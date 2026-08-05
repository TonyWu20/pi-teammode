/**
 * Team Manager — spawns and orchestrates agent Pi sessions (pi-teams inspired).
 *
 * Architecture:
 *   - Agents are independent Pi processes in tmux panes (env-var identified)
 *   - Communication via inbox files (JSON per agent) — agents poll when idle
 *   - Whiteboard is the shared discourse medium (files agents read/write)
 *   - File watcher detects whiteboard changes → writes inbox notifications
 *   - Consensus parsed from whiteboard content by the conductor extension
 */

import { spawn, spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { createConnection, createServer, type Socket } from "node:net";
import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import {
  type AgentConfig,
  type AgentRole,
  type TeamSession,
  type TeamState,
  TransitionError,
  RecoveryHint,
} from "./types.ts";
import { logError, classifyError } from "./errors.ts";
import { buildSystemPrompt } from "./agent-prompt.ts";
import * as P from "./paths.ts";
import {
  initWhiteboard,
  updateWhiteboardStatus,
  writeFileAtomic,
  writeFileSerialized,
  WHITEBOARD_TEMPLATE,
} from "./whiteboard.ts";
import { startDashboard, notifyDashboard, stopDashboard } from "./dashboard.ts";

// ── Role defaults (inlined to avoid cross-module import issues) ──

const ROLE_DEFAULTS: Record<
  AgentRole,
  { modelHint: string; thinkingLevel: string; description: string }
> = {
  thinker: {
    modelHint: "deepseek/deepseek-v4-flash",
    thinkingLevel: "xhigh",
    description: "Deep analyst: researches, analyzes, and proposes solutions",
  },
  critic: {
    modelHint: "deepseek/deepseek-v4-flash",
    thinkingLevel: "xhigh",
    description:
      "Critical reviewer: challenges assumptions, finds flaws, offers constructive feedback",
  },
  executor: {
    modelHint: "deepseek/deepseek-v4-flash",
    thinkingLevel: "xhigh",
    description:
      "Executor: validates ideas by running code, tests, and gathering data",
  },
};

// ── Agent state tracking maps ──────────────────────────────

var sessions = new Map<string, TeamSession>();
var conductorApi: any = null; // stored reference for watcher notifications
var conductorCtx: any = null; // stored reference for status updates

// Round 175-178 (conductor 860, Alpha 224, Beta 245): typed socket-op
// constants — single source of truth for the wire protocol ops. Replaces
// the scattered raw string literals (the fragile-string class: a typo or
// drift silently missed the dispatch branch).
export const OPS = {
  CONDUCTOR_NOTIFY: "conductor_notify",
  INBOX_WRITE: "inbox_write",
  SUBSCRIBE: "subscribe",
  NOTIFY: "notify",
  VOTE: "vote",
  SUMMARY_VERIFY: "summary_verify",
  WHITEBOARD_WRITE: "whiteboard_write",
  TOPIC_WRITE: "topic_write",
  // Guidance 363: the machine's real-time state push op.
  STATE: "state",
} as const;

// Round 174-178 (Alpha 210, Gamma 307): TUI toast coalescer. Every
// conductor_notify message became a ui.notify toast with no dedup/throttle
// — at high round frequency the toast stream saturated the render loop and
// the conductor's TUI became unresponsive (the hard-exit report).
// Coalesce: identical consecutive messages collapse (dedup), and a burst of
// distinct messages within 1s renders as ONE toast showing the latest with
// a count.
let lastToastText: string | null = null;
let lastToastAt = 0;
let pendingToastText: string | null = null;
let pendingToastCount = 0;
let toastTimer: ReturnType<typeof setTimeout> | null = null;
function coalescedToast(message: string): void {
  const now = Date.now();
  if (message === lastToastText && now - lastToastAt < 5000) {
    // Identical message within 5s — dedup (already shown).
    lastToastAt = now;
    return;
  }
  pendingToastText = message;
  pendingToastCount += 1;
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    if (!conductorCtx || !pendingToastText) return;
    const suffix =
      pendingToastCount > 1 ? ` (×${pendingToastCount})` : "";
    conductorCtx.ui.notify(`⚡ ${pendingToastText}${suffix}`, "info");
    lastToastText = pendingToastText;
    lastToastAt = Date.now();
    pendingToastText = null;
    pendingToastCount = 0;
    toastTimer = null;
  }, 1000);
}

export function setConductorApi(api: any): void {
  conductorApi = api;
}
export function setConductorCtx(ctx: any): void {
  conductorCtx = ctx;
}

// Round 186 (conductor 911, Alpha 252, Beta 261) + guidance 390: the
// tool-list layer of the complete-holds defense. team_vote is REMOVED from
// the agent's available tools in EVERY state where it is not the correct
// tool — the summary phase (converged/verifying), the ack phase
// (awaiting_ack — team_ack_final_call is the tool), the wait
// (waiting_for_user), and complete. The tool disappears from the prompt;
// the agent physically cannot attempt a vote the machine would reject
// (Gamma's 390 clue — the confused attempt during the summary write). In
// ACTIVE the tool is re-enabled. The server layer (the typed rejection)
// catches any bypass — defense-in-depth.
const VOTE_BANNED_STATES = [
  "awaiting_ack",
  "converged",
  "verifying",
  "waiting_for_user",
  "executing",
  "complete",
];
const REMOVED_TOOLS = ["team_vote"];

/** A4 (guidance 161): under rust-primary the agent tool gates read the
 * config's state (team_silent's readConfig) — keep it in sync with the
 * machine's pushed state. A minimal field write; the machine's typed state
 * is the authority (no setTeamState validation/state.jsonl appends). */
function syncConfigState(session: TeamSession, state: string): void {
  if ((session as any).rustActive !== true) return;
  try {
    const cfg = JSON.parse(
      fs.readFileSync(P.configPath(process.cwd(), session.id), "utf-8"),
    );
    if (cfg.state !== state) {
      cfg.state = state;
      writeFileAtomic(
        P.configPath(process.cwd(), session.id),
        JSON.stringify(cfg, null, 2),
      );
    }
  } catch {
    /* best-effort — the in-memory session.state still tracks the machine */
  }
}

/** Guidance 486: the machine's pushes drive the UI — the footer status
 * mirrors the setTeamState logic (the OPS.STATE handler's direct-apply must
 * refresh it; the footer otherwise shows the last TS-side state). */
function updateUiStatus(session: TeamSession, state: string): void {
  if (!conductorCtx) return;
  if (state === "forming" || state === "complete" || state === "stopped") {
    conductorCtx.ui.setStatus("teammode", undefined);
  } else {
    const suffix =
      state === "executing"
        ? ` · implementer: ${session.designatedImplementer || "?"}`
        : "";
    conductorCtx.ui.setStatus(
      "teammode",
      conductorCtx.ui.theme.fg(
        "accent",
        `👥 ${session.agents.length} agents · ${state}${suffix}`,
      ),
    );
  }
}

export function applyStateToolRestrictions(state: string): void {
  if (!conductorApi?.getActiveTools || !conductorApi?.setActiveTools) return;
  try {
    const active = conductorApi.getActiveTools() as string[];
    if (VOTE_BANNED_STATES.includes(state)) {
      // Hide team_vote in the states where it is not the correct tool.
      conductorApi.setActiveTools(
        active.filter((t) => !REMOVED_TOOLS.includes(t)),
      );
    } else if (state === "active" && active.includes("team_vote") === false) {
      // Re-enable team_vote in the voting phase.
      conductorApi.setActiveTools([...active, "team_vote"]);
    }
  } catch {
    // Tool-list changes are best-effort; the server layer still rejects.
  }
}

export function getSession(id: string): TeamSession | undefined {
  return sessions.get(id);
}
export function listSessions(): TeamSession[] {
  return [...sessions.values()];
}

// ── Session creation ───────────────────────────────────────

const AGENT_NAMES = [
  "Alpha",
  "Beta",
  "Gamma",
  "Delta",
  "Epsilon",
  "Zeta",
  "Eta",
  "Theta",
  "Iota",
  "Kappa",
];

// Track which agent most recently wrote each file (for notifications)
const fileAuthorMap = new Map<string, string>();

function classifyAgents(count: number): AgentConfig[] {
  const agents: AgentConfig[] = [];
  const roleCycle: AgentRole[] = ["thinker", "critic", "executor"];
  const names = AGENT_NAMES.slice(0, count);
  for (let i = 0; i < count; i++) {
    const role = roleCycle[i % roleCycle.length];
    const rd = ROLE_DEFAULTS[role];
    agents.push({
      name: names[i],
      role,
      model: rd.modelHint,
      thinkingLevel: rd.thinkingLevel,
    });
  }
  return agents;
}

/**
 * Rust-as-default derivation (round 2, contract 6) — the creation-site
 * formula: `offMarker ? false : onMarker ? true : binaryPresent`.
 * - Explicit markers are deliberate human acts: `.rust-off` is the
 *   emergency escape hatch (off); `.rust-active` is the force-on pin (on).
 * - Capability (a discoverable binary) is the DEFAULT — Rust is primary
 *   when the binary exists, with zero `/team rust on` ceremony (the
 *   conductor's guidance 032).
 * Evaluated at session CREATION only and persisted to config.json; resume
 * honors config + markers, never binary presence (one-way adoption).
 */
function deriveRustActive(cwd: string): boolean {
  if (fs.existsSync(P.rustOffPath(cwd))) return false;
  if (fs.existsSync(P.rustMarkerPath(cwd))) return true;
  return findRustBinaryCandidates().length > 0;
}

export async function createTeam(
  ctx: ExtensionContext,
  topic: string,
  agentCount: number,
): Promise<TeamSession> {
  const id = `team-${Date.now().toString(36)}`;
  const agents = classifyAgents(agentCount);

  P.ensureDirs(ctx.cwd, id);

  // Write session config. Rust-as-default (round 2, contract 6): the
  // creation-site formula — explicit markers override, capability (a
  // discoverable binary) is the default. NO `/team rust on` ceremony.
  const rustActive = deriveRustActive(ctx.cwd);
  const config = {
    id,
    topic,
    createdAt: Date.now(),
    agents,
    state: "forming" as TeamState,
    rustActive,
  };
  writeFileAtomic(P.configPath(ctx.cwd, id), JSON.stringify(config, null, 2));

  const session: TeamSession = {
    id,
    startedAt: Date.now(),
    topic,
    agents,
    state: "forming",
    whiteboardDir: P.sessionDir(ctx.cwd, id),
    lastWhiteboardUpdate: Date.now(),
    activeAgent: null,
    designatedImplementer: null,
    agentRuntimes: new Map(),
    rustActive,
  };

  // Initialize whiteboard (canonical implementation in whiteboard.ts)
  initWhiteboard(session);

  // The boot mark (the machine's only durable boot state): the extension
  // writes it at EVERY start/resume with the session's TRUE state — DERIVED,
  // never hardcoded (guidance 320). A genuinely fresh session is active/1;
  // a pre-fix session without a mark derives its round from the legacy
  // consensus store (a documented one-time transitional migration); an
  // existing mark is left untouched (the machine owns it once present).
  ensureBootMark(session);

  // Start write server for cross-process serialization (before spawning agents)
  startWriteServer(session); // fresh start — no --resume

  // Configure tmux pane border display
  spawnSync("tmux", ["set-option", "-g", "pane-border-status", "bottom"]);
  spawnSync("tmux", [
    "set-option",
    "-g",
    "pane-border-format",
    "#[fg=#{?#{==:#{@pi_role},thinker},cyan,#{?#{==:#{@pi_role},critic},yellow,green}}]" +
      "#{@pi_role} (#{@pi_name})#[default]",
  ]);

  // Spawn agents in tmux panes
  await spawnAgents(session, ctx);

  // Mark active
  setTeamState(session, "active");
  updateWhiteboardStatus(session, "Active");
  sessions.set(id, session);

  // Start file watcher
  startWatcher(session, ctx);

  // Start web dashboard
  const port = await startDashboard(session);

  return { session, port };
}

// ── Agent pane launching (shared by spawn + resume) ──────

/** Launch one agent in a tmux pane. Used for both fresh sessions and resume. */
async function launchAgentPane(
  session: TeamSession,
  agent: AgentConfig,
  index: number,
  cwd: string,
  piBin: string,
  opts?: { resume?: boolean; welcomeMessage?: string },
): Promise<void> {
  // Split pane — conductor stays in the original
  spawnSync("tmux", ["split-window", index % 2 === 0 ? "-v" : "-h", "-c", cwd]);
  spawnSync("tmux", ["select-layout", "tiled"]);

  const paneResult = spawnSync("tmux", ["display-message", "-p", "#{pane_id}"]);
  const paneId = paneResult.stdout.toString().trim();

  // Set pane metadata — role + name as user options for border formatting
  spawnSync("tmux", ["set-option", "-p", "-t", paneId, "@pi_role", agent.role]);
  spawnSync("tmux", ["set-option", "-p", "-t", paneId, "@pi_name", agent.name]);

  // Write system prompt
  const systemPrompt = buildSystemPrompt(agent, session);
  const promptFile = path.join(
    P.sessionDir(cwd, session.id),
    `prompt-${agent.name}.md`,
  );
  fs.writeFileSync(promptFile, systemPrompt, "utf-8");

  // Write launch script
  const launchScript = path.join(
    P.sessionDir(cwd, session.id),
    `launch-${agent.name}.sh`,
  );
  const sessionFile = path.join(
    P.sessionDir(cwd, session.id),
    `agent-${agent.name}.jsonl`,
  );
  const paneTitle = `${session.id}: ${agent.role} (${agent.name})`;
  const initialTask = opts?.resume
    ? `You are ${agent.name} (${agent.role}) resuming a team discussion. Read the whiteboard and pick up where you left off.`
    : `You are ${agent.name} (${agent.role}) in a team discussing: ${session.topic}. Read the whiteboard and contribute.`;

  const script = `#!/usr/bin/env bash
set -e
# Set pane title (before Pi overrides it via OSC escape sequences)
tmux select-pane -t "$TMUX_PANE" -T '${escapeQuotes(paneTitle)}'
# Re-apply after Pi starts and sets its own title
(sleep 2 && tmux select-pane -t "$TMUX_PANE" -T '${escapeQuotes(paneTitle)}') &
export PI_AGENT_NAME='${agent.name}'
export PI_TEAM_SESSION='${session.id}'
export PI_TEAM_ROLE='${agent.role}'
export PI_TEAM_TOPIC='${escapeQuotes(session.topic)}'
export PI_TEAM_WHITEBOARD='${session.whiteboardDir}'
exec ${piBin} \\
  --session '${sessionFile}' \\
  --name 'Team-${agent.name}' \\
  --append-system-prompt '${promptFile}' \\
  --model deepseek-v4-flash \\
  --thinking xhigh \\
  '${escapeQuotes(initialTask)}'
`;
  fs.writeFileSync(launchScript, script, { mode: 0o755 });

  // Launch
  spawnSync("tmux", ["send-keys", "-l", "-t", paneId, `bash ${launchScript}`]);
  spawnSync("tmux", ["send-keys", "-t", paneId, "Enter"]);

  // Record pane ID
  fs.writeFileSync(
    P.pidPath(cwd, session.id, agent.name),
    `pane:${paneId}`,
    "utf-8",
  );

  // Write inbox message
  const inboxText =
    opts?.welcomeMessage ??
    `Welcome! Read the whiteboard at \`${session.whiteboardDir}/whiteboard.md\` and start contributing your analysis on: ${session.topic}`;
  writeInbox(session, agent.name, {
    from: "conductor",
    text: inboxText,
    timestamp: new Date().toISOString(),
    read: false,
  });

  await sleep(2000);
}

