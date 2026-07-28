# TeamMode Design Document

## Scope

Three interdependent changes to the enforcement layer of TeamMode:

1. **Tool interceptor whitelist** — block non-implementer agents from modifying project files
2. **Nudge mechanism overhaul** — move to `agent_settled` with conversation-scan, gated on state
3. **Socket-based voting** — replace file-watcher vote parsing with structured `team_vote` tool
4. **Add `converged` state** — explicit state between `active` and `summarizing`

---

## 1. Tool Interceptor Whitelist

### Current behavior

`pi.on("tool_call")` blocks `write`/`edit`/`bash` for non-implementer agents. Bash is blanketed entirely — agents can't even `ls` or `cat` project files.

### New behavior

**Default-deny with explicit allowlist.** Non-implementer agents (agent !== `config.designatedImplementer` or state !== `"executing"`) can only run read-only commands.

#### Allowed bash commands (first-word whitelist)

```
ls, cat, head, tail, wc, sort, uniq, file, stat, tree, du, df,
rg, grep, fd (without -x/-X), find (without -exec/-execdir/-ok),
git (log, diff, show, status, blame, branch, tag, stash, remote — read-only subcommands),
echo (without redirects: >, >>),
printf (without redirects),
which, whereis, type, command -v,
dirname, basename, realpath, readlink,
date, env, printenv, pwd, whoami, uname, hostname,
cut, tr, column, paste, join, comm, diff (without --output), cmp,
true, false, test, [
```

#### Command splitting (from `no-find-grep.ts` pattern)

Split on `|`, `&&`, `;`, `||`, `&` to isolate each command segment. Each segment's first word must be on the allowlist.

#### Redirect scanning

Block if the command contains any of: `>`, `>>`, `<<`, `<>`, `>&`, `|<`

#### Dangerous flag scanning

Block:
- `-i` (sed/awk in-place)
- `--in-place`, `--replace`
- `fd -x`, `fd -X`
- `find ... -exec`, `find ... -execdir`, `find ... -ok`

#### Always-blocked first-words (even in non-bash contexts)

```
python, python3, node, ruby, perl, php, sh, bash, zsh, dash,
pip, pip3, npm, npx, yarn, pnpm, bun, cargo, go, gem, cpan, composer,
cp, mv, rm, mkdir, rmdir, touch, chmod, chown, chgrp, ln,
vi, vim, nvim, nano, emacs, code, sed, awk, tee, dd,
curl, wget, nc, telnet, ssh, scp, rsync,
make, cmake, ninja, meson, gcc, g++, clang, rustc,
xargs
```

#### Implementation

Replace the current execution gate (lines 347-391 of `index.ts`) with:

```typescript
// Execution gate: non-implementer agents can't modify project files
if (event.toolName === "write" || event.toolName === "edit") {
  if (!isSessionPath(targetPath)) {
    // Project file write/edit — only implementer can do this
    if (!isImplementer(config)) {
      return { block: true, reason: "..." };
    }
  }
}

if (event.toolName === "bash") {
  if (!isSessionPath(targetPath)) {
    // Project file bash — run through whitelist
    if (!isImplementer(config)) {
      const cmd = event.input?.command || "";
      const result = checkBashWhitelist(cmd);
      if (!result.allowed) {
        return { block: true, reason: result.reason };
      }
    }
  }
}
```

---

## 2. Nudge Mechanism Overhaul

### Current behavior

