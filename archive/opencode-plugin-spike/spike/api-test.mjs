// Spike part 1: can an archived fork stand in for a hidden, anchored branch?
// Usage: node api-test.mjs <baseURL> <password> <directory>
import fs from "node:fs"

const [base, password, directory] = process.argv.slice(2)
const auth = "Basic " + Buffer.from(`opencode:${password}`).toString("base64")
const mockLog = new URL("./mock/requests.jsonl", import.meta.url).pathname

async function api(method, path, body) {
  const res = await fetch(base + path, {
    method,
    headers: { authorization: auth, "content-type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  const text = await res.text()
  let json
  try {
    json = JSON.parse(text)
  } catch {
    json = text
  }
  if (!res.ok) throw new Error(`${method} ${path} → ${res.status}: ${text.slice(0, 400)}`)
  return json?.data ?? json
}

const messages = async (id) => (await api("GET", `/api/session/${id}/message`)).slice().reverse() // oldest first

async function promptAndWait(id, text, metadata) {
  const before = (await messages(id)).filter((m) => m.type === "idle").length
  const user = await api("POST", `/api/session/${id}/prompt`, { text, ...(metadata ? { metadata } : {}) })
  for (let i = 0; i < 100; i++) {
    const list = await messages(id)
    if (list.filter((m) => m.type === "idle").length > before) return { user, list }
    await new Promise((r) => setTimeout(r, 200))
  }
  throw new Error(`timed out waiting for ${id}`)
}

const mockRequests = () =>
  fs
    .readFileSync(mockLog, "utf8")
    .trim()
    .split("\n")
    .map((l) => JSON.parse(l))
const results = []
const check = (name, ok, detail) => {
  results.push({ name, ok: !!ok, detail })
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail ? `  — ${detail}` : ""}`)
}
const ids = (list) => list.filter((s) => s.id).map((s) => s.id)

// 1. Parent thread with two turns, so we can check the fork excludes the later one.
const parent = await api("POST", "/api/session", { title: "PR review", location: { directory } })
const t1 = await promptAndWait(parent.id, "REVIEW the PR: give me the main aspects")
const a1 = t1.list.filter((m) => m.type === "assistant").at(-1)
const t2 = await promptAndWait(parent.id, "LATER TURN that the branch must not see")
const u2 = t2.list.find((m) => m.type === "user" && m.text?.startsWith("LATER TURN"))
check("parent has two turns", a1 && u2, `a1=${a1?.id} u2=${u2?.id}`)

// 2. Fork through the highlighted assistant message: before = the next user message.
const fork = await api("POST", `/api/session/${parent.id}/fork`, { before: u2.id })
check("fork records its source", fork.fork?.sessionID === parent.id, JSON.stringify(fork.fork))
check("fork is not a child (parentID unset)", !fork.parentID, `parentID=${fork.parentID}`)
const forkCopied = await messages(fork.id)
check(
  "fork copied history up to the highlighted answer only",
  forkCopied.some((m) => m.type === "assistant") && !forkCopied.some((m) => m.text?.startsWith("LATER TURN")),
  forkCopied.map((m) => m.type).join(","),
)
check("fork title", true, fork.title)

// 3. Anchor lives in session metadata; archive it to hide it.
const selected = "The migration adds a non-null column without a default value"
const text = a1.content.find((p) => p.type === "text").text
const start = text.indexOf(selected)
const anchor = {
  sessionID: parent.id,
  messageID: a1.id,
  part: 0,
  quote: { exact: selected, prefix: text.slice(Math.max(0, start - 32), start), suffix: text.slice(start + selected.length, start + selected.length + 32) },
  offsets: [start, start + selected.length],
}
await api("PATCH", `/api/session/${fork.id}`, { archived: true, metadata: { burrow: { anchor } } })
const updated = await api("GET", `/api/session/${fork.id}`)
check("archive + metadata stored", updated.time?.archived && updated.metadata?.burrow?.anchor?.messageID === a1.id)

// 4. The real question: does an archived fork still answer?
const mockBefore = mockRequests().length
const question = `> ${selected}\n\nWhy does this lock the table, and what is the safe pattern?`
let branchTurn
try {
  branchTurn = await promptAndWait(fork.id, question, { burrow: { quote: anchor.quote } })
  check("archived fork accepts a prompt", true)
} catch (error) {
  check("archived fork accepts a prompt", false, String(error))
}
const reply = branchTurn?.list.filter((m) => m.type === "assistant").at(-1)
check("archived fork produced an answer", reply?.content?.[0]?.text?.startsWith("BRANCH ANSWER"), reply?.content?.[0]?.text?.split("\n")[0])

const sent = mockRequests().slice(mockBefore).find((r) => r.url.includes("chat/completions"))?.body
const roles = sent?.messages?.map((m) => m.role) ?? []
const sentText = JSON.stringify(sent?.messages ?? [])
check("model saw the parent answer", sentText.includes("Main aspects of the PR"))
check("model did not see the later parent turn", !sentText.includes("LATER TURN"))
check("model saw the quote", sentText.includes(selected), `roles=${roles.join(",")}`)

const after = await api("GET", `/api/session/${fork.id}`)
check("still archived after prompting", !!after.time?.archived, `archived=${after.time?.archived}`)
check("metadata survives prompting", after.metadata?.burrow?.anchor?.offsets?.[0] === start)

// 5. Visibility in lists.
const all = await api("GET", `/api/session?directory=${encodeURIComponent(directory)}`)
check("unfiltered list still includes the archived fork (clients must filter)", ids(all).includes(fork.id))
const live = await api("GET", `/api/session?directory=${encodeURIComponent(directory)}&archived=false`)
check("archived=false list hides it", !ids(live).includes(fork.id))
const archived = await api("GET", `/api/session?directory=${encodeURIComponent(directory)}&archived=true`)
check("archived=true list finds it", ids(archived).includes(fork.id))

// 6. A fork of a fork (nesting) behaves the same.
const forkMsgs = await messages(fork.id)
const lastAssistant = forkMsgs.filter((m) => m.type === "assistant").at(-1)
const nested = await api("POST", `/api/session/${fork.id}/fork`, {})
await api("PATCH", `/api/session/${nested.id}`, {
  archived: true,
  metadata: { burrow: { anchor: { sessionID: fork.id, messageID: lastAssistant.id } } },
})
const nestedTurn = await promptAndWait(nested.id, "> Context had\n\nNested question")
check("nested fork answers", nestedTurn.list.some((m) => m.type === "assistant" && m.content?.[0]?.text?.startsWith("BRANCH ANSWER")))
check("nested fork points at the branch", (await api("GET", `/api/session/${nested.id}`)).fork?.sessionID === fork.id)

// 7. Alternative: a real child session (parentID) — hidden natively, but starts empty.
const child = await api("POST", "/api/session", { parentID: parent.id, title: "child probe", location: { directory } })
const childTurn = await promptAndWait(child.id, "child question")
const childReq = mockRequests().at(-1)?.body
check("child session answers", childTurn.list.some((m) => m.type === "assistant"))
check(
  "child session has no parent history",
  !JSON.stringify(childReq?.messages ?? []).includes("Main aspects of the PR"),
  `${childReq?.messages?.length} messages sent`,
)

fs.writeFileSync(new URL("./api-results.json", import.meta.url), JSON.stringify({ parent: parent.id, fork: fork.id, nested: nested.id, results }, null, 2))
console.log(`\n${results.filter((r) => r.ok).length}/${results.length} passed`)
