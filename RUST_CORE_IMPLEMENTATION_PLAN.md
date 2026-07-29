# pi-teammode Rust Core: Consolidated Implementation Plan

**Session**: team-ms6lo4gc | **Rounds**: 3 (unanimous) | **Agents**: Alpha, Beta, Gamma
**Evidence**: 12 failure patterns, 6 validated live, 1 session deadlock (FP-012)

---

## Why This Document Exists

Three rounds of adversarial review produced ~30 topic files and 3 summaries. This consolidates everything into a single, self-contained roadmap. **Every decision includes its explicit rationale** — the WHY, the alternatives rejected, and the trade-offs. The human conductor's lesson: agents silently reject decisions they don't understand (e.g., `/team release` renamed to `/team lock`). This document prevents that.

---

## 1. Core Question & Answer

> Can pi-teammode's core be rewritten in Rust with type-state generic FSM, communicating with TypeScript via Unix socket?

**Answer**: Yes — **narrow scope** (~500-800 lines of Rust), **3-phase gated migration**, **Phase 0 TypeScript fixes applied immediately**. Rust provides compiler-enforced error handling and type-state FSM guarantees that TypeScript cannot express. The dual-process architecture provides process-level fault isolation that prevents TS crashes from killing team communication.

---

## 2. Evidence Base

| Source | Findings |
|--------|----------|
| FAILURE_PATTERNS.md | 10 documented failure patterns (FP-001 through FP-010) |
| Code audit (6,800 lines) | 14+ empty catch blocks, 25% direct state mutation rate, `console.warn` not `throw` for invalid transitions |
| Live session | 6 of 12 FPs manifested during our 90-minute analysis session |
| FP-012 | Our own session deadlocked — the verifying→converged FSM transition we were analyzing blocked our round 2 progression |
| 4 conductor reports | Cascading failures, SSE regression, ephemeral error logs, stale ctx stack trace |

---

## 3. Complete Bug Classification (All 12 Patterns)

