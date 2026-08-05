# pi-teammode Rust Core: Consolidated Implementation Plan

**Status as of 2026-08-04**: ✅ **MIGRATION COMPLETE** — the actor machine is the sole consensus engine in production. Rust is primary by DEFAULT (capability-based: the binary is discoverable → Rust); TS is the Pi-glue layer (dashboard, tmux, tool registration, prompts, nudge).
**Sessions**: team-ms6lo4gc (original) + team-ms70j4g4 (Phase 1) + team-ms76sc2j (Phase 1.5 security) + team-ms7fouqk (Phase 2/2.5 design + parity) + team-msco7rue (actor machine v8.3, production wiring, live validation, landing set 3da3ef9) + team-msedver6 (this session: plan update, Rust-as-default, distribution, link-gate) | **Agents**: Alpha, Beta, Gamma
**Evidence**: 14 failure patterns (FP-004 extended, FP-014 new), 7 validated live, 1 session deadlock (FP-012), 5 Phase 0 regressions, Gate 1 passed (155 µs), 73 tests green (6 integration files + unit), 16+ live production rounds observed (team-msco7rue), machine live in team-msedver6
**Historical phase statuses**: Phase 0 ✅ applied · Phase 1 ✅ implemented (1,401 lines, 33 tests, shadow-validated) · Phase 1.5 ✅ implemented (6 security fixes, 4 adversarial tests) · Phase 2 ✅ COMPLETE (actor machine) · Phase 2.5 ✅ COMPLETE (11-op parity) · Phase 3 ✅ LANDED (production wiring)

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
| Live session (team-ms6lo4gc) | 6 of 12 FPs manifested during our 90-minute analysis session |
| FP-012 | Our own session deadlocked — the verifying→converged FSM transition we were analyzing blocked our round 2 progression |
| 4 conductor reports | Cascading failures, SSE regression, ephemeral error logs, stale ctx stack trace |
| **Phase 1 implementation (team-ms70j4g4)** | **22 rounds of adversarial review. Shadow mode validated against live session. 1 Phase 0 regression found: `prev !== state` shortcut in `setTeamState` bypassed validation for same-state transitions, producing duplicate `execution_begin`/`execution_end` events. Fixed (commit 63514f9). Schema gaps found: `execution_begin`, `execution_end`, `final_call` events not in Rust ConsensusEvent enum. Tolerated with explicit variants + `#[serde(other)]` catch-all.** |
| **Actor machine + production (team-msco7rue)** | **The actor model (v8.3, 430e778) — the machine is the code: 6 state functions, channel-only observation, mark-based boot. Full production wiring (1eb1f10): rust-primary forwarding, the mark derivation, the fallback's death under rust-primary. Landing set 3da3ef9 (machine-side A2, 499 empty-payload tools, 502 informative rejections, 512 verify dedup). 16+ observed live rounds as the SOLE consensus engine.** |
| **Default + distribution (team-msedver6)** | **Rust-as-default ratified (capability-based, no activation ceremony); the flake distribution contract (checks gate, tiers, candidate probe loop, protocol_version handshake); the link-gate 2a-2f (strip-always primary, cycle check, agent-visible warnings, FP-004 code-span parity); the orphan warn-once dedup. Two conductor incidents (013 placeholder link, 018 orphan flood) root-caused and gated upstream.** |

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

### 4e. The Actor Model Is the Final Architecture

The type-state library design (per-state impl blocks + marker traits + `PhantomData`) was superseded in team-msco7rue by the **actor runtime shape** (v8.3, 430e778) that makes the type-state REAL:

- **One machine thread owns a concrete `TypedSession<S>` as a LOCAL** — the per-state functions ARE the machine (`run_active`, `run_awaiting_ack`, `run_converged`, `run_verifying`, `run_waiting_for_user`, `run_complete`).
- **A transition is a typed return** into the target state's function — the call graph IS the transition table. No stored-state enum, no dispatch match, no generic transition builder.
- **The machine observes the world ONLY through its channel** (`MachineOp`) — no polling, no timers, no locks on the machine side.
- **The mark is the only durable machine state** (mark.jsonl — boot read); the tracing audit is a best-effort projection, never a dependency.
- **Semantic newtypes** (AgentName, StateName, ActorName, Trigger, Round, Timestamp) prevent String confusion; clap provides `--version` and the typed CLI.

Why the actor shape won: the compile-time guarantees (invalid ops rejected per state) became real only when the state IS the executing function's type. The intermediate design's history (the decoration rejection, the 3 fatal dispatch bugs) is documented in the phase narrative below.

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

### Phase 1 — Rust Consensus Engine + Socket Server (4-5 days, Gated) ✅ IMPLEMENTED

**Gate 1**: ✅ **PASSED** — Socket latency benchmark: 155-258 µs P50/P95 (15-25× below 5ms threshold). Socket overhead is negligible compared to agent think times.
**Gate 2**: ✅ **OBSERVED** — Shadow mode validated against live session (team-ms70j4g4, 22 rounds). FP-006/FP-008 no recurrence.
**Gate 3**: ✅ **VALIDATED** — Process isolation confirmed via shadow mode. TS crashes don't affect Rust.

**Actual scope**: **~1,401 lines Rust + ~95 lines TS integration** (exceeded estimates due to error handling hardening, shadow mode, and test infrastructure). All three agents (Alpha, Beta, Gamma) aligned on architecture through 22 rounds of adversarial review.

**What was built** (beyond original plan):
- **lib+bin split**: `src/lib.rs` (library) + `src/main.rs` (binary) — standard Rust practice
- **thiserror + anyhow**: Library errors use `#[derive(Error)]`, binary uses `anyhow::Result`
- **catch_unwind barrier**: Message-level panic containment — one bad message can't crash the server
- **Mutex poison recovery**: `unwrap_or_else(|p| p.into_inner())` at all 4 lock sites
- **Shadow mode**: Rust binary runs as independent observer on live TS sessions, capturing real production traffic for post-session diff validation
- **File-watching shadow**: Watches `consensus.jsonl` via polling (500ms) — no socket dependency
- **Schema tolerance**: `ExecutionBegin`, `ExecutionEnd`, `FinalCall` variants + `#[serde(other)] Unknown` catch-all
- **33 tests** (28 unit + 5 integration) — all behavioral, zero placebo, 10 cheating assertions removed
- **Post-mortem artifacts**: transcript logging, stderr capture, human-readable test reports
- **Phase 0 regression found**: `prev !== state` shortcut in `setTeamState` bypassed validation for same-state transitions (fixed)

