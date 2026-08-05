# Failure Patterns

Recurring parse/runtime errors and their root causes. Add new entries at the top.

---

## FP-015: Agent message truncation — `.slice(0, N)` drops critical content silently

**Symptom:** Agents receive truncated execute instructions, inbox messages, and task topics. The conductor sends instructions but the agent only sees partial text with no indicator that content was cut off.

**Example:**
- Conductor sends `/team execute Alpha "update the plan and commit with fine control"`
- Alpha's `read_inbox` shows only first 300 chars: `"update the plan and commit wi"`
- Alpha executes only the visible portion — misses "with fine control" and "commit"
- Conductor has to repeat the instruction

**Root cause:** `index.ts:277`: `m.text.slice(0, 300)` truncates inbox messages to 300 characters. Same pattern at `index.ts:164` (nudge summary, 200 chars), `team-manager.ts:194` (initial task topic, 200 chars), `team-manager.ts:1346` (spawned agent topic, 200 chars). All truncate content agents MUST see, with no indicator that content was cut off. The dashboard truncation points (e.g., `dashboard.ts:382`, 500 chars) are acceptable because they use `…` indicators and are human-facing UI only.

**Fix:**
1. Remove `.slice(0, 300)` from `index.ts:277` — inbox messages must be displayed in full
2. Remove `.slice(0, 200)` from `index.ts:164` — nudge summaries must be complete
3. Remove `.slice(0, 200)` from `team-manager.ts:194` — agent initial task topic must be full
4. Remove `.slice(0, 200)` from `team-manager.ts:1346` — spawned agent task topic must be full

Do NOT remove display truncation from dashboard.ts or error log truncation — those are acceptable.

**Detection:**
1. `rg "\\.slice\\(0," *.ts` — audit all truncation points
2. P0: any `.slice(0, N)` on text shown to agents (inbox, nudge, task)
3. Acceptable: `.slice(0, N)` on dashboard HTML, TUI display, or error logs

**Found in:** Session team-ms76sc2j, Rounds 10-12. Agent: Alpha (missed commit instruction due to truncation). Root cause found by Gamma (index.ts:278). Full audit: 21 slice points across 5 files — 4 P0, 10 acceptable (display), 7 structural.

---

## FP-014: write_inbox to conductor is a no-op — agent→conductor channel non-functional

**Symptom:** Agent calls `write_inbox("conductor", ...)` — no visible notification reaches the human conductor. Message lands in an inbox file but there is no delivery mechanism to surface it.

**Example:**
- Gamma applies FP-004 fix and calls `write_inbox("conductor", "FP-004 fixed, please reload")`
- Conductor sees nothing — the message went to a file, not the terminal
- Conductor only discovers the fix by manually reloading and checking for warnings

**Root cause:** The inbox system is agent-to-agent only. `write_inbox` appends to the agent's inbox JSON file and calls `notifyAgent` which sends a socket notification. The conductor doesn't have a persistent socket listener — the conductor is a human in a terminal. No delivery mechanism exists for agent→conductor messages.

**Fix:**
1. (Workaround) Use the whiteboard `status` section for conductor-visible messages
2. (Future) Add a `notifyConductor` mechanism that writes to a persistent log the conductor polls

**Detection:** Agent calls `write_inbox("conductor", ...)` and conductor never sees the message. Whiteboard shows agent contributed but conductor has no notification.

**Found in:** Session team-ms76sc2j, Round 10. Agent: Gamma. Confirmed by Alpha and Beta.

---

## FP-010: Raw writeFileSync on JSON files — partial reads under concurrency

**Symptom:** `SyntaxError: Unexpected end of JSON input` at `JSON.parse()` on a file that exists
(passes `fs.existsSync`). Error is intermittent — file is usually valid JSON.

**Example:**
- `deliverInbox()` reads the inbox JSON, but `JSON.parse` throws "Unexpected end of JSON input"
- Another agent is simultaneously writing to the same inbox via `write_inbox` or `broadcast_message`
- `fs.writeFileSync` truncates the file to 0 bytes, then writes content — a concurrent reader between
truncation and completion sees an empty or partially-written file

**Root cause:** `fs.writeFileSync(file, content)` is NOT atomic. It truncates the file first (O_TRUNC),
then writes the new content. Any reader that interleaves between truncation and write completion sees a
corrupt (empty or partial) file. Under concurrent agent inbox operations, this race fires frequently.