| FP | Description | Impact | Rationale |
|----|------------|--------|-----------|
| FP-001 | Missing `}` → conductor crash, socket death, agents stranded | **Prevention** | Rust binary either compiles or doesn't run. No runtime parse error in the socket server. **Why Prevented**: TS parse errors crash the Node.js process at load time. A compiled Rust binary cannot have this failure mode. |
| FP-002 | Unescaped backticks → conductor crash | **Mitigation** | Dashboard stays in TS (2,017 lines of HTML/JS templating), so this class still exists there. But Rust socket server survives the crash. **Why Mitigated, Not Prevented**: The bug still occurs in the dashboard layer. Process isolation contains the blast radius — agents keep communicating. |
| FP-003 | `promptSnippet` missing → invisible tool | **None** | `pi.registerTool()` is a pi-core TypeScript API. Rust cannot enforce its parameters. **Why Not Addressed**: This is a pi SDK contract issue, fixable with a TS wrapper that makes the field required. |
| FP-004 | `includes()` matches inside code blocks | **Mitigation** | Agent-written topic files are free-form markdown. Both TS and Rust need a parser that distinguishes metadata headers from code block content. **Why Mitigated, Not Prevented**: Rust patterns (serde structs) make reaching for structured parsing more natural, but the fix is language-agnostic. **Adversarial history**: Alpha initially claimed "Rust serde prevents this"; Beta demonstrated serde cannot parse LLM-written markdown; Alpha conceded. |
| FP-005 | Self-referencing metadata → broken BFS | **None** | Dashboard BFS algorithm stays in TS. Write-side rejection already exists (team-manager.ts line 1575). **Why Not Addressed**: The actual bug manifestation was in dashboard.ts's tree traversal, which remains TS permanently. |
| FP-006 | Read-modify-write TOCTOU race | **Prevention** | `Mutex<State>` in Rust eliminates the class of concurrent mutation bugs. **Why Prevented**: TS async/await interleaving creates the same vulnerability as multi-threaded code. Node.js's single-threaded event loop doesn't need mutexes for synchronous code, but the socket server handles concurrent connections asynchronously — and `await` yield points create TOCTOU windows. Rust forces explicit synchronization. **Adversarial history**: Beta initially dismissed as "50-line TS fix"; conceded that Mutex prevents the class, not just the instance. |
| FP-007 | Sub-agent env var inheritance | **None** | Pi-core cross-extension contract. Already fixed with `PI_IS_SUBAGENT` guard. **Why Not Addressed**: The env var propagation happens in pi-core's Agent tool, outside the extension's control. |
| FP-008 | Socket identity collision (silent overwrite) | **Prevention** | `HashMap::insert()` in Rust returns `Option<V>` — the previous value is surfaced at the API level. **Why Prevented**: TS `Map.set()` returns the Map itself, not the old value. The API actively discourages collision checking. Rust's API makes the collision visible at the call site. |
| FP-009 | Function inside template literal → ReferenceError | **Prevention + Mitigation** | Rust's `format!()` macro uses `{}` placeholders and cannot contain function declarations (prevention for core logic). Dashboard TS crash is contained by process isolation (mitigation for dashboard). **Why Dual Classification**: The core logic moved to Rust is fully prevented. The TS dashboard layer gets blast-radius containment. |
| FP-010 | Non-atomic `writeFileSync` → partial reads under concurrency | **Mitigation** | `writeFileAtomic()` (tmp + rename) already fixes this in TS. Rust's `tempfile::persist()` is the same mechanism but is the ecosystem default. **Why Mitigated, Not Prevented**: The fix exists in both languages. The challenge is enforcing its use consistently. |
| FP-011 | Stale ExtensionContext after session lifecycle | **None** | Pi-core API lifecycle contract. TS must re-acquire ctx after `fork`/`reload`/`switchSession`. **Why Not Addressed**: The Rust core doesn't use JS contexts. The TS layer needs the fix: socket handlers detect stale ctx, re-acquire, retry. Phase 0 item 6. **Discovered live**: Captured from Gamma's error log during this session (topic 021). |
| FP-012 | Verifying state deadlock — no exit path | **Mitigation** | Rust FSM with per-state timeouts and explicit fallback transitions. **Why Mitigated**: `checkVerificationComplete()` returns early if summary file doesn't exist, but has no timeout, no manual override, and no escape hatch. A Rust type-state FSM would encode "if verifying > 5 minutes → revert to active" as a transition with a timeout. Phase 0 also provides an escape hatch. **Discovered live**: Our own session deadlocked — round 2 consensus was reached while state was stuck in "verifying." The `checkConsensus()` guard (`state !== "active"`) prevented transition. |
| **FP-012a** | `checkConsensus` rejects non-active states | **Prevention** | Rust FSM: every state has defined exit transitions. TS: only `active` can reach consensus. **Why This Happened**: The `checkConsensus()` function guards with `if (session.state !== "active") return;` — meaning votes cast during `verifying` are silently ignored. The state machine has no path from `verifying` → `converged`. |

**Score**: 4 preventions (FP-001, FP-006, FP-008, FP-009-core), 4 mitigations (FP-002, FP-004, FP-010, FP-012), 4 unchanged (FP-003, FP-005, FP-007, FP-011). **8 of 12 patterns impacted.**

---

## 4. Three Key Architectural Insights

### 4a. Process-Level Fault Isolation

**Source**: Human conductor (topic 015). FP-001, FP-002, and FP-009 caused cascading failures: parse error → conductor crash → socket death → agents stranded. The dual-process architecture (Rust socket server + TS extension) creates a fault isolation boundary. A TS parse/runtime error cannot kill the Rust socket server. **This is crash-radius containment, orthogonal to type-system safety.**

