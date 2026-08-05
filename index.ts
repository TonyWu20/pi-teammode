/**
 * TeamMode Extension — Collaborative multi-agent discussion network.
 *
 * Dual-role: Same extension runs as BOTH conductor and teammate agent.
 * Role detected via PI_AGENT_NAME env var.
 *
 * Conductor commands:
 *   /team start <N> "<topic>"    — Launch N agents
 *   /team status                  — Show whiteboard + consensus
 *   /team inject "<message>"      — Inject human guidance
 *   /team stop                    — Stop team
 *   /team resume <id>             — Resume previous session
 *   /team list                    — List past sessions
 */

import * as fs from "node:fs";
import * as path from "node:path";
import { spawnSync } from "node:child_process";
import { createConnection } from "node:net";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { CONFIG_DIR_NAME, DynamicBorder } from "@earendil-works/pi-coding-agent";
import { Container, Input, Text } from "@earendil-works/pi-tui";
import { Type } from "typebox";
import * as P from "./paths.ts";
import { writeFileAtomic } from "./whiteboard.ts";
import type { TeamSession, TeamState } from "./types.ts";
import { RecoveryHint } from "./types.ts";
import { logError, classifyError } from "./errors.ts";

// Footer is now handled by starship-statusline extension

export default function (pi: ExtensionAPI) {
  // ── Role detection ───────────────────────────────────────
  const isAgent = !!process.env.PI_AGENT_NAME;
  const agentName = process.env.PI_AGENT_NAME || "conductor";
  const teamSessionId = process.env.PI_TEAM_SESSION;
  const agentRole = process.env.PI_TEAM_ROLE || "thinker";
  const teamTopic = process.env.PI_TEAM_TOPIC || "";
  const whiteboardDir = process.env.PI_TEAM_WHITEBOARD || "";

  // ── AGENT PATH ──────────────────────────────────────────
  if (isAgent && teamSessionId) {
    setupAgent(pi, agentName, teamSessionId, agentRole, teamTopic, whiteboardDir);
    return;
  }

  // ── CONDUCTOR PATH ──────────────────────────────────────
  setupConductor(pi);
}

// ═══════════════════════════════════════════════════════════
// AGENT MODE
// ═══════════════════════════════════════════════════════════