async function spawnAgents(
  session: TeamSession,
  ctx: ExtensionContext,
): Promise<void> {
  if (!process.env.TMUX) {
    throw new Error("TeamMode requires running inside tmux.");
  }

  const piBin = findPiBinary();

  for (let i = 0; i < session.agents.length; i++) {
    await launchAgentPane(session, session.agents[i], i, ctx.cwd, piBin);
  }
}

function findPiBinary(): string {
  // Check common locations
  const candidates = [
    process.execPath, // if running as pi binary itself
  ];

  // Try to find pi via which/command
  try {
    const result = spawnSync("which", ["pi"], { encoding: "utf-8" });
    if (result.status === 0 && result.stdout.trim()) {
      return result.stdout.trim();
    }
  } catch {}

  // Try nix store path
  try {
    const nixResult = spawnSync(
      "sh",
      ["-c", "ls -d /nix/store/*pi*/bin/pi 2>/dev/null | head -1"],
      { encoding: "utf-8" },
    );
    if (nixResult.status === 0 && nixResult.stdout.trim()) {
      return nixResult.stdout.trim();
    }
  } catch {}

  // Fallback
  return "pi";
}

// ── Inbox system ───────────────────────────────────────────

interface InboxMessage {
  from: string;
  text: string;
  timestamp: string;
  read: boolean;
}

export function writeInbox(
  session: TeamSession,
  agentName: string,
  message: InboxMessage,
): void {
  const filePath = P.inboxPath(process.cwd(), session.id, agentName);
  const dir = path.dirname(filePath);
  if (!fs.existsSync(dir)) fs.mkdirSync(dir, { recursive: true });

  let msgs: InboxMessage[] = [];
  if (fs.existsSync(filePath)) {
    try {
      msgs = JSON.parse(fs.readFileSync(filePath, "utf-8"));
    } catch (err) {
      // P0-8: Log corruption, preserve backup before overwriting
      logError(process.cwd(), session.id, {
        code: "INBOX_CORRUPT_BACKUP",
        message: `Corrupted inbox for ${agentName}, backing up: ${String(err)}`,
        recovery: RecoveryHint.Correct,
        context: "writeInbox",
        agent: agentName,
      });
      try {
        fs.renameSync(filePath, filePath + `.corrupted-${Date.now()}`);
      } catch {
        /* rename failed, will overwrite */
      }
    }
  }
  msgs.push(message);
  writeFileAtomic(filePath, JSON.stringify(msgs, null, 2));
  // Push socket notification so agent can wake immediately (poll fallback if socket unavailable)
  notifyAgent(session, agentName, "inbox");
}

export function readInbox(
  session: TeamSession,
  agentName: string,
  markRead: boolean = true,
): InboxMessage[] {
  const filePath = P.inboxPath(process.cwd(), session.id, agentName);
  if (!fs.existsSync(filePath)) return [];

  try {
    const all: InboxMessage[] = JSON.parse(fs.readFileSync(filePath, "utf-8"));
    if (markRead) {
      for (const m of all) m.read = true;
      writeFileAtomic(filePath, JSON.stringify(all, null, 2));
    }
    return all;
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "INBOX_CORRUPT_READ",
      message: `Corrupted inbox read for ${agentName}: ${String(err)}`,
      recovery: RecoveryHint.Correct,
      context: "readInbox",
      agent: agentName,
    });
    return [];
  }
}

// ── Broadcast to all agents ────────────────────────────────

export function broadcastToAll(
  session: TeamSession,
  from: string,
  text: string,
): void {
  for (const agent of session.agents) {
    if (agent.name === from) continue;
    writeInbox(session, agent.name, {
      from,
      text,
      timestamp: new Date().toISOString(),
      read: false,
    });
  }
}

// ── Whiteboard watcher ─────────────────────────────────────

function startWatcher(session: TeamSession, _ctx: ExtensionContext): void {
  const dirToWatch = P.sessionDir(process.cwd(), session.id);

  let debounceTimer: ReturnType<typeof setTimeout> | null = null;
  const changedFiles = new Set<string>();

  try {
    const watcher = fs.watch(
      dirToWatch,
      { recursive: true },
      (_event, filename) => {
        if (!filename) return;
        // Ignore inbox files, runtime status, pids, jsonl sessions
        if (
          filename.includes("inboxes/") ||
          filename.includes("runtime/") ||
          filename.endsWith(".pid") ||
          filename.endsWith(".jsonl") ||
          filename.endsWith(".sock") ||
          filename.includes(".tmp.") ||
          filename === "consensus.json" ||
          filename === "config.json"
        )
          return;

        changedFiles.add(filename);

        if (debounceTimer) clearTimeout(debounceTimer);
        debounceTimer = setTimeout(() => {
          const files = [...changedFiles];
          changedFiles.clear();
          handleChanges(session, files);
        }, 1500);
      },
    );

    (session as any)._watcher = watcher;
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "WATCHER_FAILED",
      message: `File watcher failed: ${String(err)}`,
      recovery: RecoveryHint.Escalate,
      context: "startWatcher",
    });
  }
}

