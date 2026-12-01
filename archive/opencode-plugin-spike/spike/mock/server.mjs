// Minimal OpenAI-compatible chat-completions mock for the burrow spike.
// Logs every request body to requests.jsonl and streams a deterministic answer.
import http from "node:http"
import fs from "node:fs"
import path from "node:path"

const port = Number(process.argv[2] ?? 4010)
const logFile = path.join(path.dirname(new URL(import.meta.url).pathname), "requests.jsonl")

const textOf = (content) =>
  typeof content === "string"
    ? content
    : Array.isArray(content)
      ? content.map((part) => (typeof part === "string" ? part : (part.text ?? ""))).join("\n")
      : ""

function answer(messages) {
  const users = messages.filter((m) => m.role === "user")
  const assistants = messages.filter((m) => m.role === "assistant")
  const last = textOf(users.at(-1)?.content ?? "")
  const system = messages.find((m) => m.role === "system")

  if (/generate a title|title for (this|the) (conversation|session)|short title/i.test(textOf(system?.content ?? "") + last))
    return "Mock title"

  if (/REVIEW/.test(last)) {
    const filler = (topic) =>
      Array.from(
        { length: 6 },
        (_, i) =>
          `Paragraph ${i + 1} on ${topic}: the change touches several modules and this sentence exists only so the timeline is long enough to scroll and virtualize.`,
      ).join("\n\n")
    return [
      "## Main aspects of the PR",
      "",
      "### 1. Error handling",
      "The retry loop swallows timeouts instead of surfacing them to the caller.",
      "",
      filler("error handling"),
      "",
      "### 2. Database migration",
      "The migration adds a non-null column without a default value, which locks the table.",
      "",
      filler("the migration"),
      "",
      "### 3. Test coverage",
      "The new parser has no tests for empty input or unicode separators.",
      "",
      filler("tests"),
    ].join("\n")
  }

  return [
    `BRANCH ANSWER. Context had ${messages.length} messages (${users.length} user, ${assistants.length} assistant).`,
    `Last user text was: «${last.replace(/\s+/g, " ").slice(0, 400)}»`,
    "",
    "A second paragraph so the branch has some body to show in the rail.",
  ].join("\n")
}

const server = http.createServer((req, res) => {
  let body = ""
  req.on("data", (chunk) => (body += chunk))
  req.on("end", () => {
    let json = {}
    try {
      json = JSON.parse(body || "{}")
    } catch {}
    fs.appendFileSync(logFile, JSON.stringify({ t: Date.now(), url: req.url, method: req.method, body: json }) + "\n")

    if (req.method === "GET" && req.url.endsWith("/models")) {
      res.writeHead(200, { "content-type": "application/json" })
      res.end(JSON.stringify({ object: "list", data: [{ id: "mock-1", object: "model" }] }))
      return
    }
    if (!req.url.includes("/chat/completions")) {
      res.writeHead(404, { "content-type": "application/json" })
      res.end(JSON.stringify({ error: { message: `mock: unsupported ${req.url}` } }))
      return
    }

    const text = answer(json.messages ?? [])
    const id = `chatcmpl-${Date.now()}`
    const base = { id, object: "chat.completion.chunk", created: Math.floor(Date.now() / 1000), model: json.model }

    if (!json.stream) {
      res.writeHead(200, { "content-type": "application/json" })
      res.end(
        JSON.stringify({
          ...base,
          object: "chat.completion",
          choices: [{ index: 0, message: { role: "assistant", content: text }, finish_reason: "stop" }],
          usage: { prompt_tokens: 10, completion_tokens: 10, total_tokens: 20 },
        }),
      )
      return
    }

    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache", connection: "keep-alive" })
    const send = (obj) => res.write(`data: ${JSON.stringify(obj)}\n\n`)
    send({ ...base, choices: [{ index: 0, delta: { role: "assistant", content: "" }, finish_reason: null }] })
    const pieces = text.match(/[\s\S]{1,80}/g) ?? [""]
    for (const piece of pieces) send({ ...base, choices: [{ index: 0, delta: { content: piece }, finish_reason: null }] })
    send({
      ...base,
      choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
      usage: { prompt_tokens: 10, completion_tokens: 10, total_tokens: 20 },
    })
    res.write("data: [DONE]\n\n")
    res.end()
  })
})

server.listen(port, "127.0.0.1", () => console.log(`mock llm on http://127.0.0.1:${port}`))
