// Everything that depends on the app's timeline DOM lives here. The SDK has no timeline hooks yet, so this module is
// the workaround: it reads the app's own data attributes and paints with the CSS Custom Highlight API. When upstream
// grows a selection-action and text-mark registry, this file is what gets replaced.

export const HIGHLIGHT = "burrow-anchor"
export const HIGHLIGHT_FOCUS = "burrow-anchor-focus"

const PART = "[data-timeline-part-id]"
const MESSAGE = "[data-message-id]"
const BODY = '[data-slot="text-part-body"]'

/** Where a branch hangs off its parent: a passage of one text part of one message. */
export interface Anchor {
  readonly sessionID: string
  /** The message that holds the passage (the assistant message, not the turn). */
  readonly messageID: string
  /** The timeline's part id, `${messageID}:${kind}:${index}`. */
  readonly partID: string
  /** Offsets into the rendered text of the part body (textContent), as the app's own quotes use. */
  readonly start: number
  readonly end: number
  readonly quote: { readonly exact: string; readonly prefix: string; readonly suffix: string }
}

const elementOf = (node: Node | null): Element | null =>
  node ? (node instanceof Element ? node : node.parentElement) : null

/** Reads the current selection as an anchor, or undefined when it is not inside one message text part. */
export function anchorFromSelection(selection: Selection | null, sessionID: string): Anchor | undefined {
  if (!selection || selection.isCollapsed || selection.rangeCount === 0) return undefined
  const range = selection.getRangeAt(0)
  const start = elementOf(range.startContainer)
  const part = start?.closest(PART)
  const message = part?.closest(MESSAGE)
  const body = start?.closest(BODY) ?? part?.querySelector(BODY)
  const partID = part?.getAttribute("data-timeline-part-id")
  // `data-message-id` on a timeline row is the turn's user message; the part id starts with the message that owns it.
  const messageID = partID?.split(":")[0]
  if (!part || !message || !body || !partID || !messageID?.startsWith("msg_")) return undefined

  const text = body.textContent ?? ""
  const offset = (container: Node, at: number) => {
    const before = document.createRange()
    before.selectNodeContents(body)
    before.setEnd(container, at)
    return before.toString().length
  }
  const from = body.contains(range.startContainer) ? offset(range.startContainer, range.startOffset) : 0
  const to = body.contains(range.endContainer) ? offset(range.endContainer, range.endOffset) : text.length
  const exact = text.slice(from, to)
  if (!exact.trim()) return undefined

  return {
    sessionID,
    messageID,
    partID,
    start: from,
    end: to,
    quote: { exact, prefix: text.slice(Math.max(0, from - 32), from), suffix: text.slice(to, to + 32) },
  }
}

/** Finds where the anchor's quote sits in `text` now: the stored offsets, else the occurrence nearest them. */
function locate(text: string, anchor: Anchor): [number, number] | undefined {
  const { exact, prefix } = anchor.quote
  if (text.slice(anchor.start, anchor.end) === exact) return [anchor.start, anchor.end]
  let best: number | undefined
  for (let at = text.indexOf(exact); at !== -1; at = text.indexOf(exact, at + 1)) {
    const score = Math.abs(at - anchor.start) - (text.slice(Math.max(0, at - prefix.length), at) === prefix ? 1e6 : 0)
    if (best === undefined || score < Math.abs(best - anchor.start)) best = at
  }
  return best === undefined ? undefined : [best, best + exact.length]
}

function point(body: Element, offset: number): [Text, number] | undefined {
  const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT)
  let seen = 0
  let last: Text | undefined
  for (let node = walker.nextNode() as Text | null; node; node = walker.nextNode() as Text | null) {
    if (offset <= seen + node.data.length) return [node, offset - seen]
    seen += node.data.length
    last = node
  }
  return last ? [last, last.data.length] : undefined
}

/** Ranges for an anchor in the currently mounted timeline; empty while its message is virtualized away. */
export function rangesFor(anchor: Anchor): Range[] {
  const selector = `${PART.slice(0, -1)}="${CSS.escape(anchor.partID)}"]`
  return [...document.querySelectorAll(selector)].flatMap((part) => {
    const body = part.querySelector(BODY)
    if (!body) return []
    const found = locate(body.textContent ?? "", anchor)
    const from = found && point(body, found[0])
    const to = found && point(body, found[1])
    if (!from || !to) return []
    const range = document.createRange()
    range.setStart(from[0], from[1])
    range.setEnd(to[0], to[1])
    return [range]
  })
}

/** The anchor range under a viewport point, for clicks on a highlight. */
export function hit<T extends { range: Range }>(painted: readonly T[], x: number, y: number): T | undefined {
  const caret = document.caretPositionFromPoint?.(x, y)
  if (!caret) return undefined
  return painted.find(({ range }) => {
    try {
      return range.isPointInRange(caret.offsetNode, caret.offset)
    } catch {
      return false
    }
  })
}