async function handleChanges(
  session: TeamSession,
  changedFiles: string[],
): Promise<void> {
  // Suppress watcher during human injection (injectHumanMessage sets watcherSuppressUntil)
  if (process.hrtime.bigint() < (session.watcherSuppressUntil ?? 0n)) {
    return; // suppressed
  }

  // Check if summary was just written — cover initial write AND revision after REVISION_NEEDED
  const hasNewSummary = changedFiles.some((f) =>
    /^summary(-\d+)?\.md$/.test(f),
  );
  if (
    (session.state === "summarizing" ||
      session.state === "converged" ||
      session.state === "active") &&
    hasNewSummary
  ) {
    // Alpha wrote or revised the summary — ask others to verify
    setTeamState(session, "verifying");
    updateWhiteboardStatus(session, "Verifying summary...");
    if (conductorCtx)
      conductorCtx.ui.notify(
        `📝 Team ${session.id}: Summary written. Agents are verifying.`,
        "info",
      );

    // Resolve the round for the summary path — under rust-primary the
    // machine's durable round (session.round — the mark / the 363 pushes)
    // is the authority; the TS consensus store is a stale duplicate since
    // the 327 rewiring (the machine owns consensus).
    const summaryRound = getCurrentRound(session);
    const summaryFile = `summary-${summaryRound}.md`;

    for (let i = 1; i < session.agents.length; i++) {
      writeInbox(session, session.agents[i].name, {
        from: "conductor",
        text: `Alpha has written the summary at \`${session.whiteboardDir}/${summaryFile}\`. Please verify it using the **team_summary_verify** tool:\n\n- \`team_summary_verify({ action: "approved", comment: "..." })\` — if accurate and complete\n- \`team_summary_verify({ action: "revision_needed", comment: "<specific issue>" })\` — if changes are needed`,
        timestamp: new Date().toISOString(),
        read: false,
      });
    }
  }

  // Check verification progress whenever any summary file changes (catches VERIFY votes
  // that agents append during the "verifying" phase, where state != "summarizing")
  // Bug #8: was only checking "summary.md" — missed round-specific summary-N.md files
  const hasSummaryChange = changedFiles.some((f) =>
    /^summary(-\d+)?\.md$/.test(f),
  );
  if (hasSummaryChange) {
    checkVerificationComplete(session);
  }

  // Determine author from the changed file
  let author = "Someone";
  for (const file of changedFiles) {
    const fullPath = path.join(session.whiteboardDir, file);
    if (fileAuthorMap.has(fullPath)) {
      author = fileAuthorMap.get(fullPath)!;
      fileAuthorMap.delete(fullPath);
      break;
    }
    if (file.startsWith("topics/")) {
      const content = readFile(session, file);
      // P0-6: Anchor to line-start to prevent matching inside code blocks
      let m = content.match(/^\*\*Author\*\*:\s*(.+)/m);
      if (!m) m = content.match(/^#{1,2}\s*\[([^\]]+)\]/m);
      if (m) {
        author = m[1];
        break;
      }
    }
  }

  // A1 (guidance 426): under rust-primary the MACHINE emits the write
  // notifications (the write handlers' notify_whiteboard_update — the
  // machine's own voice); the watcher's every-write broadcast here was the
  // ack-loop's source (write → broadcast → nudge → ack-write → broadcast).
  // It retires under rust-primary. The TS-only path keeps it.
  const filesList = changedFiles
    .filter((f) => f.startsWith("topics/"))
    .map((f) => f.replace("topics/", ""))
    .join(", ");

  if (filesList && (session as any).rustActive !== true) {
    broadcastToAll(
      session,
      "conductor",
      `Whiteboard updated by **${author}**: ${filesList}. Check the whiteboard and contribute if you have substantive input.`,
    );
  }

  // Parse for votes / spawn proposals FIRST (so consensus state is fresh)
  for (const file of changedFiles) {
    const content = readFile(session, file);
    parseAndProcess(session, author, content);
  }

  // Push update to web dashboard AFTER parsing (so dashboard sees latest votes + state)
  notifyDashboard(session);
}

// ── Content parsing ────────────────────────────────────────

function parseAndProcess(
  session: TeamSession,
  author: string,
  content: string,
): void {
  // ── User question gate ────────────────────────────────
  // Before processing votes/consensus, check if an agent is asking the user.
  const waitingMatch = content.match(/\[\[WAITING_FOR_USER:\s*(.+?)\]\]/);
  if (waitingMatch && session.state === "active") {
    setTeamState(session, "waiting_for_user");
    updateWhiteboardStatus(
      session,
      `Awaiting user input: ${waitingMatch[1].trim()}`,
    );
    if (conductorCtx) {
      conductorCtx.ui.notify(
        `⏳ Team ${session.id}: ${author} is waiting for your input: ${waitingMatch[1].trim()}`,
        "info",
      );
    }
    // Broadcast to other agents so they know to pause
    broadcastToAll(
      session,
      "conductor",
      `⏳ ${author} asked the user a question: ${waitingMatch[1].trim()}. All progress on related matters is blocked until the user responds. Do NOT proceed — wait.`,
    );
    return; // do NOT process votes/consensus while waiting
  }

  // Check if user has responded (clears the waiting state)
  const respondedMatch = content.match(/\[\[USER_RESPONDED\]\]/);
  if (respondedMatch && session.state === "waiting_for_user") {
    setTeamState(session, "active");
    updateWhiteboardStatus(session, "Active (user responded)");
    if (conductorCtx) {
      conductorCtx.ui.notify(
        `✅ Team ${session.id}: User responded. Resuming discussion.`,
        "info",
      );
    }
    broadcastToAll(
      session,
      "conductor",
      "✅ The user has responded to the pending question. Resume work.",
    );
    return;
  }

  // Don't process votes/consensus while waiting for user
  if (session.state === "waiting_for_user") return;
  // NOTE: Vote parsing via [[VOTE: ...]] regex has been removed.
  // Votes are now delivered via the team_vote tool over the Unix socket.

  // Parse spawn proposals (tolerate markdown formatting)
  const spawnRegex =
    /[*_]{0,2}\[\[PROPOSE:\s*SPAWN\s+(\w+)\s*"([^"]+)"\]\][*_]{0,2}/gi;
  let spawnMatch;
  while ((spawnMatch = spawnRegex.exec(content)) !== null) {
    const role = spawnMatch[1] as AgentRole;
    const reason = spawnMatch[2];
    proposeSpawnInternal(session, author, role, reason);
  }

  // Consensus check is triggered by the vote socket handler (recordVoteInternal),
  // not by file-watcher parsing. Votes are now delivered via team_vote tool.
}

// ── State persistence ──────────────────────────────────────

function setTeamState(session: TeamSession, state: TeamState): void {
  const prev = session.state;
  // Validate transition — block invalid, throw TransitionError (Phase 0 item #2)
  // Fixed: removed prev !== state shortcut that skipped validation for same-state calls
  if (!isValidTransition(prev, state)) {
    throw new TransitionError(prev, state);
  }
  // Persist to config.json first
  try {
    const cfg = JSON.parse(
      fs.readFileSync(P.configPath(process.cwd(), session.id), "utf-8"),
    );
    cfg.state = state;
    // Sync designatedImplementer if execute/release functions called this
    if (state === "executing" && session.designatedImplementer) {
      cfg.designatedImplementer = session.designatedImplementer;
    } else if (state === "active") {
      cfg.designatedImplementer = null;
    }
    // Phase 0 item #5: append-only state event before snapshot write (atomic audit trail)
    // Round 110 fix (Beta 136 + Alpha 120): dedup idempotent on `to`.
    // Under Rust-primary, Rust's durable SetTeamState appends the transition
    // to state.jsonl BEFORE/AFTER pushing state:X to TS — the socket push
    // can land before Rust's file write (main.rs:580 push, then append).
    // A `last.from === prev` check is order-dependent and uses in-memory
    // prev (stale after a stuck episode). Robust rule:
    //   - if the FILE already ends at the target state → skip (idempotent,
    //     order-independent — mirrors Rust's `prev != to_state` guard)
    //   - else append with `from` derived from the FILE's last `to` (the
    //     file is authoritative; keeps every line's from == prev line's to)
    const stateJsonlPath = path.join(
      P.sessionDir(process.cwd(), session.id),
      "state.jsonl",
    );
    let fileLastTo: string | null = null;
    try {
      if (fs.existsSync(stateJsonlPath)) {
        const lines = fs
          .readFileSync(stateJsonlPath, "utf-8")
          .split("\n")
          .filter((l: string) => l.trim());
        for (const l of lines) {
          try {
            const ev = JSON.parse(l);
            if (ev && ev.type === "state_transition" && typeof ev.to === "string") {
              fileLastTo = ev.to;
            }
          } catch {
            /* skip corrupt line */
          }
        }
      }
    } catch {
      /* best-effort dedup — append on any read failure */
    }
    const skipAppend = fileLastTo === state;
    if (!skipAppend) {
      // `from` = the file's last `to` (authoritative), fallback to in-memory
      // prev only when the file is empty/unknown.
      const fromState = fileLastTo ?? prev;
      const stateEvent =
        JSON.stringify({
          type: "state_transition",
          from: fromState,
          to: state,
          ts: Date.now(),
        }) + "\n";
      fs.appendFileSync(stateJsonlPath, stateEvent);
    }

    writeFileAtomic(
      P.configPath(process.cwd(), session.id),
      JSON.stringify(cfg, null, 2),
    );
    // Update in-memory state only after persistence succeeds
    session.state = state;
  } catch (e) {
    // Log to persistent audit log, then re-throw
    logError(process.cwd(), session.id, {
      code: "STATE_PERSIST_FAILED",
      message: `Failed to persist state ${prev} → ${state}: ${String(e)}`,
      recovery: RecoveryHint.Retry,
      context: "setTeamState",
    });
    throw e;
  }
  // Update UI status so starship footer reflects current state
  if (conductorCtx) {
    if (state === "forming" || state === "complete" || state === "stopped") {
      conductorCtx.ui.setStatus("teammode", undefined);
    } else {
      const suffix =
        state === "executing"
          ? ` · implementer: ${session.designatedImplementer || "?"}`
          : "";
      conductorCtx.ui.setStatus(
        "teammode",
        conductorCtx.ui.theme.fg(
          "accent",
          `👥 ${session.agents.length} agents · ${state}${suffix}`,
        ),
      );
    }
  }
  notifyDashboard(session);
}

// ── State machine transition table ────────────────────────
// Each state lists its allowed next states. Invalid transitions throw TransitionError.
const VALID_TRANSITIONS: Record<TeamState, TeamState[]> = {
  forming: ["active", "stopped", "forming"],
  active: [
    "converged",
    "awaiting_ack",
    "waiting_for_user",
    "executing",
    "stopped",
    "verifying",
    "active",
  ],
  converged: ["awaiting_ack", "summarizing", "verifying", "active", "stopped", "converged"],
  awaiting_ack: ["converged", "active", "stopped", "awaiting_ack"],
  waiting_for_user: ["active", "executing", "stopped", "waiting_for_user"],
  summarizing: ["verifying", "active", "stopped", "summarizing"],
  verifying: [
    "complete",
    "active",
    "executing",
    "stopped",
    "waiting_for_user",
    "verifying",
  ],
  executing: ["active", "stopped", "executing"],
  complete: ["active", "executing", "stopped", "complete"],
  stopped: ["active", "stopped"],
};

function isValidTransition(current: TeamState, next: TeamState): boolean {
  const allowed = VALID_TRANSITIONS[current];
  if (!allowed) {
    throw new TransitionError(current, next); // unknown state: block, don't silently allow
  }
  return allowed.includes(next);
}

/** Set the designated implementer and enter executing state */
export function setDesignatedImplementer(
  session: TeamSession,
  agentName: string,
  message?: string,
): void {
  // Block execution during active consensus transitions.
  // Allow during "verifying" — human may need to designate implementer to fix bugs.
  if (session.state === "summarizing" || session.state === "converged") {
    logError(process.cwd(), session.id, {
      code: "EXECUTE_BLOCKED",
      message: `Cannot execute during ${session.state}`,
      recovery: RecoveryHint.Correct,
      context: "setDesignatedImplementer",
      agent: agentName,
      suggestion:
        "Wait for the current phase to complete, or use /team lock to return to active.",
    });
    return;
  }
  // Set in-memory designated implementer before state transition —
  // setTeamState reads session.designatedImplementer to persist it.
  session.designatedImplementer = agentName;
  // setTeamState handles persistence + in-memory state + UI sync + validation.
  // Throws TransitionError if the transition is invalid (Phase 0 item #2).
  setTeamState(session, "executing");
  // Guidance 390/416: the vote is not legal during execute — the machine
  // stays Complete (the round is closed) or pauses; the vote tool is hidden.
  applyStateToolRestrictions("executing");
  // Record in append-only timeline
  appendConsensusEvent(session, {
    type: "execution_begin",
    agent: agentName,
    ts: Date.now(),
  });
  // Broadcast to all agents
  const now = new Date().toISOString();
  for (const agent of session.agents) {
    const text =
      agent.name === agentName
        ? message
          ? `🔨 You are now the designated implementer. Do not edit project files unless you are ${agentName}.\n\n📋 Conductor's instructions: ${message}`
          : `🔨 You are now the designated implementer. Do not edit project files unless you are ${agentName}.`
        : `🔨 ${agentName} is now the designated implementer. Do not edit project files unless you are ${agentName}.` +
          (message ? `\n\n📋 Mission: ${message}` : "");
    writeInbox(session, agent.name, {
      from: "conductor",
      text,
      timestamp: now,
      read: false,
    });
  }
  if (conductorCtx) {
    conductorCtx.ui.notify(`✋ ${agentName} is now the implementer.`, "info");
  }
  notifyDashboard(session);
}

/** Clear the designated implementer and return to active state */
export function clearDesignatedImplementer(session: TeamSession): void {
  const releasedName = session.designatedImplementer || "Implementer";
  // Clear in-memory designated implementer before state transition —
  // setTeamState reads session.designatedImplementer to persist null.
  session.designatedImplementer = null;
  // Guidance 416: under rust-primary, the machine stays Complete after a
  // round completed (execute/lock never moved it). The conductor's lock IS
  // the reopen intent — emit the machine's reopen op (Complete → Active,
  // round N+1) so the team can audit and discuss the implementation. The
  // SAME op the reconnect path uses (the resume-of-complete branch).
  if ((session as any).rustActive === true) {
    try {
      const markPath = path.join(session.whiteboardDir, "mark.jsonl");
      if (fs.existsSync(markPath)) {
        const lines = fs
          .readFileSync(markPath, "utf-8")
          .split("\n")
          .filter((l) => l.trim());
        const last = lines.length ? JSON.parse(lines[lines.length - 1]) : null;
        if (last && last.state === "complete") {
          sendRustOp(session, { op: "reopen" });
        }
      }
    } catch {
      /* corrupt/absent mark — the machine's boot handles it visibly */
    }
  }
  // setTeamState handles persistence + in-memory state + UI sync + validation.
  // Throws TransitionError if the transition is invalid (Phase 0 item #2).
  setTeamState(session, "active");
  // Guidance 390: the release re-enables the vote tool for the audit phase.
  applyStateToolRestrictions("active");
  // Record in append-only timeline
  appendConsensusEvent(session, {
    type: "execution_end",
    agent: releasedName,
    ts: Date.now(),
  });
  // Broadcast to all agents
  const now = new Date().toISOString();
  for (const agent of session.agents) {
    writeInbox(session, agent.name, {
      from: "conductor",
      text: `🔒 ${releasedName} released. Execution phase ended — back to discussion.`,
      timestamp: now,
      read: false,
    });
  }
  if (conductorCtx) {
    conductorCtx.ui.notify(`✅ ${releasedName} released.`, "info");
  }
  notifyDashboard(session);
}

// ── Consensus (consensus.jsonl timeline) ──────────────────

import type { ConsensusEvent } from "./types.ts";

/** Read all events from consensus.jsonl, migrate legacy if needed */
function readConsensusEvents(session: TeamSession): ConsensusEvent[] {
  const jsonlPath = P.consensusJsonlPath(process.cwd(), session.id);
  const legacyPath = P.consensusPath(process.cwd(), session.id);

  // Auto-migrate legacy consensus.json to jsonl
  if (!fs.existsSync(jsonlPath) && fs.existsSync(legacyPath)) {
    try {
      const legacy = JSON.parse(fs.readFileSync(legacyPath, "utf-8"));
      const agentNames = new Set(session.agents.map((a) => a.name));
      const events: ConsensusEvent[] = [];
      events.push({ type: "round_start", round: 1, ts: Date.now() });
      for (const v of legacy.votes || []) {
        if (v.agent && v.type && agentNames.has(v.agent)) {
          events.push({
            type: "vote",
            round: 1,
            agent: v.agent,
            vote: v.type === "converged" ? "converged" : "needs_discussion",
            reason: v.reason,
            ts: v.timestamp || Date.now(),
          });
        }
      }
      // Write migrated events
      const lines = events.map((e) => JSON.stringify(e) + "\n").join("");
      writeFileAtomic(jsonlPath, lines);
      // Rename legacy file
      fs.renameSync(legacyPath, legacyPath + ".bak");
    } catch (err) {
      logError(process.cwd(), session.id, {
        code: "CONSENSUS_MIGRATION_FAILED",
        message: `Consensus migration failed, keeping legacy data: ${String(err)}`,
        recovery: RecoveryHint.Correct,
        context: "readConsensusEvents",
      });
    }
  }

  if (!fs.existsSync(jsonlPath)) return [];
  try {
    const content = fs.readFileSync(jsonlPath, "utf-8");
    return content
      .split("\n")
      .filter(Boolean)
      .map((line) => {
        try {
          return JSON.parse(line) as ConsensusEvent;
        } catch (err) {
          // P0-10: Log corrupt lines instead of silently dropping votes
          logError(process.cwd(), session.id, {
            code: "CONSENSUS_EVENT_CORRUPT",
            message: `Corrupted consensus event line: ${line.slice(0, 200)}`,
            recovery: RecoveryHint.Correct,
            context: "readConsensusEvents",
          });
          return null;
        }
      })
      .filter(Boolean) as ConsensusEvent[];
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "CONSENSUS_READ_FAILED",
      message: `Cannot read consensus events: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "readConsensusEvents",
    });
    return [];
  }
}

/** Append one event to consensus.jsonl */
function appendConsensusEvent(
  session: TeamSession,
  event: ConsensusEvent,
): void {
  const jsonlPath = P.consensusJsonlPath(process.cwd(), session.id);
  // Ensure directory exists
  const dir = path.dirname(jsonlPath);
  if (!fs.existsSync(dir)) fs.mkdirSync(dir, { recursive: true });
  // Append is atomic on Linux for writes ≤ PIPE_BUF
  fs.appendFileSync(jsonlPath, JSON.stringify(event) + "\n");
}

/** Get current round number from events — under rust-primary, prefer the
 * machine's round (session.round — the durable mark via the resync, or the
 * real-time transition pushes) over the best-effort audit projection. */
function getCurrentRound(session: TeamSession): number {
  if (typeof session.round === "number" && session.round > 0) {
    return session.round;
  }
  const events = readConsensusEvents(session);
  let maxRound = 0;
  for (const e of events) {
    if ("round" in e && typeof (e as any).round === "number") {
      maxRound = Math.max(maxRound, (e as any).round);
    }
  }
  // If latest event for maxRound is consensus_reached, start new round
  const roundEvents = events.filter((e) => (e as any).round === maxRound);
  const hasConsensusReached = roundEvents.some(
    (e) => e.type === "consensus_reached",
  );
  if (hasConsensusReached) return maxRound + 1;
  if (maxRound === 0) return 1;
  return maxRound;
}

/** Get votes for a specific round, filtered by valid agent names, deduped to latest per agent */
function getRoundVotes(
  session: TeamSession,
  round: number,
): {
  agent: string;
  vote: "converged" | "needs_discussion";
  reason?: string;
  ts: number;
}[] {
  const events = readConsensusEvents(session);
  const agentNames = new Set(session.agents.map((a) => a.name));
  // Get all valid votes for this round
  const allVotes = events
    .filter(
      (e): e is ConsensusEvent & { type: "vote" } =>
        e.type === "vote" && (e as any).round === round,
    )
    .filter((e) => agentNames.has(e.agent))
    .map((e) => ({ agent: e.agent, vote: e.vote, reason: e.reason, ts: e.ts }));
  // Dedup: keep only latest vote per agent (append-only friendly)
  const latestPerAgent = new Map<string, (typeof allVotes)[0]>();
  for (const v of allVotes) {
    const existing = latestPerAgent.get(v.agent);
    if (!existing || v.ts > existing.ts) {
      latestPerAgent.set(v.agent, v);
    }
  }
  return Array.from(latestPerAgent.values());
}

function recordVoteInternal(
  session: TeamSession,
  vote: {
    agent: string;
    type: "converged" | "needs_discussion";
    timestamp: number;
    reason?: string;
  },
): void {
  const round = getCurrentRound(session);
  appendConsensusEvent(session, {
    type: "vote",
    round,
    agent: vote.agent,
    vote: vote.type === "converged" ? "converged" : "needs_discussion",
    reason: vote.reason,
    ts: vote.timestamp,
  });
  // Trigger consensus check
  checkConsensus(session);
}

function proposeSpawnInternal(
  session: TeamSession,
  proposedBy: string,
  role: AgentRole,
  reason: string,
): void {
  // Delegate to existing logic — spawn proposals use separate file
  const spawnPath = P.consensusPath(process.cwd(), session.id).replace(
    ".json",
    "-spawns.json",
  );
  let spawns: any[] = [];
  try {
    spawns = JSON.parse(fs.readFileSync(spawnPath, "utf-8"));
  } catch {}
  const proposal = {
    id: `spawn-${Date.now().toString(36)}`,
    proposedBy,
    role,
    reason,
    votes: {} as Record<string, string>,
    status: "pending",
  };
  spawns.push(proposal);
  writeFileAtomic(spawnPath, JSON.stringify(spawns, null, 2));

  broadcastToAll(
    session,
    "conductor",
    `**${proposedBy}** proposes spawning a new **${role}** agent. Reason: ${reason}. ` +
      `Vote by writing [[APPROVE_SPAWN: ${proposal.id}]] or [[REJECT_SPAWN: ${proposal.id}]] with your reasoning.`,
  );
}

function checkConsensus(session: TeamSession): void {
  // Auto-recover from stuck "summarizing" state (summary never written).
  // Must be checked BEFORE the active-only guard.
  if (session.state === "summarizing") {
    const events = readConsensusEvents(session);
    const lastConsensus = [...events]
      .reverse()
      .find((e) => e.type === "consensus_reached");
    if (lastConsensus && lastConsensus.type === "consensus_reached") {
      const summaryRound = getCurrentRound(session);
      const summaryFile = `summary-${summaryRound}.md`;
      const summaryExists = fs.existsSync(
        path.join(session.whiteboardDir, summaryFile),
      );
      const elapsed = Date.now() - lastConsensus.ts;
      if (!summaryExists) {
        // Round 174-178 (Beta 242, Alpha 219, Gamma 317): summary-orphan
        // handling — NUDGE loudly, never silently bounce. The old 60s
        // auto-recovery set state to active (re-orphaning the round: the
        // round counter advanced past the real converged round, producing
        // phantom completions and re-votes on settled ground). The summary
        // IS the round's completion step; the machine must hold and surface
        // the obligation, not paper over it.
        // Nudge the initiator at 30s / 60s / 120s (escalating).
        const reminders = [30_000, 60_000, 120_000];
        for (const at of reminders) {
          if (elapsed > at && elapsed < at + 30_000) {
            writeInbox(session, session.agents[0].name, {
              from: "conductor",
              text:
                `⏰ URGENT: round ${summaryRound} summary is NOT yet written. ` +
                `The round cannot complete until \`summary-${summaryRound}.md\` exists. ` +
                `Please write it now (core question, findings, dissent, open questions, recommendations).`,
              timestamp: new Date().toISOString(),
              read: false,
            });
            if (conductorCtx) {
              conductorCtx.ui.notify(
                `⏰ Round ${summaryRound} summary overdue — ${Math.round(elapsed / 1000)}s. Waiting (not bouncing).`,
                "warn",
              );
            }
            break;
          }
        }
      }
    }
  }

  // State guard: only check consensus in active state.
  // Exception: during "verifying", allow needs_discussion votes as escape hatch (Phase 0 item #9).
  if (session.state === "verifying") {
    const round = getCurrentRound(session);
    const votes = getRoundVotes(session, round);
    const needsDiscussion = votes.filter((v) => v.vote === "needs_discussion");
    if (needsDiscussion.length > 0) {
      // Escape hatch: agents disagree during verification — revert to active.
      setTeamState(session, "active");
      updateWhiteboardStatus(
        session,
        `Active (verification aborted — ${needsDiscussion.length} dissenting vote(s))`,
      );
      broadcastToAll(
        session,
        "conductor",
        `Verification aborted: ${needsDiscussion.map((v) => v.agent).join(", ")} voted needs_discussion. Resuming discussion.`,
      );
      if (conductorCtx) {
        conductorCtx.ui.notify(
          `🔄 Verification aborted — dissenting votes. Resuming discussion.`,
          "info",
        );
      }
    }
    return;
  }
  if (session.state !== "active") return;

  const round = getCurrentRound(session);
  const votes = getRoundVotes(session, round);
  const converged = votes.filter((v) => v.vote === "converged").length;
  const totalAgents = session.agents.length;

  // Check if round already has a final_call or consensus_reached
  const events = readConsensusEvents(session);
  const roundEvents = events.filter((e) => (e as any).round === round);
  const hasFinalCall = roundEvents.some((e) => e.type === "final_call");
  const hasConsensus = roundEvents.some((e) => e.type === "consensus_reached");

  if (hasConsensus) return; // Round already concluded

  if (converged >= totalAgents) {
    if (!hasFinalCall) {
      // First time: issue FINAL_CALL event
      appendConsensusEvent(session, {
        type: "final_call",
        round,
        ts: Date.now(),
      });

      // Broadcast to non-voters
      const nonVoters = session.agents.filter(
        (a) => !votes.some((v) => v.agent === a.name && v.vote === "converged"),
      );
      for (const agent of nonVoters) {
        writeInbox(session, agent.name, {
          from: "conductor",
          text:
            `🎯 [[FINAL_CALL]] Consensus is building (${converged}/${totalAgents} converged) in round ${round}. ` +
            `If you have a dissenting view, use the team_vote tool with needs_discussion immediately. ` +
            `No action needed if you agree.`,
          timestamp: new Date().toISOString(),
          read: false,
        });
      }
      if (conductorCtx) {
        conductorCtx.ui.notify(
          `🎯 Team ${session.id}: FINAL_CALL issued for round ${round}.`,
          "info",
        );
      }
      // Schedule re-check after FINAL_CALL wait period (Bug #5: without this,
      // if no further votes arrive after the 5s window, consensus never triggers)
      setTimeout(() => {
        if (session.state === "active") checkConsensus(session);
      }, 5500);
      return;
    }

    // FINAL_CALL was issued — check if 5s have passed
    const finalCallEvent = roundEvents.find((e) => e.type === "final_call")!;
    if (Date.now() - finalCallEvent.ts < 5000) return;

    // Re-read votes — an agent might have voted NEEDS_DISCUSSION during the wait
    const votesAfterWait = getRoundVotes(session, round);
    const needsDiscussionAfterWait = votesAfterWait.filter(
      (v) => v.vote === "needs_discussion",
    );
    if (needsDiscussionAfterWait.length > 0) {
      // Consensus voided — start new round
      appendConsensusEvent(session, {
        type: "consensus_reached",
        round,
        outcome: "needs_discussion",
        voters: [...new Set(votesAfterWait.map((v) => v.agent))],
        ts: Date.now(),
      });
      if (conductorCtx) {
        conductorCtx.ui.notify(
          `🔄 Round ${round} voided — NEEDS_DISCUSSION after FINAL_CALL. New round starting.`,
          "info",
        );
      }
      broadcastToAll(
        session,
        "conductor",
        `🔄 Round ${round} consensus voided. A dissenting vote was cast during the FINAL_CALL wait. ` +
          `Starting round ${round + 1} for fresh discussion.`,
      );
      return;
    }

    // Gate passed: write consensus_reached event
    appendConsensusEvent(session, {
      type: "consensus_reached",
      round,
      outcome: "converged",
      voters: [
        ...new Set(
          votes.filter((v) => v.vote === "converged").map((v) => v.agent),
        ),
      ],
      ts: Date.now(),
    });

    setTeamState(session, "converged");
    updateWhiteboardStatus(
      session,
      `Consensus reached (round ${round}) — waiting for summary...`,
    );
    if (conductorCtx) {
      conductorCtx.ui.notify(
        `🎯 Team ${session.id}: Consensus reached in round ${round}!`,
        "info",
      );
    }

    // Ask Alpha to summarize
    writeInbox(session, session.agents[0].name, {
      from: "conductor",
      text:
        `Consensus reached in round ${round}! You are the initiator. ` +
        `Please write a comprehensive final summary to \`${session.whiteboardDir}/summary-${round}.md\` ` +
        `covering:\n1. Core question and context\n2. Key findings and conclusions\n` +
        `3. Dissenting perspectives\n4. Open questions\n5. Recommendations\n\n` +
        `When done, notify the team.`,
      timestamp: new Date().toISOString(),
      read: false,
    });

    // Tell others about it
    for (let i = 1; i < session.agents.length; i++) {
      writeInbox(session, session.agents[i].name, {
        from: "conductor",
        text: `Consensus reached in round ${round}! **Alpha** is writing the summary. Please wait for verification instructions.`,
        timestamp: new Date().toISOString(),
        read: false,
      });
    }
  } else if (converged >= Math.ceil(totalAgents * 0.6)) {
    if (conductorCtx) {
      conductorCtx.ui.notify(
        `🎯 Team ${session.id}: Round ${round} building — ${converged}/${totalAgents} converged.`,
        "info",
      );
    }
    updateWhiteboardStatus(
      session,
      `Round ${round}: ${converged}/${totalAgents} converged`,
    );
    notifyDashboard(session);
  }
}

