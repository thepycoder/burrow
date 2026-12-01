// Branches are opencode forks: archived (so the sidebar skips them) and tagged with their anchor in session metadata.
import type { OpenCodeClient } from "@opencode/client/promise"
import type { Anchor } from "./anchor"

export interface Branch {
  readonly id: string
  readonly title: string
  readonly anchor: Anchor
  readonly question: string
  /** The branch's latest answer, if any. */
  readonly answer?: string
}

interface BurrowMeta {
  readonly anchor?: Anchor
  readonly question?: string
}

const burrowOf = (metadata: unknown): BurrowMeta | undefined =>
  metadata && typeof metadata === "object" && "burrow" in metadata
    ? ((metadata as { burrow?: BurrowMeta }).burrow ?? undefined)
    : undefined

/** Forks the session through the anchored message, hides the fork, and asks the question in it. */
/** The id of the message after `messageID`, paging oldest first (the API caps a page at 200). */
async function nextMessage(client: OpenCodeClient, sessionID: string, messageID: string) {
  let found = false
  let page = await client.message.list({ sessionID, order: "asc", limit: 200 })
  for (;;) {
    for (const message of page.data) {
      if (found) return { found, next: message.id }
      if (message.id === messageID) found = true
    }
    if (!page.cursor.next) return { found, next: undefined }
    page = await client.message.list({ sessionID, cursor: page.cursor.next, limit: 200 })
  }
}

export async function createBranch(client: OpenCodeClient, sessionID: string, anchor: Anchor, question: string) {
  const { found, next: before } = await nextMessage(client, sessionID, anchor.messageID)
  if (!found) throw new Error(`Message ${anchor.messageID} is not in session ${sessionID}`)
  // `before` is exclusive: forking before the next message keeps the highlighted answer and drops later turns.
  const fork = await client.session.fork({ sessionID, ...(before ? { before } : {}) })
  await client.session.update({
    sessionID: fork.id,
    archived: true,
    title: question.slice(0, 80),
    metadata: { burrow: { anchor: { ...anchor }, question } },
  })
  await client.session.prompt({
    sessionID: fork.id,
    text: `About this passage from your previous answer:\n\n> ${anchor.quote.exact.replace(/\n/g, "\n> ")}\n\n${question}`,
    metadata: { burrow: { quote: anchor.quote.exact } },
  })
  return fork.id
}

/** The branches anchored in `sessionID`, newest first, with their latest answer. */
export async function listBranches(client: OpenCodeClient, sessionID: string, directory: string): Promise<Branch[]> {
  const sessions = (await client.session.list({ archived: true, directory, limit: 200 })).data
  const mine = sessions.flatMap((session) => {
    const meta = burrowOf(session.metadata)
    return meta?.anchor?.sessionID === sessionID ? [{ session, meta }] : []
  })
  return Promise.all(
    mine.map(async ({ session, meta }) => {
      const last = (await client.message.list({ sessionID: session.id, order: "desc", limit: 1, type: "assistant" }))
        .data[0]
      const content = last && "content" in last && Array.isArray(last.content) ? last.content : []
      const text = content.find((part: { type?: string }) => part.type === "text") as { text?: string } | undefined
      return {
        id: session.id,
        title: session.title ?? "Branch",
        anchor: meta.anchor as Anchor,
        question: meta.question ?? "",
        answer: text?.text,
      }
    }),
  )
}

/** The anchor of `sessionID` itself when it is a branch, for navigating up. */
export async function parentOf(client: OpenCodeClient, sessionID: string): Promise<Anchor | undefined> {
  return burrowOf((await client.session.get({ sessionID })).metadata)?.anchor
}