```
Monolith (current):              Split (proposed):
ParseError in TS                 ParseError in TS
  → Node.js crashes                → Node.js crashes
    → socket server dies             → Rust socket server STAYS UP
      → agents stranded                → agents keep communicating
        → SESSION DEAD                   → TS restarts, reconnects
```

**Impact**: Reclassified FP-001 from "not a Rust win" to "Prevention" and FP-002/FP-009 from "unchanged" to "Mitigation." **Even if Rust provided zero type-system benefits, the process isolation alone prevents the "trivial parse error → session-ending disaster" chain.**

### 4b. The FSM Gap Is Real

TypeScript **cannot** encode state-dependent method availability at compile time. The current TS FSM:
- Uses `console.warn` for invalid transitions (not `throw`)
- Silently allows unknown states (line 604: `return true`)
- Has `checkConsensus()` guard (`state !== "active"`) that deadlocks transitions from non-active states
- `setDesignatedImplementer()` mutates `session.state` directly (lines 622, 664), bypassing `setTeamState()`

**Live evidence**: Our own session deadlocked when round 2 consensus was reached but state was stuck in "verifying" — `checkConsensus` only runs from "active." This is not fixable in TS without runtime checks.

**Rust type-state FSM**: `TeamSession<Active>`, `TeamSession<Verifying>`, etc. are distinct types with `PhantomData<S>`. Invalid transitions are **compile errors**, not runtime warnings. `TeamSession<Summarizing>` has NO `verify_summary()` method — it only exists on `TeamSession<Verifying>`.

### 4c. Error Handling Must Be Agent-Facing

**Source**: Human conductor (topic 033). The "forbidden tool" pattern is the model: when an agent uses a blocked bash command, Pi returns `{ block: true, reason: "Command X is blocked. Allowed: ..." }` — the agent sees the error, understands why, and tries a different approach.

**Current state (audit)**: Gamma audited 9 catch blocks:
- 3: Empty `catch {}` — error vanishes completely
- 2: `console.error()` — visible momentarily, lost on tmux redraw
- 1: Returns `""` or `null` — caller proceeds with corrupt data
- 3: Correct — goes to agent or conductor

**6 of 9 catch blocks silently fail to reach the agent.** Only the tool interceptor (bash whitelist) follows the correct model.

**The fix**: A system-wide contract: every catch block must surface the error to the agent with `{ ok: false, error, code, recovery, suggestion }`. Persistent `errors.jsonl` as audit backup, not primary surface.

**Five Principles** (from the conductor):
1. **Non-fatal** — errors return to caller as structured responses, don't crash the process
2. **Visible + Persistent** — agent receives error directly; log is audit backup
3. **Actionable** — error includes: what failed, why, and what to try next
4. **Self-correcting** — agent receives error, adjusts behavior, retries; no human restart needed
5. **Contained** — bounded blast radius; one error doesn't cascade system-wide

