# Pi Context — Quick Reference

Full details: [docs/session-lessons-team-ms76sc2j.md](docs/session-lessons-team-ms76sc2j.md)

## Process Checklist

- [ ] Reproduce bug on filesystem before proposing fix — not just code trace
- [ ] Severity = impact × visibility. `console.warn` on every render = HIGH, not "cosmetic"
- [ ] Cross-cutting fixes (dashboard.ts, config) must not be gated by Rust-only execution scope
- [ ] Trivial known fixes: apply immediately. Don't classify. Don't defer.
- [ ] When a fix "doesn't work": check for second bug underneath. Test end-to-end.
- [ ] `process.cwd()` is project root for pi extensions — not `path.resolve(sessionRoot, '..')`
- [ ] `write_inbox("conductor", ...)` is a no-op. Use whiteboard `status` section.

## Path Layout

```
{project}/                    ← process.cwd()
  .pi/team-sessions/{id}/     ← sessionRoot (3 levels deep)
    topics/                   ← topicsDir
```
