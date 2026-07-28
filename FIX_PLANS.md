# TeamMode Fix Plans (Revised)

> Based on adversarial review by Alpha (thinker), Beta (critic), Gamma (executor)
> Session: `team-mrzdezwh` — 2026-07-24
> Replaces original FIX_PLANS.md from session `team-mrzb272g`

---

## Architecture Decision: In-Process Coordinator + Unix Socket

The coordinator runs **in-process** in `team-manager.ts` — no separate `coordinator.js` child process. A Unix socket server accepts write requests from agent processes. The coordinator:

- **Serializes writes** with per-file promise chains (not a spin-wait mutex)
- **Atomic writes** via `writeFileSync(tmp) + renameSync(target)` — filesystem-guaranteed atomicity
- **Section-aware insertion** for whiteboard.md (prevents fragmentation)
- **Safety-net interceptor** blocking built-in `write`/`edit` on session paths

**Rationale**: Separate process adds lifecycle complexity with no benefit — if the conductor crashes, the team is dead regardless. In-process avoids child process management, crash recovery, and socket cleanup.

---

## `type:script` as AgentRole: REJECTED

**Unanimous decision** (Alpha, Beta, Gamma — three independent reasoning paths):

| Agent | Reasoning |
|---|---|
| **Alpha** | Lifecycle asymmetry (coordinator must start before agents); role-to-model contamination (AgentRole maps to LLM config); violates equal-peers principle (coordinator has authority over agents) |
| **Beta** | Pi agents are fundamentally LLM-powered (prompt → LLM → tools); a script executor is a category error; coordinator is infrastructure, not a peer agent |
| **Gamma** | Chicken-and-egg problem (coordinator needed to safely spawn the coordinator); Pi Agent types ≠ TeamMode roles |

**Nuance**: TeamMode may define an internal `ScriptService` class for lifecycle management without making scripts peer agents. A `type:script` as a Pi Agent type (for code-writing workflows) is a separate, future consideration.

---

## B1 Fix: 3-Phase Implementation (~185 lines total)

### Phase 1: Atomic Writes + Path Consolidation (~30 lines)

**Goal**: Eliminate file corruption. Every write is atomic — no agent ever sees a partially-written file.

**Files**: `whiteboard.ts`, `team-manager.ts`

```typescript
// whiteboard.ts — add this function
import { randomUUID } from 'node:crypto';

function writeFileAtomic(filePath: string, content: string | Buffer): void {
  const tmp = `${filePath}.tmp.${randomUUID()}`;
  fs.writeFileSync(tmp, content, 'utf-8');
  fs.renameSync(tmp, filePath); // atomic on same filesystem
}

// Replace ALL fs.writeFileSync calls on session files with writeFileAtomic()
```

**Also consolidate**: Remove duplicate `initWhiteboard()`, `updateWhiteboardStatus()`, `appendToWhiteboard()` from `team-manager.ts`. Route all calls through canonical implementations in `whiteboard.ts`. The whiteboard template is single-sourced in `whiteboard.ts`.

---

### Phase 2: Per-File Write Queue (~40 lines)

**Goal**: Serialize concurrent writes to the same file within the conductor process.

**Files**: `whiteboard.ts`, `team-manager.ts`, `types.ts`

```typescript
// whiteboard.ts — per-file write queue
const writeChains = new Map<string, Promise<void>>();

async function writeFileSerialized(filePath: string, content: string | Buffer): Promise<void> {
  const prev = writeChains.get(filePath) ?? Promise.resolve();
  const next = prev.then(() => writeFileAtomic(filePath, content));
  writeChains.set(filePath, next);
  // Clean up resolved chains to prevent memory leak
  next.finally(() => {
    if (writeChains.get(filePath) === next) writeChains.delete(filePath);
  });
  return next;
}
```

**Also fix the suppression window bug** (separate from B9):

```typescript
// types.ts — add to TeamSession interface
watcherSuppressUntil?: bigint; // process.hrtime.bigint() — monotonic, immune to NTP skew

// team-manager.ts — injectHumanMessage():
session.watcherSuppressUntil = process.hrtime.bigint() + BigInt(10_000_000_000); // 10s

// team-manager.ts — handleChanges():
if (process.hrtime.bigint() < (session.watcherSuppressUntil ?? 0n)) return;
```

---

### Phase 3: Cross-Process Serialization with Unix Socket (~115 lines)

**Goal**: All agent writes route through the coordinator for serialized, race-free execution with synchronous feedback.

**Files**: `team-manager.ts`, `index.ts` (agent mode), `agent-prompt.ts`

#### 3a. Socket Server in team-manager.ts (~30 lines)