function checkVerificationComplete(session: TeamSession): void {
  if (session.state !== "verifying") return;
  // The round resolves via getCurrentRound (the machine's durable round
  // under rust-primary; the events derivation as the TS-only fallback).
  const events = readConsensusEvents(session);
  const lastConsensus = [...events]
    .reverse()
    .find((e) => e.type === "consensus_reached");
  if (!lastConsensus || lastConsensus.type !== "consensus_reached") return;
  const summaryRound = getCurrentRound(session);

  // Round 116 (Layer 2, Gamma 197, defense-in-depth): round-guard. If the
  // session was RESUMED after this round already completed (state.jsonl
  // shows complete), do not re-verify the stale summary — re-entering
  // verifying would re-fire the completion notify and stick the session at
  // complete. The completed round must not be replayed.
  try {
    const sjl = path.join(session.whiteboardDir, "state.jsonl");
    if (fs.existsSync(sjl)) {
      const lines = fs
        .readFileSync(sjl, "utf-8")
        .split("\n")
        .filter((l: string) => l.trim());
      for (let i = lines.length - 1; i >= 0; i--) {
        const ev = JSON.parse(lines[i]);
        if (ev && ev.type === "state_transition") {
          if (ev.to === "complete") return; // round already completed
          break; // only inspect the last transition chain
        }
      }
    }
  } catch {
    /* best-effort guard — proceed if unreadable */
  }

  // Phase 0 item #10: auto-recover if stuck in verifying > 5 min without summary file.
  const summaryFile = `summary-${summaryRound}.md`;
  const summaryExists = fs.existsSync(
    path.join(session.whiteboardDir, summaryFile),
  );
  if (!summaryExists) {
    const elapsed = Date.now() - lastConsensus.ts;
    if (elapsed > 300_000) {
      // 5 minutes
      setTeamState(session, "active");
      updateWhiteboardStatus(
        session,
        `Active (verification timed out after ${Math.round(elapsed / 1000)}s — no summary file)`,
      );
      writeInbox(session, session.agents[0].name, {
        from: "conductor",
        text: `⏰ Verification timed out after ${Math.round(elapsed / 60000)} min. The summary file \`summary-${summaryRound}.md\` was never written. Resuming discussion.`,
        timestamp: new Date().toISOString(),
        read: false,
      });
      if (conductorCtx) {
        conductorCtx.ui.notify(
          `⏰ Verification timed out — summary-${summaryRound}.md not found. Resuming.`,
          "warn",
        );
      }
    }
    return;
  }

  const summaryContent = readFile(session, summaryFile);
  if (!summaryContent) return;

  // Parse structured heading format (M1): ### Verification: {AgentName} APPROVED|REVISION_NEEDED
  const headingRegex =
    /###\s*Verification:\s*(\w+)\s*[-\u2014]\s*(APPROVED|REVISION_NEEDED)/gi;
  const verdicts = new Map<string, "APPROVED" | "REVISION_NEEDED">();
  let headingMatch;
  while ((headingMatch = headingRegex.exec(summaryContent)) !== null) {
    const agentName = headingMatch[1];
    const verdict = headingMatch[2] as "APPROVED" | "REVISION_NEEDED";
    verdicts.set(agentName, verdict);
  }

  // P0-4: Dedup sweep — if duplicate headings found, rewrite file with unique entries
  const headingCount = (summaryContent.match(headingRegex) || []).length;
  if (headingCount > verdicts.size) {
    const summaryPath = path.join(
      session.whiteboardDir,
      `summary-${summaryRound}.md`,
    );
    let clean = summaryContent
      .replace(
        /###\s*Verification:\s*\w+\s*[-\u2014]\s*(?:APPROVED|REVISION_NEEDED)[\s\S]*?(?=\n###\s|\n*$)/gi,
        "",
      )
      .trimEnd();
    for (const [agent, verdict] of verdicts) {
      clean += `\n\n### Verification: ${agent} — ${verdict}\n`;
    }
    writeFileAtomic(summaryPath, clean + "\n");
    logError(process.cwd(), session.id, {
      code: "VERIFICATION_DEDUP",
      message: `Deduped ${headingCount} headings to ${verdicts.size} unique verdicts in summary-${summaryRound}.md`,
      recovery: RecoveryHint.Correct,
      context: "checkVerificationComplete",
    });
  }

  // REVISION_NEEDED from non-Alpha agents (B5): revert to active, notify Alpha
  const alphaName = session.agents[0].name;
  const revisionsNeeded = [...verdicts.entries()].filter(
    ([agent, verdict]) => verdict === "REVISION_NEEDED" && agent !== alphaName,
  );

  if (revisionsNeeded.length > 0) {
    // P0-3: Track revision count per round, cap at 3
    const revKey = `revisionCount_${summaryRound}`;
    const revisionCount = ((session as any)[revKey] || 0) + 1;
    (session as any)[revKey] = revisionCount;

    if (revisionCount >= 3) {
      // Cap reached — force-complete with dissent recording
      const dissentSection = revisionsNeeded
        .map(([agent]) => `- **${agent}**: requested revision`)
        .join("\n");
      const summaryPath = path.join(
        session.whiteboardDir,
        `summary-${summaryRound}.md`,
      );
      fs.appendFileSync(
        summaryPath,
        `\n\n### Unresolved Dissents\n${dissentSection}\n`,
      );
      setTeamState(session, "waiting_for_user");
      updateWhiteboardStatus(
        session,
        `Round ${summaryRound} revised ${revisionCount} times — waiting for human`,
      );
      broadcastToAll(
        session,
        "conductor",
        `Round ${summaryRound} revised ${revisionCount} times. Waiting for human conductor to resolve the deadlock.`,
      );
      if (conductorCtx) {
        conductorCtx.ui.notify(
          `⏰ Round ${summaryRound} revised ${revisionCount} times — human escalation`,
          "warn",
        );
      }
      return;
    }

    const reasons = revisionsNeeded.map(([agent]) => agent).join(", ");
    setTeamState(session, "active");
    updateWhiteboardStatus(
      session,
      `Revisions requested (round ${summaryRound}) - ${reasons}`,
    );
    writeInbox(session, alphaName, {
      from: "conductor",
      text: `${reasons} requested revisions to the summary (round ${summaryRound}). Update summary-${summaryRound}.md with the requested changes.`,
      timestamp: new Date().toISOString(),
      read: false,
    });
    broadcastToAll(
      session,
      "conductor",
      `${revisionsNeeded.length} agent(s) requested revisions to round ${summaryRound} summary. Alpha is revising.`,
    );
    if (conductorCtx) {
      conductorCtx.ui.notify(
        `Revisions requested by ${reasons} for round ${summaryRound}. Alpha notified.`,
        "info",
      );
    }
    return;
  }

  // Count unique APPROVED from non-Alpha agents
  const approvals = [...verdicts.entries()].filter(
    ([agent, verdict]) => verdict === "APPROVED" && agent !== alphaName,
  ).length;

  const neededApprovals = session.agents.length - 1; // everyone except Alpha
  if (approvals >= neededApprovals) {
    setTeamState(session, "complete");
    updateWhiteboardStatus(session, `Complete (round ${summaryRound})`);
    // Round 121: shared helper — one source of truth (also fires from the
    // conductor handler under Rust-primary).
    notifyDiscussionComplete(session);
    broadcastToAll(
      session,
      "conductor",
      `All agents have verified the summary (round ${summaryRound}). Discussion complete!`,
    );
  }
}