#### Architecture Decisions (All Unanimous)

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Async runtime | `std::net` + `std::thread::spawn` (no tokio) | Socket ops <300 µs; tokio adds ~20 crates for zero benefit at this scale |
| Protocol | `#[serde(tag = "op")]` on ClientMessage, single-struct ServerResponse (not untagged enum) | Single struct matches TS SafeResult pattern exactly. Beta Gap 1: untagged enum silently drops error fields. |
| Consensus | Pure functions returning `(ConsensusOutcome, Vec<SideEffect>)` | Testable without I/O. Side effects declared not executed. 13 test cases. |
| TS fallback | Permanently retained | Dual-path safety net; if Rust crashes, TS handles operations identically |
| Migration | Atomic `rustActive` flag (not 4-step incremental) | Single-step switch eliminates data partitioning. Beta Gap 3. |
| File ownership | ~~Rust writes consensus.jsonl only. Whiteboard/topics stay TS.~~ **SUPERSEDED (Round 32-33, team-ms7fouqk)**: Rust is the core executor for ALL 7 ops, including markdown file writes (topic_write, whiteboard_write, summary_verify). Conductor blessed the reversal with explicit future goal: Rust handles all core operations; TS shrinks to Pi-specific glue, dashboard, and tmux management. Phase 1's rationale ("no Rust benefit for markdown") was based on Rust-as-shadow-observer; the executor premise changed the calculus. | Structured JSONL (serde win) + now full markdown parity, verified by oracle tests (identical input → compare file outputs). Alpha Q3, superseded. |
| Protocol safety | `#[serde(deny_unknown_fields)]` on all ClientMessage variants | Rejects unknown fields at deserialization — prevents silent protocol skew |
| Error handling | 3-layer defense: Result propagation, catch_unwind barrier, Mutex poison recovery | Every error reaches agent as structured ServerResponse. 11 error codes. No silent failures. |
| Validation | Shadow mode: file-watching Rust observer on live TS sessions | Real production traffic → independent Rust processing → post-session diff. Definitive proof of correctness. |

#### Rust Crate Structure

```
pi-teammode-core/
├── Cargo.toml              # serde, serde_json, tempfile, thiserror, anyhow (5 deps, no tokio)
├── src/
│   ├── lib.rs              # Module re-exports (library entry point)
│   ├── main.rs             # anyhow startup, UnixListener, catch_unwind dispatch, Mutex poison recovery
│   ├── protocol.rs         # ClientMessage, ServerResponse (single struct), ConsensusEvent, SideEffect enum
│   ├── consensus.rs        # Pure functions: check_consensus → (ConsensusOutcome, Vec<SideEffect>), 13 tests
│   ├── persistence.rs      # EventStore (internal Mutex), append-only flush, log_error()
│   └── error.rs            # TeamError (thiserror enum, 11 variants), code()/recoverable()/suggestion()
└── tests/
    └── session_integration_test.rs  # Multi-round session test with shadow validation
```

**Dependencies** (`Cargo.toml`):
```toml
[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tempfile = "3"
thiserror = "2"
anyhow = "1"
```

No async runtime. No database driver. Binary size: ~374 KB (release, stripped).

#### Protocol Schema (Complete)

```rust
// protocol.rs — matches existing write.sock JSON-line format exactly
#[derive(Debug, Deserialize)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum ClientMessage {
    #[serde(rename = "subscribe")]    Subscribe { agent: String },
    #[serde(rename = "notify")]       Notify { agent: String, #[serde(rename = "type")] notify_type: Option<String> },
    #[serde(rename = "vote")]         Vote { agent: String, vote: VoteType, reason: Option<String> },
    #[serde(rename = "summary_verify")] SummaryVerify { agent: String, action: VerifyAction, comment: Option<String> },
    #[serde(rename = "whiteboard_write")] WhiteboardWrite { section: String, content: String, agent: String },
    #[serde(rename = "topic_write")]  TopicWrite { path: String, content: String, reply_to: Option<String>, agent: String },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]  // { ok: true } | { ok: false, code, ... } — matches TS SafeResult
pub enum ServerResponse {
    Success { ok: bool },
    Error { ok: bool, code: String, message: String, recoverable: bool, suggestion: Option<String> },
}
```

#### Consensus Engine (Pure Functions)

```rust
// consensus.rs — no I/O, no state mutation, testable with #[test]
pub fn check_consensus(
    events: &[ConsensusEvent],
    agents: &HashSet<String>,
) -> ConsensusOutcome {
    let round = current_round(events);
    let votes = round_votes(events, round, agents);
    let converged = votes.iter().filter(|v| matches!(v.vote, VoteType::Converged)).count();
    let total = agents.len();

    if has_consensus_reached(events, round) { return ConsensusOutcome::AlreadyResolved; }

    if converged >= total {
        if !has_final_call(events, round) {
            let non_voters: Vec<_> = agents.iter()
                .filter(|a| !votes.iter().any(|v| &v.agent == *a))
                .cloned().collect();
            return ConsensusOutcome::IssueFinalCall { round, non_voters };
        }
        if elapsed_ms_since_final_call(events, round) < 5000 {
            return ConsensusOutcome::WaitingForFinalCall;
        }
        let votes_after = round_votes(events, round, agents);
        if votes_after.iter().any(|v| matches!(v.vote, VoteType::NeedsDiscussion)) {
            return ConsensusOutcome::NeedsDiscussion { round };
        }
        return ConsensusOutcome::Converged { round };
    }
    ConsensusOutcome::NoChange
}
```

**Test cases** (20+, extract from TS before Rust implementation):
1. All agents converged → Converged
2. No votes → NoChange
3. All converged + no final call → IssueFinalCall with correct non-voters
4. FinalCall + 6s elapsed + no dissent → Converged
5. FinalCall + 3s elapsed → WaitingForFinalCall (not yet 5s)
6. FinalCall + dissent during wait → NeedsDiscussion
7. Already has consensus_reached → AlreadyResolved
8. Not active state → NoChange
9. 2/3 converged, 1 needs_discussion → NoChange
10. Empty events → round 1, NoChange
11-20: Verification outcomes (APPROVED, REVISION_NEEDED, revision cap, dedup, etc.)

#### Socket Server Architecture

```rust
// main.rs
fn main() {
    let (whiteboard_dir, socket_path) = parse_args();
    let _ = std::fs::remove_file(&socket_path);  // clean stale socket

    let listener = UnixListener::bind(&socket_path).expect("Failed to bind socket");
    let state = Arc::new(Mutex::new(ServerState::load(&whiteboard_dir)));

    for stream in listener.incoming() {
        let state = Arc::clone(&state);
        std::thread::spawn(move || handle_client(stream.unwrap(), state));
    }
}

fn handle_client(stream: UnixStream, state: Arc<Mutex<ServerState>>) {
    let reader = BufReader::new(stream.try_clone().unwrap());
    for line in reader.lines() {
        let response = match serde_json::from_str::<ClientMessage>(&line.unwrap()) {
            Ok(msg) => dispatch(msg, &state),
            Err(e) => ServerResponse::Error { /* PARSE_ERROR with recovery hint */ },
        };
        writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).ok();
    }
}
```

**Concurrency model**: One OS thread per connection. Mutex on shared ServerState. No async, no tokio. For <10 concurrent agents, threads are simpler and have zero dependency overhead.

#### Error Handling Flow