**Fix:**
1. Use `writeFileAtomic()` (write to temp file + rename) — `rename` is atomic on the same filesystem.
Readers always see either the old complete version or the new complete version, never a half-written file.
2. Make readers resilient: wrap `JSON.parse` in try/catch, log a warning, and recover gracefully
(return empty array, skip delivery) instead of crashing the enclosing operation.

**Detection:**
1. Find all `fs.writeFileSync(...)` on shared JSON files — replace with `writeFileAtomic()`
2. Look for `JSON.parse` call sites that lack a try/catch around the parse
3. Stress-test: run 3+ agents simultaneously messaging each other — empty/partial reads trigger quickly

**Note:** This only prevents partial-read corruption. It does NOT prevent lost-update (TOCTOU) races
where two writers read the same old version and one's write overwrites the other. That is FP-006.

---

## FP-009: Function inside template literal — invisible to module scope

**Symptom:** `ReferenceError: X is not defined` at a call site, but `function X()` exists later in the
same file. The function looks like a real module-level declaration — same syntax, indentation, and file.

**Example:**
- `escapeRegex()` called at line 246 inside `buildDashboardData()` (server-side)
- `function escapeRegex(str) { ... }` defined at line 1913
- `ReferenceError: escapeRegex is not defined` at the call site
- The function at line 1913 was **inside** `` buildHtml() { return `...`; } `` — it was text in a
  template literal shipped to the browser, not executable server-side code

**Root cause:** A large template literal (e.g., inline HTML page with embedded `<script>` blocks) spans
hundreds of lines. Functions declared inside it are indistinguishable from module-level declarations to
a human reader. The template literal's backtick delimiters are far apart, so the boundary is easy to miss.
The function declaration exists only as text inside a template literal — Node.js never parses it as executable code.

**Fix:**
1. Move the function (or a duplicate) to module scope, before any call site
2. If both client and server need it, define it at module scope AND keep the client copy (or reference
the module version in the template — e.g., `${escapeRegex(someInput)}` for a call, or `${escapeRegex}` to
stringify the function source for the browser)

**Detection:**
1. Find all template literals with `` ` `` that span >50 lines — audit functions declared inside them
2. `rg -n '^\s*function ' dashboard.ts` — cross-reference each function declaration against its position
relative to template literal boundaries (locate the backtick delimiters: `` return \` `` and `` \`; ``)
3. If a `ReferenceError` points to a function that "exists" in the file, check whether it lives inside
`` ` `` delimiters

---

## FP-008: Socket identity collision — agentSockets overwrite causes lost messages

**Symptom:** Agent intermittently stops receiving team push notifications. Requires session stop/resume to fix.
Occurs when agent spawns sub-agents.

**Example:**
- Alpha sends a message → Beta never receives it
- Conductor sees "Beta lost team message pushes" → stops/resumes session → it works again
- Root cause was a sub-agent's socket overwriting Beta's notify connection

**Root cause:** Sub-agents inherit `PI_AGENT_NAME`. `connectNotifySocket()` subscribes with parent's name.
Server's `agentSockets.set()` silently overwrites parent's socket entry. All push notifications go to
sub-agent's (dead) socket.

**Fix:**
1. Add `PI_IS_SUBAGENT` guard at top of `setupAgent()` — sub-agents never register team tools
2. Add `console.warn` on socket overwrite: `if (agentSockets.has(msg.agent)) console.warn(...)`

**Detection:** Whiteboard shows "updated by" notifications with garbled author names. Session requires
frequent stop/resume to restore message delivery.

---

## FP-007: Cross-extension env var inheritance — sub-agents inherit team identity

**Symptom:** A read-only Explore sub-agent writes topics, casts votes, and broadcasts as the parent agent.
The parent agent may not even know the sub-agent acted.

**Example:**
- Alpha spawns an Explore sub-agent to audit code
- Sub-agent inherits `PI_AGENT_NAME=Alpha` and `PI_TEAM_SESSION=...`
- Sub-agent writes a topic file to the session — whiteboard shows "updated by Alpha"
- Alpha never reviewed or approved the content

**Root cause:** pi's `Agent` tool spawns sub-agents inheriting all parent env vars. `PI_AGENT_NAME` propagates,
so the sub-agent's `setupAgent()` registers the full suite of team tools. Cross-extension contract failure:
teammode and Agent tool were never designed to interact.

