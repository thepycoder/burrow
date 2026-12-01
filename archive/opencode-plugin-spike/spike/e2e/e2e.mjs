// End-to-end spike check in the official OpenCode Desktop 2.2.7 with the burrow plugin loaded.
// Assumes step1.mjs already created the parent session ("REVIEW…" then "LATER TURN…") and it is the routed tab.
import fs from "node:fs"
import { chromium } from "playwright-core"

const SELECT = "The migration adds a non-null column without a default value"
const QUESTION = "Why does this lock the table, and what is the safe pattern?"
const NESTED_SELECT = "A second paragraph so the branch has some body"
const NESTED_QUESTION = "Nested: can you go deeper on this?"
const shots = "/home/claude/spike/e2e"
const mockLog = "/home/claude/spike/mock/requests.jsonl"

const results = []
const check = (name, ok, detail) => {
  results.push({ name, ok: !!ok, detail })
  console.log(`${ok ? "PASS" : "FAIL"}  ${name}${detail !== undefined ? `  — ${typeof detail === "string" ? detail : JSON.stringify(detail)}` : ""}`)
}

const browser = await chromium.connectOverCDP("http://127.0.0.1:9333")
const page = browser.contexts()[0].pages().find((p) => p.url().startsWith("oc://renderer"))
page.setDefaultTimeout(30000)
const burrow = () => page.evaluate(() => window.__burrow)
const until = async (fn, what, ms = 30000) => {
  const end = Date.now() + ms
  for (;;) {
    const value = await fn()
    if (value) return value
    if (Date.now() > end) throw new Error(`timed out: ${what}`)
    await page.waitForTimeout(250)
  }
}

/** Selects `text` inside a rendered text part with a real mouse drag; returns what the browser selected. */
async function dragSelect(text) {
  const box = await page.evaluate((needle) => {
    for (const body of document.querySelectorAll('[data-slot="text-part-body"]')) {
      const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT)
      for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        const at = node.data.indexOf(needle)
        if (at === -1) continue
        node.parentElement.scrollIntoView({ block: "center" })
        const range = document.createRange()
        range.setStart(node, at)
        range.setEnd(node, at + needle.length)
        const rects = [...range.getClientRects()]
        const first = rects[0]
        const last = rects.at(-1)
        return { x1: first.left + 1, y1: first.top + first.height / 2, x2: last.right - 1, y2: last.top + last.height / 2 }
      }
    }
    return null
  }, text)
  if (!box) throw new Error(`text not found in timeline: ${text}`)
  await page.waitForTimeout(300)
  // scrollIntoView moved things; measure again.
  const again = await page.evaluate((needle) => {
    for (const body of document.querySelectorAll('[data-slot="text-part-body"]')) {
      const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT)
      for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        const at = node.data.indexOf(needle)
        if (at === -1) continue
        const range = document.createRange()
        range.setStart(node, at)
        range.setEnd(node, at + needle.length)
        const rects = [...range.getClientRects()]
        return { x1: rects[0].left + 1, y1: rects[0].top + rects[0].height / 2, x2: rects.at(-1).right - 1, y2: rects.at(-1).top + rects.at(-1).height / 2 }
      }
    }
  }, text)
  await page.mouse.move(again.x1, again.y1)
  await page.mouse.down()
  await page.mouse.move((again.x1 + again.x2) / 2, again.y2, { steps: 5 })
  await page.mouse.move(again.x2, again.y2, { steps: 5 })
  await page.mouse.up()
  await page.waitForTimeout(300)
  return page.evaluate(() => window.getSelection().toString())
}

async function askBranch(question) {
  await page.keyboard.press("Control+Shift+K")
  const dialog = page.getByRole("dialog").filter({ hasText: "Ask in a branch" })
  await dialog.waitFor()
  await page.screenshot({ path: `${shots}/04-dialog.png` })
  await page.keyboard.type(question)
  await page.keyboard.press("Enter")
  await dialog.waitFor({ state: "hidden" })
}

const mockRequests = () => fs.readFileSync(mockLog, "utf8").trim().split("\n").map((line) => JSON.parse(line).body)

// ---- 1. Select a passage in the parent answer and branch from it.
const parentID = (await burrow()).session
check("routed on the parent session", parentID?.startsWith("ses_"), parentID)
const selected = await dragSelect(SELECT)
check("mouse drag selected the passage", selected.trim() === SELECT, selected)
await page.screenshot({ path: `${shots}/03-selected.png` })
const before = mockRequests().length
await askBranch(QUESTION)

const state = await until(async () => {
  const s = await burrow()
  return s.branches.length === 1 && s.painted.length === 1 ? s : undefined
}, "branch listed and painted")
const branchID = state.branches[0]
check("branch created and highlight painted on the exact passage", state.painted[0].text === SELECT, state.painted[0].text)

const card = page.locator(`[data-burrow-branch="${branchID}"]`)
await card.waitFor()
await until(async () => (await card.textContent()).includes("BRANCH ANSWER"), "answer in the rail")
check("rail card shows quote, question and answer", (await card.textContent()).includes(QUESTION))
check("new branch is focused in the rail", (await card.getAttribute("data-focused")) === "true")
await page.mouse.click(5, 300) // clear the selection so the highlight is visible
await page.waitForTimeout(500)
await page.screenshot({ path: `${shots}/05-branch-rail.png` })

