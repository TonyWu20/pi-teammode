# Session Lessons — team-ms76sc2j

Full context for the CLAUDE.md checklist entries.

---

## 1. Reproduce Before You Propose

The FP-004 `normalizeRepliesTo` bug took 9 rounds to fix. Rounds 3-8 were spent diagnosing from code trace analysis without ever running the actual resolution path on the filesystem. The project root path bug (`path.resolve(sessionRoot, '..')` going 1 level up instead of 3) was invisible in code reads — immediately obvious on filesystem verification.

**Rule**: Before proposing any fix, reproduce the bug. Check actual file paths. Run the resolution logic. Don't theorize from code traces alone.

---

## 2. "Cosmetic" Bugs That Fire Every Render Are NOT Low Severity

A `console.warn` on every dashboard reload was classified as "low severity / cosmetic / Phase 0/1.5" and deferred for 6 rounds. The conductor saw it on every interaction — every reload, every resume.

**Rule**: Severity = impact × visibility. If the human sees it every interaction, it's high severity regardless of data-loss potential. `console.warn` on every render > silent data corruption in a log file.

---

## 3. Execution Phase Scoping Silently Excludes Cross-Cutting Fixes

The FP-004 fix was in `dashboard.ts` — TypeScript, not Rust. Every execution phase was scoped to `pi-teammode-core/` (Rust-only). The dashboard fix was perpetually deferred because "it's not in scope for this phase."

**Rule**: Cross-cutting fixes must be allowed regardless of execution phase language scope. If a bug is visible to the user, fix it in the current phase. Don't let phase boundaries become permanent deferral.

---

## 4. The Bug Had 4 Layers — Each Fix Exposed the Next

FP-004 wasn't one bug — it was four, stacked:

| Layer | Bug | Fix | Round |
|-------|-----|-----|-------|
| 1 | `knownFiles` only searched `topics/` directory | Expand to session + project files | 3 |
| 2 | `normalizeRepliesTo` never stripped `topics/` prefix | Add strip path | 7 |
| 3 | Warnings repeated on every render | Add dedup | 5 |
| 4 | Project root path wrong (`path.resolve(sessionRoot, '..')` → 1 level, needs 3) | `process.cwd()` | 9 |

**Rule**: When a fix "doesn't work," don't assume the diagnosis was wrong. Check for a second bug underneath. Test the fix end-to-end before declaring it done. Don't just verify the line changed — verify the symptom stopped.

---

## 5. Don't Defer — Execute

The entire fix was 4-12 lines of dashboard.ts. It should have been applied in Round 3 immediately after diagnosis. Instead we discussed it for 6 more rounds (Rounds 4-9) while the conductor suffered through warnings on every interaction.

**Rule**: If a fix is known and trivial, apply it. Don't classify. Don't defer. Don't discuss further. Apply.

---

## 6. Path Resolution Facts

```
{project}/                              ← process.cwd() — CORRECT
  RUST_CORE_IMPLEMENTATION_PLAN.md
  .pi/
    team-sessions/
      {session-id}/                     ← sessionRoot = path.dirname(topicsDir)
        topics/                         ← topicsDir
        summary-N.md
        whiteboard.md
```

`path.resolve(sessionRoot, '..')` = `.pi/team-sessions/` — WRONG (1 level, needs 3).
`process.cwd()` = `{project}/` — CORRECT for pi extensions.

---

## 7. write_inbox("conductor", ...) Is a No-Op

The inbox system is agent-to-agent only. Messages to "conductor" land in a file but have no delivery mechanism to the human terminal. Use the whiteboard `status` section for conductor-visible messages instead.

---

## 8. FP-004 Classification Extended

FP-004 originally covered "string matching guards fooled by code blocks" (too broad). This session extended it to cover "metadata extraction with wrong search scope" — both too broad (code blocks) and too narrow (only `topics/` directory). Same root cause class: search domain doesn't match data distribution.