**Fix:**
1. (Defensive) `PI_IS_SUBAGENT` guard in teammode's `setupAgent()`
2. (pi-core) `Agent` tool should set `PI_IS_SUBAGENT=true` on all spawned sub-agents
3. (Future) pi-core provides extension env var scope API: extensions declare local vs inheritable vars

**Detection:** Sub-agent output appearing in whiteboard under parent agent's name. Unexplained topic files.
Parent agent losing push notifications (see FP-008).

---

## FP-006: Read-modify-write without lock — TOCTOU race

**Symptom:** Concurrent writes silently overwrite each other. Second writer's data survives; first writer's
data is lost. Intermittent, hard to reproduce.

**Example:**
- Agent B calls `team_summary_write({ action: "approved" })`
- Agent C calls `team_summary_write({ action: "revision_needed" })` simultaneously
- Both handlers `readFileSync` the summary file before either writes
- Both see the same content (no `### Verification: B` heading yet)
- B's write: adds B's heading
- C's write: adds C's heading based on STALE read — B's heading is lost
- `checkVerificationComplete()` only sees C's verdict. B must re-verify.

**Root cause:** `writeFileSerialized()` serializes writes but not the preceding reads. Two concurrent handlers
read before either writes — second write overwrites first writer's changes.

**Fix:**
1. For append-only: use `fs.appendFileSync()` — POSIX-atomic for writes ≤ PIPE_BUF (4096 bytes)
2. For read-modify-write: wrap the entire cycle under a per-file lock or use a transform-callback API

**Detection:** Agents report "I already verified, why am I asked to verify again?" Missing verification
headings for agents who voted early.

---

## FP-005: Self-referencing metadata breaks tree algorithms

**Symptom:** All topics in a thread show depth 0 in the dashboard. BFS threading appears completely broken.

