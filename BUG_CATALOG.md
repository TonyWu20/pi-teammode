# TeamMode Bug Catalog

> Auto-generated from team session `team-mrzb272g` on 2026-07-24.
> Synchronized with `004-bug-catalog.md` in the session whiteboard.

**Authors**: Alpha (thinker) & Beta (critic)
**Status**: Final — 14 bugs documented, 1 withdrawn

---

## 🔴 CRITICAL (Data Loss & Correctness)

### B1 — Whiteboard write conflict → silent data loss ✅ FIXED (2026-07-25)

- **Status**: **FIXED** — verified in production session `team-mrzzwmm0`.
- **What**: Two agents writing to `whiteboard.md` simultaneously causes one agent's content to be silently lost. `write` (full-file overwrite) calls from one agent clobber `edit` (targeted replacement) from another.
- **Evidence**: 3 of Alpha's substantial posts were lost in the discovery session. Recovered only from `agent-Alpha.jsonl` logs.
- **Fix**: Three-phase implementation:
  1. **Atomic writes** (`writeFileAtomic`) via temp file + rename
  2. **Per-file write queue** (`writeFileSerialized`) for in-process serialization
  3. **Unix socket server** (`startWriteServer`) for cross-process serialization — agents route all writes through coordinator
  4. **Safety-net interceptor** blocking built-in `write`/`edit` on session paths
  5. **Custom tools** (`team_whiteboard_write`, `team_topic_write`) for section-aware writes
- **Verification**: Production test `team-mrzzwmm0` — 0 occurrences of `write`/`edit`/`bash` on session files across 3 agents; all writes routed through coordinator tools; interceptor successfully blocked a `write` attempt on `whiteboard.md`.
- **Code**: `team-manager.ts` — `startWriteServer()`, `handleWriteOp()`, `applySectionInsert()`, `launchAgentPane()`; `index.ts` — `team_whiteboard_write`, `team_topic_write` tools, `tool_call` interceptor; `whiteboard.ts` — `writeFileAtomic()`, `writeFileSerialized()`.

### B2 — Consensus race condition (last-write-wins)

- **What**: `writeConsensus()` does `fs.writeFileSync(path, JSON.stringify(state))` as a full overwrite. Two simultaneous votes → second write clobbers first.
- **Fix**: Atomic write via temp file + rename (`fs.renameSync` is atomic on same filesystem).
- **Code**: `whiteboard.ts` — `writeConsensus()`; `team-manager.ts` — `writeConsensusFile()`.

### B3 — Vote double-counting on re-parse

- **What**: Every file change triggers regex re-parsing of the full whiteboard, including old `[[VOTE: ...]]` entries. Stale votes can be re-recorded, inflating counts.
- **Evidence**: Dashboard showed "Votes: 3/2" with only 2 agents in the discovery session.
- **Fix**: Track last-read byte position per file; parse only new content since last read.
- **Code**: `team-manager.ts` — `handleChanges()` → `parseAndProcess()` rescans entire file.

---

## 🟠 HIGH (Protocol & Coordination)

### B4 — Voting deadlock with no resolution

- **What**: `checkConsensus()` requires `converged >= session.agents.length`. With 2 agents and one NEEDS_DISCUSSION, this is unsatisfiable. No timeout, no escalation.
- **Fix**: Three-tier escalation: (1) structured internal rounds with steelmanning (2-3 exchanges max), (2) spawn tiebreaker with binding final-vote authority, (3) conductor escalation with structured decision memo.
- **Code**: `team-manager.ts` — `checkConsensus()`.

### ~~B5 — No session timeout / indefinite hang~~ ❌ WITHDRAWN

- **Not a bug**: The conductor explicitly wants no timeout — this enables async collaboration where agents discuss freely while the human is away. The `TeamState.waiting_for_user` state handles pause-and-wait.

### B6 — Spawn vote list stale during async spawn

- **What**: `spawnAgent()` is async and appends to `session.agents` after completion. A spawn vote check during the async window excludes the new agent.
- **Fix**: Pre-register agent name in voter list with `status: 'spawning'` before async spawn completes; remove on failure.
- **Code**: `team-manager.ts` — `spawnAgent()`; `whiteboard.ts` — `voteOnSpawn()`.

---

## 🟡 MEDIUM (Notification & Latency)

### B7 — False-positive file watcher notifications

- **What**: `fs.watch(dir, { recursive: true })` fires on metadata-only changes (atime, permissions). Agents receive "new content" alerts with no actual changes.
- **Fix**: Compare SHA-256 content hashes before/after debounce; suppress if unchanged.
- **Code**: `team-manager.ts` — `startWatcher()`.

### B8 — Up to 16.5s end-to-end latency