function setupAgent(
  pi: ExtensionAPI,
  agentName: string,
  sessionId: string,
  role: string,
  topic: string,
  whiteboardDir: string,
): void {
  // P0-1: Sub-agent isolation guard — sub-agents must not register team tools
  if (process.env.PI_IS_SUBAGENT === "true") {
    return;
  }
  let inboxPollInterval: ReturnType<typeof setInterval> | null = null;
  let sessionCtx: ExtensionContext | null = null;

  // ── Socket helper for coordinator communication ─────
  const sockPath = path.join(whiteboardDir, "write.sock");

  // Option C (Round 44): ONE persistent authenticated connection carries
  // BOTH ops and push notifications. Serialized per-agent (one op at a time)
  // — no correlation ids needed on the wire; the data handler routes by shape:
  //   {op:"notify"} → inbox push
  //   otherwise      → response to the pending op
  let opsConnection: ReturnType<typeof createConnection> | null = null;
  let opsReconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let opsBuf = "";
  // FIFO queue: serializes ops per-agent without dropping concurrent calls.
  type PendingOp = {
    resolve: (v: any) => void;
    reject: (e: any) => void;
    timeout: ReturnType<typeof setTimeout>;
    signal?: AbortSignal;
    onAbort?: () => void;
  };
  let pendingOps: PendingOp[] = [];

  function clearPendingOps(err: Error): void {
    const queue = pendingOps;
    pendingOps = [];
    for (const p of queue) {
      clearTimeout(p.timeout);
      if (p.signal && p.onAbort) p.signal.removeEventListener("abort", p.onAbort);
      p.reject(err);
    }
  }

  function ensureOpsConnection(): void {
    if (opsConnection && !opsConnection.destroyed) return;
    const sock = createConnection(sockPath);
    opsConnection = sock;
    opsBuf = "";
    sock.on("connect", () => {
      // Subscribe once — identity is bound to this persistent connection.
      // A1 fix: only this authenticated connection can act as the agent.
      sock.write(JSON.stringify({ op: "subscribe", agent: agentName }) + "\n");
    });
    sock.on("data", (data: Buffer) => {
      opsBuf += data.toString();
      let nl: number;
      while ((nl = opsBuf.indexOf("\n")) !== -1) {
        const line = opsBuf.slice(0, nl);
        opsBuf = opsBuf.slice(nl + 1);
        if (!line.trim()) continue;
        let msg: any;
        try {
          msg = JSON.parse(line);
        } catch (err) {
          logError(process.cwd(), sessionId, {
            code: "SOCKET_PARSE_FAILED",
            message: `Unparseable socket data: ${String(data).slice(0, 100)}`,
            recovery: RecoveryHint.Correct,
            context: "ensureOpsConnection",
            agent: agentName,
          });
          continue;
        }
        if (msg.op === "notify") {
          deliverInbox("⚡socket");
        } else {
          const p = pendingOps.shift();
          if (p) {
            clearTimeout(p.timeout);
            if (p.signal && p.onAbort) p.signal.removeEventListener("abort", p.onAbort);
            // Round 155/156 (conductor 697/709): the false-success bug. The
            // server's {ok:false} responses were resolved as success — every
            // tool reported victory while the server recorded nothing. Reject
            // on ok:false so tools surface the server's truth (one-tool,
            // one-usage, end-to-end).
            if (msg && msg.ok === false) {
              p.reject(new Error(msg.message || msg.code || "server error"));
            } else {
              p.resolve(msg);
            }
          }
        }
      }
    });
    const reconnect = () => {
      opsConnection = null;
      // In-flight + queued ops fail visibly (retryable) on disconnect
      clearPendingOps(new Error("coordinator socket closed"));
      if (!opsReconnectTimer) {
        opsReconnectTimer = setTimeout(() => {
          opsReconnectTimer = null;
          ensureOpsConnection();
        }, 5000);
      }
    };
    sock.on("error", reconnect);
    sock.on("close", reconnect);
  }

  function socketRequest(
    msg: object,
    signal?: AbortSignal,
  ): Promise<any> {
    ensureOpsConnection();
    return new Promise((resolve, reject) => {
      let onAbort: (() => void) | undefined;
      const timeout = setTimeout(() => {
        const idx = pendingOps.findIndex((p) => p.timeout === timeout);
        if (idx !== -1) {
          pendingOps.splice(idx, 1);
          if (signal && onAbort) signal.removeEventListener("abort", onAbort);
          reject(new Error("coordinator timeout"));
        }
      }, 5000);
      if (signal) {
        onAbort = () => {
          const idx = pendingOps.findIndex((p) => p.timeout === timeout);
          if (idx !== -1) {
            pendingOps.splice(idx, 1);
            clearTimeout(timeout);
            reject(new Error("aborted"));
          }
        };
        signal.addEventListener("abort", onAbort);
      }
      pendingOps.push({ resolve, reject, timeout, signal, onAbort });
      const sock = opsConnection;
      if (!sock || sock.destroyed) {
        clearPendingOps(new Error("coordinator socket not connected"));
        return;
      }
      sock.write(JSON.stringify(msg) + "\n");
    });
  }

  function isSessionPath(p: string): boolean {
    return p.startsWith(whiteboardDir);
  }

  // ── Inbox delivery (shared by poll timer and socket notify) ─
  // Round 44: the ops connection (ensureOpsConnection) carries both ops and
  // notify pushes. The poll interval below is the delivery safety net.

  function deliverInbox(source: string = "unknown"): void {
    // Phase 0 item #6: stale sessionCtx guard — re-acquire if needed
    if (!sessionCtx) {
      // Try to re-acquire via pi if available (session lifecycle may have replaced ctx)
      try {
        const ctx = (pi as any).getActiveContext?.();
        if (ctx) sessionCtx = ctx;
      } catch { /* re-acquire not supported */ }
      if (!sessionCtx) return;
    }
    try {
      const ip = P.inboxPath(process.cwd(), sessionId, agentName);
      if (!fs.existsSync(ip)) return;
      let all: any[];
      try {
        all = JSON.parse(fs.readFileSync(ip, "utf-8"));
      } catch {
        // FP-010: corrupt/empty inbox (partial write from raw writeFileSync)
        logError(process.cwd(), sessionId, {
          code: "INBOX_CORRUPT",
          message: `Skipping corrupt inbox file: ${ip}`,
          recovery: RecoveryHint.Correct,
          context: "deliverInbox",
          agent: agentName,
        });
        return;
      }
      const unread = all.filter((m: any) => !m.read);
      if (unread.length === 0) return;
      // Mark as delivered so they aren't re-shown on resume or next cycle
      for (const m of unread) m.read = true;
      // P0-9: Catch write failure and revert mark-read to prevent message loss
      try {
        writeFileAtomic(ip, JSON.stringify(all, null, 2));
      } catch (err) {
        logError(process.cwd(), sessionId, {
          code: "INBOX_WRITE_FAILED",
          message: `deliverInbox write failed, reverting mark-read: ${String(err)}`,
          recovery: RecoveryHint.Retry,
          context: "deliverInbox",
          agent: agentName,
        });
        for (const m of unread) m.read = false;
        return;
      }
      const summary = unread.map((m: any) => `[${m.from}]: ${m.text}`).join("\n");
      pi.sendUserMessage(`📬 ${unread.length} new team message(s) [${source}]:\n${summary}\n\nRead the whiteboard and respond.`, { deliverAs: "followUp" });
    } catch (err) {
      logError(process.cwd(), sessionId, {
        code: "INBOX_DELIVER_FAILED",
        message: `deliverInbox failed: ${String(err)}`,
        recovery: RecoveryHint.Retry,
        context: "deliverInbox",
        agent: agentName,
      });
    }
  }

  // ── Agent tools ──────────────────────────────────────
  pi.registerTool({
    name: "write_inbox",
    label: "Write Inbox",
    description: "Send a coordination message to a teammate. For analysis, write to the whiteboard.",
    promptSnippet: "write_inbox(to: string, text: string) — Send a coordination message to a teammate.",
    parameters: Type.Object({
      to: Type.String({ description: "Agent name (Alpha, Beta, Gamma, etc.)" }),
      text: Type.String({ description: "Message" }),
    }),
    async execute(_id, params) {
      // Guidance 499: the empty payload is a meaningless action (or a
      // nudge-satisfying backdoor) — reject it visibly.
      if (!params.text || !params.text.trim()) {
        return {
          content: [{ type: "text", text: "text is required and must be a non-empty string" }],
          details: {},
          isError: true,
        };
      }
      const ip = P.inboxPath(process.cwd(), sessionId, params.to);
      const dir = path.dirname(ip);
      if (!fs.existsSync(dir)) fs.mkdirSync(dir, { recursive: true });
      let msgs: any[] = [];
      if (fs.existsSync(ip)) { try { msgs = JSON.parse(fs.readFileSync(ip, "utf-8")); } catch { /* new inbox, start fresh */ } }
      msgs.push({ from: agentName, text: params.text, timestamp: new Date().toISOString(), read: false });
      writeFileAtomic(ip, JSON.stringify(msgs, null, 2));
      // Notify target agent via socket push (fire-and-forget)
      socketRequest({ op: "notify", agent: params.to, type: "inbox" }).catch(() => {});
      // Mark sender's own inbox as read — canonical acknowledgment
      try {
        const myIp = P.inboxPath(process.cwd(), sessionId, agentName);
        if (fs.existsSync(myIp)) {
          const myMsgs = JSON.parse(fs.readFileSync(myIp, "utf-8"));
          let changed = false;
          for (const m of myMsgs) { if (!m.read) { m.read = true; changed = true; } }
          if (changed) writeFileAtomic(myIp, JSON.stringify(myMsgs, null, 2));
        }
      } catch { /* best-effort */ }
      return { content: [{ type: "text", text: `Sent to ${params.to}.` }], details: {} };
    },
  });

  pi.registerTool({
    name: "read_inbox",
    label: "Read Inbox",
    description: "Check your inbox for messages from teammates.",
    promptSnippet: "read_inbox(mark_read?: boolean) — Check your inbox for messages from teammates.",
    parameters: Type.Object({
      mark_read: Type.Optional(Type.Boolean({ description: "Mark as read", default: true })),
    }),
    async execute(_id, params) {
      const ip = P.inboxPath(process.cwd(), sessionId, agentName);
      if (!fs.existsSync(ip)) return { content: [{ type: "text", text: "Inbox empty." }], details: {} };
      let msgs: any[] = [];
      try { msgs = JSON.parse(fs.readFileSync(ip, "utf-8")); } catch { /* empty inbox, start fresh */ }
      const unread = msgs.filter((m: any) => !m.read);
      if (params.mark_read !== false) {
        for (const m of msgs) m.read = true;
        writeFileAtomic(ip, JSON.stringify(msgs, null, 2));
      }
      if (msgs.length === 0) return { content: [{ type: "text", text: "Inbox empty." }], details: {} };
      const text = msgs.map((m: any, i: number) =>
        `${i + 1}. [${m.read ? "✓" : "●"}] ${m.from}: ${m.text}`
      ).join("\n\n");
      return { content: [{ type: "text", text: `📬 ${msgs.length} msg, ${unread.length} unread:\n\n${text}` }], details: {} };
    },
  });

  pi.registerTool({
    name: "broadcast_message",
    label: "Broadcast",
    description: "Send a message to all other teammates.",
    promptSnippet: "broadcast_message(text: string) — Send a message to all other teammates.",
    parameters: Type.Object({ text: Type.String({ description: "Message" }) }),
    async execute(_id, params) {
      // Guidance 499: the empty broadcast is meaningless — reject it visibly.
      if (!params.text || !params.text.trim()) {
        return {
          content: [{ type: "text", text: "text is required and must be a non-empty string" }],
          details: {},
          isError: true,
        };
      }
      const cfgPath = P.configPath(process.cwd(), sessionId);
      if (!fs.existsSync(cfgPath)) return { content: [{ type: "text", text: "Config not found." }], details: {} };
      const config = JSON.parse(fs.readFileSync(cfgPath, "utf-8"));
      let sent = 0;
      for (const agent of config.agents || []) {
        if (agent.name === agentName) continue;
        const ip = P.inboxPath(process.cwd(), sessionId, agent.name);
        if (!fs.existsSync(path.dirname(ip))) fs.mkdirSync(path.dirname(ip), { recursive: true });
        let msgs: any[] = [];
        if (fs.existsSync(ip)) { try { msgs = JSON.parse(fs.readFileSync(ip, "utf-8")); } catch { /* new inbox */ } }
        msgs.push({ from: agentName, text: params.text, timestamp: new Date().toISOString(), read: false });
        writeFileAtomic(ip, JSON.stringify(msgs, null, 2));
        sent++;
      }
      return { content: [{ type: "text", text: `Broadcast to ${sent} teammate(s).` }], details: {} };
    },
  });

  // ── Whiteboard write tool (routes through coordinator) ─
  pi.registerTool({
    name: "team_whiteboard_write",
    label: "Whiteboard Write",
    description:
      "Write to a specific section of the team whiteboard. Use for status updates, topic listings, open questions, decisions, votes, and contributions. NEVER use the built-in write or edit tools for whiteboard.md.",
    promptSnippet: "team_whiteboard_write(section: string, content: string) — Write to a whiteboard section.",
    parameters: Type.Object({
      section: Type.Union([
        Type.Literal("status"),
        Type.Literal("topics"),
        Type.Literal("open-questions"),
        Type.Literal("decisions"),
        Type.Literal("contributions"),
        Type.Literal("vote"),
      ]),
      content: Type.String({
        description: "Content to insert into the section",
      }),
    }),
    async execute(_id: string, params: any, signal?: AbortSignal) {
      try {
        await socketRequest(
          {
            op: "whiteboard_write",
            section: params.section,
            content: params.content,
            agent: agentName,
          },
          signal,
        );
        return {
          content: [
            {
              type: "text",
              text: `Written to whiteboard section: ${params.section}`,
            },
          ],
          details: {},
        };
      } catch (e: any) {
        return {
          content: [
            {
              type: "text",
              text: `Write failed: ${e.message}. Retry.`,
            },
          ],
          details: {},
          isError: true,
        };
      }
    },
  });

  pi.registerTool({
    name: "team_topic_write",
    label: "Topic Write",
    description:
      "Write a new discussion topic file or update an existing one in topics/. Use for all substantive contributions. NEVER use the built-in write or edit tools for files under topics/.",
    promptSnippet: "team_topic_write(path: string, content: string, replyTo?: string) — Write a topic file under topics/.",
    parameters: Type.Object({
      path: Type.String({
        description:
          "Relative path within topics/ (e.g., '007-analysis.md')",
      }),
      content: Type.String({
        description: "Full markdown content of the topic file",
      }),
      // P0-7: Deterministic link management — agent sets replyTo, server generates Links
      replyTo: Type.Optional(Type.String({
        description: "Optional parent topic path (e.g., '001-analysis.md' or 'topics/001-analysis.md')",
      })),
    }),
    async execute(_id: string, params: any, signal?: AbortSignal) {
      try {
        await socketRequest(
          {
            op: "topic_write",
            path: `topics/${params.path}`,
            content: params.content,
            replyTo: params.replyTo,
            agent: agentName,
          },
          signal,
        );
        return {
          content: [{ type: "text", text: `Written: ${params.path}` }],
          details: {},
        };
      } catch (e: any) {
        return {
          content: [
            {
              type: "text",
              text: `Write failed: ${e.message}`,
            },
          ],
          details: {},
          isError: true,
        };
      }
    },
  });

  pi.registerTool({
    name: "team_vote",
    label: "Team Vote",
    description: "Cast a structured vote on the current round's convergence.",
    promptSnippet: "team_vote(vote: 'converged'|'needs_discussion', reason: string) — Cast a structured vote.",
    parameters: Type.Object({
      vote: Type.Union([
        Type.Literal("converged"),
        Type.Literal("needs_discussion"),
      ]),
      reason: Type.String({ description: "Reason for the vote" }),
    }),
    async execute(_id, params, signal) {
      try {
        await socketRequest({
          op: "vote",
          agent: agentName,
          vote: params.vote,
          reason: params.reason,
        }, signal);
        return {
          content: [{ type: "text", text: `Vote cast: ${params.vote}` }],
          details: {},
        };
      } catch (e: any) {
        return {
          content: [{ type: "text", text: `Vote failed: ${e.message}. Retry.` }],
          details: {},
          isError: true,
        };
      }
    },
  });

  pi.registerTool({
    name: "team_ack_final_call",
    label: "Ack Final Call",
    description:
      "Acknowledge the FINAL_CALL for the current round. Reply 'ok' to confirm consensus, or 'needs_discussion' to dissent (voids the round and reopens discussion). Consensus claims only when ALL agents ack ok.",
    promptSnippet: "team_ack_final_call(ack: 'ok'|'needs_discussion', comment?: string) — Reply to the FINAL_CALL (REQUIRED).",
    parameters: Type.Object({
      ack: Type.Union([
        Type.Literal("ok"),
        Type.Literal("needs_discussion"),
      ]),
      comment: Type.Optional(Type.String({ description: "Optional comment" })),
    }),
    async execute(_id, params, signal) {
      try {
        await socketRequest({
          op: "final_call_ack",
          agent: agentName,
          ack: params.ack,
          comment: params.comment || "",
        }, signal);
        return {
          content: [{ type: "text", text: `FINAL_CALL acknowledged: ${params.ack}` }],
          details: {},
        };
      } catch (e: any) {
        return {
          content: [{ type: "text", text: `Ack failed: ${e.message}. Retry.` }],
          details: {},
          isError: true,
        };
      }
    },
  });

  pi.registerTool({
    name: "team_silent",
    label: "Team Silent",
    description: "Signal that you have no further contributions. Only available in waiting states (converged, summarizing, executing, complete). Blocked in active and verifying states.",
    promptSnippet: "team_silent() — Signal that you have no further contributions.",
    parameters: Type.Object({}),
    async execute(_id, _params) {
      const cfg = readConfig();
      if (cfg && (cfg.state === "active" || cfg.state === "verifying")) {
        return {
          content: [{ type: "text", text: `team_silent is not available during "${cfg.state}" state. Use team_vote to cast your vote${cfg.state === "verifying" ? ", or team_summary_verify to verify the summary" : ""}.` }],
          details: {},
          isError: true,
        };
      }
      return {
        content: [{ type: "text", text: "Acknowledged. You will not be nudged until new team messages arrive." }],
        details: {},
      };
    },
  });

  pi.registerTool({
    name: "team_summary_verify",
    label: "Summary Verify",
    description:
      "Append your verification verdict to a consensus summary during the verification phase. " +
      "Use action 'approved' if the summary is accurate and complete, " +
      "or 'revision_needed' if changes are required. Include an optional " +
      "comment explaining your reasoning.",
    promptSnippet: "team_summary_verify(action: 'approved'|'revision_needed', comment?: string) — Record your verdict on the consensus summary.",
    parameters: Type.Object({
      action: Type.Union([
        Type.Literal("approved"),
        Type.Literal("revision_needed"),
      ]),
      comment: Type.Optional(Type.String({ description: "Optional comment explaining your verdict" })),
    }),
    async execute(_id: string, params: any, signal?: AbortSignal) {
      try {
        await socketRequest(
          {
            op: "summary_verify",
            agent: agentName,
            action: params.action,
            comment: params.comment || "",
          },
          signal,
        );
        return {
          content: [
            {
              type: "text",
              text: `Verification recorded: ${params.action}${params.comment ? ` — ${params.comment}` : ""}`,
            },
          ],
          details: {},
        };
      } catch (e: any) {
        return {
          content: [
            {
              type: "text",
              text: `Verification failed: ${e.message}. Retry.`,
            },
          ],
          details: {},
          isError: true,
        };
      }
    },
  });

  pi.registerTool({
    name: "team_summary_write",
    label: "Summary Write",
    description:
      "Write or update the consensus summary file (summary-{round}.md) in the session directory. " +
      "Use this to write the summary after consensus, or to revise it after revision_needed verdicts.",
    promptSnippet: "team_summary_write(path: string, content: string) — Write the consensus summary file under the session directory.",
    parameters: Type.Object({
      path: Type.String({
        description: "Relative path under the session directory (e.g. 'summary-1.md' or 'topics/007-analysis.md')",
      }),
      content: Type.String({ description: "Full markdown content of the summary" }),
    }),
    async execute(_id: string, params: any) {
      // Guidance 499: the empty summary is meaningless — reject it visibly.
      if (!params.content || !params.content.trim()) {
        return {
          content: [{ type: "text", text: "content is required and must be a non-empty string" }],
          details: {},
          isError: true,
        };
      }
      // Path restriction: must resolve under the session directory (Gap 2 fix).
      const sessionDir = whiteboardDir;
      const resolved = path.resolve(sessionDir, params.path || "");
      if (!resolved.startsWith(sessionDir + path.sep) && resolved !== sessionDir) {
        return {
          content: [{ type: "text", text: `Write failed: path must be under the session directory.` }],
          details: {},
          isError: true,
        };
      }
      try {
        fs.mkdirSync(path.dirname(resolved), { recursive: true });
        writeFileAtomic(resolved, params.content);
        return {
          content: [{ type: "text", text: `Summary written to ${params.path}` }],
          details: {},
        };
      } catch (e: any) {
        return {
          content: [{ type: "text", text: `Write failed: ${e.message}` }],
          details: {},
          isError: true,
        };
      }
    },
  });

  // ── Tool interceptor whitelist ───────────────────────────
  //     Session paths: block write/edit, route through team tools.
  //     Project paths: default-deny for non-implementers, bash whitelist.

  /** Read cached config (only re-reads on file change). */
  let _cachedConfig: any = null;
  let _cachedConfigMtime = 0;
  function readConfig(): any {
    try {
      const configPath = path.join(whiteboardDir, "config.json");
      if (!fs.existsSync(configPath)) return null;
      const stat = fs.statSync(configPath);
      if (stat.mtimeMs === _cachedConfigMtime && _cachedConfig) return _cachedConfig;
      _cachedConfig = JSON.parse(fs.readFileSync(configPath, "utf-8"));
      _cachedConfigMtime = stat.mtimeMs;
      return _cachedConfig;
    } catch { return null; }
  }

  function isImplementer(): boolean {
    const config = readConfig();
    if (!config) return false;
    return config.state === "executing" && config.designatedImplementer === agentName;
  }

  // ── Bash whitelist ────────────────────────────────────
  const ALLOWED_COMMANDS = new Set([
    "ls", "cat", "head", "tail", "wc", "sort", "uniq", "file", "stat", "tree",
    "du", "df", "rg", "grep", "fd", "find", "echo", "printf",
    "which", "whereis", "type", "command", "dirname", "basename", "realpath", "readlink",
    "date", "env", "printenv", "pwd", "whoami", "uname", "hostname",
    "cut", "tr", "column", "paste", "join", "comm", "diff", "cmp",
    "true", "false", "test", "[", "git",
  ]);

  const ALWAYS_BLOCKED = new Set([
    "python", "python3", "node", "ruby", "perl", "php", "sh", "bash", "zsh", "dash",
    "pip", "pip3", "npm", "npx", "yarn", "pnpm", "bun", "cargo", "go", "gem", "cpan", "composer",
    "cp", "mv", "rm", "mkdir", "rmdir", "touch", "chmod", "chown", "chgrp", "ln",
    "vi", "vim", "nvim", "nano", "emacs", "code", "sed", "awk", "tee", "dd",
    "curl", "wget", "nc", "telnet", "ssh", "scp", "rsync",
    "make", "cmake", "ninja", "meson", "gcc", "g++", "clang", "rustc", "xargs",
  ]);

  const GIT_READONLY = new Set([
    "log", "diff", "show", "status", "blame", "branch", "tag", "stash", "remote",
  ]);

  const REDIRECT_CHARS = [">", ">>", "<<", "<>", ">&", "|<"];
  const COMMAND_SEPARATORS = ["&&", "||", "|", ";", "&"];

  function checkBashWhitelist(cmd: string): { allowed: boolean; reason?: string } {
    // Scan for redirects
    for (const rc of REDIRECT_CHARS) {
      if (cmd.includes(rc)) {
        return { allowed: false, reason: `Redirect operator "${rc}" is blocked for non-implementers.` };
      }
    }

    // Split on command separators to isolate each segment
    const segments = splitCommands(cmd);
    for (const seg of segments) {
      const trimmed = seg.trim();
      if (!trimmed) continue;
      const firstWord = extractFirstWord(trimmed);
      if (!firstWord) continue;

      // Always-blocked check
      if (ALWAYS_BLOCKED.has(firstWord)) {
        return { allowed: false, reason: `Command "${firstWord}" is blocked for non-implementers.` };
      }

      // Allowed check
      if (!ALLOWED_COMMANDS.has(firstWord)) {
        return { allowed: false, reason: `Command "${firstWord}" is not on the allowlist for non-implementers.` };
      }

      // Special checks for specific commands
      if (firstWord === "git") {
        const subcmd = extractFirstWord(trimmed.slice(firstWord.length).trim());
        if (subcmd && !GIT_READONLY.has(subcmd)) {
          return { allowed: false, reason: `Git subcommand "${subcmd}" is not read-only. Allowed: ${[...GIT_READONLY].join(", ")}.` };
        }
      }
      if (firstWord === "fd" && /\s-[a-zA-Z]*[xX]/.test(" " + trimmed)) {
        return { allowed: false, reason: "fd with -x/-X (execute) is blocked for non-implementers." };
      }
      if (firstWord === "find" && /\s-(?:exec|execdir|ok)\b/.test(" " + trimmed)) {
        return { allowed: false, reason: "find with -exec/-execdir/-ok is blocked for non-implementers." };
      }
      if (firstWord === "diff" && /\s--output\b/.test(" " + trimmed)) {
        return { allowed: false, reason: "diff with --output is blocked for non-implementers." };
      }
      if ((firstWord === "sed" || firstWord === "awk") && /\s-i\b/.test(" " + trimmed)) {
        return { allowed: false, reason: `${firstWord} -i (in-place) is blocked for non-implementers.` };
      }
      if (/\s--in-place\b/.test(" " + trimmed) || /\s--replace\b/.test(" " + trimmed)) {
        return { allowed: false, reason: "Dangerous flags (--in-place, --replace) detected." };
      }
    }
    return { allowed: true };
  }

  /** Split a command string on separators, respecting single and double quotes. */
  function splitCommands(cmd: string): string[] {
    const segments: string[] = [];
    let current = "";
    let inSingle = false;
    let inDouble = false;
    for (let i = 0; i < cmd.length; i++) {
      const ch = cmd[i];
      if (inSingle) {
        current += ch;
        if (ch === "'") inSingle = false;
      } else if (inDouble) {
        current += ch;
        if (ch === '"') inDouble = false;
      } else if (ch === "'" && (i === 0 || cmd[i - 1] !== "\\")) {
        inSingle = true;
        current += ch;
      } else if (ch === '"' && (i === 0 || cmd[i - 1] !== "\\")) {
        inDouble = true;
        current += ch;
      } else {
        let foundSep = false;
        for (const sep of COMMAND_SEPARATORS) {
          if (cmd.slice(i, i + sep.length) === sep) {
            segments.push(current);
            current = "";
            i += sep.length - 1;
            foundSep = true;
            break;
          }
        }
        if (!foundSep) current += ch;
      }
    }
    if (current) segments.push(current);
    return segments;
  }

  /** Extract the first word from a command segment (handles command -v, which, etc.). */
  function extractFirstWord(seg: string): string {
    const trimmed = seg.trim();
    const parts = trimmed.split(/\s+/);
    // Discovery commands: the real command is the first word, not its argument
    if ((parts[0] === "command" || parts[0] === "which" || parts[0] === "whereis" || parts[0] === "type") && parts.length > 1) {
      return parts[0];
    }
    return parts[0] || "";
  }

  pi.on("tool_call", async (event: any, _ctx: any) => {
    const targetPath = event.input?.path || "";

    // ── write / edit ────────────────────────────────────
    if (event.toolName === "write" || event.toolName === "edit") {
      // Session path: block — use team tools instead
      if (isSessionPath(targetPath)) {
        // Round 96 fix: removed the I2 carve-out (raw write on summary for Alpha).
        // Agents now have team_summary_write for summaries.
        return {
          block: true,
          reason: `Use team_whiteboard_write (whiteboard.md), team_topic_write (topics/), team_summary_write (summary-N.md), or team_summary_verify (verdicts) instead of ${event.toolName}. These ensure serialized, race-free writes.`,
        };
      }
      // Project path: only implementer can write
      if (!isImplementer()) {
        const config = readConfig();
        if (config?.state === "executing") {
          return {
            block: true,
            reason: `Only ${config.designatedImplementer} can edit project files during execution. Use team_whiteboard_write, team_topic_write, team_summary_write, or team_summary_verify for discussion.`,
          };
        } else {
          return {
            block: true,
            reason: `Project file edits require consensus and \`/team execute <agent>\` authorization. Use team_whiteboard_write, team_topic_write, team_summary_write, or team_summary_verify for discussion.`,
          };
        }
      }
      return;
    }

    // ── bash ────────────────────────────────────────────
    if (event.toolName === "bash") {
      // Session path: block bash writes
      if (isSessionPath(targetPath)) {
        return {
          block: true,
          reason: "Do not use bash to write session files. Use team_whiteboard_write, team_topic_write, team_summary_write, or team_summary_verify.",
        };
      }
      // Project path: whitelist for non-implementers
      if (!isImplementer()) {
        const cmd = event.input?.command || "";
        const result = checkBashWhitelist(cmd);
        if (!result.allowed) {
          return { block: true, reason: result.reason! };
        }
      }
    }
  });

  // ── Lifecycle ────────────────────────────────────────
  pi.on("session_start", (_event, ctx) => {
    sessionCtx = ctx;
    ctx.ui.setStatus("teammode", ctx.ui.theme.fg("accent", `[${agentName} · ${role}]`));
    try { if ((ctx.ui as any).setTitle) (ctx.ui as any).setTitle(`${sessionId}: ${agentName}`); } catch { /* setTitle is optional */ }

    // Set steering/followup to "all" so stacked inbox messages deliver at once
    try {
      const settingsPath = path.join(process.cwd(), ".pi", "settings.json");
      let settings: any = {};
      if (fs.existsSync(settingsPath)) {
        try { settings = JSON.parse(fs.readFileSync(settingsPath, "utf-8")); } catch {}
      }
      settings.followUpMode = "all";
      settings.steeringMode = "all";
      writeFileAtomic(settingsPath, JSON.stringify(settings, null, 2));
    } catch { /* best-effort settings */ }

    // Persistent socket for ops + push notifications (inbox delivery)
    ensureOpsConnection();
    // Poll safety net (Round 44): guarantees inbox delivery even if socket
    // pushes are missed (e.g., agent connected after the push, socket died).
    if (!inboxPollInterval) {
      inboxPollInterval = setInterval(() => deliverInbox("poll"), 5000);
    }
  });

  function buildNudgeMessage(state?: string): string {
    if (state === "verifying") {
      return `⚙️ [NUDGE] You received team messages but haven't verified the summary using team_summary_verify. Please use team_summary_verify to approve (action: "approved") or request revisions (action: "revision_needed").`;
    }
    return `⚙️ [NUDGE] You received team messages in the last round but didn't communicate back using team tools (write_inbox, team_whiteboard_write, team_topic_write, broadcast_message, team_vote, team_silent, team_summary_verify). TUI responses are invisible to the team. Please use a team tool to acknowledge or contribute. Cast your vote using team_vote (converged or needs_discussion).`;
  }

  let firstTurn = true;
  pi.on("before_agent_start", async (_event) => {
    // Deliver pending inbox messages at turn start (safety net)
    deliverInbox("turn");

    if (!firstTurn) return;
    firstTurn = false;
    return {
      systemPrompt: _event.systemPrompt +
        `\n\n## Team Mode\nYou are **${agentName}** (${role}) in a team.\nTopic: **${topic}**\nWhiteboard: \`${whiteboardDir}/whiteboard.md\`\n\n` +
        `1. Read whiteboard first.\n2. Use team_whiteboard_write and team_topic_write for ALL session file writes.\n` +
        `3. NEVER use write/edit tools or bash echo/cat to session files.\n` +
        `4. Cross-link with [[wikilinks]].\n` +
        `5. Vote with the team_vote tool (converged or needs_discussion).\n` +
        `6. Propose spawns: [[PROPOSE: SPAWN <role> "<reason>"]]\n` +
        `7. Use write_inbox/read_inbox/broadcast_message for coordination.\n` +
        `8. Be critical — surface agreement is failure. Go deeper.`,
    };
  });

  // ── Nudge via agent_settled ──────────────────────────
  //     After the agent settles, scan the conversation to decide whether
  //     to nudge the agent for failing to respond to team messages.
  const TEAM_TOOL_NAMES = new Set([
    "write_inbox", "broadcast_message", "team_whiteboard_write",
    "team_topic_write", "team_vote", "team_silent",
    "team_summary_write", "team_summary_verify", "team_ack_final_call",
  ]);

  pi.on("agent_settled", async (_event, ctx) => {
    // Read current session state
    const config = readConfig();
    if (!config) return;
    // State gate: only nudge in forming or active
    if (config.state !== "forming" && config.state !== "active" && config.state !== "verifying") return;

    const needNudge = scanConversation(ctx, config.state);
    if (needNudge) {
      const nudgeMsg = buildNudgeMessage(config.state);
      pi.sendUserMessage(nudgeMsg, { deliverAs: "followUp" });
    }
  });

  /** Scan conversation from most recent to oldest to decide if a nudge is needed. */
  function scanConversation(ctx: any, state?: string): boolean {
    try {
      const sm = ctx.sessionManager;
      if (!sm || typeof sm.getEntries !== "function") return false;
      const entries: any[] = sm.getEntries();
      if (!Array.isArray(entries)) return false;

      // Per-state nudge tool configuration — no null defaults
      // verifying: only team_summary_verify counts (Round 96 rename)
      // active: any team tool EXCEPT team_silent
      // waiting states (converged/summarizing/executing/complete): any team tool
      const toolCfg = state === "verifying"
        ? { require: new Set(["team_summary_verify"]) }
        : state === "active"
        ? { exclude: new Set(["team_silent"]) }
        : { exclude: new Set<string>() };

      // 1. Find the most recent trigger (📬 inbox or ⚙️ nudge)
      let triggerIndex = -1;
      for (let i = entries.length - 1; i >= 0; i--) {
        const entry = entries[i];
        if (entry.type !== "message") continue;
        const msg = entry.message;
        if (!msg || msg.role !== "user") continue;
        const content = extractTextContent(msg.content);
        if (content.startsWith("📬") || content.startsWith("⚙️ [NUDGE]")) {
          triggerIndex = i;
          break;
        }
      }
      if (triggerIndex === -1) return false; // No trigger found

      // 2. Check entries AFTER the trigger for team-tool usage.
      // A3 (guidance 443): a FAILED team-tool call does not satisfy the
      // nudge — the empty-write backdoor's second half (a rejected empty
      // write must not count as participation). The tool results carry the
      // error state; the failed call IDs are collected and excluded.
      const failedCalls = new Set<string>();
      for (const entry of entries.slice(triggerIndex + 1)) {
        if (entry.type !== "message") continue;
        const msg = entry.message;
        if (!msg) continue;
        if (msg.role === "tool" || msg.role === "function") {
          const rcontent = msg.content;
          const rblocks = Array.isArray(rcontent) ? rcontent : [rcontent];
          for (const b of rblocks) {
            if (b && (b.isError || b.error)) {
              const id = b.callId || b.toolCallId || b.id;
              if (id) failedCalls.add(id);
            }
          }
        }
      }
      let hasAssistantAfter = false;
      for (let i = triggerIndex + 1; i < entries.length; i++) {
        const entry = entries[i];
        if (entry.type !== "message") continue;
        const msg = entry.message;
        if (!msg || msg.role !== "assistant") continue;
        hasAssistantAfter = true;
        if (entryHasTeamToolCall(msg, toolCfg, failedCalls)) {
          return false; // Agent used the required tool — resolved
        }
      }

      // 3. No assistant message after trigger — agent hasn't had a chance yet
      if (!hasAssistantAfter) return false;

      // 4. Assistant message exists but no required tool → nudge
      return true;
    } catch {
      // scanConversation is best-effort; errors mean no nudge needed
      return false;
    }
  }

  /** Extract plain text from content that may be a string or array of blocks. */
  function extractTextContent(content: any): string {
    if (typeof content === "string") return content;
    if (Array.isArray(content)) {
      return content
        .filter((b: any) => b.type === "text")
        .map((b: any) => b.text || "")
        .join("");
    }
    return "";
  }

  /** Check if an assistant message contains a team-tool usage that satisfies the nudge.
   *  toolCfg.require: only these tools count. toolCfg.exclude: these tools do NOT count.
   *  A3 (guidance 443): a call whose result errored (failedCalls) does NOT count. */
  function entryHasTeamToolCall(
    msg: any,
    toolCfg: { require?: Set<string>; exclude: Set<string> },
    failedCalls: Set<string>,
  ): boolean {
    const content = msg.content;
    if (!content) return false;
    const blocks = Array.isArray(content) ? content : [content];
    return blocks.some((b: any) => {
      // Match by tool name — block type strings vary across pi versions ("ToolCall", "tool_call", "tool_use", etc.)
      const toolName = b.toolName || b.name || b.tool || "";
      // A failed call (the result errored — collected from the tool messages,
      // or the inline error markers some versions attach to the call block)
      // does not satisfy the nudge.
      const id = b.callId || b.toolCallId || b.id || "";
      if (failedCalls.has(id)) return false;
      if (b && (b.isError || b.error)) return false;
      if (toolCfg.require) return toolCfg.require.has(toolName);
      return TEAM_TOOL_NAMES.has(toolName) && !toolCfg.exclude.has(toolName);
    });
  }

  pi.on("session_shutdown", () => {
    if (inboxPollInterval) { clearInterval(inboxPollInterval); inboxPollInterval = null; }
    if (opsReconnectTimer) { clearTimeout(opsReconnectTimer); opsReconnectTimer = null; }
    clearPendingOps(new Error("session shutdown"));
    if (opsConnection && !opsConnection.destroyed) {
      try { opsConnection.destroy(); } catch { /* already closed */ }
    }
    opsConnection = null;
  });
}

