# TODOS

## Nudge mechanism missing for `verifying` state — DONE ✅

`index.ts:651` — the nudge state gate only covers `forming` and `active`. When a team session enters `verifying`, non-Alpha agents are asked to review the summary and post `[[VERIFY: APPROVED|REVISION_NEEDED]]`, but the nudging mechanism won't prod them if they go silent. The session hangs indefinitely waiting for approvals.

**Fix (applied):** Added `"verifying"` to the state gate + `team_summary_write` tool + structured verification + REVISION_NEEDED flow + nudge scanner state-specificity.

**Commit log**: `fb0c074`, `557714e`, `8c58ca1`

## `/team execute <agent-name>` should accept an optional message — DONE ✅

Allow attached instructions with the execute command, e.g. `/team execute bob -- fix the null check and add a test`. This would inject the extra message into the executor's inbox alongside the existing execute prompt, avoiding the need for a separate follow-up message.

**Fix (applied):** `parts.slice(2).join(" ")` parsed, passed to `setDesignatedImplementer()`, written to implementer's inbox.

## Rename `/team release` to `/team lock` — DONE ✅

The current `/team release` name is confusing — it doesn't "release" agents, it constrains them back to only touching team session artifacts. `/team lock` better conveys what actually happens: agents are locked down to the sandbox.

**Fix (applied):** `/team lock` (no aliases), 🔒 emoji, help text updated.

**Commit**: `caebbfd`, `12a3c98`

---

## `repliesTo` normalization should be server-side — DONE ✅

`dashboard.ts` — `repliesTo` from markdown metadata (e.g. `"001-foo.md"`) doesn't match the `file` key format (`"topics/001-foo.md"`). Currently normalized in frontend `assignThreads()` (line 1280), but server-side `computeDepths()` also uses unnormalized `repliesTo` via `byFile.has(t.repliesTo)`.

**Fix (applied):** Normalize `repliesTo` in `buildDashboardData()` before `computeDepths()`. Frontend normalization stripped, `console.warn` canary added.

---

## `summaryScroll` preservation has same scroll-loss bug — DONE ✅

`dashboard.ts` `captureState()` — reads `summaryPane.scrollTop` from `#tab-summary` which may have `display: none` when another tab is active. Hidden elements return `scrollTop = 0`, permanently losing the summary scroll position on SSE updates.

**Fix (applied):** Visibility guard — `classList.contains('active')` check before capturing scroll.

---

## Board vertical scrolling — DONE ✅

Fixed: `.board-container` now uses `align-items: stretch` + `.board-column` has `overflow-y: auto` for per-column Kanban scrolling. Responsive breakpoint resets to `overflow-y: visible` when stacked vertically.

---

## Socket-based verification

**Proposed in**: team-ms5i2wvh, Round 2 — conductor's design  
**Deferred**: team_summary_write built as enabling step

Dedicated socket for verification. When Alpha writes summary, socket opens. Agents write to socket with structured `{ agent, action, comment }`. Verification auto-appended to summary with agent-name headings. Dedup by last-write-wins per agent. Socket closes when unique authors ≥ N-1.

**Benefits over current `team_summary_write` tool**:
- Real-time feedback (socket events vs file polling)
- No tool-visibility issue (FP-003) — agents write to socket, not tool
- Automatic dedup (per-connection agent identity)
- Self-closing on threshold
- No board noise

**Files**: `team-manager.ts` (socket lifecycle + appended write)