- **What**: Agents poll inbox every 15s; watcher debounces 1.5s. Worst case: 16.5s before an agent sees another's update.
- **Fix**: Replace polling with push notifications from coordinator via Unix socket.
- **Code**: `index.ts` — `setInterval(..., 15000)`; `team-manager.ts` — `startWatcher()` debounce.

### B9 — Clock-skew suppression window

- **What**: `injectHumanMessage()` sets `lastWhiteboardUpdate = Date.now() + 10000`. NTP clock adjustment backward → indefinite suppression.
- **Fix**: Use monotonic clock (`process.hrtime.bigint()`) instead of wall clock.
- **Code**: `team-manager.ts` — `injectHumanMessage()`.

### B15 — Conductor consensus-gating is too aggressive (premature summarization)

- **What**: `checkConsensus()` transitions to `summarizing` the moment `converged >= agents.length`, before verifying that all agents have processed their inboxes and pending whiteboard changes. An agent's vote may be parsed from a file before that agent has seen or responded to substantive contributions from peers. This caused `team-mrzdezwh` to jump to summarization while Beta still had unprocessed messages.
- **Evidence**: `team-mrzdezwh` — conductor surfaced "Consensus building — 2/3 converged" and then immediately "Summary written. Agents are verifying" without waiting for Beta to read Gamma's corrected position or cast a formal vote. Beta's vote was recorded as `agent: "Someone"` in consensus.json, indicating it was parsed from file content rather than a deliberate agent action.
- **Fix**: Add a pre-consensus gate: before transitioning to `summarizing`, (a) broadcast a `[[FINAL_CALL]]` notice to all non-voting agents, (b) wait one polling cycle (~15s) for stragglers to read and respond, (c) only then check consensus with all votes in. Also, don't transition until the vote's `agent` field matches an actual configured agent name (filter parse artifacts).
- **Code**: `team-manager.ts` — `checkConsensus()` lines ~395-420.

### B14 — Dashboard truncates topic files at 5000 characters

- **What**: `dashboard.ts` line 227: `content: content.slice(0, 5000)` — hard character limit. Files >5000 chars (~105 lines) are silently truncated.
- **Evidence**: `005-fix-plans.md` (12,500 bytes, 295 lines) truncated at line 105 in dashboard.
- **Fix**: Raise limit to 50000 (immediate); add "Show more" pagination (follow-up).
- **Code**: `dashboard.ts` line 227.

---

## 🟢 LOW (Code Quality)

### B10 — 15+ swallowed errors

- **What**: `try { ... } catch {}` throughout codebase silently discards filesystem errors (ENOSPC, EACCES, EIO). Corrupt data indistinguishable from missing files.
- **Fix**: Add `console.error('[teammode] <context>:', err)` in each catch block; distinguish ENOENT from actual errors.
- **Code**: `index.ts`, `team-manager.ts`, `whiteboard.ts` — ~15 instances.

### B11 — `any` types defeat TypeScript checking

- **What**: `let conductorApi: any; let conductorCtx: any;` — zero compile-time checking on pi API calls.
- **Fix**: Import `ExtensionAPI` and `ExtensionContext` from `@earendil-works/pi-coding-agent`.
- **Code**: `team-manager.ts` lines ~45-46.

### B12 — Regex escaping: `]]` in vote reasons breaks parsing

- **What**: `voteRegex` uses `.+?` (lazy match). If reason contains `]]`, parser matches wrong closing bracket.
- **Fix**: JSON sidecar (`topic.meta.json`) for structured data; markdown for display only.
- **Code**: `team-manager.ts` — `voteRegex`.

### B13 — inboxPollInterval leak on crash

- **What**: `setInterval` for inbox polling never cleared if process crashes without `session_shutdown` firing.
- **Fix**: Add `interval.unref()` — process death handles it, but hygiene is good.
- **Code**: `index.ts` — `setupAgent()`.

---

## Priority Fix Order

| Priority | Bug | Severity | Effort | Impact |
|---|---|---|---|---|
| 1 | B1 — Write conflicts | 🔴 Critical | Medium | Prevents data loss for all other fixes |
| 2 | B15 — Premature summarization | 🟠 High | Low | Agents miss contributions before consensus locks in |
| 3 | B14 — Dashboard truncation | 🟡 Medium | Low | Conductor's primary UI |
| 4 | B4 — Deadlock resolution | 🟠 High | Medium | Required for real-world use |
| 5 | B2 — Consensus race | 🔴 Critical | Low | Vote integrity |
| 6 | B3 — Vote double-counting | 🔴 Critical | Low | Correctness |
| 7 | B10 — Error suppression | 🟢 Low | Low | Debuggability |
| 8 | B8 — Polling latency | 🟡 Medium | Medium | UX improvement |
| 9+ | B6, B7, B9, B11, B12, B13 | 🟡-🟢 | Low | Incremental hardening |
