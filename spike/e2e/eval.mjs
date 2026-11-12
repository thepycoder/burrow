// Evaluates an expression in the desktop renderer. Usage: node eval.mjs '<js expression>'
import { chromium } from "playwright-core"
const browser = await chromium.connectOverCDP("http://127.0.0.1:9333")
const page = browser.contexts()[0].pages().find((p) => p.url().startsWith("oc://renderer"))
console.log(JSON.stringify(await page.evaluate(process.argv[2]), null, 1))
await browser.close()
