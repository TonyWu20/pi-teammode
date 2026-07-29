# TODOS

## Nudge mechanism missing for `verifying` state

`index.ts:651` — the nudge state gate only covers `forming` and `active`. When a team session enters `verifying`, non-Alpha agents are asked to review the summary and post `[[VERIFY: APPROVED|REVISION_NEEDED]]`, but the nudging mechanism won't prod them if they go silent. The session hangs indefinitely waiting for approvals.

**Fix:** Add `"verifying"` to the state gate:

```
if (config.state !== "forming" && config.state !== "active" && config.state !== "verifying") return;
```

## `/team execute <agent-name>` should accept an optional message

Allow attached instructions with the execute command, e.g. `/team execute bob -- fix the null check and add a test`. This would inject the extra message into the executor's inbox alongside the existing execute prompt, avoiding the need for a separate follow-up message.

## Rename `/team release` to `/team lock`

The current `/team release` name is confusing — it doesn't "release" agents, it constrains them back to only touching team session artifacts. `/team lock` better conveys what actually happens: agents are locked down to the sandbox.

---

## `repliesTo` normalization should be server-side

`dashboard.ts` — `repliesTo` from markdown metadata (e.g. `"001-foo.md"`) doesn't match the `file` key format (`"topics/001-foo.md"`). Currently normalized in frontend `assignThreads()` (line 1280), but server-side `computeDepths()` also uses unnormalized `repliesTo` via `byFile.has(t.repliesTo)`.

**Fix:** Normalize `repliesTo` in `buildDashboardData()` (server-side) so both `computeDepths()` and frontend consumers benefit from a single source of truth. Same normalization logic as `assignThreads`: try `topics/` prefix, `.md` suffix, partial match.

---

## `summaryScroll` preservation has same scroll-loss bug

`dashboard.ts` `captureState()` — reads `summaryPane.scrollTop` from `#tab-summary` which may have `display: none` when another tab is active. Hidden elements return `scrollTop = 0`, permanently losing the summary scroll position on SSE updates.

**Fix:** Apply the same visibility-guard pattern used for `boardScroll` (line 1198):

```javascript
var summaryTabPane = document.getElementById('tab-summary');
if (summaryTabPane && summaryTabPane.classList.contains('active')) {
  var summaryPane = document.getElementById('tab-summary');
  USER_STATE.summaryScroll = summaryPane ? summaryPane.scrollTop : 0;
}
```

---

## Board vertical scrolling — DONE ✅

Fixed: `.board-container` now uses `align-items: stretch` + `.board-column` has `overflow-y: auto` for per-column Kanban scrolling. Responsive breakpoint resets to `overflow-y: visible` when stacked vertically.