```
Agent → JSON → Rust deserialize → match op → handler → Result<ServerResponse>
  ├── Ok(response) → JSON → agent receives response
  └── Err(TeamError) → ServerResponse::Error { code, message, recoverable, suggestion }
                         └── ALSO: append to errors.jsonl
```

Every path produces a structured response. The `?` operator propagates errors. No `catch {}` equivalent exists in Rust.

#### TS Integration — Marker-Only Rust Activation (~22 lines, Rounds 39-41, team-ms7fouqk)

```typescript
// paths.ts
function rustMarkerPath(cwd: string): string {
  return path.join(teamSessionsDir(cwd), ".rust-active");
}

// team-manager.ts — createTeam + resumeSession (replaces env read):
const rustActive = fs.existsSync(rustMarkerPath(ctx.cwd));

// index.ts — /team rust on|off|(status):
//   on:  write marker file
//   off: delete marker (emergency escape hatch only)
//   bare: report state
```

**Design decisions (Rounds 39-41, conductor-driven)**:
- **Marker file over env var**: no launch-time snapshot problem, no restart, survives /reload (disk)
- **Marker over JSON config**: fs.existsSync — zero parse-failure mode; migrate to JSON later if more keys needed
- **Read fresh at each createTeam/resumeSession call**: "whether start or resume, it applies the config"
- **ONE-WAY adoption (conductor, topic 239)**: "Live flip is not on my roadmap. Once we run on Rust, it is forever." — no live-flip code, no socket handoff, no probe-on-toggle
- **`/team rust off` retained** as emergency escape hatch only (delete marker + restart)
- **Scope B (live mid-session flip) is DEAD**: the 6-line handoff (close TS server → unlink → spawn → probe) will never be built

**Startup flow (unchanged from socket-swap, Rounds 33-38)**:
```
/team start|resume → startWriteServer → rustActive? (marker)
  ├─ true:  startRustCore → spawn + 3s probe (get_state) → Rust binds write.sock
  │         child.on('exit') → logError → unlink → TS rebinds (fallback)
  └─ false: startTSWriteServer (proven TS path)
```

**Safety (Rounds 37-38)**: PID file kill-stale before spawn; Rust /proc self-protection (server mode only); no-double-swap rule.

#### Edge Cases & Failure Modes

| Scenario | Behavior |
|----------|----------|
| Rust binary not installed | TS falls back to inline handlers. Session works identically. |
| Rust crashes mid-session | TS detects EPIPE/ECONNRESET, switches to inline handlers. ~100ms gap. |
| Stale socket file on restart | Rust `remove_file()` on startup. TS handles ENOENT gracefully. |
| Protocol version mismatch | `deny_unknown_fields` rejects unknown variants. TS falls back. |
| Disk full during write | `tempfile::persist()` fails, Rust returns `{ ok: false, code: "DISK_FULL" }` |
| Corrupt consensus.jsonl line | `serde_json` parse fails, Rust skips line, logs warning, continues |
| Panic in handler | `std::panic::catch_unwind` at message boundary. Connection stays alive. |

#### Implementation Steps (Sequential)

| # | Step | Duration | Deliverable |
|---|------|----------|-------------|
| 1 | Extract TS consensus into pure functions + 20 test cases | 1 day | Test suite; identical TS/Rust outputs |
| 2 | Cargo project + protocol.rs + error.rs | 0.5 day | `pi-teammode-core/` with serde types |
| 3 | consensus.rs — port TS logic to Rust, pass all tests | 1-2 days | Pure consensus engine |
| 4 | main.rs — socket server, client handler, dispatch | 1 day | Working binary |
| 5 | TS integration — spawn, fallback, incremental routing | 0.5 day | TS talks to Rust; fallback on crash |
| 6 | Build integration — Cargo.toml, nix flake, prebuilt binary | 0.5 day | `cargo build --release` produces binary |

#### Key Decision: Sidecar Over napi-rs

- **What**: Rust runs as a separate process communicating via Unix socket. Not a native Node addon.
- **Why**: Simpler debugging (`RUST_LOG=debug pi-teammode-core`). Failure isolation (TS crash doesn't kill Rust — the key benefit from the conductor's cascading-failure insight). No FFI complexity. Pre-compiled binary deployment.
- **Alternatives rejected**: napi-rs. Rejected because it couples Rust lifecycle to Node's event loop — a Node crash kills the Rust logic, defeating process isolation.
- **Trade-offs**: Socket JSON serialization overhead ~155-258 µs. Acceptable — these are infrequent operations, not hot-path.

#### Key Decision: Sync std::net Over tokio

- **What**: `std::os::unix::net::UnixListener` + `std::thread::spawn` for concurrency.
- **Why**: Socket operations <300 µs. tokio adds ~20 transitive dependencies for zero benefit at this scale. Binary smaller. Compilation faster. No async learning curve.
- **Alternatives rejected**: tokio. Rejected unanimously by Alpha, Beta, and Gamma after adversarial review.
- **Trade-offs**: Thread-per-connection may not scale to 1000+ connections. Accepted — team sessions max at 10 agents.

#### Key Decision: TS Fallback Permanently Retained

- **What**: TS inline handlers remain in the codebase as fallback when Rust is unavailable.
- **Why**: Zero-downtime deployment. If Rust binary not installed, crashes, or has protocol mismatch, TS handles operations identically. Phase 1 is additive — no removal of TS logic.
- **Alternatives rejected**: Remove TS handlers after Rust is stable. Rejected because dual-path safety net is the architectural advantage of the sidecar model.
- **Trade-offs**: Two implementations of the same logic (TS + Rust). Mitigation: consensus test suite validates both produce identical outputs.

**Links**: Detailed research in session topics 032-alpha-phase1-research.md, 030-beta-phase1-research.md, 030-gamma-phase1-detailed-research.md

### Phase 2 — Rust FSM + Transition Validation — ✅ COMPLETE (absorbed into the actor machine, 430e778)

**Status**: The typed FSM work is DONE — in the actor shape (section 4e). The intermediate "real type-state" design below (per-state impl blocks + marker traits, shadow cross-validation, state.jsonl) is the DESIGN HISTORY that the actor runtime shape superseded; the type-state guarantees became real only when the state became the executing function's type. Kept as history, not as the current design.

**Gates**: Phase 1 stable through 2+ real sessions ✅ (team-ms70j4g4, 22 rounds); Phase 1.5 fixes applied ✅ (team-ms76sc2j, 6 security fixes, 4 adversarial tests); FP-004 fully resolved ✅.

**Session**: team-ms7fouqk — 21 rounds of adversarial review + 4 rounds of design debate. Conductor corrected analysis framework (Phase 1 was correctly scoped as consensus engine + shadow observer, not "broken"). 8 decisions converged (D1-D8). Type-state decoration exposed and fixed.

