# Implementation Plan — Adversarially Reviewed (All Findings Required)

**Status**: Adversarially reviewed (Alpha + Beta + Gamma, 3+1 rounds, 27 findings → 25 consolidated).
**Files**: `index.ts`, `team-manager.ts`, `dashboard.ts`, `agent-prompt.ts`, `whiteboard.ts`
**Net lines**: ~300

---

## All Required Findings (F1–F25)

### F1: Server-side `summary_verify` socket op handler
**File**: `team-manager.ts` — socket dispatch (~line 1308)

Add explicit `msg.op === "summary_verify"` branch in `startWriteServer()`:
1. Resolve round from stored `session.verificationRound` (see F16)
2. Verify `summary-{round}.md` exists (else return error)
3. Append structured verification block: `### Verification: {agent} — APPROVED|REVISION_NEEDED\n{optional comment}\n`
4. Set `fileAuthorMap.set(summaryPath, msg.agent)` (see F15)
5. Call `checkVerificationComplete()` synchronously with idempotency guard (see F17)

### F2: Prompt update
**File**: `agent-prompt.ts`

Update `buildVerificationPrompt()` to instruct `team_summary_write` tool usage instead of raw `[[VERIFY:]]`. Add tool to system prompt. Update inbox text in `handleChanges()` to say "use `team_summary_write` tool".

### F3: Close raw write bypass
**File**: `index.ts` — tool_call interceptor

Replace `startsWith("summary")` with `/^summary(-\d+)?\.md$/`. Add agent identity check: only the first agent (Alpha) may use raw write. Allow ONLY in states other than `verifying`. During `verifying`, ALL agents must use `team_summary_write`.

### F4: Fix verification inbox path
**File**: `team-manager.ts` — `handleChanges()`

Change `summary.md` to `summary-${lastConsensus.round}.md` in inbox message.

### F5: REVISION_NEEDED flow
**File**: `team-manager.ts`

1. Any REVISION_NEEDED from non-Alpha → immediate `verifying → active`
2. Broadcast rejection reason to all agents
3. Notify Alpha with specific feedback
4. Reset approval count
5. Alpha calling `team_summary_write` → error: "Alpha does not verify own summary."

### F6: Nudge scanner state-specificity
**File**: `index.ts` — `scanConversation()`

During `verifying`: require `team_summary_write` specifically. Other team tools do NOT suppress nudge. Implement via pre-check before TEAM_TOOL_NAMES lookup.

### F7: Agent dedup + structured heading format
**File**: `team-manager.ts` — `checkVerificationComplete()`

Format: `### Verification: {AgentName} — APPROVED|REVISION_NEEDED`
Regex: `/###\s*Verification:\s*(\w+)\s*[—–-]\s*(APPROVED|REVISION_NEEDED)/`
Deduplicate by agent name. **No legacy `[[VERIFY:]]` regex fallback.**

### F8: `/team release` naming
**Files**: `index.ts` + `team-manager.ts`

Keep `/team release` with 🔓 emoji. Do NOT rename to `/team lock`. Add `/team unlock` as alias.

### F9: `ts`/`timestamp` field mismatch
**File**: `team-manager.ts`

Change `ts: Date.now()` to `timestamp: new Date().toISOString()` in `setDesignatedImplementer()` and `clearDesignatedImplementer()`.

### F10: State-aware nudge message
**File**: `index.ts`

Dynamic text per state: `verifying` → "use team_summary_write", `active` → "use team_vote", `executing` → "use team_whiteboard_write or team_topic_write".

### F11: `/team execute` state validation
**Files**: `index.ts` + `team-manager.ts`

Remove `converged`/`summarizing` from command handler gate. Add `verifying → executing` to VALID_TRANSITIONS. Reject with clear error message.

### F12: Remove dead `parseVerifyVotes()`
**File**: `whiteboard.ts`

### F13: Remove orphan `consensus.json` write
**File**: `whiteboard.ts` — `initWhiteboard()`