```typescript
import { createServer, type Socket } from 'node:net';

function startWriteServer(session: TeamSession): number {
  const server = createServer((socket: Socket) => {
    let buf = '';
    socket.on('data', (data: Buffer) => {
      buf += data.toString();
      let nl: number;
      while ((nl = buf.indexOf('\n')) !== -1) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        try {
          const msg = JSON.parse(line);
          handleWriteOp(session, msg)
            .then((result) => socket.write(JSON.stringify(result) + '\n'))
            .catch((e) => socket.write(JSON.stringify({ ok: false, error: e.message }) + '\n'));
        } catch (e: any) {
          socket.write(JSON.stringify({ ok: false, error: e.message }) + '\n');
        }
      }
    });
    socket.on('error', () => { /* client disconnected */ });
  });
  server.listen(0, '127.0.0.1');
  const port = (server.address() as any).port;
  (session as any).writeServerPort = port;
  (session as any).writeServer = server;
  return port;
}

async function handleWriteOp(session: TeamSession, msg: any): Promise<object> {
  const target = path.join(session.whiteboardDir, msg.path || 'whiteboard.md');
  // Path traversal protection
  if (!target.startsWith(session.whiteboardDir)) {
    return { ok: false, error: 'Path outside session directory' };
  }
  let content = msg.content;
  if (msg.op === 'whiteboard_write' && msg.section) {
    const existing = fs.existsSync(target) ? fs.readFileSync(target, 'utf-8') : '';
    content = applySectionInsert(existing, msg.section, msg.content);
  }
  await writeFileSerialized(target, content);
  return { ok: true };
}

function applySectionInsert(current: string, section: string, content: string): string {
  const markers: Record<string, string> = {
    'status': '## Status',
    'topics': '## Topics',
    'open-questions': '## Open Questions',
    'decisions': '## Decisions',
    'contributions': '',
    'vote': '## Convergence Points',
  };
  const marker = markers[section];
  if (!marker) return current + '\n\n' + content;

  if (section === 'status') {
    return current.replace(/## Status:.*/, `## Status: ${content}`);
  }

  const startIdx = current.indexOf(marker);
  if (startIdx === -1) return current + '\n\n' + content;

  const nextSectionIdx = current.indexOf('\n## ', startIdx + marker.length);
  const insertIdx = nextSectionIdx === -1 ? current.length : nextSectionIdx;

  return current.slice(0, insertIdx) + '\n' + content + '\n' + current.slice(insertIdx);
}
```

**Start in `createTeam()` before `spawnAgents()`**:
```typescript
const port = startWriteServer(session);
// Pass to agents via launch script:  export PI_WRITE_SERVER_PORT='${port}'
```

**Clean up in `stopTeam()`**:
```typescript
// team-manager.ts — stopTeam(), before sessions.delete():
const server = (session as any).writeServer;
if (server) server.close();
```

#### 3b. Custom Tools in Agent Mode (~45 lines)

```typescript
// index.ts — setupAgent(), after existing tool registrations
import { createConnection } from 'node:net';

function socketRequest(port: number, msg: object, signal?: AbortSignal): Promise<any> {
  return new Promise((resolve, reject) => {
    const sock = createConnection(port, '127.0.0.1');
    const timeout = setTimeout(() => { sock.destroy(); reject(new Error('coordinator timeout')); }, 5000);
    if (signal) signal.addEventListener('abort', () => { clearTimeout(timeout); sock.destroy(); reject(new Error('aborted')); });
    sock.write(JSON.stringify(msg) + '\n');
    let buf = '';
    sock.on('data', (data: Buffer) => {
      buf += data.toString();
      const nl = buf.indexOf('\n');
      if (nl !== -1) {
        clearTimeout(timeout);
        sock.destroy();
        try { resolve(JSON.parse(buf.slice(0, nl))); } catch (e) { reject(e); }
      }
    });
    sock.on('error', (e: Error) => { clearTimeout(timeout); reject(e); });
  });
}

// Tool 1: Whiteboard section writes
pi.registerTool({
  name: 'team_whiteboard_write',
  label: 'Whiteboard Write',
  description: 'Write to a specific section of the team whiteboard. Use for status updates, topic listings, open questions, decisions, votes, and contributions. NEVER use the built-in write or edit tools for whiteboard.md.',
  parameters: Type.Object({
    section: Type.Union([
      Type.Literal('status'), Type.Literal('topics'),
      Type.Literal('open-questions'), Type.Literal('decisions'),
      Type.Literal('contributions'), Type.Literal('vote'),
    ]),
    content: Type.String({ description: 'Content to insert into the section' }),
  }),
  async execute(_id: string, params: any, signal?: AbortSignal) {
    const port = parseInt(process.env.PI_WRITE_SERVER_PORT || '0');
    if (!port) return { content: [{ type: 'text', text: 'Write server unavailable.' }], details: {}, isError: true };
    try {
      await socketRequest(port, { op: 'whiteboard_write', section: params.section, content: params.content }, signal);
      return { content: [{ type: 'text', text: `Written to whiteboard section: ${params.section}` }], details: {} };
    } catch (e: any) {
      return { content: [{ type: 'text', text: `Write failed: ${e.message}. Retry.` }], details: {}, isError: true };
    }
  },
});