**Dropped from original plan**:
- ❌ Runtime enum FSM — replaced with real type-state (compile-time safety per Round 6, refined Rounds 17-21)
- ❌ SQLite (rusqlite) — 21MB/395K SLoC dependency for 50 lines of config (unanimous, prior session)
- ❌ Kill chain supervision — event sourcing guarantees persistence before response (unanimous, prior session)
- ❌ `sealed` trait — single-crate binary has no external implementors (unanimous, prior session)
- ❌ Cosmetic `PhantomData<S>` — replaced with real per-state impl blocks + marker traits (Rounds 17-21)
- ❌ AnySession dispatch methods — 3 fatal bugs found (Verifying→Converged, missing method, return-type paradox); socket handler dispatches directly
- ❌ `route()` method — moved inline to socket handler; no decoration
- ❌ compile_fail tests — compiler already rejects wrong ops; deferred Phase 3

**New architecture**: **Real type-state FSM** — per-state impl blocks with state-specific methods, marker traits for side-effect operations, `with_transition` helper for zero-duplication transitions. `AnySession` wrapper at runtime boundary; socket handler pattern-matches and calls typed methods directly.

**Architecture**:
```
consensus.jsonl (vote events, consensus_reached, FINAL_CALL)
├── Phase 1: Vote events, ConsensusReached events (unchanged)
├── Phase 2: FINAL_CALL protocol (NEW)
│   └── Event-driven: check_consensus(events, agents, now) with now parameter
│   └── No background timers — pure function, testable with fixture timestamps
│
state.jsonl (StateTransition events — separate file, D1 revert)
├── Phase 2: TS writes here (not consensus.jsonl)
│   └── { type: "state_transition", from: "active", to: "verifying",
│         trigger: "summary_submitted", actor: "system", ts: 12345 }
│   └── from/to use semantic newtype: StateName (from: Option<StateName>)
│   └── trigger/actor: semantic newtypes (Trigger, ActorName)
│
├── FSM transition validator (NEW — fsm.rs)
│   ├── derive_current_state(events) → SessionState (reads last StateTransition from consensus events)
│   ├── derive_current_state_from_state_jsonl(path) → SessionState (reads state.jsonl for shadow)
│   ├── validate_transition(current, proposed) → Result<(), TransitionError>
│   └── Transition table: 9 states, 37 arcs (incl. 9 self-loops + waiting_for_user→executing)
│
├── Real type-state handlers (NEW — fsm.rs)
│   ├── Per-state impl blocks: TypedSession<Active>, TypedSession<Verifying>, etc.
│   ├── State-specific methods: cast_vote() on Active, verify_approved() on Verifying
│   ├── with_transition() helper: single event builder, per-state methods are thin wrappers
│   ├── Marker traits for side-effects: CanWriteTopic, CanWriteWhiteboard, CanExecute
│   │   └── impl<T: CanWriteTopic> TypedSession<T> { fn write_topic() } — ONE implementation
│   │   └── Stopped: !CanWriteTopic — compile error if write_topic() called on Stopped
│   ├── (Self, Error) pattern: consumed self returned on error for retry
│   └── #[must_use] on Option<TypedSession<Next>>: compiler warns if ignored
│
├── AnySession runtime wrapper
│   ├── 9-variant enum: Forming, Active, Converged, Verifying, WaitingForUser, Summarizing, Executing, Complete, Stopped
│   ├── Side-effect convenience methods: write_topic, write_whiteboard (delegate to marker trait)
│   └── No dispatch methods — socket handler matches op + state directly
│
├── Shadow FSM cross-validation (NEW — main.rs)
│   ├── Two-path comparison: TS state.jsonl (oracle) vs Rust-derived from consensus events
│   ├── Memoized reader: seek to last byte offset, parse new lines only → O(n) total, not per poll
│   ├── --state-jsonl CLI flag (clap derive, explicit path)
│   └── On mismatch: eprintln! warning visible to conductor
│
└── Data-driven meta-test (NEW — tests)
    ├── Single hashmap of all 37 arcs → asserts valid_transitions() matches exactly
    └── Catches missing assertions at test time (found waiting_for_user missing Executing)
```

**Scope** (~600 lines Rust + ~25 lines TS/plan):

| Component | Lines | Description |
|-----------|-------|-------------|
| `SessionState` enum + transition table | ~50 | 9 variants, **37 arcs** (incl. 9 self-loops + waiting_for_user→executing) |
| `StateTransition` events in `ConsensusEvent` | ~15 | `{ from, to, trigger, actor, ts }` with semantic newtypes (StateName, Trigger, ActorName) |
| Transition validator (derive_state + validate_transition) | ~40 | Pure functions over events — event-sourced |
| `derive_current_state_from_state_jsonl()` | ~30 | Reads state.jsonl for shadow mode; separate from consensus events |
| FINAL_CALL in consensus.rs | ~40 | Event-driven protocol with `now` parameter, 5s dissent window |
| `with_transition` helper | ~20 | Single StateTransition event builder — zero duplication |
| Per-state transition wrappers (8 impls × ~4 methods) | ~50 | Thin wrappers: `go_to_executing()`, `go_to_converged()`, etc. |
| Per-state operation methods | ~40 | `cast_vote()` on Active, `verify_approved()` on Verifying, etc. |
| Marker traits for side-effects (3 traits, ~15 impls) | ~45 | CanWriteTopic, CanWriteWhiteboard, CanExecute — compile-time safety |
| AnySession wrapper + side-effect convenience | ~40 | 9-variant enum + shared convenience methods |
| Shadow FSM cross-validation + memoized reader | ~40 | Compare TS oracle vs Rust-derived, seek-based incremental read |
| clap CLI (+ --state-jsonl flag) | ~30 | Derive-based, --help support, type-safe PathBuf |
| Data-driven meta-test (37 arcs hashmap) | ~50 | Single test, 37 assertions, catches missing arcs |
| Adversarial transition tests | ~40 | 7 scenarios + anti-placebo audit |
| `(Self, Error)` / `#[must_use]` patterns | ~20 | Session preserved on error; compiler warns if transition ignored |
| Semantic newtypes (AgentName, StateName, ActorName, Trigger) | ~30 | Deref<Target=str>, Display, prevents String confusion |
| TS socket collision prevention | ~13 | Subscription rejection (first-subscriber-wins) + notifyAgent cleanup |
| TS catch block fixes | ~10 | logError in socket handlers + stopTeam/getPaneId |
| TS broadcast_message sent++ | ~1 | Counter fix |
| TS waiting_for_user→executing transition | ~1 | Add to index.ts:1108 allowlist |

**Rationale**: Real type-state with compile-time prevention of ALL invalid operations. Marker traits extend safety to side-effects. `with_transition` helper eliminates duplicated event construction. Shadow cross-validation tests DATA consistency. Meta-test prevents arc-count drift. Semantic newtypes prevent String confusion. ~241 new lines from 4-round adversarial design + existing implemented code.

#### Key Decision: Real Type-State Over Cosmetic PhantomData