const sent = mockRequests().slice(before).find((body) => JSON.stringify(body.messages ?? []).includes(QUESTION))
const sentText = JSON.stringify(sent?.messages ?? [])
check("branch model call saw the parent answer", sentText.includes("Main aspects of the PR"))
check("branch model call did not see the later parent turn", !sentText.includes("LATER TURN"))
check("branch model call saw the quoted passage", sentText.includes(SELECT))

// ---- 2. The sidebar does not list the branch.
await page.waitForTimeout(300)
const sidebarButton = page.locator("button").first()
await sidebarButton.click()
await page.waitForTimeout(800)
await page.screenshot({ path: `${shots}/06-sidebar.png` })
const sidebar = await page.evaluate(() => {
  const nav = document.querySelector("nav, aside, [data-component='sidebar'], [data-slot='sidebar']")
  return nav ? nav.innerText : document.body.innerText
})
check("sidebar does not list the branch", !sidebar.includes(QUESTION), sidebar.slice(0, 300).replace(/\n/g, " | "))
await page.keyboard.press("Escape")
await sidebarButton.click().catch(() => {})
await page.waitForTimeout(500)

// ---- 3. Click on the highlight focuses its card.
await page.evaluate(() => {
  CSS.highlights.get("burrow-anchor-focus")?.clear()
})
const center = await page.evaluate((needle) => {
  for (const body of document.querySelectorAll('[data-slot="text-part-body"]')) {
    const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT)
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const at = node.data.indexOf(needle)
      if (at === -1) continue
      node.parentElement.scrollIntoView({ block: "center" })
      const range = document.createRange()
      range.setStart(node, at + 5)
      range.setEnd(node, at + 15)
      const r = range.getBoundingClientRect()
      return { x: r.left + r.width / 2, y: r.top + r.height / 2 }
    }
  }
}, SELECT)
await page.evaluate(() => document.querySelector("[data-burrow-branch]")?.setAttribute("data-focused", "false"))
await page.mouse.click(center.x, center.y)
await page.waitForTimeout(500)
check("clicking the highlight focuses its branch", (await burrow()).focused === branchID)

// ---- 4. Open the branch: full timeline, rail shows the way back up.
await card.getByRole("button", { name: /Open branch/ }).click()
await until(async () => (await burrow()).session === branchID, "branch routed")
await until(async () => (await burrow()).parent === parentID, "branch knows its parent")
await page.getByText("BRANCH ANSWER").first().waitFor()
check("branch opens as a full session with its parent link", true)
await page.waitForTimeout(800)
await page.screenshot({ path: `${shots}/07-branch-open.png` })

// ---- 5. Nested branch from inside the branch.
const nestedSelected = await dragSelect(NESTED_SELECT)
check("selected text inside the branch answer", nestedSelected.trim() === NESTED_SELECT, nestedSelected)
await askBranch(NESTED_QUESTION)
const nested = await until(async () => {
  const s = await burrow()
  return s.session === branchID && s.branches.length === 1 && s.painted.length === 1 ? s : undefined
}, "nested branch painted")
check("nested branch anchored inside the branch", nested.painted[0].text === NESTED_SELECT, nested.painted[0].text)
await page.mouse.click(5, 300)
await page.waitForTimeout(1500)
await page.screenshot({ path: `${shots}/08-nested.png` })

// ---- 6. Back up to the parent: the timeline remounts and the highlight is repainted.
await page.getByRole("button", { name: /Back to parent/ }).click()
const back = await until(async () => {
  const s = await burrow()
  return s.session === parentID && s.painted.length === 1 ? s : undefined
}, "parent repainted after navigation")
check("highlight repainted after the parent timeline remounts", back.painted[0].text === SELECT)
await page.waitForTimeout(800)
await page.screenshot({ path: `${shots}/09-back-to-parent.png` })

// ---- 7. Scroll away and back (virtualized timeline).
const scroll = await page.evaluate(async () => {
  const part = document.querySelector('[data-slot="text-part-body"]')
  let scroller = part?.parentElement
  while (scroller && !(scroller.scrollHeight > scroller.clientHeight + 10 && /(auto|scroll)/.test(getComputedStyle(scroller).overflowY)))
    scroller = scroller.parentElement
  if (!scroller) return { scroller: false }
  scroller.scrollTop = scroller.scrollHeight
  await new Promise((r) => setTimeout(r, 600))
  const atBottom = window.__burrow.painted.length
  scroller.scrollTop = 0
  await new Promise((r) => setTimeout(r, 600))
  return { scroller: true, height: scroller.scrollHeight, client: scroller.clientHeight, atBottom, atTop: window.__burrow.painted.length }
})
check("highlight survives scrolling the timeline", scroll.atTop === 1, scroll)

fs.writeFileSync(`${shots}/e2e-results.json`, JSON.stringify({ parentID, branchID, results }, null, 2))
console.log(`\n${results.filter((r) => r.ok).length}/${results.length} passed`)
await browser.close()