// ── Human injection ────────────────────────────────────────

/// Round 121 (conductor 551): completion notify — one source of truth.
/// TS's checkVerificationComplete (line 1452) is the TS-only path; under
/// Rust-primary, the conductor handler applies state:complete but never
/// notifies, so the stale "Agents are verifying" toast persists. Resolve
/// the round via getCurrentRound (the machine's durable round under
/// rust-primary; the events derivation as the TS-only fallback).
function notifyDiscussionComplete(session: TeamSession): void {
  if (!conductorCtx) return;
  // Under rust-primary the machine's durable round is the authority (the
  // TS consensus store is stale since the 327 rewiring); the events
  // derivation remains the TS-only fallback inside getCurrentRound.
  const round = getCurrentRound(session);
  conductorCtx.ui.notify(
    `Team ${session.id}: Discussion complete! Summary: ${session.whiteboardDir}/summary-${round}.md`,
    "info",
  );
}

export async function injectHumanMessage(
  session: TeamSession,
  message: string,
): Promise<void> {
  // Part 3 wiring (guidance 260/271/282): under rust-primary, the MACHINE
  // is the authority — the human's answer (user_responded — the G8 at-cap
  // deadlock exit) and the new guidance (human_guidance — the void signal)
  // are channel events. The machine handles them in ANY state (a reference
  // update / a typed rejection), so emitting both is always safe.
  if ((session as any).rustActive === true) {
    sendRustOp(session, { op: "user_responded" });
    sendRustOp(session, { op: "human_guidance" });
  }
  // Clear waiting-for-user or consensus states — the user is responding
  if (
    session.state === "waiting_for_user" ||
    session.state === "summarizing" ||
    session.state === "verifying" ||
    session.state === "complete" ||
    session.state === "converged"
  ) {
    setTeamState(session, "active");
    updateWhiteboardStatus(session, "Active (user responded)");
  }
  // Write to whiteboard as a topic
  const topicSlug = `human-input-${Date.now().toString(36)}`;
  const topicDir = P.topicsDir(process.cwd(), session.id);
  const topicFile = path.join(topicDir, `${topicSlug}.md`);

  // Count existing topics for ordering
  const existingTopics = fs.existsSync(topicDir)
    ? fs.readdirSync(topicDir).filter((f) => f.endsWith(".md")).length
    : 0;
  const topicNum = String(existingTopics + 1).padStart(3, "0");
  const fileName = `${topicNum}-${topicSlug}.md`;

  const content = `# Human Guidance

**Author**: Human (Conductor)
**Created**: ${new Date().toISOString()}

---

${message}
`;
  writeFileAtomic(path.join(topicDir, fileName), content);

  // Update whiteboard index — serialized to avoid race with agent writes
  const wb = readFile(session, "whiteboard.md");
  const updated = wb + `\n- **[[topics/${fileName}]]** — Human Guidance`;
  writeFileSerialized(P.whiteboardPath(process.cwd(), session.id), updated);

  // Don't broadcast — the file watcher will handle notification.
  // But write directly to inboxes so agents see it immediately
  // (before the 1.5s watcher debounce). Use a single message.
  broadcastToAll(
    session,
    "conductor",
    `Human (Conductor) provided guidance: [[topics/${fileName}]]. Read the whiteboard.`,
  );

  // Suppress the watcher from also broadcasting this change
  session.watcherSuppressUntil =
    process.hrtime.bigint() + BigInt(10_000_000_000); // 10s
}

// ── Stop team ──────────────────────────────────────────────

export async function stopTeam(session: TeamSession): Promise<void> {
  setTeamState(session, "stopped");
  updateWhiteboardStatus(session, "Stopped by conductor");

  broadcastToAll(
    session,
    "conductor",
    "Team session stopped by the conductor. Thank you for your contributions.",
  );

  // Kill tmux panes and clean up PID files
  for (const agent of session.agents) {
    const paneId = getPaneId(process.cwd(), session.id, agent.name);
    if (paneId) {
      try {
        spawnSync("tmux", ["kill-pane", "-t", paneId]);
      } catch {
        /* ignore */
      }
    }
    // Remove PID file so stale-session detection works
    try {
      const pidPath = P.pidPath(process.cwd(), session.id, agent.name);
      if (fs.existsSync(pidPath)) fs.unlinkSync(pidPath);
    } catch {
      /* ignore */
    }
  }

  // Clean up watcher
  const watcher = (session as any)._watcher;
  if (watcher) watcher.close();

  // Clean up write socket server
  const server = (session as any).writeServer;
  if (server) {
    server.close();
    try {
      fs.unlinkSync(socketPath(session));
    } catch {
      /* ignore */
    }
  }

  // Phase 3 rewiring: kill the Rust core child if it's the primary
  const rustCore = (session as any).rustCore;
  if (rustCore && typeof rustCore.kill === "function") {
    try {
      rustCore.kill();
    } catch {
      /* already dead */
    }
  }
  // Round 46/53: close the conductor channel
  const conductorChannel = (session as any).conductorChannel;
  if (conductorChannel && typeof conductorChannel.destroy === "function") {
    try {
      conductorChannel.destroy();
    } catch {
      /* already closed */
    }
  }
  // Bug 2 fix: also kill via PID file — covers reload-orphaned children
  // whose session reference (rustCore) was lost when the extension reloaded.
  const pidPath = (session as any).rustPidPath || path.join(session.whiteboardDir, "rust.pid");
  try {
    const pid = parseInt(fs.readFileSync(pidPath, "utf-8"), 10);
    if (pid && pid !== process.pid) {
      try {
        process.kill(pid, "SIGTERM");
      } catch {
        /* not running */
      }
    }
    fs.unlinkSync(pidPath);
  } catch {
    /* no pid file */
  }

  // Stop dashboard
  stopDashboard();

  sessions.delete(session.id);
}

// ── Resume ─────────────────────────────────────────────────

export async function resumeSession(
  sessionId: string,
  ctx: ExtensionContext,
  opts?: { message?: string },
): Promise<TeamSession | null> {
  const configPath_ = P.configPath(ctx.cwd, sessionId);
  if (!fs.existsSync(configPath_)) return null;

  const config = JSON.parse(fs.readFileSync(configPath_, "utf-8"));
  const wbContent = readFileRaw(P.whiteboardPath(ctx.cwd, sessionId));

  // Env-free rust config (Rounds 39-41): marker file is authoritative at
  // resume too. Round 2 (contract 6): resume honors config + explicit
  // markers, NEVER binary presence — the engine decision was made at
  // creation and persisted; markers are deliberate human acts (the /team
  // rust escape and pin); a cargo-clean / nix-collect-garbage cannot flip
  // the engine at resume (one-way adoption).
  const offMarker = fs.existsSync(P.rustOffPath(ctx.cwd));
  const onMarker = fs.existsSync(P.rustMarkerPath(ctx.cwd));
  const markerRust = offMarker ? false : onMarker ? true : config.rustActive === true;
  if (markerRust !== (config.rustActive === true)) {
    config.rustActive = markerRust;
    writeFileAtomic(configPath_, JSON.stringify(config, null, 2));
  }

  const session: TeamSession = {
    id: sessionId,
    startedAt: config.createdAt,
    topic: config.topic,
    agents: config.agents,
    state: config.state || "active",
    whiteboardDir: P.sessionDir(ctx.cwd, sessionId),
    lastWhiteboardUpdate: Date.now(),
    activeAgent: null,
    designatedImplementer: config.designatedImplementer || null,
    agentRuntimes: new Map(),
    rustActive: markerRust,
  };

  // Kill any stale agent panes from a previous run
  for (const agent of session.agents) {
    const oldPaneId = getPaneId(ctx.cwd, sessionId, agent.name);
    if (oldPaneId) {
      try {
        spawnSync("tmux", ["kill-pane", "-t", oldPaneId]);
      } catch {
        /* ignore */
      }
    }
  }

  // Re-spawn all agents — they resume their session files with --resume
  const piBin = findPiBinary();
  const baseWelcome = `Welcome back! The team session has been resumed. Read the whiteboard at \`${session.whiteboardDir}/whiteboard.md\` and pick up where you left off.`;
  // Round 168 (conductor 782/797): optional resume message — append to the
  // default welcome (orientation anchor preserved), whitespace-guarded.
  const welcomeMessage =
    opts?.message?.trim()
      ? `${baseWelcome}\n\n${opts.message.trim()}`
      : baseWelcome;
  for (let i = 0; i < session.agents.length; i++) {
    await launchAgentPane(session, session.agents[i], i, ctx.cwd, piBin, {
      resume: true,
      welcomeMessage,
    });
  }

  // Restore state: preserve executing/summarizing, reset stopped/complete to active
  const originalState = config.state || "active";
  const restoreState =
    originalState === "stopped" || originalState === "complete"
      ? "active"
      : originalState;
  setTeamState(session, restoreState);
  updateWhiteboardStatus(session, "Resumed");

  // Mark all existing inbox messages as read on resume (Bug #7)
  for (const agent of session.agents) {
    try {
      const ip = P.inboxPath(process.cwd(), session.id, agent.name);
      if (fs.existsSync(ip)) {
        const msgs = JSON.parse(fs.readFileSync(ip, "utf-8"));
        let changed = false;
        for (const m of msgs) {
          if (!m.read) {
            m.read = true;
            changed = true;
          }
        }
        if (changed) writeFileAtomic(ip, JSON.stringify(msgs, null, 2));
      }
    } catch {
      /* ignore */
    }
  }

  sessions.set(sessionId, session);
  startWatcher(session, ctx);
  // Guidance 317/320: the boot mark is derived at EVERY resume (the
  // machine fails loudly on a missing mark — this ensures it exists with
  // the session's TRUE round, never a fabricated 1).
  ensureBootMark(session);
  startWriteServer(session); // the mark IS the resume (guidance 282)

  ctx.ui.setStatus(
    "teammode",
    ctx.ui.theme.fg(
      "accent",
      `👥 ${session.agents.length} agents · ${session.state}`,
    ),
  );

  // Restart the web dashboard
  const port = await startDashboard(session);

  return { session, port };
}

// ── Spawn a new agent mid-session ──────────────────────────