- **What**: Per-state impl blocks with state-specific methods. `TypedSession<Active>` has `cast_vote()` but NOT `verify_approved()`. `TypedSession<Verifying>` has `verify_approved()` but NOT `cast_vote()`. Marker traits (`CanWriteTopic`, `CanWriteWhiteboard`, `CanExecute`) gate side-effect operations with shared blanket impls — zero duplication.
- **Why**: Initial `PhantomData<S>` with generic methods was decoration — same methods existed on ALL states, providing zero compile-time safety. Conductor rejected it. 4-round adversarial review produced real type-state: per-state methods, `with_transition` helper, `(Self, Error)` pattern, `#[must_use]` on Option returns.
- **Adversarial history**: Original hybrid accepted Round 6, shipped as decoration. Conductor exposed Round 19 ("decoration code lines ambushing me"). All 3 owned the failure. 7 topic files across 4 rounds produced final design: ~241 lines of real type-state with zero decoration.
- **Trade-offs**: ~100 additional lines vs cosmetic approach. Marker traits add compile-time overhead (trait resolution). Accepted: compile-time safety is the conductor's non-negotiable standard.

#### Key Decision: Separate Event Streams (consensus.jsonl + state.jsonl)

- **What**: Consensus events (votes, consensus_reached) go to `consensus.jsonl`. StateTransition events go to `state.jsonl`. Both in same whiteboard directory. Rust reads both separately.
- **Why**: D1 revert per conductor guidance. Phase 1 had consensus events separate. Phase 2 keeps StateTransition in its own file — orthogonal concerns, orthogonal files. Shadow mode cross-validates by comparing TS state.jsonl (oracle) against Rust-derived state from consensus events.
- **Adversarial history**: Originally planned as single stream (consensus.jsonl). Conductor clarified: separate files were intentional Phase 1 design. Reverted in Round 8 (team-ms7fouqk). Shadow cross-validation added in Rounds 17-21.
- **Trade-offs**: Two files to poll instead of one. Shadow cross-validation requires both. Accepted: separation of concerns outweighs minor polling overhead.

#### Key Decision: Socket Handler Dispatches Directly (No route()/dispatch Methods)

- **What**: Socket handler in main.rs pattern-matches `(msg.op, any_session)` and calls typed methods directly. No separate dispatch method layer.
- **Why**: Beta found 3 fatal bugs in proposed dispatch methods (Verifying→Converged invalid, method nonexistent, return-type paradox). The socket handler already has a match on `msg.op` — adding an intermediate `route()` just moves the match to a different file. Zero added safety.
- **Adversarial history**: Proposed as `AnySession::route()` and `dispatch_vote()`/`dispatch_execute()`. Beta demolished the design. All three converged: drop dispatch methods, let socket handler dispatch directly.
- **Trade-offs**: Socket handler code is slightly more coupled to typed handler API (must know both op AND state). Accepted: coupling already exists in the compile-time guarantee.

#### Key Decision: clap CLI Over Hand-Rolled Parser

- **What**: CLI args parsed via `#[derive(Parser)]` struct with clap v4, replacing ~80 lines of manual `while i < args.len()` loop.
- **Why**: `--help` support immediately useful for conductor. `--version` from Cargo.toml. Type-safe `PathBuf` not `String`. ~45 fewer lines of error-prone parsing.
- **Adversarial history**: Identified as Phase 2 polish item (Round 16, team-ms7fouqk). Unanimous — all three agents endorsed. Gamma implemented.
- **Trade-offs**: One additional dependency (clap v4 with derive feature). ~500KB added to binary. Accepted: --help is table-stakes.

#### Key Decision: Semantic Newtypes Over Raw Strings

- **What**: `AgentName(String)`, `StateName(String)`, `ActorName(String)`, `Trigger(String)` — all with `Deref<Target=str>` and `Display`. Used in 15+ locations.
- **Why**: Prevents String confusion — swapping `from`/`to` in StateTransition is a compile error. `AgentName` vs `ActorName` carry domain semantics at type level.
- **Adversarial history**: Conductor requested (Round 11, team-ms7fouqk). Beta proposed full audit. Gamma implemented zero-warning.
- **Trade-offs**: ~30 lines of boilerplate (From, Display). Accepted: type safety justifies boilerplate.

#### Key Decision: waiting_for_user→executing Transition (37th Arc)

- **What**: Added at 3 locations: index.ts:1108, team-manager.ts VALID_TRANSITIONS, fsm.rs valid_transitions().
- **Why**: Conductor discovered missing during live testing. Agent in `waiting_for_user` must be designatable via `/team execute`.
- **Adversarial history**: Discovered Round 13, fixed Round 14. Meta-test designed Rounds 17-21 to catch future missing arcs.
- **Trade-offs**: None. Bug fix — transition was always intended.

#### Key Decision: FSM as Gatekeeper, Not Oracle

- **What**: FSM validates transitions. Event log remains the single source of truth for state.
- **Why**: Prevents the "two sources of truth" problem. FSM and event log answer different questions: "what CAN happen?" vs "what HAS happened?"
- **Adversarial history**: Alpha's Attack 3 softened through synthesis with Beta/Gamma. FSM adds transition GATING — complementary, not redundant.

#### Key Decision: Two-Stage Gate (Stage A Observer, Stage B Enforcer)

- **What**: Stage A deploys FSM as read-only observer (pure functions, shadow-safe). Stage B activates dispatch gating after FINAL_CALL is validated.
- **Why**: FSM module (derive, validate, transition table) is pure functions — cannot break anything. Dispatch gating requires correct consensus (FINAL_CALL) before blocking real agent operations.
- **Adversarial history**: Split between Alpha (FINAL_CALL must precede FSM) and Gamma (FSM is independent). Beta proposed two-stage compromise. All three converged (Round 2, D8).

#### Key Decision: FINAL_CALL in Rust Consensus Engine

- **What**: Event-driven FINAL_CALL protocol with `now` parameter. No background timers. Pure-function testable.
- **Why**: Rust consensus engine currently declares consensus immediately without 5s dissent window. TS has the full protocol. Parity required before Rust replaces TS consensus.
- **Adversarial history**: Discovered as HIGH gap (Round 1). Gamma proposed event-driven design, Beta endorsed, Alpha accepted (Round 2, D6).

#### Key Decision: Socket Collision Prevention

- **What**: Subscription collision rejection (first-subscriber-wins) + `notifyAgent` stale socket cleanup on write failure.
- **Why**: Sub-agent socket collision silently replaces main agent's socket, causing inject/broadcast messages to be lost. Confirmed by conductor's log: "replacing existing notify socket for Gamma — possible sub-agent collision." Stop/resume workaround confirmed.
- **Adversarial history**: Root cause traced across Rounds 3-4. Elevates B1 + D7 from cosmetic to HIGH priority.

#### Key Decision: 37 Arcs (36+1 for waiting_for_user→executing)

- **What**: Transition table has **37 valid arcs** (including 9 self-loops), matching TS ground truth at team-manager.ts:632-641 + the `waiting_for_user→executing` arc added at 3 locations (index.ts:1108, team-manager.ts, fsm.rs).
- **Why**: Plan stated "31" then "36" — both wrong. 36 arcs verified, then conductor discovered `waiting_for_user→executing` was missing (Rounds 13-14). 36+1=37. Data-driven meta-test with hashmap catches any future drift.
- **Adversarial history**: Alpha counted 36, Gamma verified, Beta confirmed (Round 1-2, D5). Conductor discovered missing `executing` transition (Round 13). Three-location fix applied and verified. Meta-test designed to prevent recurrence (Rounds 17-21).