// Tool 2: Topic file writes
pi.registerTool({
  name: 'team_topic_write',
  label: 'Topic Write',
  description: 'Write a new discussion topic file or update an existing one in topics/. Use for all substantive contributions. NEVER use the built-in write or edit tools for files under topics/.',
  parameters: Type.Object({
    path: Type.String({ description: "Relative path within topics/ (e.g., '007-analysis.md')" }),
    content: Type.String({ description: 'Full markdown content of the topic file' }),
  }),
  async execute(_id: string, params: any, signal?: AbortSignal) {
    const port = parseInt(process.env.PI_WRITE_SERVER_PORT || '0');
    if (!port) return { content: [{ type: 'text', text: 'Write server unavailable.' }], details: {}, isError: true };
    try {
      await socketRequest(port, { op: 'topic_write', path: `topics/${params.path}`, content: params.content }, signal);
      return { content: [{ type: 'text', text: `Written: ${params.path}` }], details: {} };
    } catch (e: any) {
      return { content: [{ type: 'text', text: `Write failed: ${e.message}` }], details: {}, isError: true };
    }
  },
});
```

#### 3c. Safety-Net Interceptor (~10 lines)

```typescript
// index.ts — after tool registrations
pi.on('tool_call', async (event: any) => {
  if ((event.toolName === 'write' || event.toolName === 'edit')
      && isSessionPath(event.input?.path || '')) {
    return {
      block: true,
      reason: `Use team_whiteboard_write (whiteboard.md) or team_topic_write (topics/) instead of ${event.toolName}. These ensure serialized, race-free writes.`,
    };
  }
});

function isSessionPath(p: string): boolean {
  const wb = process.env.PI_TEAM_WHITEBOARD || '';
  return wb ? p.startsWith(wb) : p.includes('team-sessions/');
}
```

#### 3d. System Prompt Update (~10 lines)

Add to `agent-prompt.ts:buildSystemPrompt()` output:

```
### Writing to the Whiteboard

Use **team_whiteboard_write** and **team_topic_write** for ALL session file writes.
These tools route through a coordinator that serializes writes — eliminating data
loss from concurrent writes. The built-in `write` and `edit` tools are blocked for
session files; use the team-specific tools instead.

- **team_whiteboard_write(section, content)**: Write to a whiteboard section
  (status, topics, open-questions, decisions, contributions, vote)
- **team_topic_write(path, content)**: Write a topic file under topics/