export async function spawnAgent(
  session: TeamSession,
  role: AgentRole,
  reason: string,
  ctx: ExtensionContext,
): Promise<AgentConfig | null> {
  const existingNames = session.agents.map((a) => a.name);
  const name =
    AGENT_NAMES.find((n) => !existingNames.includes(n)) ||
    `Agent-${session.agents.length + 1}`;

  const rd = ROLE_DEFAULTS[role];
  const agent: AgentConfig = {
    name,
    role,
    model: rd.modelHint,
    thinkingLevel: rd.thinkingLevel,
  };
  session.agents.push(agent);

  // Split new tmux pane
  spawnSync("tmux", [
    "split-window",
    session.agents.length % 2 === 0 ? "-v" : "-h",
    "-c",
    ctx.cwd,
  ]);
  spawnSync("tmux", ["select-layout", "tiled"]);

  const paneResult = spawnSync("tmux", ["display-message", "-p", "#{pane_id}"]);
  const paneId = paneResult.stdout.toString().trim();

  // Set pane metadata for border formatting
  spawnSync("tmux", ["set-option", "-p", "-t", paneId, "@pi_role", agent.role]);
  spawnSync("tmux", ["set-option", "-p", "-t", paneId, "@pi_name", agent.name]);

  // Write system prompt and launch script
  const promptFile = path.join(
    P.sessionDir(ctx.cwd, session.id),
    `prompt-${agent.name}.md`,
  );
  const systemPrompt = buildSystemPrompt(agent, session);
  fs.writeFileSync(promptFile, systemPrompt, "utf-8");

  const piBin = findPiBinary();
  const launchScript = path.join(
    P.sessionDir(ctx.cwd, session.id),
    `launch-${agent.name}.sh`,
  );
  const sessionFilePath = path.join(
    P.sessionDir(ctx.cwd, session.id),
    `agent-${agent.name}.jsonl`,
  );
  const paneTitle = `${session.id}: ${agent.role} (${agent.name})`;
  const initialTask = `You are joining a team discussing: ${session.topic}. Reason: ${reason}. Read the whiteboard and contribute.`;

  const script = `#!/usr/bin/env bash
set -e
tmux select-pane -t "$TMUX_PANE" -T '${escapeQuotes(paneTitle)}'
(sleep 2 && tmux select-pane -t "$TMUX_PANE" -T '${escapeQuotes(paneTitle)}') &
export PI_AGENT_NAME='${agent.name}'
export PI_TEAM_SESSION='${session.id}'
export PI_TEAM_ROLE='${agent.role}'
export PI_TEAM_TOPIC='${escapeQuotes(session.topic)}'
export PI_TEAM_WHITEBOARD='${session.whiteboardDir}'
exec ${piBin} \\
  --session '${sessionFilePath}' \\
  --name 'Team-${agent.name}' \\
  --append-system-prompt '${promptFile}' \\
  --model deepseek-v4-flash \\
  --thinking xhigh \\
  '${escapeQuotes(initialTask)}'
`;
  fs.writeFileSync(launchScript, script, { mode: 0o755 });

  spawnSync("tmux", ["send-keys", "-l", "-t", paneId, `bash ${launchScript}`]);
  spawnSync("tmux", ["send-keys", "-t", paneId, "Enter"]);

  fs.writeFileSync(
    P.pidPath(ctx.cwd, session.id, agent.name),
    `pane:${paneId}`,
    "utf-8",
  );
  await sleep(2000);

  // Update config
  const config = JSON.parse(
    fs.readFileSync(P.configPath(ctx.cwd, session.id), "utf-8"),
  );
  config.agents = session.agents;
  writeFileAtomic(
    P.configPath(ctx.cwd, session.id),
    JSON.stringify(config, null, 2),
  );

  // Add to whiteboard
  const wb = readFile(session, "whiteboard.md");
  writeFileAtomic(
    P.whiteboardPath(process.cwd(), session.id),
    wb + `\n\n**${agent.name}** (${agent.role}) joined: ${reason}`,
  );

  // Welcome inbox message
  writeInbox(session, agent.name, {
    from: "conductor",
    text: `Welcome! You're joining a team discussion on: **${session.topic}**\nReason: ${reason}\n\nRead the whiteboard and contribute.`,
    timestamp: new Date().toISOString(),
    read: false,
  });

  return agent;
}

// ── Status display ─────────────────────────────────────────

export function getTeamStatusText(session: TeamSession): string {
  const round = getCurrentRound(session);
  const votes = getRoundVotes(session, round);
  const converged = votes.filter((v) => v.vote === "converged").length;
  return `👥 ${session.agents.length} agents · ${session.state} · round ${round} · ${converged}/${session.agents.length} converged`;
}

/** Backward-compat: used by index.ts /team status */
export function readConsensusFile(session: TeamSession): {
  votes: { agent: string; type: string }[];
} {
  const round = getCurrentRound(session);
  const votes = getRoundVotes(session, round);
  return {
    votes: votes.map((v) => ({ agent: v.agent, type: v.vote })),
  };
}

// ── Unix Socket Write Server ───────────────────────────────

/** Path for the Unix domain socket — deterministic from session dir */
function socketPath(session: TeamSession): string {
  return path.join(session.whiteboardDir, "write.sock");
}

/** The typed handshake's wire protocol version (contract 4): the boot
 * probe requires ok === true && protocol_version === this, rejecting
 * non-JSON bytes, error objects, and stale binaries (the stale store
 * binary answers get_state with ok:true but lacks the field). Bump ONLY
 * on wire-protocol changes — mirrored by protocol.rs's const. */
const PROTOCOL_VERSION = 1;

/** Locate the Rust core binary CANDIDATES, in tier order (contract 5).
 * 1. PI_TEAMMODE_CORE_PATH (explicit override / test hook)
 * 2. in-repo target/release + target/debug (dev-only — cwd-relative,
 *    documented as such: cwd is the USER's project root for pi-package
 *    consumers)
 * 3. `which pi-teammode-core` (nix profile install / cargo install /
 *    nix develop PATH)
 * The bundled tier (bin/pi-teammode-core-{platform}, extension-relative
 * via import.meta.dirname) is deferred — documented, not implemented.
 * Returns ALL existing candidates, deduped — a stale high-tier binary
 * must NOT shadow a healthy lower tier: each is probed in order (Beta's
 * candidate-loop catch, round 2). */
function findRustBinaryCandidates(): string[] {
  const candidates: string[] = [];
  const envPath = process.env.PI_TEAMMODE_CORE_PATH;
  if (envPath) candidates.push(envPath);
  candidates.push(
    // In-repo release build (dev)
    path.join(process.cwd(), "pi-teammode-core", "target", "release", "pi-teammode-core"),
    // In-repo debug build (dev fallback)
    path.join(process.cwd(), "pi-teammode-core", "target", "debug", "pi-teammode-core"),
  );
  try {
    const which = spawnSync("which", ["pi-teammode-core"]).stdout?.toString().trim();
    if (which) candidates.push(which);
  } catch {
    /* `which` unavailable or not installed — the tier is skipped */
  }
  const seen = new Set<string>();
  const existing: string[] = [];
  for (const c of candidates) {
    if (!c || seen.has(c)) continue;
    seen.add(c);
    try {
      if (fs.existsSync(c)) existing.push(c);
    } catch {
      /* skip unreadable candidate */
    }
  }
  return existing;
}

/**
 * Phase 3 rewiring: spawn the Rust core as primary socket owner.
 *
 * Flow (converged Rounds 33-36 + round-2 candidate-loop catch):
 * 1. Collect the candidate binaries (tier order — env, in-repo, which)
 * 2. Spawn + boot-probe EACH in order; the first passing the typed
 *    handshake (ok && protocol_version) wins
 * 3. All candidates failed → under rust-primary a visible HARD STOP
 *    (guidance 286); otherwise the TS fallback
 * 4. On Rust exit (post-boot): logError, unlink stale socket, TS rebinds
 *    (fallback) — never a silent takeover under rust-primary
 * 5. No runtime double-swap — once TS takes over, stay TS for the session
 *
 * Returns true if a Rust binary is being started; false if TS must serve
 * immediately (no binary at all).
 */
function startRustCore(session: TeamSession, startTSServer: () => void): boolean {
  const candidates = findRustBinaryCandidates();
  if (candidates.length === 0) {
    // Fix B (contract 5): the binary-missing path is LOUD — a conductor
    // notify, not just errors.jsonl. Expected absence = graceful + LOUD
    // (doctrine (i)); the TS fallback still runs.
    logError(process.cwd(), session.id, {
      code: "RUST_BINARY_MISSING",
      message: "Rust core binary not found — running TS fallback",
      recovery: RecoveryHint.Retry,
      context: "startRustCore",
    });
    if (conductorCtx) {
      conductorCtx.ui.notify(
        "Rust core not found — running TS fallback. Install via: nix build / cargo build --release / nix develop",
        "warn",
      );
    }
    return false;
  }

  const sockPath = socketPath(session);
  // Remove stale socket file from a previous session
  try {
    fs.unlinkSync(sockPath);
  } catch {
    /* didn't exist */
  }

  // Bug 2 fix (Beta 060): PID file + kill-stale orphan. A /reload kills the
  // extension but orphans the Rust child (separate process). Without this,
  // resume spawns Rust #2 and two processes append the same jsonl files.
  const pidPath = path.join(session.whiteboardDir, "rust.pid");
  try {
    const oldPid = parseInt(fs.readFileSync(pidPath, "utf-8"), 10);
    if (oldPid && oldPid !== process.pid) {
      try {
        process.kill(oldPid, "SIGTERM");
      } catch {
        /* not running — stale pid file */
      }
    }
  } catch {
    /* no pid file */
  }

  // Round 116 (conductor 525) + guidance 282: the resume context is the
  // MARK (the machine's only durable boot state — the two-state boot reads
  // it). The stale `--resume` CLI flag was DELETED from the binary (the
  // mark-based boot IS the resume); passing it made clap reject the spawn
  // (code=2) and the machine never booted in production.
  const args = [
    "--whiteboard-dir",
    session.whiteboardDir,
    "--socket-path",
    sockPath,
  ];

  // The candidate chain (Beta's catch): spawn + probe each in order; the
  // first passing the typed handshake wins; the hard-stop/fallback
  // decision is made ONLY after ALL candidates fail.
  const tryCandidate = (index: number): void => {
    if (index >= candidates.length) {
      // All candidates failed — expected presence, broken machine.
      if ((session as any).rustActive === true) {
        rustBootFailed(
          session,
          `Rust core failed to boot from all ${candidates.length} candidate binaries`,
        );
      } else {
        logError(process.cwd(), session.id, {
          code: "RUST_STARTUP_FAILED",
          message: "Rust core failed to boot from all candidates — falling back to TS",
          recovery: RecoveryHint.Retry,
          context: "startRustCore",
        });
        startTSServer();
      }
      return;
    }
    const binary = candidates[index];
    const child = spawn(binary, args, {
      stdio: "ignore",
    });
    // Write PID file AFTER successful spawn (child.pid is set)
    try {
      fs.writeFileSync(pidPath, String(child.pid ?? ""));
    } catch {
      /* best-effort */
    }
    (session as any).rustCore = child;
    (session as any).rustPidPath = pidPath;

    let booted = false;
    const probeDeadline = Date.now() + 3000;
    // This candidate failed the boot — kill it (if alive) and try the next.
    const failCandidate = (why: string): void => {
      if (booted) return;
      if (child.exitCode === null) {
        try {
          child.kill();
        } catch {
          /* already gone */
        }
      }
      tryCandidate(index + 1);
    };

    const probe = (): void => {
      if (booted) return;
      if (child.exitCode !== null) {
        // Died before binding — this candidate fails; try the next.
        failCandidate(`exited before binding (code=${child.exitCode})`);
        return;
      }
      if (fs.existsSync(sockPath)) {
        // Socket exists — probe get_state to confirm health + the typed
        // handshake (ok && protocol_version).
        const probeConn = createConnection(sockPath);
        let probed = false;
        probeConn.on("connect", () => {
          probeConn.write(JSON.stringify({ op: "get_state" }) + "\n");
        });
        probeConn.on("data", (d: Buffer) => {
          if (probed) return;
          probed = true;
          probeConn.destroy();
          // Contract 4: parse the JSON; require ok === true AND an exact
          // protocol_version match. Reject non-JSON bytes, error objects,
          // and stale binaries (the stale store binary answers ok:true but
          // lacks the version field — only this check catches it).
          let payload: any = null;
          try {
            payload = JSON.parse(d.toString().trim());
          } catch {
            /* junk — rejected below */
          }
          const handshakeOk =
            payload && payload.ok === true && payload.protocol_version === PROTOCOL_VERSION;
          if (!handshakeOk) {
            logError(process.cwd(), session.id, {
              code: "RUST_PROBE_REJECTED",
              message: `Rust candidate ${binary} failed the typed handshake (protocol_version)`,
              recovery: RecoveryHint.Retry,
              context: "startRustCore",
            });
            failCandidate("typed handshake failed");
            return;
          }
          booted = true;
          if (conductorCtx) {
            conductorCtx.ui.notify(`⚡ Rust core primary on ${sockPath}`, "info");
          }
        });
        probeConn.on("error", () => {
          if (probed || booted) return;
          probeConn.destroy();
          if (Date.now() < probeDeadline) {
            setTimeout(probe, 100);
          } else {
            // Fix A (contract 4): the probe-error deadline branch is no
            // longer an unguarded silent TS takeover — it fails THIS
            // candidate and the chain tries the next.
            failCandidate("probe connection error at deadline");
          }
        });
        return;
      }
      if (Date.now() < probeDeadline) {
        setTimeout(probe, 100);
      } else {
        failCandidate("socket did not appear within 3s");
      }
    };

    // Mid-run death detector: after a successful boot, an exit is VISIBLE
    // (notify), never a silent "TS takes over" — the fallback dies under
    // rust-primary (guidance 286). Pre-boot exits are handled by the probe
    // chain (failCandidate), never here.
    child.on("exit", (code, signal) => {
      (session as any).rustCore = undefined;
      // Bug 2 fix: clean up PID file on exit
      try {
        fs.unlinkSync(pidPath);
      } catch {
        /* already gone */
      }
      if (child.killed) {
        // Intentional kill (chain fail / startup timeout) — the chain is
        // already handling the next candidate.
        return;
      }
      if (!booted) return; // the probe chain handles pre-boot exits
      logError(process.cwd(), session.id, {
        code: "RUST_CORE_EXITED",
        message: `Rust core exited (code=${code ?? "?"}, signal=${signal ?? "none"})`,
        recovery: RecoveryHint.Retry,
        context: "startRustCore",
      });
      // Guidance 286: under rust-primary a mid-run exit is VISIBLE (notify),
      // never a silent "TS takes over" — the fallback dies.
      if ((session as any).rustActive === true) {
        if (conductorCtx) {
          conductorCtx.ui.notify(
            `⚠️ Rust core exited mid-run for ${session.id} (code=${code ?? "?"}) — the machine is down.`,
            "error",
          );
        }
        return;
      }
      // No double-swap: only take over if TS isn't already serving
      if (!(session as any).writeServer) {
        try {
          fs.unlinkSync(sockPath);
        } catch {
          /* stale socket may already be gone */
        }
        startTSServer();
      }
    });

    setTimeout(probe, 50);
  };

  tryCandidate(0);
  return true;
}