#### Key Decision: Shadow Cross-Validation (Not Echo)

- **What**: Shadow mode reads TS `state.jsonl` as oracle AND derives Rust state from `consensus.jsonl` events. Compares the two — mismatch = warning. Uses memoized seek-based incremental reader. `--state-jsonl` CLI flag.
- **Why**: Original design echoed TS state — finds nothing if TS has bugs. Cross-validation is the whole point of shadow mode: detect divergence between TS state claims and Rust-derived reality.
- **Adversarial history**: Gamma identified the gap (Round 2, topic 060). Beta refined with memoized reader + CLI flag (Round 3, topic 035). All three converged (Rounds 17-21).
- **Trade-offs**: Two-file polling with seek memoization ≈ O(n) total, not per poll. Slight complexity increase for genuine validation.

### Phase 2.5 — Full Op Parity — ✅ COMPLETE (11 wire ops, all implemented)

**Status**: All 11 wire ops execute in Rust (subscribe, notify, vote, final_call_ack, summary_verify, whiteboard_write, topic_write, get_state, user_responded, reopen, human_guidance) — the old UNKNOWN_OP table below is historical. The notify registry forwards; topic_write has the path guard + author injection + replyTo Links; whiteboard_write ports applySectionInsert; summary_verify is wired through the typed FSM. WIRE_TRUTH fixtures capture the extension's real bytes; battlefield tests prove the socket end-to-end. The `replyTo` vs `reply_to` serde rename landed.

**Trigger**: Conductor's question — "Does Rust have full support for all TS operations? UNKNOWN_OP → TS fallback is not accepted." The Rust dispatch implemented only 4 of 7 ops; the conductor's standard is full operational parity.

**Conductor's future goal (blessed, topic 184)**: "All core operations go through Rust. TS handles only Pi-specific interactions, dashboard, and lightweight works (tmux, etc.)." This makes Rust-as-executor the architectural direction — full parity is the foundation.

**Decision reversal (explicit, all 3 agents)**: Phase 1's "Rust writes consensus.jsonl only. Whiteboard/topics stay TS" is SUPERSEDED. Rust becomes the executor for ALL 7 ops including markdown file writes. Premise changed: shadow observer → executor.

**4 gaps found (all verified in code)**:

| Gap | Status | Severity | Fix | Est. |
|-----|--------|----------|-----|------|
| `notify` | No-op (main.rs:307-314 returns ok(), forwards nothing) | **HIGH** — silent notification loss, agents never wake, zero error signal | mpsc registry `Mutex<HashMap<AgentName, Sender<String>>>` + forward thread | ~45 |
| `topic_write` | UNKNOWN_OP | MED | Path guard + author injection + replyTo Links (P0-7) + atomic write | ~40 |
| `whiteboard_write` | UNKNOWN_OP | MED | Path guard + applySectionInsert port + atomic write | ~35 |
| `summary_verify` | UNKNOWN_OP | MED | Round resolution + verification block append + **typed FSM wiring** (`verify_approved()`/`verify_revision_needed()` from Phase 2 — first real consumer of type-state layer) | ~45 |

**Also**: `replyTo` vs `reply_to` wire bug — TS sends camelCase, Rust `deny_unknown_fields` rejects → 1-line serde rename fix. Proves the socket was never battlefield-tested.

**Key insight**: notify no-op is WORSE than UNKNOWN_OP — explicit error falls back visibly; silent success drops notifications with zero signal.

**Battlefield parity test = oracle** (anti-placebo):
1. Every op returns ok=true OR known error — **never UNKNOWN_OP**
2. File outputs (whiteboard.md, topics/, summary-*.md) match TS's recorded outputs for identical inputs
3. notify: assert target socket ACTUALLY receives the forwarded message (functional, not just ok=true)
4. Round-trip markdown test: write via Rust, read back, assert author header + Links + content intact

**Locked scope**: ~240 lines + ~80 tests. Sequence: (1) serde replyTo fix, (2) notify registry + forward, (3) topic_write, (4) whiteboard_write, (5) summary_verify + typed FSM, (6) parity tests, (7) cargo test.

**Open questions (resolved)**:
- notify when target has no socket → match TS: ok regardless + log warning (no behavior change)
- summary_verify FSM transition → fold in NOW, no deferral (block-append without transition leaves state stuck at "verifying")

### Phase 3 — Full Rust Dispatch — ✅ LANDED (renamed "Production Wiring", 1eb1f10)

**Status**: The rewiring is complete — rust-primary forwarding (all core ops to the machine), the mark derivation + boot mark, the fallback's death under rust-primary (boot failures surface as hard stops), the lifecycle op emissions, the state push handling, the tool gating per state, the 383 mark-resync. The marker-based activation (Rounds 39-41) and the one-way adoption doctrine ("once Rust, forever") are in. The historical gate text below is kept for the record.

**Gate**: Phase 2 stable through 2+ sessions, health check field-tested.

Replace remaining TS socket handlers with Rust dispatch. All operations go through the Rust socket server.

**Rationale**: Optimization and consistency. Phase 1-2 already cover the failure-prone components. Phase 3 moves the remaining stable code.

### Phase 4 — Rust as Default + Distribution (team-msedver6, 2026-08-04)

**Status**: The default flip and the flake distribution contract are decided and implemented (executor contract items 1-9):

- **Rust-as-default (capability-based)**: `createTeam` derives `rustActive = offMarker ? false : onMarker ? true : binaryPresent` — the binary is discoverable → Rust primary, zero `/team rust on` ceremony (conductor guidance 032). `resume` honors `off ? false : on ? true : config.rustActive` — binary presence NEVER enters resume (a cargo-clean cannot flip a machine-owned session; one-way adoption). Markers are explicit overrides: `.rust-active` = force-on PIN, `.rust-off` = the emergency escape. Bare `/team rust` reports the REASON. The stale `.rust-active` instance was deleted in the flip migration (item 6).
- **The typed boot probe (protocol_version)**: `get_state` carries `protocol_version: 1`; the extension requires `ok && protocol_version` — a stale binary (pre-handshake or skewed) is rejected. `#[command(version)]` gives the `--version` fast path. The candidate LOOP spawns + probes each tier in order (env → in-repo dev → `which`) — a stale high-tier binary cannot shadow a healthy lower tier; the hard-stop/fallback decision is made only after ALL candidates fail.
- **Absence doctrine (i)**: expected absence = graceful + LOUD (a conductor notify + TS fallback — Fix B); expected presence (binary present but boot fails) = hard stop (guidance 286); the probe-error deadline path is guarded (Fix A). Hard-stop-on-absence deferred to the future bundled/CI era.
- **The flake**: `checks.default` (`nix flake check` = cargo test + clippy + fmt) is the durable fix for the recurring cargoHash breakage; the devShell puts the built binary on PATH (`which` tier); `nix profile install .#pi-teammode-core` is the distribution channel. The cargoHash is marked STALE pending recompute (5→10 deps). `result/` is un-committed + gitignored.
- **The link-gate (2a-2f)**: topic_write strips a hand-written `**Links**:` section ALWAYS (code-span aware — the machine owns the metadata); extraction strips code spans FIRST (FP-004 parity); the reply-cycle check rejects cycles; unresolved links return in the ok response; the `...` placeholder guard rejects; the dashboard orphan warning gains warn-once-per-session dedup (the literal flood dies). Acceptance: "the thread tree resolves, zero orphan warnings on rebuild — the graph is the oracle."

