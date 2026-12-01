// Connects to the running desktop app over CDP and saves a screenshot. Usage: node shot.mjs <name>
import { chromium } from "playwright-core"

const browser = await chromium.connectOverCDP("http://127.0.0.1:9333")
const page = browser.contexts()[0].pages().find((p) => p.url().startsWith("oc://renderer"))
await page.screenshot({ path: `/home/claude/spike/e2e/${process.argv[2] ?? "shot"}.png` })
console.log(page.url(), await page.title())
console.log((await page.evaluate(() => document.body.innerText)).slice(0, 1500))
await browser.close()