/**
 * Guidance 286: the rust-primary boot-failure handler — a HARD STOP with a
 * conductor-visible notify, never a silent TS takeover. Used by the
 * candidate chain when ALL candidates fail (expected presence, broken
 * machine). Missing-binary (expected absence) is Fix B's graceful+loud
 * path — NOT this handler.
 */
function rustBootFailed(session: TeamSession, why: string): void {
  logError(process.cwd(), session.id, {
    code: "RUST_BOOT_FAILED",
    message: `${why} — the machine is NOT running (no TS fallback under rust-primary)`, // prettier-ignore
    recovery: RecoveryHint.Retry,
    context: "startRustCore",
  });
  if (conductorCtx) {
    conductorCtx.ui.notify(
      `⚠️ Rust core failed to start for ${session.id}: ${why}. The session's Rust path is visibly down — fix the spawn, then resume.`,
      "error",
    );
  }
}

function startWriteServer(session: TeamSession): void {
  const rustActive = (session as any).rustActive === true;

  // Phase 3 rewiring: if rustActive, Rust owns the socket as primary.
  if (rustActive) {
    const tookOver = startRustCore(session, () => {
      startTSWriteServer(session);
    });
    // If startRustCore returned false (no binary), fall back immediately.
    // If true, Rust owns the socket — TS server starts only on Rust exit.
    if (!tookOver) {
      startTSWriteServer(session);
    } else {
      // Round 46/53: TS subscribes as conductor to receive Rust's
      // NotifyConductor/status pushes over the socket channel.
      connectConductorChannel(session);
    }
    return;
  }

  // Default: TS owns the socket (proven path, rustActive default OFF)
  startTSWriteServer(session);
}

/**
 * Round 46/53: conductor channel — TS extension connects to Rust's socket
 * as agent:"conductor", receives NotifyConductor/UpdateWhiteboardStatus/
 * WriteInbox pushes, and applies them to the TUI + whiteboard.
 */
/**
 * The boot mark's state/round — DERIVED from the session's real state,
 * never hardcoded (guidance 320): the existing mark's value if present
 * (the machine owns it once it exists — don't touch); else the legacy
 * state/consensus stores' last state + highest round (a DOCUMENTED one-time
 * transitional migration for pre-fix sessions); else a genuinely fresh
 * session is active/1 (its true state, not a fabricated default).
 */
function deriveMarkState(session: TeamSession): { state: string; round: number } {
  const markPath = path.join(session.whiteboardDir, "mark.jsonl");
  try {
    if (fs.existsSync(markPath)) {
      const lines = fs
        .readFileSync(markPath, "utf-8")
        .split("\n")
        .filter((l) => l.trim());
      const last = lines.length ? JSON.parse(lines[lines.length - 1]) : null;
      if (last && typeof last.state === "string" && typeof last.round === "number") {
        return { state: last.state, round: last.round };
      }
    }
  } catch {
    /* fall through to the legacy derivation */
  }
  // One-time transitional migration: derive from the legacy stores.
  let state = "active";
  let maxRound = 1;
  const stateJsonlPath = path.join(session.whiteboardDir, "state.jsonl");
  try {
    if (fs.existsSync(stateJsonlPath)) {
      for (const l of fs.readFileSync(stateJsonlPath, "utf-8").split("\n")) {
        try {
          const ev = JSON.parse(l);
          if (ev && ev.type === "state_transition" && typeof ev.to === "string") {
            state = ev.to;
          }
        } catch {
          /* skip */
        }
      }
    }
  } catch {
    /* active */
  }
  const consensusPath = path.join(session.whiteboardDir, "consensus.jsonl");
  try {
    if (fs.existsSync(consensusPath)) {
      for (const l of fs.readFileSync(consensusPath, "utf-8").split("\n")) {
        try {
          const ev = JSON.parse(l);
          if (ev && typeof ev.round === "number") {
            maxRound = Math.max(maxRound, ev.round);
          }
        } catch {
          /* skip */
        }
      }
    }
  } catch {
    /* round 1 */
  }
  return { state, round: maxRound };
}

/**
 * Write the boot mark if absent — called at EVERY session start/resume.
 * The machine fails loudly on a missing mark (guidance 286/320); this
 * ensures the mark exists before the machine boots.
 */
function ensureBootMark(session: TeamSession): void {
  const markPath = path.join(session.whiteboardDir, "mark.jsonl");
  if (!fs.existsSync(markPath)) {
    const derived = deriveMarkState(session);
    fs.writeFileSync(markPath, JSON.stringify(derived) + "\n");
  }
}

/**
 * Part 3 wiring: send a machine op over the conductor channel (the
 * extension's signal to the machine — user_responded/reopen/human_guidance
 * and the forwarded core ops under rust-primary).
 * Best-effort: a disconnected channel is surfaced by the connect/exit paths.
 */
function sendRustOp(session: TeamSession, op: Record<string, unknown>): void {
  const sock = (session as any).conductorChannel as Socket | undefined;
  if (sock && !sock.destroyed) {
    sock.write(JSON.stringify(op) + "\n");
  }
}

function connectConductorChannel(session: TeamSession): void {
  const sockPath = socketPath(session);
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;

  const connect = (): void => {
    const sock = createConnection(sockPath);
    (session as any).conductorChannel = sock;
    let buf = "";
    sock.on("connect", () => {
      sock.write(JSON.stringify({ op: "subscribe", agent: "conductor" }) + "\n");
      // Part 3 wiring: the machine's only durable boot state is the MARK.
      // On a resume of a COMPLETED session the machine boots Complete and
      // holds — the conductor's resume IS the reopen intent, so emit the
      // reopen signal once (the machine's Complete→Active arc).
      try {
        const markPath = path.join(session.whiteboardDir, "mark.jsonl");
        if (fs.existsSync(markPath)) {
          const lines = fs
            .readFileSync(markPath, "utf-8")
            .split("\n")
            .filter((l) => l.trim());
          const last = lines.length ? JSON.parse(lines[lines.length - 1]) : null;
          if (last && last.state === "complete") {
            sendRustOp(session, { op: "reopen" });
          }
        }
      } catch {
        /* corrupt/absent mark — the machine's boot handles it visibly */
      }
      // Round 110 fix (Gamma 176) + Part 3 wiring: durable state resync.
      // Guidance 383: under rust-primary the resync reads the MARK — the
      // machine's durable boot truth, the SAME source the machine boots from
      // (complete → complete; anything else → active). The audit's last
      // transition is a MID-SESSION record, stale across reloads (the machine
      // boots Active from the mark while the audit still shows the pre-reload
      // converged) — the wrong source for the boot state. The machine's
      // real-time transition pushes (the 363 fix) cover the mid-session
      // states; the mark covers the boot/reload. Under the TS-only path the
      // state.jsonl derivation stands.
      try {
        let lastTo: string | null = null;
        if ((session as any).rustActive === true) {
          const markPath = path.join(session.whiteboardDir, "mark.jsonl");
          if (fs.existsSync(markPath)) {
            const lines = fs
              .readFileSync(markPath, "utf-8")
              .split("\n")
              .filter((l) => l.trim());
            const last = lines.length ? JSON.parse(lines[lines.length - 1]) : null;
            if (last && typeof last.round === "number") {
              // The mark's round is the machine's round (the durable boot
              // truth — fsm.rs writes {state, round} at every transition);
              // surface it so the round display never derives from the
              // best-effort audit projection (the crash window: a death
              // between emit_audit and write_mark keeps the mark's round,
              // loses the audit's line).
              session.round = last.round;
            }
            if (last && typeof last.state === "string") {
              // The two-state boot: complete holds; anything else is active.
              lastTo = last.state === "complete" ? "complete" : "active";
            }
          }
        } else {
          const sjl = path.join(session.whiteboardDir, "state.jsonl");
          if (fs.existsSync(sjl)) {
            const lines = fs
              .readFileSync(sjl, "utf-8")
              .split("\n")
              .filter((l) => l.trim());
            for (const l of lines) {
              try {
                const ev = JSON.parse(l);
                if (ev && ev.type === "state_transition" && typeof ev.to === "string") {
                  lastTo = ev.to;
                }
              } catch {
                /* skip corrupt line */
              }
            }
          }
        }
        if (lastTo && lastTo !== session.state) {
          if ((session as any).rustActive === true) {
            // Guidance 383/416: under rust-primary the machine's typed state
            // IS the authority — apply it DIRECTLY. The TS transition table
            // must not gate the machine's state (it rejected the resync's
            // application — CONDUCTOR_RESYNC_REJECTED — leaving the state
            // stale and the tool gating following the stale state).
            session.state = lastTo as TeamState;
            applyStateToolRestrictions(lastTo);
            syncConfigState(session, lastTo);
            updateUiStatus(session, lastTo);
            updateWhiteboardStatus(session, lastTo);
          } else {
            try {
              setTeamState(session, lastTo as TeamState);
            } catch {
              // TS table may reject (e.g. stopped→active needs user action);
              // log for audit but don't crash the channel.
              logError(process.cwd(), session.id, {
                code: "CONDUCTOR_RESYNC_REJECTED",
                message: `Resync state ${session.state} → ${lastTo} rejected by TS transition table`,
                recovery: RecoveryHint.Correct,
                context: "conductor_channel_resync",
              });
            }
          }
        }
      } catch {
        /* best-effort resync */
      }
    });
    sock.on("data", (data: Buffer) => {
      buf += data.toString();
      let nl: number;
      while ((nl = buf.indexOf("\n")) !== -1) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        if (!line.trim()) continue;
        let msg: any;
        try {
          msg = JSON.parse(line);
        } catch {
          continue;
        }
        // Guidance 363: the machine's REAL-TIME state push — the typed
        // successor to the deleted "state:" prefix. The machine is the
        // authority: session.state applies DIRECTLY (no TS-table
        // validation — the resync could be REJECTED), the statusbar + the
        // tool gates track the machine, and the state-driven prompts fire.
        if (msg.op === OPS.STATE && typeof msg.to === "string") {
          const prevState = session.state;
          session.state = msg.to as TeamState;
          if (typeof msg.round === "number") {
            // The transition pushes carry the machine's round (the 363 fix);
            // apply it — the round display reads the durable/real-time source,
            // never the best-effort audit projection.
            session.round = msg.round;
          }
          applyStateToolRestrictions(msg.to);
          syncConfigState(session, msg.to);
          updateWhiteboardStatus(session, msg.to);
          // Guidance 486: the pushes drive the UI — the footer status + the
          // superseding toasts. The "state:" path is dead under rust-primary
          // (the machine emits OPS.STATE); without these the stale "Agents
          // are verifying" toast and the stale footer persist.
          updateUiStatus(session, msg.to);
          if (msg.to === "complete") {
            notifyDiscussionComplete(session);
          } else if (msg.to === "active" && prevState === "complete") {
            if (conductorCtx) {
              conductorCtx.ui.notify(
                `Team ${session.id}: Active — discussion resumed.`,
                "info",
              );
            }
          }
          continue;
        }
        if (msg.op === OPS.CONDUCTOR_NOTIFY) {
          const message = String(msg.message ?? "");
          // State directive (state:new_state) → apply; status: → status bar; else TUI notify
          if (message.startsWith("state:")) {
            const newState = message.slice("state:".length);
            // Round 132 (conductor 594): reopen-notify. Track the previous
            // state so a complete→active reset supersedes the stale
            // "Discussion complete!" toast with a resumed notice.
            const prevState = session.state;
            try {
              setTeamState(session, newState as TeamState);
              // Round 186 (conductor 911, Alpha 252): the tool-list layer —
              // complete removes team_vote, active re-enables it. Lives in
              // the state-apply handler so it tracks the machine's state.
              applyStateToolRestrictions(newState);
              // Round 121 (conductor 551): under Rust-primary, TS's
              // checkVerificationComplete never runs (Rust drives the
              // completion) — emit the superseding notify at the choke
              // point so the stale "Agents are verifying" toast is
              // replaced by "Discussion complete!".
              if (newState === "complete") {
                notifyDiscussionComplete(session);
              } else if (newState === "active" && prevState === "complete") {
                if (conductorCtx) {
                  conductorCtx.ui.notify(
                    `Team ${session.id}: Active — discussion resumed.`,
                    "info",
                  );
                }
              }
            } catch (e) {
              // Round 94 fix: log instead of silently swallowing — future
              // desyncs leave an audit trail.
              logError(process.cwd(), session.id, {
                code: "CONDUCTOR_STATE_APPLY_FAILED",
                message: `Failed to apply state ${newState}: ${String(e)}`,
                recovery: RecoveryHint.Correct,
                context: "conductor_notify",
              });
            }
            updateWhiteboardStatus(session, newState);
          } else if (message.startsWith("status:")) {
            // Round 94 fix: bare status messages were toasted and lost —
            // the status bar never updated (stuck at "verifying"). Route
            // status: prefixed messages to updateWhiteboardStatus.
            updateWhiteboardStatus(session, message.slice("status:".length));
          } else {
            // Round 174-178 (Alpha 210, Gamma 307): coalesce toasts —
            // 1s window + identical-message dedup (see coalescedToast).
            coalescedToast(message);
          }
        } else if (msg.op === OPS.INBOX_WRITE) {
          // Rust asked TS to deliver an inbox message
          writeInbox(session, msg.to, {
            from: "conductor",
            text: String(msg.message ?? ""),
            timestamp: new Date().toISOString(),
            read: false,
          });
        }
      }
    });
    // Round 53 follow-up: conductor channel must reconnect. The empty error
    // handler + missing close handler left the conductor permanently blind
    // after any disconnect. Mirror the opsConnection 5s reconnect pattern.
    const scheduleReconnect = (): void => {
      (session as any).conductorChannel = undefined;
      if (!reconnectTimer) {
        reconnectTimer = setTimeout(() => {
          reconnectTimer = null;
          connect();
        }, 5000);
      }
    };
    sock.on("error", scheduleReconnect);
    sock.on("close", scheduleReconnect);
  };

  connect();
}