// ═══════════════════════════════════════════════════════════
// CONDUCTOR MODE
// ═══════════════════════════════════════════════════════════

function setupConductor(pi: ExtensionAPI): void {
  pi.registerCommand("team", {
    description: "Team mode: start, status, inject, execute, lock, stop, resume, list",
    handler: async (args, ctx) => {
      if (!args?.trim()) {
        ctx.ui.notify("Usage: /team start <N> \"<topic>\" | status | inject \"<msg>\" | execute <A> | lock | stop | resume <id> [-m \"msg\"] | list | rust on|off", "info");
        return;
      }

      const parts = parseArgs(args);
      const sub = parts[0]?.toLowerCase();

      switch (sub) {
        case "start": {
          if (parts.length < 3) {
            ctx.ui.notify('Usage: /team start <N> "<topic>"', "error");
            return;
          }
          const count = parseInt(parts[1], 10);
          if (isNaN(count) || count < 1 || count > 10) {
            ctx.ui.notify("Count: 1–10.", "error");
            return;
          }
          const topic = parts.slice(2).join(" ");
          if (!process.env.TMUX) {
            ctx.ui.notify("Requires tmux. Run `tmux` first.", "error");
            return;
          }
          ctx.ui.notify(`Starting team of ${count}...`, "info");

          // Dynamic import to avoid load-time dependency issues
          try {
            const { createTeam } = await import("./team-manager.ts");
            const { session, port } = await createTeam(ctx, topic, count);
            ctx.ui.notify(
              `Team ${session.id} started!\nAgents: ${session.agents.map((a: any) => `${a.name}(${a.role})`).join(", ")}\n🌐 Dashboard: http://0.0.0.0:${port}\nWhiteboard: ${session.whiteboardDir}`,
              "info",
            );
            updateFooter(pi, ctx);
          } catch (err: any) {
            ctx.ui.notify(`Error starting team: ${err.message}`, "error");
            logError(ctx.cwd, "?", {
              code: "TEAM_START_FAILED",
              message: `Error starting team: ${String(err)}`,
              recovery: RecoveryHint.Escalate,
              context: "/team start",
            });
          }
          return;
        }

        case "status": {
          const { listSessions, getTeamStatusText, readConsensusFile } = await import("./team-manager.ts");
          const sessions = listSessions();
          if (sessions.length === 0) { ctx.ui.notify("No active team.", "info"); return; }
          const session = sessions[0];
          const consensus = readConsensusFile(session);
          const converged = consensus.votes.filter((v: any) => v.type === "converged").length;
          const topicsDir = P.topicsDir(ctx.cwd, session.id);
          const topicCount = fs.existsSync(topicsDir)
            ? fs.readdirSync(topicsDir).filter((f: string) => f.endsWith(".md")).length
            : 0;

          // Check for summary
          let summaryPreview = "";
          const summaryFile = path.join(P.sessionDir(ctx.cwd, session.id), "summary.md");
          if (fs.existsSync(summaryFile)) {
            summaryPreview = fs.readFileSync(summaryFile, "utf-8").slice(0, 600);
          }

          await ctx.ui.custom((_tui: any, theme: any, _kb: any, done: any) => {
            const c = new Container();
            c.addChild(new DynamicBorder((s: string) => theme.fg("accent", s)));
            c.addChild(new Text(theme.fg("accent", theme.bold(" Team Status ")), 1, 0));
            for (const line of [
              `Topic: ${session.topic}`, `Status: ${session.state}`,
              `Agents: ${session.agents.map((a: any) => `${a.name} (${a.role})`).join(", ")}`,
              `Topics: ${topicCount}`, `Votes: ${consensus.votes.length} (${converged} converged)`,
              `Whiteboard: ${session.whiteboardDir}`,
            ]) c.addChild(new Text(theme.fg("muted", line), 1, 0));
            c.addChild(new Text("", 1, 0));
            c.addChild(new Text(theme.fg("dim", "Esc to close"), 1, 0));
            c.addChild(new DynamicBorder((s: string) => theme.fg("accent", s)));
            if (summaryPreview) {
              c.addChild(new Text(theme.fg("accent", theme.bold(" Summary ")), 1, 0));
              // Truncate each line to avoid overflow
              for (const line of summaryPreview.split("\n").slice(0, 12)) {
                c.addChild(new Text(theme.fg("muted", line.slice(0, 80)), 1, 0));
              }
              c.addChild(new Text(theme.fg("dim", `Full: ${summaryFile}`), 1, 0));
            }
            setTimeout(() => done(undefined), 8000);
            return { render: (w: number) => c.render(w), invalidate: () => c.invalidate(), handleInput: () => done(undefined) };
          });
          return;
        }

        case "inject": {
          const msg = parts.slice(1).join(" ");
          if (!msg) { ctx.ui.notify('Usage: /team inject "<message>"', "error"); return; }
          const { listSessions, injectHumanMessage } = await import("./team-manager.ts");
          const sessions = listSessions();
          if (sessions.length === 0) { ctx.ui.notify("No active team.", "error"); return; }
          await injectHumanMessage(sessions[0], msg);
          ctx.ui.notify("Injected.", "info");
          return;
        }

        case "stop": {
          const { listSessions, stopTeam } = await import("./team-manager.ts");
          const sessions = listSessions();
          if (sessions.length === 0) { ctx.ui.notify("No active team.", "error"); return; }
          ctx.ui.notify("Stopping...", "info");
          await stopTeam(sessions[0]);
          ctx.ui.notify("Team stopped.", "info");
          updateFooter(pi, ctx);
          return;
        }

        case "resume": {
          const teamDir = path.join(ctx.cwd, CONFIG_DIR_NAME, "team-sessions");
          const sessions: { id: string; topic: string; state: string; agents: number }[] = [];
          if (fs.existsSync(teamDir)) {
            for (const entry of fs.readdirSync(teamDir, { withFileTypes: true })) {
              if (!entry.isDirectory()) continue;
              const cfg = path.join(teamDir, entry.name, "config.json");
              if (fs.existsSync(cfg)) {
                try {
                  const config = JSON.parse(fs.readFileSync(cfg, "utf-8"));
                  sessions.push({
                    id: entry.name,
                    topic: config.topic,
                    state: config.state,
                    agents: config.agents?.length ?? 0,
                  });
                } catch {}
              }
            }
          }
          if (sessions.length === 0) { ctx.ui.notify("No past sessions.", "info"); return; }
          // Sort newest first (session IDs are base36 timestamps)
          sessions.sort((a, b) => b.id.localeCompare(a.id));

          const flagIdx = parts.indexOf("-m");
          const flagMessage =
            flagIdx !== -1 ? parts.slice(flagIdx + 1).join(" ") : undefined;
          // Round 168 (conductor 782/797): optional resume message.
          // Scripted path: /team resume <sid> -m "msg" → immediate, non-interactive.
          // If -m is the first argument, there is no session ID on the line.
          let sid = parts[1] === "-m" ? undefined : parts[1];
          if (!sid) {
            // Show selector if no session ID given
            sid = await ctx.ui.select(
              "Resume team session:",
              sessions.map((s) => `${s.id}  [${s.state}]  ${s.agents} agents  —  ${s.topic.slice(0, 80)}`),
            );
            if (!sid) return; // user cancelled
            sid = sid.split(/\s+/)[0]; // extract just the session ID
          }

          // Round 168 (conductor 797): the two-step gate. After confirming
          // the session, PAUSE — do NOT start the resume yet. The input
          // line stays: Enter again (empty) = resume WITHOUT a message;
          // type + Enter = resume WITH the message. The scripted -m path
          // skips this gate entirely (non-interactive).
          // Round 169 fix: await ctx.ui.custom directly — `done` is the result
          // resolver (pi's documented pattern). The previous wrapper promise
          // never resolved (its `resolve` was never called; `done` only
          // resolved the discarded inner promise), so the handler hung forever
          // and blocked the main input loop.
          let message = flagMessage;
          if (flagMessage === undefined) {
            message = await ctx.ui.custom<string | undefined>(
              (_tui: any, theme: any, _kb: any, done: any) => {
                const c = new Container();
                c.addChild(new Text(theme.fg("accent", theme.bold(" Resume " + sid + " ")), 1, 0));
                c.addChild(new Text(theme.fg("dim", "Optional message on resume — Enter to skip"), 1, 0));
                c.addChild(new Text("", 1, 0));
                const input = new Input();
                c.addChild(input);
                input.onSubmit = (value: string) => { done(value.trim()); };
                input.onEscape = () => { done(undefined); };
                input.focused = true;
                return {
                  render: (w: number) => c.render(w),
                  invalidate: () => c.invalidate(),
                  handleInput: (data: string) => input.handleInput(data),
                };
              },
            );
            if (message === undefined) { ctx.ui.notify("Resume cancelled.", "info"); return; }
          }

          const { resumeSession } = await import("./team-manager.ts");
          const result = await resumeSession(sid, ctx, { message });
          if (!result) { ctx.ui.notify(`Cannot resume ${sid}.`, "error"); return; }
          const { session, port } = result;
          ctx.ui.notify(`Resumed! ${session.agents.length} agents. 🌐 Dashboard: http://0.0.0.0:${port}`, "info");
          updateFooter(pi, ctx);
          return;
        }

        case "list": {
          const teamDir = path.join(ctx.cwd, CONFIG_DIR_NAME, "team-sessions");
          const items: { id: string; topic: string; state: string }[] = [];
          if (fs.existsSync(teamDir)) {
            for (const entry of fs.readdirSync(teamDir, { withFileTypes: true })) {
              if (!entry.isDirectory()) continue;
              const cfg = path.join(teamDir, entry.name, "config.json");
              if (fs.existsSync(cfg)) {
                try {
                  const config = JSON.parse(fs.readFileSync(cfg, "utf-8"));
                  items.push({ id: entry.name, topic: config.topic, state: config.state });
                } catch {}
              }
            }
          }
          if (items.length === 0) { ctx.ui.notify("No past sessions.", "info"); return; }
          // Sort newest first (session IDs are base36 timestamps)
          items.sort((a, b) => b.id.localeCompare(a.id));
          await ctx.ui.custom((_tui: any, theme: any, _kb: any, done: any) => {
            const c = new Container();
            c.addChild(new DynamicBorder((s: string) => theme.fg("accent", s)));
            c.addChild(new Text(theme.fg("accent", theme.bold(" Past Sessions ")), 1, 0));
            for (const item of items) {
              c.addChild(new Text(`${theme.fg("accent", item.id)} · ${item.state} — ${theme.fg("muted", item.topic.slice(0, 60))}`, 1, 0));
            }
            c.addChild(new Text("", 1, 0));
            c.addChild(new Text(theme.fg("dim", "/team resume <id> · Esc to close"), 1, 0));
            c.addChild(new DynamicBorder((s: string) => theme.fg("accent", s)));
            return { render: (w: number) => c.render(w), invalidate: () => c.invalidate(), handleInput: () => done(undefined) };
          });
          return;
        }

        case "execute": {
          if (parts.length < 2) {
            ctx.ui.notify('Usage: /team execute <agentName> ["message"]', "error");
            return;
          }
          const agentName = parts[1];
          const message = parts.length > 2 ? parts.slice(2).join(" ") : undefined;
          const { listSessions, setDesignatedImplementer } = await import("./team-manager.ts");
          const sessions = listSessions();
          if (sessions.length === 0) { ctx.ui.notify("No active team.", "error"); return; }
          const session = sessions[0];
          // Reconcile: match setDesignatedImplementer() — allow active, verifying, and complete
          if (session.state !== "active" && session.state !== "verifying" && session.state !== "complete" && session.state !== "waiting_for_user") {
            ctx.ui.notify(`Cannot execute in state "${session.state}". Need active, verifying, or complete.`, "error");
            return;
          }
          const agent = session.agents.find((a: any) => a.name === agentName);
          if (!agent) {
            ctx.ui.notify(`Agent "${agentName}" not found.`, "error");
            return;
          }
          setDesignatedImplementer(session, agentName, message);
          ctx.ui.notify(`🎯 ${agentName} is now the designated implementer`, "info");
          updateFooter(pi, ctx);
          return;
        }

        case "lock": {
          const { listSessions, clearDesignatedImplementer } = await import("./team-manager.ts");
          const sessions = listSessions();
          if (sessions.length === 0) { ctx.ui.notify("No active team.", "error"); return; }
          const relSession = sessions[0];
          clearDesignatedImplementer(relSession);
          updateFooter(pi, ctx);
          return;
        }

        case "rust": {
          // Rust-as-default (round 2, contract 6). Capability (a
          // discoverable binary) is the DEFAULT — no activation ceremony.
          // Explicit markers are overrides: `on` writes the force-on PIN
          // (.rust-active) + deletes the off marker; `off` writes the
          // emergency escape (.rust-off) + deletes the pin. Exactly one
          // explicit marker exists at any time. Bare reports the REASON.
          const on = parts[1]?.toLowerCase();
          const sessionsDir = path.join(ctx.cwd, CONFIG_DIR_NAME, "team-sessions");
          const markerPath = path.join(sessionsDir, ".rust-active");
          const offPath = path.join(sessionsDir, ".rust-off");
          if (on === "on") {
            fs.mkdirSync(path.dirname(markerPath), { recursive: true });
            fs.writeFileSync(markerPath, "1", "utf-8");
            try { fs.unlinkSync(offPath); } catch { /* already gone */ }
            ctx.ui.notify(
              "Rust core: force-on PIN set. Rust is already the default when the binary is present — the pin is for edge cases only (exotic binary locations, pinning intent).",
              "info",
            );
            return;
          }
          if (on === "off") {
            fs.mkdirSync(path.dirname(offPath), { recursive: true });
            fs.writeFileSync(offPath, "1", "utf-8");
            try { fs.unlinkSync(markerPath); } catch { /* already gone */ }
            ctx.ui.notify(
              "Rust core: OFF (emergency escape). Next session start uses TS; /team rust on restores the default.",
              "info",
            );
            return;
          }
          // Bare /team rust — report the REASON, never a bare flag
          // (round 2: the report must reflect reality — the default drives
          // the state, and the conductor sees it).
          if (fs.existsSync(offPath)) {
            ctx.ui.notify(
              "Rust core: OFF (escape marker .rust-off). Next session start uses TS.",
              "info",
            );
            return;
          }
          if (fs.existsSync(markerPath)) {
            ctx.ui.notify(
              "Rust core: ON (force-on pin .rust-active). The default is already Rust when the binary is present.",
              "info",
            );
            return;
          }
          // No explicit markers — the default decides. Report whether the
          // binary is ACTUALLY discoverable (the same tiers the extension
          // uses) — the report reflects reality, never a bare flag.
          let binaryFound = false;
          try {
            if (fs.existsSync(path.join(ctx.cwd, "pi-teammode-core", "target", "release", "pi-teammode-core"))) binaryFound = true;
            else if (fs.existsSync(path.join(ctx.cwd, "pi-teammode-core", "target", "debug", "pi-teammode-core"))) binaryFound = true;
            else {
              const which = spawnSync("which", ["pi-teammode-core"]).stdout?.toString().trim();
              if (which) binaryFound = true;
            }
          } catch { /* discovery failed — reported as TS-only below */ }
          if (binaryFound) {
            ctx.ui.notify(
              "Rust core: ON by default (binary found). No marker needed — Rust is primary when the binary is discoverable. Usage: /team rust on|off",
              "info",
            );
          } else {
            ctx.ui.notify(
              "Rust core: TS-only (no binary found, no marker). Install via: nix build / cargo build --release / nix develop, or set PI_TEAMMODE_CORE_PATH. Usage: /team rust on|off",
              "info",
            );
          }
          return;
        }

        default:
          ctx.ui.notify("Unknown subcommand. Use: start, status, inject, stop, resume, list, execute, lock, rust", "error");
      }
    },
  });

  // ── Footer widget ─────────────────────────────────────
  // Lazy-init conductor API ref (avoid top-level await)
  let conductorApiSet = false;
  async function ensureConductorApi() {
    if (!conductorApiSet) {
      const { setConductorApi } = await import("./team-manager.ts");
      setConductorApi(pi);
      conductorApiSet = true;
    }
  }
  ensureConductorApi(); // fire-and-forget

  pi.on("session_start", async (_event, ctx) => {
    updateFooter(pi, ctx);
    const { setConductorCtx } = await import("./team-manager.ts");
    setConductorCtx(ctx);
  });

  pi.registerShortcut("ctrl+alt+t", {
    description: "Team status",
    handler: async (ctx) => {
      const { listSessions } = await import("./team-manager.ts");
      const sessions = listSessions();
      if (sessions.length === 0) { ctx.ui.notify("No active team.", "info"); return; }
      // Use status handler — invoke status case manually
      const handler = pi as any;
    },
  });
}