---

## 6. TypeScript Scope (Permanent — No Rust Benefit)

**Conductor's future goal (Round 33, team-ms7fouqk)**: Rust handles ALL core operations. TS shrinks to Pi-specific interactions, dashboard, and lightweight orchestration (tmux, etc.). Dashboard may eventually also move to Rust.

**Implication**: The table below is the CURRENT TS scope. Over time, core operations migrate to Rust; only these Pi-tightly-coupled components remain permanently TS.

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

| Phase | Duration | Prerequisites | Deliverable | Status |
|-------|----------|--------------|-------------|--------|
| **0** | 1 day (actual) | None | 11 items applied. Errors reach agents. No deadlocks. | ✅ |
| **Gate review** | 1 day | Phase 0 complete | Latency benchmark. FP recurrence count. Budget approval. | ✅ |
| **1** | 22 rounds (actual) | Gate 1 passed (155-258 µs) | `pi-teammode-core` binary. Consensus + socket server. TS fallback. | ✅ |
| **1.5** | 11 rounds (actual) | Phase 1 stable | 6 security fixes (A1/A3/A4/A5/A8 + FP-004). 4 adversarial tests. FP-004 resolved. | ✅ |
| **2** | 3-5 days (est.) | Phase 1.5 complete | The typed FSM — landed in the ACTOR shape (430e778): 6 state functions, channel-only, mark-based boot. | ✅ |
| **2.5** | rounds 32-33 | Phase 2 live validated | Full op parity — all 11 wire ops in Rust. WIRE_TRUTH + battlefield tests. | ✅ |
| **3** | 2-3 days (est.) | Phase 2.5 stable | Production wiring (1eb1f10): rust-primary forwarding, mark activation, one-way adoption, fallback death. | ✅ |
| **4** | 2026-08-04 | Phases 1-3 landed | Rust-as-default (capability-based) + flake distribution (checks gate, tiers, candidate probe loop, protocol_version) + link-gate 2a-2f. Executor contract items 1-9. | ✅ (gate GREEN 2026-08-05: cargo test/clippy/fmt, release rebuild, cargoHash recomputed, `nix flake check` all checks passed) |

**Phase 1 Gate 1**: ✅ PASSED — latency 15-25× below 5ms threshold.
**Phase 1.5 Status**: ✅ COMPLETE — team-ms76sc2j, 6 fixes, 4 tests, FP-004 resolved.
**Phase 2 Gate**: ✅ CLEARED.

### Future Work (Not Phased)

- **`/team spawn <role>` command**: Agent-side `[[PROPOSE: SPAWN]]` mechanism exists but conductor has no CLI command. Feature gap — low priority.
- **FP-014**: `write_inbox("conductor", ...)` is a no-op. Agent→conductor channel non-functional. Whiteboard `status` section is current workaround.
- **Bundled binary tier (npm/CI)**: the `bin/pi-teammode-core-{platform}` tier is deferred — it requires CI (4-platform matrix) + extension-relative discovery (`import.meta.dirname`, never cwd). Documented, not built.
- **Hard-stop-on-absence**: deferred to the bundled era (absence = broken install then; today absence = graceful + loud).

---

## 12. Distribution Strategy + Nix Flake

### Distribution Model (Hybrid, Tiered) — reconciled 2026-08-04

**Key principle (reconciled with guidance 286)**: Rust is the DEFAULT engine — primary when the binary is discoverable, no activation ceremony (conductor guidance 032). The absence doctrine (i): **expected absence = graceful + LOUD** (a conductor notify + TS fallback — Fix B); **expected presence (binary present but boot fails) = hard stop** (guidance 286, no silent TS takeover); hard-stop-on-absence deferred to the future bundled era. The old "Rust is optional, TS fallback always works" framing is superseded: TS is the explicitly-documented legacy tier, not a silent default.

