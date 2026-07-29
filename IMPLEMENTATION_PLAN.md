# Implementation Plan — Adversarially Reviewed

**Status**: Adversarially reviewed (Alpha + Beta + Gamma, 3 rounds, 18 findings).  
**Files**: `index.ts`, `team-manager.ts`, `dashboard.ts`, `agent-prompt.ts`, `whiteboard.ts`  
**Net lines**: ~120

---

## 🔴 Blocker Fixes (6) — MUST address before implementation

### B1: Server-side `summary_verify` socket op handler [TODO 1]

**File**: `team-manager.ts` — socket dispatch (~line 1308)

Add explicit `msg.op === "summary_verify"` branch in `startWriteServer()`:
1. Resolve `lastConsensus.round` from `consensus.jsonl`
2. Verify `summary-{round}.md` exists (else return error: "Alpha must write summary first")
3. Append structured verification block: `### Verification: {agent} — APPROVED|REVISION_NEEDED\n{optional comment}\n`
4. Set `fileAuthorMap.set(summaryPath, msg.agent)` for watcher notifications
5. Call `checkVerificationComplete()` synchronously
6. Detect REVISION_NEEDED → transition `verifying → active`, notify Alpha with feedback

### B2: Prompt update — `buildVerificationPrompt()` [TODO 1 / NEW]

**File**: `agent-prompt.ts`

Update `buildVerificationPrompt()` to instruct `team_summary_write` tool usage instead of raw `[[VERIFY:]]` markers. Add tool description to system prompt so agents know the tool exists. Update inbox text in `handleChanges()` to say "use `team_summary_write` tool" instead of "write `[[VERIFY:]]`".

### B3: Close raw write bypass for summary files [TODO 1]

**File**: `index.ts` — tool_call interceptor