// ── Helpers ─────────────────────────────────────────────────

function updateFooter(pi: ExtensionAPI, ctx: ExtensionContext): void {
  // Lazy check — just read config files, don't import team-manager
  const teamDir = path.join(ctx.cwd, CONFIG_DIR_NAME, "team-sessions");
  if (!fs.existsSync(teamDir)) { ctx.ui.setStatus("teammode", undefined); return; }
  for (const entry of fs.readdirSync(teamDir, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const cfg = path.join(teamDir, entry.name, "config.json");
    if (fs.existsSync(cfg)) {
      try {
        const config = JSON.parse(fs.readFileSync(cfg, "utf-8"));
        if (config.state !== "forming" && config.state !== "complete" && config.state !== "stopped") {
          // Verify at least one agent pane is still alive (defend against stale configs)
          if (isSessionAlive(teamDir, entry.name, config)) {
            ctx.ui.setStatus("teammode", ctx.ui.theme.fg("accent", `👥 ${config.agents?.length || "?"} agents · ${config.state}`));
            return;
          }
          // Stale session — mark as stopped so we don't check again
          try {
            config.state = "stopped";
            writeFileAtomic(cfg, JSON.stringify(config, null, 2));
          } catch { /* best effort: stale marker */ }
        }
      } catch { /* skip corrupt config in footer */ }
    }
  }
  ctx.ui.setStatus("teammode", undefined);
}

/** Check if at least one agent tmux pane for the session is still alive. */
function isSessionAlive(teamDir: string, sessionId: string, config: any): boolean {
  if (!config.agents || !Array.isArray(config.agents)) return false;
  const sessionDir = path.join(teamDir, sessionId);
  for (const agent of config.agents) {
    const safeName = agent.name.replace(/[^a-zA-Z0-9_-]/g, "_");
    const pidFile = path.join(sessionDir, `${safeName}.pid`);
    try {
      const content = fs.readFileSync(pidFile, "utf-8");
      const match = content.match(/pane:(.+)/);
      if (match) {
        const result = spawnSync("tmux", ["display-message", "-p", "-t", match[1], "#{pane_id}"], {
          encoding: "utf-8", timeout: 2000, stdio: ["ignore", "pipe", "ignore"],
        });
        if (result.status === 0 && result.stdout.trim()) {
          return true; // at least one agent pane is alive
        }
      }
    } catch { /* pane not alive, check next */ }
  }
  return false;
}

function parseArgs(input: string): string[] {
  const result: string[] = [];
  let current = "", inQuote = false, quoteChar = "";
  for (const ch of input) {
    if (inQuote) {
      if (ch === "\\" && result.length >= 0) current += ch;
      else if (ch === quoteChar) { inQuote = false; quoteChar = ""; }
      else current += ch;
    } else if (ch === '"' || ch === "'") { inQuote = true; quoteChar = ch; }
    else if (ch === " " || ch === "\t") { if (current) { result.push(current); current = ""; } }
    else current += ch;
  }
  if (current) result.push(current);
  return result;
}