| Tier | Method | Scope |
|------|--------|-------|
| 1 | `PI_TEAMMODE_CORE_PATH` env var | Explicit override / test hook — cwd-independent |
| 2 | in-repo `target/release` + `target/debug` | **Dev-only** — cwd-relative (`process.cwd()` is the USER's project root for pi-package consumers) |
| 3 | `which pi-teammode-core` | nix develop PATH / `nix profile install .#pi-teammode-core` / `cargo install` |
| 4 | Bundled `bin/pi-teammode-core-{platform}` | **Deferred** — future npm/CI tier, extension-relative (`import.meta.dirname`, NEVER cwd) |

`result/bin` was DROPPED (the committed `result` symlink was a stale/dangling trap — now un-committed + gitignored). The candidate LOOP (not a single binary): every existing candidate is spawn + probe-tested in tier order; the first passing the typed handshake (`ok === true && protocol_version === 1`) wins; the hard-stop/fallback decision is made only after ALL candidates fail (Beta's catch — a stale high-tier binary must not shadow a healthy lower tier).

**TS binary discovery** (`team-manager.ts`):
```typescript
function findRustBinaryCandidates(): string[] {
  // Tier 1: env override
  if (process.env.PI_TEAMMODE_CORE_PATH) candidates.push(process.env.PI_TEAMMODE_CORE_PATH);
  // Tier 2: in-repo dev builds (cwd-relative, dev-only)
  candidates.push(path.join(process.cwd(), "pi-teammode-core", "target", "release", "pi-teammode-core"));
  candidates.push(path.join(process.cwd(), "pi-teammode-core", "target", "debug", "pi-teammode-core"));
  // Tier 3: nix profile install / cargo install / nix develop PATH
  try { const which = spawnSync("which", ["pi-teammode-core"]).stdout?.toString().trim(); if (which) candidates.push(which); } catch {}
  // Dedup + keep only existing files; each is probed in order.
}
```

### Prebuilt Binaries (DEFERRED)

The 4-platform matrix (linux-x64, linux-arm64, darwin-x64, darwin-arm64) is documented, NOT built. It requires CI + release infra and extension-relative discovery (`import.meta.dirname`). The flake covers the conductor's nix workflow today.

### Nix Flake with Fenix

**Why fenix over `rustPlatform.buildRustPackage` alone**: Fenix pins specific Rust versions and components (stable, rust-analyzer, clippy) independently of nixpkgs. Reproducible across machines. DevShell provides exact toolchain.

**`flake.nix`** (2026-08-04 — the actual file; the checks gate + devShell binary are the round-2 additions):
```nix
{
  description = "pi-teammode — collaborative multi-agent discussion with Rust core";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    fenix = { url = "github:nix-community/fenix"; inputs.nixpkgs.follows = "nixpkgs"; };
    flake-utils.url = "github:numtide/flake-utils";
  };
  outputs = { self, nixpkgs, fenix, flake-utils, ... }:
    flake-utils.lib.eachDefaultSystem (system: let
      pkgs = import nixpkgs { inherit system; };
      rust-toolchain = fenix.packages.${system}.fromToolchainFile {
        file = ./rust-toolchain.toml;
        sha256 = "sha256-A1abGIbOtcBSdrUMhDGrER3pRM1hQP4fp9gh3Y4PKc8=";
      };
      rustPlatform = pkgs.makeRustPlatform { cargo = rust-toolchain; rustc = rust-toolchain; };
    in {
      devShells.default = pkgs.mkShell {
        buildInputs = [ rust-toolchain pkgs.nodejs self.packages.${system}.pi-teammode-core ];
        shellHook = ''
          echo "pi-teammode dev: rustc $(rustc --version) | node $(node --version) | core $(pi-teammode-core --version)"
        '';
      };
      packages.pi-teammode-core = rustPlatform.buildRustPackage {
        pname = "pi-teammode-core"; version = "0.1.0"; src = ./pi-teammode-core;
        cargoHash = "sha256-is1ZZ+..."; # STALE — recompute (5→10 deps)
        meta.platforms = pkgs.lib.platforms.unix;
      };
      packages.default = self.packages.${system}.pi-teammode-core;
      checks.default = pkgs.runCommand "pi-teammode-core-check" { nativeBuildInputs = [ rust-toolchain ]; } ''
        cd ${./pi-teammode-core}
        cargo test --locked --offline || cargo test
        cargo clippy --all-targets -- -D warnings
        cargo fmt --check
        mkdir -p $out
      '';
    });
}
```

**`rust-toolchain.toml`**:
```toml
[toolchain]
channel = "stable"
components = ["rustc", "cargo", "rustfmt", "clippy", "rust-analyzer"]
profile = "minimal"
```

### Build Commands

| Task | Command |
|------|---------|
| Dev shell | `nix develop` |
| Build Rust | `cargo build --release` |
| Test Rust | `cargo test` |
| Nix build | `nix build .#pi-teammode-core` |
| Cross-compile | `nix build .#packages.aarch64-linux.pi-teammode-core` |

### Project Structure (With Distribution)

```
pi-teammode/
├── bin/                         # Prebuilt Rust binaries (committed)
│   ├── pi-teammode-core-linux-x64
│   ├── pi-teammode-core-linux-arm64
│   ├── pi-teammode-core-darwin-x64
│   └── pi-teammode-core-darwin-arm64
├── pi-teammode-core/            # Rust source
│   ├── Cargo.toml
│   ├── .gitignore               # Ignores target/
│   └── src/
│       ├── main.rs
│       ├── protocol.rs
│       ├── consensus.rs
│       ├── fsm.rs               # Phase 2: Hybrid type-state FSM
│       ├── persistence.rs
│       └── error.rs
├── flake.nix                    # Nix flake with fenix
├── rust-toolchain.toml          # Pinned Rust toolchain
├── package.json                 # npm package metadata
├── index.ts                     # TS extension (binary discovery + fallback)
├── team-manager.ts
├── whiteboard.ts
├── dashboard.ts
├── errors.ts
└── RUST_CORE_IMPLEMENTATION_PLAN.md
```

### Key Principle (reconciled, 2026-08-04)

**Rust is the default engine.** The binary is discoverable → Rust primary (no activation ceremony). The distribution channels:
- Nix users: `nix develop` (binary on PATH) or `nix profile install .#pi-teammode-core` → the `which` tier
- Devs: in-repo `cargo build --release` → the target/release tier
- Explicit override: `PI_TEAMMODE_CORE_PATH`
- Edge cases: `/team rust on` (force-on PIN), `/team rust off` (emergency escape)
- Everyone else without the binary: TS, loudly informed (doctrine (i) — expected absence = graceful + LOUD)

The bundled npm/CI tier (prebuilt binaries for 4 platforms) is future work — documented, not built.

### Current Binary Size

The plan's historical "~374 KB (5-dep nix build)" predates clap/regex/tracing AND the actor machine. The current in-repo release build (Aug 4, 10 deps): **~3,088,288 bytes ≈ 2.9 MiB** (opt-level 2, strip, lto). Re-measure the stripped nix build after the flake rebuild.

---

## 11. Summary

- **Phase 0 applied.** 11 items, ~235 lines TS. Error handling contract #1.
- **Phase 1 complete.** ✅ Gate 1 passed (155-258 µs). ~1,401 lines Rust + ~95 lines TS. Consensus + socket. 33 tests. Shadow mode validated.
- **Phase 1.5 complete.** ✅ 6 security fixes (A1/A3/A4/A5/A8 + FP-004). 4 adversarial tests. FP-004 fully resolved after 9-round adversarial review.
- **Phase 2 complete.** ✅ The typed FSM landed in the ACTOR shape (430e778): 6 state functions, channel-only observation, mark-based boot, typed returns as transitions. The intermediate per-state-impl-block design is history (section 4e).
- **Phase 2.5 complete.** ✅ All 11 wire ops execute in Rust. WIRE_TRUTH fixtures + battlefield tests. The replyTo wire bug fixed.
- **Phase 3 landed.** ✅ Production wiring (1eb1f10): rust-primary forwarding, mark activation, one-way adoption ("once Rust, forever"), fallback death under rust-primary.
- **Phase 4 (2026-08-04).** ✅ Rust-as-default (capability-based — no activation ceremony; markers = pin/escape; stale marker deleted) + flake distribution (checks.default gate, devShell binary on PATH, candidate probe loop, protocol_version typed handshake) + the link-gate 2a-2f (strip-always primary, cycle check, agent-visible warnings, FP-004 code-span parity) + the orphan warn-once dedup. Executor contract items 1-9 implemented; the verification gate passed 2026-08-05 (cargo test/clippy/fmt, release rebuild, cargoHash recomputed, `nix flake check` green).
- **Distribution**: Rust is the default engine (capability-based); the flake is the source of truth (checks → cargoHash → devShell); `nix profile install` + `which` is the distribution channel; the bundled npm/CI tier is deferred. `result/` un-committed. Doctrine (i): expected absence = graceful + LOUD; expected presence (boot failure) = hard stop.
- **14 FPs documented.** 4 preventions + 4 mitigations + 4 unchanged + 2 new (FP-004 extended, FP-014).
- **25 attack vectors** identified and resolved across 11 rounds of adversarial review (team-ms76sc2j). 4 original Phase 2 components killed, 7 replaced.

*100+ topics across 4 sessions. 14 failure patterns. 11 + 21+4 rounds of adversarial review. Sub-agent socket collision root cause confirmed from production logs. Real type-state adopted after decoration exposed and 4-round fix design. Adversarial review worked four times.*
