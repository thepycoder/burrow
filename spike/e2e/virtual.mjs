// Does the highlight survive the virtualized timeline unmounting and remounting the anchored message?
import fs from "node:fs"
import { chromium } from "playwright-core"

const { parentID } = JSON.parse(fs.readFileSync("/home/claude/spike/e2e/e2e-results.json", "utf8"))
const browser = await chromium.connectOverCDP("http://127.0.0.1:9333")
const page = browser.contexts()[0].pages().find((p) => p.url().startsWith("oc://renderer"))
page.setDefaultTimeout(20000)

// Route the parent tab.
await page.locator("[data-slot], div, span").filter({ hasText: /^## Main aspects of the PR$/ }).first().click()
await page.waitForFunction((id) => window.__burrow?.session === id, parentID)
await page.waitForTimeout(1500)

const result = await page.evaluate(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
  const anchorPart = () => {
    const ids = window.__burrow.painted.length ? null : null
    return document.querySelectorAll("[data-timeline-part-id]").length
  }
  const part = document.querySelector('[data-slot="text-part-body"]')
  let scroller = part?.parentElement
  while (scroller && !(scroller.scrollHeight > scroller.clientHeight + 10 && /(auto|scroll)/.test(getComputedStyle(scroller).overflowY)))
    scroller = scroller.parentElement
  const has = (text) => [...document.querySelectorAll('[data-slot="text-part-body"]')].some((b) => b.textContent.includes(text))
  const sample = () => ({
    scrollTop: Math.round(scroller.scrollTop),
    parts: document.querySelectorAll("[data-timeline-part-id]").length,
    anchoredMounted: has("The migration adds a non-null column without a default value, which locks"),
    painted: window.__burrow.painted.length,
  })
  const log = { height: scroller.scrollHeight, client: scroller.clientHeight }
  scroller.scrollTop = scroller.scrollHeight
  await sleep(1200)
  log.bottom = sample()
  // Walk back up to the top in steps, as a user would.
  for (let i = 0; i < 60 && scroller.scrollTop > 0; i++) {
    scroller.scrollTop = Math.max(0, scroller.scrollTop - 1200)
    await sleep(120)
  }
  await sleep(1200)
  log.top = sample()
  // Find the anchored paragraph again and centre it.
  for (const body of document.querySelectorAll('[data-slot="text-part-body"]')) {
    const el = [...body.querySelectorAll("p")].find((p) => p.textContent.startsWith("The migration adds"))
    if (el) {
      el.scrollIntoView({ block: "center" })
      break
    }
  }
  await sleep(800)
  log.atAnchor = sample()
  log.paintedText = window.__burrow.painted.map((p) => p.text)
  return log
})
console.log(JSON.stringify(result, null, 1))
await page.screenshot({ path: "/home/claude/spike/e2e/14-after-virtual-scroll.png" })
fs.writeFileSync("/home/claude/spike/e2e/virtual-results.json", JSON.stringify(result, null, 2))
await browser.close()