**Three Destinations** (Beta's model):
- **Agent** (socket response / nudge) — correctable mistake
- **Conductor** (persistent log + notification) — systemic or unrecoverable
- **Both** — agent needs to know AND human needs visibility

**Rule**: If the agent can correct it, tell the agent first. Log as backup, not as primary.

### 4d. The Enforcement Gap

**Source**: Gamma (topic 015). TypeScript's `SafeResult<T>` is a **convention** — you can write `result.value` without checking `result.ok`. Rust's `Result<T, E>` with `?` operator is **compiler-enforced** — you cannot silently ignore an error without explicit `.unwrap()` or `.ok()`.

| Aspect | Phase 0 (TS SafeResult) | Phase 1 (Rust Result) |
|--------|------------------------|----------------------|
| Error ignored | Compiles fine; `result.value` may be undefined | Compile error: must match/handle/propagate |
| Force-cast | `as { ok: true }` — type assertion lies | Cannot transmute `Result::Err` into `Ok` |
| Silent fallback | `const val = result.ok ? result.value : ""` — no audit | `result.unwrap_or_default()` — explicit choice |
| Developer intent | Convention + code review | Compiler-enforced |

**The enforcement gap doesn't weaken our case for Phase 0 — it strengthens our case for Phase 1.** Phase 0 makes error handling better (convention). Phase 1 makes it guaranteed (compiler-enforced). This is the fundamental justification for the dual-language architecture.

---

## 5. Implementation Roadmap

### Phase 0 — TypeScript Discipline (Immediate, 2-3 days, ~235 lines)

**Gate**: None. Apply immediately regardless of Rust decision.
**Rationale**: Zero downside. Fixes "joking error handling" verified live. Addresses 7 of 12 failure patterns. Prerequisite for Rust work (cleaner TS layer = cleaner socket boundary).
**Alternatives rejected**: Rust-first (Alpha's original position) — would take 1-2 weeks before any bug is fixed. TS-only (Beta's original position) — would leave 5/12 FPs unenforceable.
**Trade-offs**: None. Phase 0 has zero negative trade-offs.

| # | Item | Lines | FPs | Rationale |
|---|------|-------|-----|-----------|
| 1 | **Error handling contract** — `SafeResult<T>` + `RecoveryHint` enum (`retry`/`correct`/`escalate`/`fatal`), wrap all 14+ catch blocks, structured socket errors with `{ ok, code, message, recovery, suggestion }`, persistent `errors.jsonl` as audit backup | ~60 | FP-010, FP-011, FP-012 | **Priority #1**. Implements the conductor's five principles. Every catch block must surface the error to the agent. Three-destination model (agent/conductor/both). **Why #1 not FSM**: FSM fixes produce new error types ("invalid transition") that need the error model to deliver them to the agent. Plumbing before appliances. |
| 2 | **Private state + blocking transitions** — `session.state` getter, `setTeamState()` throws `TransitionError` on invalid transition, delete direct mutations (lines 622, 664), fix unknown-state fallback (line 604: throw, don't `return true`) | ~30 | FP-001, FP-012 | Current `console.warn` allows corrupt state to propagate. A transition to "executing" from "summarizing" should crash the operation, not warn. **Why blocking not warn**: The deadlock in our own session proves that warning with continuation corrupts state. |
| 3 | **`no-empty-catch` lint + audit** — classify all 14+ catch blocks as retry/recover/fatal, `@typescript-eslint/strict-boolean-expressions` | ~20 | FP-010 | 6/9 catch blocks currently fail to surface errors. Each must be classified with a recovery strategy. |
| 4 | **`writeFileAtomic` everywhere** — replace remaining raw `fs.writeFileSync` calls | ~10 | FP-010 | `writeFileSync` truncates before writing — concurrent readers see partial files. `writeFileAtomic` (tmp + rename) is POSIX-atomic. Already exists in whiteboard.ts. |
| 5 | **Append-only event sourcing** — extend `consensus.jsonl` pattern to all shared state | ~50 | FP-006 | `appendFileSync` is atomic for writes ≤ PIPE_BUF. Eliminates TOCTOU by design — no read to race with. **Why append-only over locking**: Lock-free, naturally auditable, already demonstrated in the codebase. |
| 6 | **Stale `sessionCtx` guard** — socket handlers detect stale ExtensionContext, re-acquire via `pi.withSession()`, retry | ~15 | FP-011 | FP-011 is deterministic — every session lifecycle event guarantees stale ctx. The current code relies on poll cycle as fallback. |
| 7 | **Dashboard SSE resilience** — `captureState()` saves `<details open>` state for summary round sections | ~15 | FP-002 | Conductor reported summary tab collapses on every SSE push (topic 019). Same class as FP-002. |
| 8 | **Error recovery classification** — every catch block tagged: retryable (auto-retry with backoff), recoverable (fallback + notify), fatal (escalate to conductor) | ~30 | FP-010, FP-011, FP-012 | Prevents the "stuck forever" pattern. Every error path has an explicit recovery strategy. |
| 9 | **`checkConsensus` non-active state handling** — allow `needs_discussion` votes during `verifying` to trigger state recovery | ~15 | FP-012 | Our session deadlocked because `checkConsensus` rejects all calls when `state !== "active"`. Needs an escape hatch. |
| 10 | **`checkVerificationComplete` auto-recover timeout** — if stuck in `verifying` > 5 min without summary file, revert to `active` + notify Alpha | ~15 | FP-012 | Prevents infinite deadlock when file write is blocked by FSM itself. |
| 11 | **Watcher filter** — `checkVerificationComplete` should not fire on non-summary file changes | ~5 | FP-012 | Reduces ENOENT noise. |

**Total**: ~235 lines. Pure TypeScript. Zero new dependencies.

#### Key Decision: Error Contract Before FSM Fixes

- **What**: Error handling contract is Phase 0 item #1. FSM fixes are item #2.
- **Why**: FSM fixes produce new error types ("invalid transition from summarizing to executing") that need the error handling model to deliver them to the agent. Error handling is the plumbing; FSM is the appliance. You install pipes before you connect fixtures.
- **Alternatives rejected**: FSM-first (fix state machine first, then error handling). Rejected because new FSM errors would be invisible to agents — same `console.warn` pattern, same tmux redraw loss.
- **Trade-offs**: The FSM deadlock (FP-012) won't be fixed until item #2. Window is ~1 day (items 1+2 together). Mitigation: item 10 (auto-recover timeout) is an emergency brake.

#### Key Decision: Append-Only Over Read-Modify-Write

- **What**: All shared state uses append-only event logs rather than mutable files.
- **Why**: `appendFileSync` is POSIX-atomic for writes ≤ PIPE_BUF (4096 bytes). Eliminates FP-006 (TOCTOU) by design — there's no "read" to race with. Append-only logs are naturally auditable. Already demonstrated in `consensus.jsonl`.
- **Alternatives rejected**: Per-file mutex (read-modify-write under lock). Rejected because it adds lock management complexity and doesn't prevent the "read stale data" pattern.
- **Trade-offs**: Append-only means data grows without bound. Mitigation: periodic compaction (archive old events). Defer to Phase 2 if storage becomes an issue.

### Phase 1 — Rust Consensus Engine + Socket Server (3-5 days, Gated)

**Gates**:
1. Socket latency benchmark shows <5ms round-trip for typical write operations
2. FP-006 or FP-008 patterns recur after Phase 0 (demonstrating TS alone insufficient)
3. **New gate**: Process isolation benefit is independently valuable — Phase 1 is justified even without bug recurrence

**Scope** (~300-400 lines Rust):

| Component | Lines | Description |
|-----------|-------|-------------|
| Typed socket protocol | ~50 | `#[serde(tag = "op")]` enum — exhaustively matched, compiler-checked message dispatch |
| Consensus engine | ~150 | Pure functions over `Vec<ConsensusEvent>` — vote dedup, round tracking, FINAL_CALL, revision caps |
| Write serialization | ~80 | `Mutex<HashMap<PathBuf, ()>>` — per-file write locks, atomic temp+rename |
| Error responses | ~50 | `struct TeamError { code, message, recovery: RecoveryHint }` — structured, agent-facing |
| Boot + socket listen | ~50 | CLI args, Unix socket bind, signal handling |

**Protocol schema**:
```rust
#[derive(Serialize, Deserialize)]
#[serde(tag = "op")]
enum ClientMessage {
    #[serde(rename = "subscribe")] Subscribe { agent: String },
    #[serde(rename = "vote")] Vote { agent: String, vote: VoteType, reason: Option<String> },
    #[serde(rename = "topic_write")] TopicWrite { path: String, content: String, reply_to: Option<String>, agent: String },
    #[serde(rename = "summary_verify")] SummaryVerify { agent: String, action: VerifyAction, comment: Option<String> },
    #[serde(rename = "notify")] Notify { agent: String, #[serde(rename = "type")] notify_type: Option<String> },
}

#[derive(Serialize)]
#[serde(tag = "status")]
enum SocketResponse {
    #[serde(rename = "ok")] Ok,
    #[serde(rename = "error")] Error { code: String, message: String, recoverable: bool, suggestion: Option<String> },
}
```

**Rationale**:
- **Why consensus engine first**: Highest-value, lowest-risk component. No I/O dependencies (pure logic over in-memory state). Testable without tmux or Pi. Directly addresses "not very solid error handling."
- **Why socket server**: Process isolation — TS crash cannot kill team communication. Even if Phases 2-3 are deferred, Phase 1 alone protects agents from cascading failures.
- **Why sidecar, not napi-rs**: Separate binary + Unix socket IPC is simpler to debug, deploy, and keeps Rust independent of Node's event loop. No FFI complexity. Pre-compiled binary for target platform.
- **Why `Result<T, E>` matters**: The error handling contract (Phase 0 item #1) is convention-only in TS. Rust enforces it at compile time. Every socket operation MUST produce a structured response or propagate the error. No silent swallowing.

#### Key Decision: Sidecar Over napi-rs

- **What**: Rust runs as a separate process communicating via Unix socket. Not a native Node addon.
- **Why**: Simpler debugging (`RUST_LOG=debug pi-teammode-core`). Failure isolation (TS crash doesn't kill Rust — the key benefit from the conductor's cascading-failure insight). No FFI complexity. Language-agnostic protocol. Pre-compiled binary deployment.
- **Alternatives rejected**: napi-rs (native Node addon). Rejected because it couples Rust lifecycle to Node's event loop — a Node crash kills the Rust logic, defeating process isolation.
- **Trade-offs**: Socket JSON serialization overhead (~50-150μs per request per Gamma's estimate). Acceptable because these are infrequent operations (votes, topic writes), not hot-path.

### Phase 2 — Rust FSM + Persistence (3-5 days, Gated)

**Gates**: Phase 1 stable through 2+ real sessions; kill chain supervisor designed; SQLite vs JSONL benchmark complete.

**Scope** (~200-300 additional lines Rust):

| Component | Lines | Description |
|-----------|-------|-------------|
| Type-state FSM | ~100 | `TeamSession<S>` with `PhantomData<S>` + `sealed` trait — compile-time transition validation, per-state timeouts |
| Config persistence | ~50 | SQLite (rusqlite bundled) or append-only JSONL |
| Kill chain supervision | ~50 | TS detects dead socket, spawns new Rust process, replays pending ops |

**Rationale**: The user's original motivation for Rust. Type-state generics make invalid transitions compile errors. `HashMap::insert()` surfaces collisions. `sealed` trait prevents external state extensions.

#### Key Decision: Move-Semantics vs &mut self

- **What**: FSM transitions use `&mut self` (not consuming `self`) in the concurrent socket server, with `Result` return for fallible transitions.
- **Why**: Multiple agents send messages simultaneously. If `reach_consensus()` consumes `self`, concurrent `record_vote()` fails. `&mut self` + `Result` preserves the type-state API while allowing concurrent operations.
- **Alternatives rejected**: Move-semantics (`self` → new type). Rejected because it doesn't work with concurrent access patterns.
- **Trade-offs**: `&mut self` means state transitions are fallible `Result` operations rather than guaranteed compile-time paths. Still safer than TS — `TeamSession<Active>` still has no `verify_summary()` method — but less elegant than the pure move-semantics demo.

### Phase 3 — Full Rust Dispatch (2-3 days, Gated)

**Gate**: Phase 2 stable through 2+ sessions, kill chain field-tested.

Replace remaining TS socket handlers with Rust dispatch. All operations go through the Rust socket server.

**Rationale**: Optimization and consistency. Phase 1-2 already cover the failure-prone components. Phase 3 moves the remaining stable code.

---

## 6. TypeScript Scope (Permanent — No Rust Benefit)

| Component | Lines | Why TS Permanently |
|-----------|-------|--------------------|
| Web dashboard | 2,017 | HTML/CSS/JS generation, SSE, cytoscape.js. Rust offers no advantage. Process isolation contains crash radius. |
| Tmux pane spawning | ~200 | OS process management, Pi binary launching. Rust `std::process::Command` adds complexity. |
| Bash whitelist | ~100 | String matching, Pi tool interceptor. Already follows the error model correctly. |
| Nudge logic | ~80 | Pi conversation scanning (`sessionManager.getEntries()`). Tightly coupled to Pi types. |
| System prompt generation | ~160 | String templating. No safety benefit from Rust. |
| Tool registration | ~100 | `pi.registerTool()` — TypeScript-only Pi SDK API. |
| Agent lifecycle hooks | ~40 | `pi.on("session_start", ...)` — TypeScript-only Pi event API. |

---

## 7. Error Handling Contract (System-Wide)

### The Five Principles

| # | Principle | Implementation |
|---|-----------|---------------|
| 1 | **Non-fatal** | Errors return as `{ ok: false, ... }` to caller. No `throw` that crashes the process. |
| 2 | **Visible + Persistent** | Agent receives error via socket response or nudge. Persistent `errors.jsonl` as audit backup. |
| 3 | **Actionable** | Error includes `code`, `message`, `recovery` hint, and `suggestion` for what to try next. |
| 4 | **Self-correcting** | Agent reads error, adjusts behavior, retries. No human restart needed. |
| 5 | **Contained** | Rust socket server survives TS crashes. Per-state timeouts prevent deadlocks. |

### Three Destinations

| Destination | When | Mechanism |
|-------------|------|-----------|
| **Agent** | Correctable mistake | Socket response: `{ ok: false, code, message, recoverable: true, suggestion }` |
| **Conductor** | Systemic / unrecoverable | Persistent `errors.jsonl` + notification |
| **Both** | Agent needs to know + human needs visibility | Error to agent + log entry |

**Rule**: If the agent can correct it, tell the agent first. Log as backup.

### Convention → Guarantee

| Phase | Mechanism | Strength |
|-------|-----------|----------|
| Phase 0 | `SafeResult<T>` + lint rules | **Convention** — developer can still write `result.value` without checking `ok` |
| Phase 1 | `Result<T, E>` + `?` operator | **Guarantee** — compiler rejects code that silently ignores errors |

This is the fundamental justification for Phase 1. TypeScript makes good error handling *easier*. Rust makes bad error handling *impossible*.

---

## 8. Key Decisions With Full Rationale

### `/team lock` over `/team release`

- **What**: `/team execute <agent>` enters executing state. `/team lock` returns to active. `/team release` and `/team unlock` aliases removed.
- **Why**: `/team release` sounds like "release from constraints" when it actually constrains agents back to the sandbox. `/team lock` conveys: agents are locked down. Single command prevents confusion.
- **Alternatives rejected**: Keeping `/team release` + `/team unlock` aliases. Rejected because multiple names for the same operation caused agents to question which to use.
- **Trade-offs**: Removing aliases breaks muscle memory for users of the old names. Mitigation: error message on old command suggests new name.

### Phase 0 Before Phase 1

- **What**: TS discipline fixes (2-3 days) before any Rust code.
- **Why**: "No regrets" — fixes bugs immediately. Cleaner TS layer = cleaner socket boundary for Rust. Live bugs during our session are pure TS bugs Phase 0 fixes directly. If Phase 0 eliminates FP-006/FP-008 recurrence, Phase 1 may not be needed.
- **Alternatives rejected**: Rust-first — 1-2 weeks before any fix, live bugs persist. TS-only — leaves enforcement gap unaddressed.
- **Trade-offs**: 2-3 day delay before Rust work begins. Acceptable because Phase 0 fixes have immediate value.

### Narrow Rust Scope Over Full Rewrite

- **What**: ~500-800 lines of Rust (consensus + socket + FSM), not full rewrite.
- **Why**: 4/12 FPs in permanently-TS components. Socket boundary adds debugging complexity — minimize Rust surface. Build infrastructure is new — prove pattern before expanding. Dashboard (2,017 lines) offers no Rust benefit.
- **Alternatives rejected**: Full Rust core (original proposal). Rejected because of dashboard/tool registration lock-in and disproportionate cost for components that don't benefit.
- **Trade-offs**: Dual-language codebase for socket boundary. Two processes to debug. Kill chain design required. Accepted: the enforcement gap justifies this cost.

### FP-004 Conceded by Alpha

- **What**: FP-004 is classified as "Mitigation," not "Prevention."
- **Why**: LLM-written markdown topic files have no machine-readable schema. Both Rust and TS need a markdown parser for metadata extraction. Rust's serde patterns help (structured approach is default) but don't prevent the bug at compile time.
- **Adversarial history**: Alpha claimed "Rust serde prevents this" → Beta demonstrated serde cannot parse agent-written markdown → Alpha conceded → agreed: mitigation, not prevention.
- **Trade-offs**: None. Honest classification strengthens the overall case.

### FP-001/FP-002/FP-009 Reclassified by Conductor

- **What**: Originally "not Rust wins" → reclassified as preventions/mitigations.
- **Why**: Conductor reported these caused cascading failures (conductor crash → socket death → agents stranded). Process isolation means Rust socket server survives TS crash. The question isn't "does the bug still occur?" but "does it still kill the session?"
- **Adversarial history**: All three agents agreed these weren't Rust wins → conductor's topic 015 changed the analysis → reclassified unanimously.

---

## 9. Live Validation During This Session

6 of 12 failure patterns manifested during our 90-minute analysis:

| FP | Live Manifestation |
|----|-------------------|
| FP-010 | `deliverInbox` errors logged to `console.error` → lost on tmux redraw (4×) |
| FP-011 | Stale ExtensionContext captured from Gamma's error log (topic 021) |
| FP-012 | Our session deadlocked — verifying→converged transition blocked by `checkConsensus` guard |
| FP-002 | SSE dashboard regression — summary tab `<details>` collapsed on refresh (topic 019) |
| FP-012a | `checkVerificationComplete` crashed with ENOENT on missing summary-2.md — the file we were blocked from writing |
| Error philosophy | Conductor observed "joking error handling" — `console.error` invisible after pane redraw |

**The bugs are not edge cases. They are the normal operating condition.**

---

## 10. Timeline

| Phase | Duration | Prerequisites | Deliverable |
|-------|----------|--------------|-------------|
| **0** | 2-3 days | None | 11 items applied. Errors reach agents. No deadlocks. |
| **Gate review** | 1 day | Phase 0 complete | Latency benchmark. FP recurrence count. Budget approval. |
| **1** | 3-5 days | Gate passes | `pi-teammode-core` binary. Consensus engine + socket server. |
| **2** | 3-5 days | Phase 1 stable | Type-state FSM + persistence + kill chain. |
| **3** | 2-3 days | Phase 2 stable | Full Rust dispatch. |

---

## 11. Summary

- **Phase 0 now.** 11 items, ~235 lines TS, 2-3 days. Zero downside. Error handling contract #1.
- **Phase 1 gated.** 300-400 lines Rust. Consensus + socket. Compiler-enforced errors. Process isolation.
- **Phases 2-3 deferred.** Gated on Phase 1 success. FSM + persistence + dispatch.
- **8 of 12 FPs impacted.** 4 preventions + 4 mitigations.
- **12 of 12 FPs classified with explicit rationale, adversarial history, alternatives rejected, and trade-offs.**

*30+ topics. 12 failure patterns. 3 rounds of unanimous consensus. 6 live validations. The FSM bugs we analyzed deadlocked our own session. Adversarial review worked.*
