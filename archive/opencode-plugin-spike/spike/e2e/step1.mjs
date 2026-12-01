// Step 1: start a session through the real UI and inspect the timeline DOM the plugin relies on.
import { chromium } from "playwright-core"

const browser = await chromium.connectOverCDP("http://127.0.0.1:9333")
const page = browser.contexts()[0].pages().find((p) => p.url().startsWith("oc://renderer"))
page.setDefaultTimeout(30000)

const composer = page.locator('[contenteditable="true"], textarea').first()
await composer.click()
await page.keyboard.type("REVIEW the PR: give me the main aspects")
await page.keyboard.press("Enter")
await page.getByText("Main aspects of the PR").first().waitFor()
await page.waitForTimeout(1500)

await composer.click()
await page.keyboard.type("LATER TURN that the branch must not see")
await page.keyboard.press("Enter")
await page.getByText("BRANCH ANSWER").first().waitFor()
await page.waitForTimeout(1500)
await page.screenshot({ path: "/home/claude/spike/e2e/02-session.png" })

console.log(
  JSON.stringify(
    await page.evaluate(() => ({
      url: location.href,
      messages: [...document.querySelectorAll("[data-message-id]")].map((m) => ({
        id: m.getAttribute("data-message-id"),
        parts: [...m.querySelectorAll("[data-timeline-part-id]")].map((p) => ({
          id: p.getAttribute("data-timeline-part-id"),
          body: !!p.querySelector('[data-slot="text-part-body"]'),
          text: p.textContent.slice(0, 60),
        })),
      })),
    })),
    null,
    1,
  ),
)
await browser.close()
