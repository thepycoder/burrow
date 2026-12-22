// The sent time under a prompt, as the desktop's (`ui::conv::sent_label`).
// Run: node --test 'crates/burrowd/web/tests/*.test.mjs'

import assert from "node:assert/strict";
import { test } from "node:test";
import { sentAt } from "../util.js";

test("sent times get shorter the closer they are", () => {
  const now = new Date(2026, 11, 22, 10, 0);
  const at = (...a) => new Date(...a).getTime();
  assert.equal(sentAt(at(2026, 11, 22, 8, 5), now), "08:05");
  assert.equal(sentAt(at(2026, 11, 21, 23, 59), now), "Mon 23:59");
  assert.equal(sentAt(at(2026, 11, 16, 9, 0), now), "Wed 09:00");
  assert.equal(sentAt(at(2026, 11, 15, 9, 0), now), "15 Dec 09:00");
  assert.equal(sentAt(at(2025, 11, 30, 17, 45), now), "30 Dec 2025 17:45");
});
