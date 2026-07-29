# Failure Patterns

Recurring parse/runtime errors and their root causes. Add new entries at the top.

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
