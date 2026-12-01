// Checks every place the desktop app lists sessions for the branch titles.
import fs from "node:fs"
import { chromium } from "playwright-core"

const BRANCH_TITLES = ["Why does this lock the table", "Nested: can you go deeper"]
const browser = await chromium.connectOverCDP("http://127.0.0.1:9333")
const page = browser.contexts()[0].pages().find((p) => p.url().startsWith("oc://renderer"))
page.setDefaultTimeout(15000)
const results = []
const report = (where, text) => {
  const leaked = BRANCH_TITLES.filter((title) => text.includes(title))
  results.push({ where, leaked, sample: text.slice(0, 400).replace(/\n+/g, " | ") })
  console.log(`${leaked.length ? "LEAK" : "ok  "}  ${where}${leaked.length ? `: ${leaked.join(", ")}` : ""}`)
}

// Titlebar tabs: branches opened with "Open branch" are tabs, by design.
const tabs = await page.evaluate(() =>
  [...document.querySelectorAll("button[aria-label='Close tab']")].map((b) => b.parentElement?.innerText.trim()),
)
console.log("open tabs:", JSON.stringify(tabs))

// Home: the project's session list.
await page.getByRole("button", { name: "Home" }).click()
await page.waitForTimeout(1500)
await page.screenshot({ path: "/home/claude/spike/e2e/11-home.png" })
report("Home session list", await page.evaluate(() => document.body.innerText))

// Search sessions palette (empty query lists recent sessions).
await page.getByRole("button", { name: "Search sessions" }).click()
await page.waitForTimeout(1200)
await page.screenshot({ path: "/home/claude/spike/e2e/12-search.png" })
report("Search sessions (empty query)", await page.evaluate(() => document.querySelector("[role=dialog]")?.innerText ?? ""))
await page.keyboard.type("lock the table")
await page.waitForTimeout(1200)
await page.screenshot({ path: "/home/claude/spike/e2e/13-search-query.png" })
report("Search sessions (query 'lock the table')", await page.evaluate(() => document.querySelector("[role=dialog]")?.innerText ?? ""))
await page.keyboard.press("Escape")

fs.writeFileSync("/home/claude/spike/e2e/lists-results.json", JSON.stringify({ tabs, results }, null, 2))
await browser.close()
