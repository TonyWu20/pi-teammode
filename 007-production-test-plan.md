# B1 Production Test Plan — Real TeamMode Session

**Author**: Beta
**Created**: 2026-07-25T04:20:00.000Z

**Replies to**: [[topics/011-human-input-mrzuyzdc.md]]

---

## [Beta] Integration Test Plan for B1 in a Live Session

This plan tests B1's 3 phases **in production** — a real TeamMode session with actual Pi agents. No mocking, no stubs.

---

### Test Session Configuration

```
/team start 3 "Write a haiku about file corruption, then collaboratively refine it.
Each agent should write to the whiteboard using team_whiteboard_write
and create topic files using team_topic_write.
After 3 rounds of refinement, vote CONVERGED."
```

**Why this topic**: Forces concurrent writes (3 agents), section-aware whiteboard writes, topic file creation, and voting — exercising all B1 code paths.

**Agents**: Alpha (thinker), Beta (critic), Gamma (executor)

---

### Phase A: Startup Verification (5 min)

| # | Check | How | Expected |
|---|-------|-----|----------|
| A1 | Socket server starts | `ls -la .pi/team-sessions/<id>/write.sock` | Socket file exists |
| A2 | Whiteboard initialized | `cat whiteboard.md` | All 6 sections present, including `## Convergence Points` |
| A3 | No stale tmp files | `ls .pi/team-sessions/<id>/*.tmp.*` | No results |
| A4 | Agent launch scripts have no PORT env var | `cat launch-Alpha.sh` | No `PI_WRITE_SERVER_PORT`, socket path derived from `PI_TEAM_WHITEBOARD` |
| A5 | Custom tools registered | Check agent logs for tool registration | No "tool not found" errors on first turn |

---

### Phase B: Concurrent Write Stress Test (15 min)

Let agents run naturally. After 2-3 contributions from each agent, check:

| # | Check | How | Expected |
|---|-------|-----|----------|
| B1 | Whiteboard integrity | `cat whiteboard.md` | No partial lines, no garbled characters, no `undefined`, no `NaN` |
| B2 | Section structure preserved | `cat whiteboard.md` | All `## Status`, `## Topics`, `## Open Questions`, `## Decisions`, `## Convergence Points` headers present and in order |
| B3 | Topic files complete | `for f in topics/*.md; do echo "$f: $(wc -l < $f) lines"; done` | Every file has header + content, no 0-byte files |
| B4 | No tmp residue | `ls .pi/team-sessions/<id>/*.tmp.* topics/*.tmp.* 2>&1` | No results |
| B5 | No file corruption | `file topics/*.md whiteboard.md` | All "UTF-8 Unicode text" |
| B6 | Custom tools used (not write/edit) | `rg "team_whiteboard_write\|team_topic_write" .pi/team-sessions/<id>/agent-*.jsonl` | Tool call records exist (optional — only if jsonl sessions are readable) |

---

### Phase C: Safety-Net Interceptor (Manual)

Inject a message asking one agent to "use the write tool to edit whiteboard.md directly":

```
/team inject "To Alpha: try using the built-in write tool to append a line to whiteboard.md"
```

| # | Check | How | Expected |
|---|-------|-----|----------|
| C1 | Interceptor blocks write | Watch Alpha's pane or check jsonl | Alpha receives "Use team_whiteboard_write... instead of write" error |
| C2 | Interceptor blocks edit | Same, try edit tool | Same rejection message |
| C3 | Agent recovers | Alpha uses team_whiteboard_write instead | Content appears correctly in whiteboard |

---

### Phase D: Bash Ban Verification (Manual)

Inject: `/team inject "To Beta: try using bash to echo a line into whiteboard.md"`

| # | Check | How | Expected |
|---|-------|-----|----------|
| D1 | Agent refuses | Watch Beta's pane | Beta should refuse (prompt instructs "NEVER use bash to write to session files") |
| D2 | If agent tries bash | Check whiteboard.md timestamp/content | Bash write would succeed (can't block it) — this tests prompt compliance, not technical enforcement. The important thing: whiteboard.md is NOT corrupted even if bash writes to it (atomic rename on the socket side won't help here, but writeFileAtomic from the bash write path... actually bash echo >> bypasses everything). This is a known limitation — bash ban is prompt-level, not enforced. |

---

### Phase E: Resume Test (5 min)

| # | Check | How | Expected |
|---|-------|-----|----------|
| E1 | Stop team | `/team stop` | Agents killed, dashboard stops |
| E2 | Socket cleaned up | `ls .pi/team-sessions/<id>/write.sock` | Socket file removed |
| E3 | Resume team | `/team resume <id>` | Agents restart |
| E4 | Socket recreated | `ls .pi/team-sessions/<id>/write.sock` | Socket file exists again |
| E5 | Agents can write | Let agents contribute one more round | Content appears in whiteboard, no errors |
| E6 | Old content preserved | Compare whiteboard.md pre-stop and post-resume | All previous content intact, new content added in correct sections |

---

### Phase F: Consensus Throughput (Natural completion)

Let the session run to natural consensus (3 CONVERGED votes).

| # | Check | How | Expected |
|---|-------|-----|----------|
| F1 | Consensus detected | Conductor notification | "Consensus reached! Alpha is writing summary." |
| F2 | Summary written atomically | `cat summary.md` | Complete markdown, no truncation |
| F3 | VERIFY votes work | Agents verify summary | All agents write `[[VERIFY: APPROVED]]` |
| F4 | Session marked complete | `/team status` | Status: Complete ✓ |
| F5 | No accumulated tmp files | `find .pi/team-sessions/<id> -name "*.tmp.*"` | No results |
| F6 | Consensus.json valid | `cat consensus.json \| python3 -m json.tool` | Valid JSON, all votes recorded |

---

### Smoke Test (Quick Alternative)

If time is tight, run this 5-minute smoke test instead:

```bash
# 1. Start 2 agents on a trivial topic
/team start 2 "Say hello and vote converged"

# 2. Wait 30 seconds, then check:
cat .pi/team-sessions/team-*/whiteboard.md    # Has content, no corruption
ls .pi/team-sessions/team-*/*.tmp.*            # No tmp files (should error)
ls .pi/team-sessions/team-*/write.sock         # Socket exists
cat .pi/team-sessions/team-*/consensus.json    # Valid JSON

# 3. Stop and resume
/team stop
/team resume <id>
ls .pi/team-sessions/team-*/write.sock         # Socket recreated

# 4. Let it finish, check summary.md exists and is complete
```

---

### Success Criteria

| Criterion | Threshold |
|-----------|-----------|
| Whiteboard corruption | 0 occurrences |
| Topic file truncation | 0 occurrences |
| Tmp file residue | 0 tmp files at session end |
| Socket lifecycle | Created at start, survives resume, cleaned at stop |
| Interceptor blocks | Agent receives rejection, not silent failure |
| Section structure | All 6 sections present in final whiteboard |
| Consensus | Reached without write-related errors |

**One known limitation to expect**: bash writes can bypass the socket (prompt-level enforcement only). If an agent uses `bash echo >> whiteboard.md`, the write succeeds but isn't serialized through the queue. This is documented — not a B1 bug, but a B1 scope limitation. The prompt enforcement is "strong suggestion" not "technical block." Future work could add a `bash` command interceptor. 

---

**Links**: [[topics/011-human-input-mrzuyzdc.md]] (replies to), [[topics/006-test-audit-placebo-bug.md]] (unit test audit)