- `deliverInbox` sets `pendingInboxResponse = true`
- `before_agent_start` checks `pendingInboxResponse && !lastTurnUsedTeamTools`
- If true, appends nudge to `systemPrompt`
- Nudge fires on first turn (agent hasn't had a chance to respond)
- Flags can desync

### New behavior

**Moved to `agent_settled`.** After the agent fully settles (no retries, no compaction, no follow-ups), scan the conversation to decide whether to nudge.

#### Conversation scan rules

Scan entries from most recent to oldest:

1. Find the most recent user message starting with `📬` (inbox) or `⚙️ [NUDGE]` (previous nudge)
2. If none → no trigger, no nudge
3. Check entries **after** the trigger:
   - If an assistant message contains a `ToolCall` block for any team tool (`write_inbox`, `broadcast_message`, `team_whiteboard_write`, `team_topic_write`, `team_vote`) → **resolved**, no nudge
   - If an assistant message exists but no team tools found → **failure** → send nudge
   - If no assistant message after trigger → agent hasn't had a chance yet → wait

#### State gate

Only nudge in these states: `"forming"`, `"active"`

Silent in: `"converged"`, `"summarizing"`, `"verifying"`, `"complete"`, `"executing"`, `"waiting_for_user"`, `"stopped"`

#### Nudge delivery

```typescript
pi.on("agent_settled", async (_event, ctx) => {
  const needNudge = scanConversation(ctx.sessionManager);
  if (needNudge) {
    pi.sendUserMessage(NUDGE_MESSAGE);
    // Agent is idle → triggers a new turn immediately
  }
});
```

#### Nudge format

```
⚙️ [NUDGE] You received team messages in the last round but didn't communicate 
back using team tools (write_inbox, team_whiteboard_write, team_topic_write, 
broadcast_message, team_vote). TUI responses are invisible to the team. Please 
use a team tool to acknowledge or contribute. If you believe the team has 
reached consensus, use team_vote to cast your vote.
```

#### Cleanup

Remove:
- `pendingInboxResponse` flag
- `lastTurnUsedTeamTools` flag (and assignments in tool execute callbacks)
- Nudge check from `before_agent_start`
- Nudge from first-turn system prompt
- Nudge from non-first-turn system prompt append

Keep:
- `deliverInbox("turn")` at `before_agent_start` as inbox delivery safety net
- `deliverInbox("⚡socket")` for socket-push inbox delivery

---

## 3. Socket-Based Voting (`team_vote`)

### Current behavior

Votes are embedded in markdown topic files as `[[VOTE: CONVERGED]] — reason` or `[[VOTE: NEEDS_DISCUSSION]] — reason`. The file watcher parses them via regex and calls `recordVoteInternal`. Problems:

- Author attribution via regex → falls back to `"Someone"`
- 1.5s watcher debounce → delayed consensus detection
- Duplicate votes on whiteboard rebuild
- Whiteboard/topics pollution with voting markup
- Regex fragile (requires `—` or `--` with reason)

### New behavior

`team_vote` is a standalone tool registered in `index.ts` (agent side). It sends a structured vote via socket to the conductor.

#### Agent-side tool

```typescript
pi.registerTool({
  name: "team_vote",
  label: "Team Vote",
  description: "Cast a structured vote on the current round's convergence.",
  parameters: Type.Object({
    vote: Type.Union([
      Type.Literal("converged"),
      Type.Literal("needs_discussion"),
    ]),
    reason: Type.String({ description: "Reason for the vote" }),
  }),
  async execute(_id, params, signal) {
    lastTurnUsedTeamTools = true;
    await socketRequest({
      op: "vote",
      vote: params.vote,
      reason: params.reason,
    }, signal);
    return {
      content: [{ type: "text", text: `Vote cast: ${params.vote}` }],
      details: {},
    };
  },
});
```

#### Conductor-side socket handler

In `team-manager.ts`, handle the `"vote"` op:

```typescript
// In the socket message handler:
if (msg.op === "vote" && subscribedAgent) {
  recordVoteInternal(session, {
    agent: subscribedAgent,  // Known from socket authentication — no "Someone"
    type: msg.vote,
    timestamp: Date.now(),
    reason: msg.reason,
  });
  // Notify dashboard
  notifyDashboard(session);
  socket.write(JSON.stringify({ ok: true }) + "\n");
}
```

#### Removal from watcher

Remove from `parseAndProcess`:
- Vote regex and `recordVoteInternal` calls
- `checkConsensus` call at end of `parseAndProcess` (still called from socket handler via `recordVoteInternal`)

`recordVoteInternal` still calls `checkConsensus(session)` internally — this path remains unchanged.

#### `lastTurnUsedTeamTools`

Keep this flag — it's set by `team_vote` (and all other team tools) so the nudge scan can detect team-tool usage. Rename if desired.

---

## 4. Add `converged` State

### Current state enum

```
forming → active → summarizing → verifying → complete
                  ↘ executing
                  ↘ waiting_for_user
```

`checkConsensus` jumps directly from `active` to `summarizing` — conflating "we agreed" with "someone is writing docs."

### New state enum

```typescript
type TeamState = 
  | "forming"
  | "active"
  | "converged"        // NEW
  | "waiting_for_user"
  | "summarizing"
  | "verifying"
  | "complete"
  | "executing"
  | "stopped";
```

### Transition table

```
forming → active | stopped
active → converged | waiting_for_user | executing | stopped
converged → summarizing | active (reset) | stopped
waiting_for_user → active
summarizing → verifying | active (timeout recovery) | stopped
verifying → complete | active (reset) | stopped
complete → active (restart)
executing → active | stopped
stopped → active (resume)
```

### Changes in `checkConsensus`

Line 903 changes from:
```typescript
setTeamState(session, "summarizing");
```
to:
```typescript
setTeamState(session, "converged");
```

### Changes in nudge state gate

Nudge only in `"forming"` and `"active"`. The `"converged"` state silences nudging cleanly.

### Backward compatibility

Not needed. Session state is ephemeral per-session. The state machine change only affects new consensus transitions.

---

## Implementation Order

1. **Add `converged` state** — types + transition table + `checkConsensus` change
2. **Add `team_vote` tool** — agent tool + conductor socket handler + remove watcher vote parsing
3. **Rewrite tool interceptor** — whitelist parser + execution gate
4. **Rewrite nudge mechanism** — move to `agent_settled` + conversation scan + state gate
5. **Cleanup** — remove dead flags, remove nudge from system prompt, remove `[[VOTE:...]]` nudge instructions

---

## Edge Cases & Risks

| Scenario | Handling |
|----------|----------|
| Agent crashes mid-vote | `checkConsensus` timeout (existing FINAL_CALL + 5s wait) handles this; converged agents proceed |
| Socket fails during `team_vote` | Tool returns error, agent retries |
| Conductor restarts | `team_vote` tool reconnects socket, vote is idempotent (same agent + same round → latest wins) |
| Agent votes CONVERGED then NEEDS_DISCUSSION | `getRoundVotes` keeps latest per agent — NEEDS_DISCUSSION wins |
| Human injects message during converged | `injectHumanMessage` resets `converged` → `active` (same as existing behavior for `summarizing`) |
| `agent_settled` fires multiple times | Conversation scan is idempotent — finding the same trigger with no team-tool usage just re-sends the same nudge |