Replace `path.basename(targetPath).startsWith("summary")` with precise regex:
- `/^summary(-\d+)?\.md$/` — only matches `summary.md` and `summary-1.md`, `summary-2.md`, etc.
- Allow ONLY during `verifying` state (for Alpha's initial summary write)
- Block raw `write`/`edit` on summary files in all other states

### B4: Fix verification inbox path [TODO 1]

**File**: `team-manager.ts` — `handleChanges()` (~line 980)

Change the inbox message from:
```
Alpha has written the summary at `${whiteboardDir}/summary.md`
```
to:
```
Alpha has written the summary at `${whiteboardDir}/summary-${lastConsensus.round}.md`
```

### B5: REVISION_NEEDED flow [TODO 1 / NEW]

**File**: `team-manager.ts` — `checkVerificationComplete()` and `summary_verify` handler

Add REVISION_NEEDED handling:
1. Any `REVISION_NEEDED` from a non-Alpha agent triggers immediate `verifying → active` transition
2. Broadcast the rejection reason to all agents
3. Notify Alpha: "Beta requested revisions: `<reason>`. Please update summary-{round}.md."
4. Reset approval count; re-verification starts fresh when Alpha writes updated summary

### B6: Nudge scanner state-specificity [TODO 1 / NEW]

**File**: `index.ts` — `scanConversation()` and `agent_settled` handler

When `config.state === "verifying"`:
1. Require `team_summary_write` specifically — other team tools (including `team_silent`) do NOT suppress the nudge
2. Update `NUDGE_MESSAGE` text for `verifying` state: "use `team_summary_write` to verify the summary" instead of "use team_vote to cast your vote"

---

## 🟡 Must-Fix (7) — Address during implementation

### M1: Agent dedup + structured heading format [TODO 1.6]

**File**: `team-manager.ts` — `checkVerificationComplete()`

Define structured heading format for verification blocks:
```
### Verification: {AgentName} — APPROVED
```
```
### Verification: {AgentName} — REVISION_NEEDED
{comment}
```

Update scanner regex: `/###\s*Verification:\s*(\w+)\s*[—–-]\s*(APPROVED|REVISION_NEEDED)/`
Deduplicate by agent name (latest block per agent wins). Keep old `[[VERIFY:]]` regex as fallback for backward compatibility but log a warning.

### M2: `/team release` → keep as is or rename to `/team unlock` [TODO 3]

**Files**: `index.ts` + `team-manager.ts`

Do NOT rename to `/team lock` (confusing — "lock" implies applying a lock, not removing one). Keep as `/team release` with 🔓 emoji, OR rename to `/team unlock`. Do not change 🔓→🔒.

### M3: `ts`/`timestamp` field mismatch [TODO 2]

**File**: `team-manager.ts` — `setDesignatedImplementer()` and `clearDesignatedImplementer()`

Change `ts: Date.now()` to `timestamp: new Date().toISOString()` in both functions' `writeInbox()` calls. This matches the `InboxMessage` interface which expects `timestamp: string`.

### M4: State-aware nudge message text [TODO 1]

**File**: `index.ts` — `NUDGE_MESSAGE` constant

Generate nudge message dynamically based on `config.state`:
- `verifying`: "use `team_summary_write` to verify the summary"
- `active`: "use `team_vote` to cast your vote"
- `executing`: "use `team_whiteboard_write` or `team_topic_write` to report progress"

### M5: `/team execute` state validation reconciliation [TODO 2]

**Files**: `index.ts` + `team-manager.ts`

Reconcile the two state checks:
- Command handler allows `converged`, `summarizing`, `verifying`, `active`
- `setDesignatedImplementer()` blocks `converged`, `summarizing`
- **Fix**: Command handler should match `setDesignatedImplementer()` — allow only `active` and `verifying`. Update `VALID_TRANSITIONS` to include `verifying → executing`.

### M6: `fileAuthorMap` for `summary_verify` op [TODO 1]

**File**: `team-manager.ts` — `summary_verify` handler

Set `fileAuthorMap.set(summaryPath, msg.agent)` in the new `summary_verify` socket handler so the watcher notification correctly attributes the change.

### M7: Store `verificationRound` on session [TODO 1]

**File**: `team-manager.ts`

When transitioning to `verifying` state, store `session.verificationRound = lastConsensus.round`. Use this pinned value in `checkVerificationComplete()` and the `summary_verify` handler instead of dynamically re-reading `consensus.jsonl`.

---

## 🟢 Nice-to-Have (5) — Defer to follow-up

- **N1**: File existence check in `summary_verify` — return error if `summary-{round}.md` doesn't exist
- **N2**: Double `checkVerificationComplete()` call idempotency guard (socket + watcher both fire)
- **N3**: Remove orphan `consensus.json` write from `initWhiteboard()` in `whiteboard.ts`
- **N4**: Remove dead `parseVerifyVotes()` from `whiteboard.ts`
- **N5**: Use precise regex `/^summary(-\d+)?\.md$/` in interceptor instead of `startsWith("summary")`

---

## Original TODOs (Revised)

### TODO 1: `verifying` state + `team_summary_write` tool

**Files**: `index.ts` + `team-manager.ts` + `agent-prompt.ts`  
**Incorporates**: B1, B2, B3, B4, B5, B6, M1, M4, M6, M7, N1, N2, N5

1. **State gate**: add `"verifying"` to nudge eligibility check, with state-specific logic (B6)
2. **TEAM_TOOL_NAMES**: add `"team_summary_write"`; during `verifying`, require it specifically (B6)
3. **Register `team_summary_write` tool** in `setupAgent()`: parameters `{ action: "approved"|"revision_needed", comment?: string }`, sends `socketRequest({ op: "summary_verify", agent, action, comment })`
4. **Socket op handler `"summary_verify"`** in `startWriteServer()`: resolve round → verify file exists → append structured block → set fileAuthorMap → call checkVerificationComplete (B1, M6, N1)
5. **Update verification inbox text**: reference `summary-{round}.md` (not `summary.md`), instruct `team_summary_write` usage (B4, B2)
6. **Update `checkVerificationComplete()`**: structured heading scan + agent-name dedup, handle REVISION_NEEDED → revert to active, store/use `verificationRound` (M1, B5, M7)
7. **Close raw write bypass**: replace `startsWith("summary")` with precise regex, gate on `verifying` state (B3, N5)
8. **Update `buildVerificationPrompt()`** in `agent-prompt.ts`: reference `team_summary_write` (B2)
9. **State-aware nudge message**: different text per state (M4)
10. **Idempotency guard**: for double `checkVerificationComplete()` calls (N2)

### TODO 2: `/team execute <agent> ["message"]`

**Files**: `index.ts` + `team-manager.ts`  
**Incorporates**: M3, M5

1. Parse `parts.slice(2).join(" ")` for optional message; skip if empty
2. Pass `message?: string` to `setDesignatedImplementer(session, agentName, message?)`
3. Write `📋 Conductor's instructions: <message>` to implementer's inbox only (after existing broadcast)
4. **Fix `ts` → `timestamp`** in `setDesignatedImplementer()` and `clearDesignatedImplementer()` inbox messages (M3)
5. **Reconcile state gates**: command handler + `setDesignatedImplementer()` agree on allowed states (M5)
6. **Add `verifying → executing`** to `VALID_TRANSITIONS` (M5)

### TODO 3: `/team release` naming

**Files**: `index.ts` + `team-manager.ts`  
**Incorporates**: M2

1. Keep `/team release` as primary name, or rename to `/team unlock` — do NOT use `/team lock`
2. Keep 🔓 emoji — do NOT change to 🔒
3. Update help text if renamed

### TODO 4: `repliesTo` normalization server-side

**File**: `dashboard.ts`

1. Normalize `repliesTo` in `buildDashboardData()` before `computeDepths()`:
   - Try exact match in `topicsMap`
   - Try with `topics/` prefix
   - Try appending `.md` extension
   - Try prefix + `.md`
   - Case-insensitive partial match (last resort, log warning)
2. Strip frontend normalization from `assignThreads()`, replace with `console.warn('repliesTo not normalized:', rawRepliesTo, 'from:', topicFile)` canary

### TODO 5: `summaryScroll` visibility guard

**File**: `dashboard.ts`

1. Guard `summaryScroll` capture with `classList.contains('active')`, single `getElementById` call