### F14: File existence check in `summary_verify`
**File**: `team-manager.ts` — socket handler

Return error if `summary-{round}.md` doesn't exist.

### F15: `fileAuthorMap` for `summary_verify`
**File**: `team-manager.ts` — socket handler

### F16: Store `verificationRound` on session
**File**: `team-manager.ts`

Pin `session.verificationRound` on entering `verifying` state. Use in `checkVerificationComplete()` and socket handler.

### F17: Double-call idempotency guard
**File**: `team-manager.ts` — `checkVerificationComplete()`

Guard against double-execution when socket handler + watcher both call `checkVerificationComplete()`.

### F18: Precise summary regex (folded into F3)

### F19: B3 state gate correction: `"verifying"` → `"active"/"summarizing"` plus agent check (folded into F3)

### F20: Merge duplicate B1/B5 REVISION_NEEDED (folded into F5)

### F21: Merge duplicate B6/M4 nudge specs (folded into F6 + F10)

### F22: Alpha `team_summary_write` error (folded into F5)

### F23: TEAM_TOOL_NAMES mechanism clarification (folded into F6)

### F24: Document interceptor interaction (folded into F3)

### F25: Lines estimate: ~300

---

## TODOs

### TODO 1: `verifying` state + `team_summary_write` tool
**Files**: `index.ts` + `team-manager.ts` + `agent-prompt.ts` + `whiteboard.ts`

1. State gate: add `"verifying"` to nudge check, state-specific logic (F6)
2. TEAM_TOOL_NAMES: add `"team_summary_write"`; during verifying, require it specifically (F6)
3. Register `team_summary_write` tool: params `{ action, comment? }`, socketRequest to `summary_verify` op
4. Socket op handler `"summary_verify"`:
   - Resolve round from `session.verificationRound` (F16)
   - Verify file exists — error if not (F14)
   - Reject Alpha calls with error (F5, F22)
   - Append structured heading block (F7)
   - Set fileAuthorMap (F15)
   - Detect REVISION_NEEDED → transition, notify (F5)
   - Call checkVerificationComplete with idempotency guard (F1, F17)
   - Use serialized write (writeFileSerialized, I1)
5. Update verification inbox: `summary-{round}.md`, `team_summary_write` usage (F4, F2)
6. Rewrite `checkVerificationComplete()`: verificationRound, structured scan, dedup, REVISION_NEEDED flow, NO `[[VERIFY:]]` fallback (F7, F16, F5)
7. Close raw write bypass: precise regex, agent identity check, `state !== "verifying"` gate (F3, F18, F19, I2)
8. Update `buildVerificationPrompt()`: reference `team_summary_write` (F2)
9. State-aware nudge message: dynamic per state (F10)
10. Document interceptor: `team_summary_write` passes through (F24)
11. Remove dead `parseVerifyVotes()` (F12)
12. Remove orphan `consensus.json` write from `initWhiteboard()` (F13)

### TODO 2: `/team execute <agent> ["message"]`
**Files**: `index.ts` + `team-manager.ts`

1. Parse optional message; skip if empty
2. Pass `message?` to `setDesignatedImplementer()`
3. Write conductor's instructions to implementer's inbox
4. Fix `ts` → `timestamp` (F9)
5. Reconcile state gates; add `verifying → executing` (F11)

### TODO 3: `/team release` naming
**Files**: `index.ts` + `team-manager.ts`

1. Keep `/team release` with 🔓 emoji (F8). Add `/team unlock` as alias.

### TODO 4: `repliesTo` normalization server-side
**File**: `dashboard.ts`

1. Normalize in `buildDashboardData()` before `computeDepths()`: exact → prefix → .md → prefix+.md → case-insensitive partial
2. Strip frontend normalization, add `console.warn` canary

### TODO 5: `summaryScroll` visibility guard
**File**: `dashboard.ts`

1. Guard with `classList.contains('active')`