Additionally: **NEVER use `bash` to write to session files.** The built-in
`write`/`edit` tools are blocked for session paths, but `bash` commands like
echo/cat/printf can bypass this. If you need to write to a session file, use
`team_whiteboard_write` or `team_topic_write` — never `bash`.
```

#### 3e. Launch Script Update (~5 lines)

```bash
# In team-manager.ts spawnAgents() — add to launch script template
export PI_WRITE_SERVER_PORT='${port}'
```

---

## B2 Fix: Atomic Consensus Write (Updated)

**Root cause**: `fs.writeFileSync` full overwrite + `Date.now()` tmp filename collision.

**Fix**: Use `writeFileAtomic()` from Phase 1 with `crypto.randomUUID()`:

```typescript
// team-manager.ts — writeConsensusFile()
function writeConsensusFile(session: TeamSession, data: any): void {
  writeFileAtomic(P.consensusPath(process.cwd(), session.id), JSON.stringify(data, null, 2));
}
```

Add read-retry on parse failure (50ms delay, one retry).

---

## B8 Fix: Push Notifications (Partially Addressed)

**Original**: "Replace inbox polling with push from coordinator."

**Revised**: The Phase 3 socket provides synchronous write acknowledgment. Agents know their write succeeded immediately. The 15s inbox poll remains for non-write messages (spawn proposals, human guidance) at the reduced debounce of 100ms for coordinator notifications.

---

## Whiteboard Tidying (~30 lines)

Enabled by Phase 3's section-aware writes — content is inserted into the correct section at write time, preventing fragmentation.

**Consolidate template** (~5 lines):
```typescript
// whiteboard.ts — single source of truth
export const WHITEBOARD_TEMPLATE = `# Team Discussion: {TOPIC}\n\n...`;
```

**Augment buildIndex()** (~15 lines):
```typescript
// whiteboard.ts — add status field
export interface WhiteboardTopic {
  // ... existing fields ...
  status?: 'active' | 'resolved'; // parsed from topic header: **Status**: resolved
}
```

---

## Updated Implementation Order

| Order | Fix | Lines | Dependencies |
|---|---|---|---|
| 1 | B1 Phase 1 — Atomic writes + consolidation | ~30 | None |
| 2 | B1 Phase 2 — Write queue + suppression fix | ~40 | Phase 1 |
| 3 | B14 — Dashboard truncation (5000→50000) | ~1 | None |
| 4 | B10 — Error logging (15 catch sites) | ~25 | None |
| 5 | B11 — `any` types → typed imports | ~5 | None |
| 6 | B2 — Atomic consensus write | ~5 | Phase 1 |
| 7 | B3 — Incremental parse (byte-position) | ~30 | None |
| 8 | B9 — Monotonic clock (fixed in Phase 2) | ~10 | Phase 2 |
| 9 | B7 — Content hashing | ~15 | None |
| 10 | B13 — `setInterval.unref()` | ~1 | None |
| 11 | B6 — Pre-register spawn agents | ~20 | None |
| 12 | B4 — Deadlock escalation (3-tier) | ~60 | None |
| 13 | B12 — JSON sidecar for structured data | ~30 | None |
| 14 | **B1 Phase 3 — Socket + custom tools** | **~115** | Phase 1, Phase 2 |
| 15 | Whiteboard tidying — section-aware writes | ~30 | Phase 3 |

**B1 total**: ~185 lines (Phase 1-3)
**All fixes total**: ~387 lines

---

## Updated Design Decisions

| Decision | Original FIX_PLANS | Revised |
|---|---|---|
| Coordinator | Separate `coordinator.js` process | **In-process** in `team-manager.ts` |
| Transport | Unix socket (new process) | Unix socket (in-process server) |
| Locking | Spin-wait mutex (deadlock!) | **Per-file promise chain** (async queue) |
| Write atomicity | `appendFileSync` (4KB limit) | **`writeFileSync(tmp) + renameSync`** (any size) |
| `type:script` role | Not addressed | **Rejected** — coordinator is infrastructure |
| Agent write tools | Built-in `write`/`edit` | **`team_whiteboard_write` + `team_topic_write`** |
| Built-in `write` on session | Allowed (last-write-wins) | **Blocked** with safety-net interceptor |
| Whiteboard structure | Append-only blobs | **Section-aware writes** |
| Phase 3 transport | Deferred to future | **Unix socket now** (per human guidance) |
| Template source | Duplicated in 2 files | **Single source** in `whiteboard.ts` |

---

## Verification Checklist

After implementation, confirm:

- [ ] Phase 1: Every `fs.writeFileSync` on session files uses `writeFileAtomic()`
- [ ] Phase 1: No duplicate `initWhiteboard()`/`updateWhiteboardStatus()` between `team-manager.ts` and `whiteboard.ts`
- [ ] Phase 2: Per-file write chains properly clean up on resolution (no memory leak)
- [ ] Phase 2: Suppression window uses `process.hrtime.bigint()`, not `Date.now() + 10000`
- [ ] Phase 3: Socket server starts in `createTeam()` before `spawnAgents()`
- [ ] Phase 3: `PI_WRITE_SERVER_PORT` passed correctly in launch scripts
- [ ] Phase 3: Both custom tools handle socket-unavailable gracefully (return error, don't crash)
- [ ] Phase 3: `tool_call` interceptor only blocks session paths, not all file writes
- [ ] System prompt instructs agents to use custom tools for session files
- [ ] Whiteboard template is single-sourced in `whiteboard.ts`

---

## Final Review

- [[VERIFY: APPROVED]] — **Beta**: All converged agreements correctly captured. Phase 1-3 code is consistent with the three-draft synthesis (012 + 028 simplification + 013 additions). Design decisions table accurate. Verification checklist complete. Path traversal protection, AbortSignal support, monotonic clock, per-file cleanup — all present. ~387 lines total. Ready for implementation.
- [[VERIFY: APPROVED]] — **Gamma**: FIX_PLANS.md updated with all converged decisions: 3-phase implementation, `type:script` rejection, Unix socket NOW, two custom tools + safety-net interceptor, section-aware tidiness. All three agents' feedback incorporated (Beta's bash ban, optional chaining, AbortSignal; Alpha's socket cleanup, template consolidation; my simplified handleWriteOp). Consistent with the canonical spec (Gamma draft 028 + Beta's 3 amendments).