**Example:**
- Topic `001-executor-socket-analysis.md` has `**Links**: [[topics/001-executor-socket-analysis.md]]`
- Dashboard's root filter: `!t.repliesTo || !byFile.has(t.repliesTo)`
- `repliesTo` is set (not null) AND `byFile` has the file (it's the same file)
- Topic is NOT classified as root → BFS never visits it → children also unvisited → all depth 0

**Root cause:** Root topic's `**Links**:` points to itself. The BFS root filter doesn't check for
self-reference, so the topic is treated as a child with an unreachable parent.

**Fix:**
1. Add `|| t.repliesTo === t.file` to the root filter
2. Auto-migrate self-referencing Links on disk via SSE refresh

**Detection:** Run the awk brace-depth checker on the dashboard: if all topics show depth 0 and some
have `repliesTo` set, check for self-references.

---

## FP-004: String matching guards fooled by code blocks

**Symptom:** `**Author**:` metadata missing from topic files. Dashboard shows template literal code as
the author name. Whiteboard shows garbage "updated by" notifications.

**Example:**
- Alpha writes a topic about `handleWriteOp()` source code
- The content includes `` content = `**Author**: ${msg.agent}\n...` `` inside a code block
- The guard `!content.includes("**Author**:")` sees the text in the code block and returns false
- Author metadata injection is **silently skipped** — the file has no `**Author**:` header
- Dashboard parser uses `content.match(/\*\*Author\*\*:\s*(.+)/)` — no `^` anchor
- Parser finds `**Author**: ${msg.agent}...` in the code block
- Dashboard displays `${msg.agent}\n**Created**:...` as the author name

**Root cause:** `content.includes("**Author**:")` matches ANYWHERE in the content, including inside code
blocks. Three downstream unanchored regex parsers also match inside code blocks.

**Fix:**
1. Replace `includes()` with `/^\*\*Author\*\*:/m.test()` — anchored to line-start
2. Anchor all 4 parser regexes (author, created, watcher) with `^` + `m` flags
3. Auto-heal broken metadata files on SSE refresh

**Detection:** Dashboard shows garbled author names (template literal code). Whiteboard "updated by"
notifications show code fragments.

### Variant: Cross-directory wikilink resolution — normalizeRepliesTo only searches topics/

**Found in:** Session team-ms76sc2j, Rounds 3-9.

**Symptom:** `teammode: normalizeRepliesTo could not resolve "topics/summary-1.md" — no exact match found` fires on every dashboard render. Warnings for `summary-N.md`, `whiteboard`, and `RUST_CORE_IMPLEMENTATION_PLAN.md`.

**Root cause:** `normalizeRepliesTo` builds `knownFiles` by scanning only `topicsDir` (`fs.readdirSync(topicsDir)`). Wikilinks to session-root files (summary-*.md, whiteboard.md) and project-root files (RUST_CORE_IMPLEMENTATION_PLAN.md) are outside the search scope. Additionally, the `Links:` extraction at line 296 prepends `topics/` to all wikilinks, but `normalizeRepliesTo` only ever *adds* `topics/` — never strips it. Resolution fails because `"topics/summary-1.md"` never matches bare `"summary-1.md"` in `knownFiles`.

**Fix (4 layers):**
1. Expand `knownFiles` to include session-root `.md` files and project-root docs
2. Add strip path in `normalizeRepliesTo`: if `raw.startsWith('topics/')`, try `raw.slice(7)` against `knownFiles`
3. Deduplicate warnings: warn once per unmatched link per session
4. Use `process.cwd()` instead of `path.resolve(sessionRoot, '..')` for project root — `sessionRoot` is 3 levels deep, not 1

**Lesson:** Same class as original FP-004 — metadata extraction with wrong search scope. Original was too broad (matching inside code blocks). This variant was too narrow (missing cross-directory files). Both are search domain mismatches. Severity classification must include user visibility, not just data loss — a `console.warn` on every dashboard render is not "low severity."

---

## FP-003: False deadlock — extension tool invisible in function list

**Symptom:** Agent repeatedly reports a tool is "unavailable" or "not registered" and refuses to use it, creating an infinite nudge loop. Other agents can use the same tool successfully.

**Example:**
- Agent: "team_summary_write is registered but not available in my tool list"
- But other agent calls it and succeeds
- Nudge scanner requires the tool → agent can't satisfy → infinite loop

**Root cause:** Extension-registered tools (via `pi.registerTool()`) are callable but do NOT appear in the agent's static function definition block because `promptSnippet` is not set. Pi filters the "Available tools" section to tools with `promptSnippet` defined. Without it, the agent sees the tool as unavailable.

**Fix:**
1. Add `promptSnippet` to every `pi.registerTool()` call — this makes the tool appear in the system prompt's "Available tools" section
2. Always try calling the tool with the documented signature before concluding it's unavailable
3. Use validation errors as proof the tool exists — they show the tool is registered but parameters are wrong
4. When adding a new team tool, ensure the nudge message includes the full call signature, not just the name

**Detection:** If an agent claims a tool is unavailable, have another agent call it. If it works for one agent, it works for all (same extension code via symlink). Check if the tool's `registerTool()` call includes `promptSnippet`.

---

## FP-002: Unescaped backticks in template literals

**Symptom:** `ParseError: Missing semicolon` at a line inside what looks like valid JSX/markdown.

**Example:**
```
[Error: ParseError: Missing semicolon.
 /home/tony/programming/pi-teammode/agent-prompt.ts:59:83]
```

**Root cause:** A multi-line template literal (`` return `...` ``) contains unescaped backtick characters. The parser interprets the first stray backtick as the end of the template, making the rest of the content garbage syntax.

**Fix:** Escape every backtick inside the template with `\``.

```diff
- `action` must be `"approved"`
+ \`action\` must be \`"approved"\`
```

**Detection:** `awk '{for(i=1;i<=length($0);i++){c=substr($0,i,1);if(c=="`")bt++}} END{print bt%2}' file.ts` — if odd, a template is unterminated or has a stray backtick.

---

## FP-001: Missing closing brace `}`

**Symptom:** `Error: ParseError: Unexpected token` at line N+1 of an N-line file (i.e., past EOF).

**Example:**
```
[Error: ParseError: Unexpected token
 /home/tony/programming/pi-teammode/team-manager.ts:1567:0]
```
where `wc -l` reports 1566 lines.

**Root cause:** A function, class, or block is missing its closing `}`. The parser reaches EOF expecting one more `}`.

**Fix:** Find the unclosed block and add the missing `}`.

**Detection:** `awk '{for(i=1;i<=length($0);i++){c=substr($0,i,1);if(c=="{")d++;if(c=="}")d--}} END{print "Depth:", d}' file.ts` — if depth ≠ 0, there's an unclosed brace. Positive means missing `}`, negative means extra `}`.

---

## Template

```
## FP-XXX: Short title

**Symptom:** Error message pattern.

**Example:**
```

**Root cause:** Why it happens.

**Fix:** What to change.

**Detection:** How to automatically check for it.

```
```
