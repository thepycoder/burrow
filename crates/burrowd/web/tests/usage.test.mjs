// The agents' quota use (view::usage_summary's twin).
// Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { apply, usageSummary } from "../model.js";

const lim = (group, window, used, resets_at = null) => ({ group, window, used, resets_at });

test("usage lines, by group, with resets", () => {
  apply({ type: "snapshot", threads: [], active: [], settings: [], usage: [] });
  assert.equal(usageSummary("claude", 0), null);
  apply({
    type: "agent_usage",
    usage: [
      { backend: "claude", checked_at: 1000, limits: [lim("", "5h", 1.9, 1000 + 3600000 + 20 * 60000), lim("", "week", 17, 500)] },
      {
        backend: "antigravity",
        checked_at: 1000,
        limits: [lim("Gemini", "5h", 74.3), lim("Gemini", "week", 51.2), lim("Claude & GPT", "5h", 0)],
        error: "timed out",
      },
      { backend: "copilot", checked_at: 0, limits: [], error: "not signed in" },
    ],
  });
  const c = usageSummary("claude", 1000);
  assert.equal(c.line, "5h 2% · week 0%");
  assert.equal(c.detail, "5h: 2% used, resets in 1 h 20 min\nweek: 0% used (reset since)\nChecked under a minute ago");
  assert.equal(c.maxUsed, 1.9);
  const a = usageSummary("antigravity", 1000);
  assert.equal(a.line, "Gemini 5h 74% · week 51% · Claude & GPT 5h 0%");
  assert.ok(a.detail.endsWith("Last check failed: timed out"));
  assert.equal(usageSummary("copilot", 1000).line, "Usage unknown: not signed in");
});