/** The existing TS socket server (now the fallback path). */
function startTSWriteServer(session: TeamSession): void {
  const sockPath = socketPath(session);
  // Remove stale socket file if present
  try {
    fs.unlinkSync(sockPath);
  } catch {
    /* didn't exist */
  }

  // Track agent sockets for push notifications
  const agentSockets = new Map<string, Socket>();
  (session as any).agentSockets = agentSockets;

  const server = createServer((socket: Socket) => {
    let subscribedAgent: string | null = null;
    let buf = "";
    socket.on("data", (data: Buffer) => {
      buf += data.toString();
      let nl: number;
      while ((nl = buf.indexOf("\n")) !== -1) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        try {
          const msg = JSON.parse(line);
          if (msg.op === OPS.SUBSCRIBE) {
            // Phase 2: reject duplicate subscriptions (first-subscriber-wins)
            if (agentSockets.has(msg.agent)) {
              socket.write(
                JSON.stringify({
                  ok: false,
                  code: "AGENT_ALREADY_SUBSCRIBED",
                  message: `Agent '${msg.agent}' already has an active subscription`,
                }) + "\n",
              );
              return;
            }
            subscribedAgent = msg.agent;
            agentSockets.set(msg.agent, socket);
            socket.write(JSON.stringify({ ok: true }) + "\n");
          } else if (msg.op === OPS.NOTIFY) {
            // Forward notification to target agent's subscribed socket
            const targetSock = agentSockets.get(msg.agent);
            if (targetSock && !targetSock.destroyed) {
              try {
                targetSock.write(
                  JSON.stringify({ op: "notify", type: msg.type || "inbox" }) +
                    "\n",
                );
              } catch {
                logError(process.cwd(), session.id, {
                  code: "NOTIFY_FORWARD_FAILED",
                  message: `Forward notification failed for ${msg.agent}`,
                  recovery: RecoveryHint.Retry,
                  context: "startWriteServer",
                  agent: msg.agent,
                });
              }
            }
            socket.write(JSON.stringify({ ok: true }) + "\n");
          } else if (msg.op === OPS.VOTE && msg.agent) {
            // Guidance 327/332/338: under rust-primary the machine is the
            // SOLE consensus engine — a vote the TS server ever sees (a
            // fallback leak) is FORWARDED to the machine, never recorded
            // into the TS duplicate store. The fallback is dead under
            // rust-primary, so this branch is the safety net, not the path.
            if ((session as any).rustActive === true) {
              sendRustOp(session, {
                op: "vote",
                agent: msg.agent,
                vote: msg.vote,
                reason: msg.reason ?? "",
              });
              socket.write(JSON.stringify({ ok: true }) + "\n");
            } else {
              recordVoteInternal(session, {
                agent: msg.agent,
                type: msg.vote,
                timestamp: Date.now(),
                reason: msg.reason,
              });
              notifyDashboard(session);
              socket.write(JSON.stringify({ ok: true }) + "\n");
            }
          } else if (msg.op === OPS.SUMMARY_VERIFY && msg.agent) {
            // Guidance 327: the same forwarding under rust-primary.
            if ((session as any).rustActive === true) {
              sendRustOp(session, {
                op: "summary_verify",
                agent: msg.agent,
                action: msg.action,
                comment: msg.comment ?? "",
              });
              socket.write(JSON.stringify({ ok: true }) + "\n");
            } else {
              handleSummaryVerify(session, msg, socket);
            }
          } else {
            handleWriteOp(session, msg)
              .then((result) => socket.write(JSON.stringify(result) + "\n"))
              .catch((e) =>
                socket.write(
                  JSON.stringify({ ok: false, error: e.message }) + "\n",
                ),
              );
          }
        } catch (e: unknown) {
          const msg = String(e);
          logError(process.cwd(), session.id, {
            code: "SOCKET_PARSE_ERROR",
            message: `Socket parse error: ${msg}`,
            recovery: RecoveryHint.Correct,
            context: "startWriteServer",
            agent: subscribedAgent || undefined,
          });
          socket.write(JSON.stringify({ ok: false, error: msg }) + "\n");
        }
      }
    });
    socket.on("error", () => {
      if (subscribedAgent) {
        logError(process.cwd(), session.id, {
          code: "SOCKET_ERROR",
          message: `Socket error for ${subscribedAgent}`,
          recovery: RecoveryHint.Retry,
          context: "startWriteServer",
          agent: subscribedAgent,
        });
        agentSockets.delete(subscribedAgent);
      }
    });
    socket.on("close", () => {
      if (subscribedAgent) {
        logError(process.cwd(), session.id, {
          code: "SOCKET_CLOSE",
          message: `Socket closed for ${subscribedAgent}`,
          recovery: RecoveryHint.Retry,
          context: "startWriteServer",
          agent: subscribedAgent,
        });
        agentSockets.delete(subscribedAgent);
      }
    });
  });
  server.listen(sockPath);
  (session as any).writeServer = server;
}

/** Push a notification to a specific agent via their persistent socket. */
export function notifyAgent(
  session: TeamSession,
  agentName: string,
  type: string,
): void {
  // Round 46/53: under rustActive, the notify must route through Rust's
  // parity-tested notify_channels registry (TS's agentSockets map is empty
  // because TS's server never started).
  if ((session as any).rustActive === true) {
    const sockPath = socketPath(session);
    const sock = createConnection(sockPath);
    sock.on("connect", () => {
      sock.write(
        JSON.stringify({ op: "notify", agent: agentName, type }) + "\n",
      );
    });
    sock.on("error", () => {
      /* Rust down — inbox poll fallback delivers */
    });
    // Connection is fire-and-forget; close after a short grace period
    setTimeout(() => { try { sock.destroy(); } catch { /* closed */ } }, 2000);
    return;
  }
  const agentSockets = (session as any).agentSockets as
    | Map<string, Socket>
    | undefined;
  const sock = agentSockets?.get(agentName);
  if (sock && !sock.destroyed) {
    try {
      sock.write(JSON.stringify({ op: "notify", type }) + "\n");
    } catch (err) {
      // Remove stale socket entry on write failure
      agentSockets?.delete(agentName);
      logError(process.cwd(), session.id, {
        code: "NOTIFY_FAILED",
        message: `Push notification failed for ${agentName}: ${String(err)}`,
        recovery: RecoveryHint.Retry,
        context: "notifyAgent",
        agent: agentName,
      });
    }
  } else {
    // Round 44: silent drop was invisible. Log it — the inbox poll
    // fallback (agent side) will still deliver, but the failure must
    // be observable, not FP-010 class.
    logError(process.cwd(), session.id, {
      code: "NOTIFY_NO_SOCKET",
      message: `No active socket for ${agentName} — inbox poll fallback will deliver`,
      recovery: RecoveryHint.Retry,
      context: "notifyAgent",
      agent: agentName,
    });
  }
}

/**
 * Handle summary_verify socket op (B1).
 * Resolves the round, appends structured verification block to summary-{round}.md,
 * sets fileAuthorMap, and calls checkVerificationComplete().
 */
function handleSummaryVerify(
  session: TeamSession,
  msg: any,
  socket: Socket,
): void {
  (async () => {
    try {
      // The round resolves via getCurrentRound (the machine's durable round
      // under rust-primary; the events derivation as the TS-only fallback).
      const events = readConsensusEvents(session);
      const lastConsensus = [...events]
        .reverse()
        .find((e) => e.type === "consensus_reached");
      if (!lastConsensus || lastConsensus.type !== "consensus_reached") {
        socket.write(
          JSON.stringify({
            ok: false,
            error:
              "No consensus reached yet. Wait for consensus before verifying.",
          }) + "\n",
        );
        return;
      }
      const round = getCurrentRound(session);

      const summaryFile = `summary-${round}.md`;
      const summaryPath = path.join(session.whiteboardDir, summaryFile);

      // N1: Verify the summary file exists before appending
      if (!fs.existsSync(summaryPath)) {
        socket.write(
          JSON.stringify({
            ok: false,
            error: `Summary file ${summaryFile} does not exist. Alpha must write the summary first.`,
          }) + "\n",
        );
        return;
      }

      // Append structured verification block — atomic appendFileSync (P0-2, POSIX-atomic for ≤PIPE_BUF)
      const comment = msg.comment ? `\n${msg.comment}` : "";
      const block = `\n\n### Verification: ${msg.agent} — ${msg.action.toUpperCase()}${comment}\n`;
      fs.appendFileSync(summaryPath, block);

      // M6: Set fileAuthorMap for watcher notifications
      fileAuthorMap.set(summaryPath, msg.agent);

      // B1: Call checkVerificationComplete synchronously
      checkVerificationComplete(session);

      socket.write(JSON.stringify({ ok: true }) + "\n");
    } catch (e: any) {
      socket.write(JSON.stringify({ ok: false, error: e.message }) + "\n");
    }
  })();
}

async function handleWriteOp(session: TeamSession, msg: any): Promise<object> {
  const target = path.join(session.whiteboardDir, msg.path || "whiteboard.md");
  // Path traversal protection
  if (!target.startsWith(session.whiteboardDir)) {
    return { ok: false, error: "Path outside session directory" };
  }
  // A2 (guidance 443): the raw input must be a non-empty string. The empty
  // write was a silent backdoor — it satisfied the nudge, was accepted (the
  // old guard checked the MERGED content, which never fails for the section
  // merge), and changed nothing (no watcher broadcast). Reject it visibly.
  if (typeof msg.content !== "string" || !msg.content.trim()) {
    return {
      ok: false,
      error: "content is required and must be a non-empty string",
    };
  }
  let content = msg.content;
  if (msg.op === OPS.WHITEBOARD_WRITE && msg.section) {
    const existing = fs.existsSync(target)
      ? fs.readFileSync(target, "utf-8")
      : "";
    content = applySectionInsert(existing, msg.section, msg.content);
  }
  // Inject author metadata for topic files written via team_topic_write
  // P0-6: Use anchor regex instead of includes() to avoid matching inside code blocks
  if (
    msg.op === OPS.TOPIC_WRITE &&
    msg.agent &&
    !/^\*\*Author\*\*:/m.test(content)
  ) {
    content = `**Author**: ${msg.agent}\n**Created**: ${new Date().toISOString()}\n\n${content}`;
  }
  // P0-7: Deterministic Links generation from replyTo parameter
  if (
    msg.op === OPS.TOPIC_WRITE &&
    typeof msg.replyTo === "string" &&
    msg.replyTo.length > 0
  ) {
    // Strip any agent-written **Links**: section (end-anchored, body-safe)
    content = content.replace(/\n\*\*Links\*\*:.*$/, "");
    // Validate replyTo target exists
    const linkTarget = msg.replyTo.startsWith("topics/")
      ? msg.replyTo
      : `topics/${msg.replyTo}`;
    const targetPath = path.join(session.whiteboardDir, linkTarget);
    if (!fs.existsSync(targetPath)) {
      return {
        ok: false,
        error: `replyTo target "${linkTarget}" does not exist.`,
      };
    }
    // Reject self-references
    if (path.basename(targetPath) === path.basename(msg.path)) {
      return {
        ok: false,
        error:
          "replyTo cannot reference the same file. Root topics should omit replyTo.",
      };
    }
    content = content.trimEnd() + `\n\n**Links**: [[${linkTarget}]]`;
  }
  await writeFileSerialized(target, content);
  if (msg.agent) fileAuthorMap.set(target, msg.agent);
  return { ok: true };
}

function applySectionInsert(
  current: string,
  section: string,
  content: string,
): string {
  const markers: Record<string, string> = {
    status: "## Status",
    topics: "## Topics",
    "open-questions": "## Open Questions",
    decisions: "## Decisions",
    contributions: "## Topics",
    vote: "## Convergence Points",
  };
  const marker = markers[section];
  if (!marker) return current + "\n\n" + content;

  if (section === "status") {
    return current.replace(/## Status:.*/, `## Status: ${content}`);
  }

  const startIdx = current.indexOf(marker);
  if (startIdx === -1) return current + "\n\n" + content;

  const nextSectionIdx = current.indexOf("\n## ", startIdx + marker.length);
  const insertIdx = nextSectionIdx === -1 ? current.length : nextSectionIdx;

  return (
    current.slice(0, insertIdx) +
    "\n" +
    content +
    "\n" +
    current.slice(insertIdx)
  );
}

// ── Helpers ────────────────────────────────────────────────

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function escapeQuotes(s: string): string {
  return s.replace(/'/g, "'\\''");
}

function readFile(session: TeamSession, relativePath: string): string {
  const absPath = path.join(session.whiteboardDir, relativePath);
  try {
    const stat = fs.statSync(absPath);
    if (!stat.isFile()) return "";
    return fs.readFileSync(absPath, "utf-8");
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "READ_FILE_FAILED",
      message: `Cannot read file ${relativePath}: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "readFile",
    });
    return "";
  }
}

function readFileRaw(absolutePath: string): string {
  try {
    return fs.readFileSync(absolutePath, "utf-8");
  } catch (err) {
    logError(process.cwd(), "conductor", {
      code: "READ_FILE_RAW_FAILED",
      message: `Cannot read file ${absolutePath}: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "readFileRaw",
    });
    return "";
  }
}

function getPaneId(
  _cwd: string,
  _sessionId: string,
  _agentName: string,
): string | null {
  // We can't easily get pane IDs after the fact without storing them.
  // For now, rely on the PID file that stored pane info.
  const pidFilePath = path.join(
    P.sessionDir(_cwd, _sessionId),
    `${_agentName.replace(/[^a-zA-Z0-9_-]/g, "_")}.pid`,
  );
  try {
    const content = fs.readFileSync(pidFilePath, "utf-8");
    const match = content.match(/pane:(.+)/);
    return match ? match[1].trim() : null;
  } catch {
    return null;
  }
}
