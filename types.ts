/**
 * TeamMode types — shared by all modules.
 */

import type { ChildProcess } from "node:child_process";

// ── Agent roles ────────────────────────────────────────────

export type AgentRole = "thinker" | "critic" | "executor";

export interface AgentConfig {
  name: string; // display name, e.g. "Alpha"
  role: AgentRole;
  model?: string; // model override (provider/id format)
  thinkingLevel?: string; // thinking-level override
}

// ── Whiteboard data model ──────────────────────────────────

export interface WhiteboardTopic {
  id: string;
  file: string; // relative to whiteboard dir, e.g. "topics/001-initial.md"
  title: string;
  parentTopicId?: string; // null for root topics
  createdBy: string; // agent name
  createdAt: number; // unix ms
}

export interface WhiteboardIndex {
  topics: WhiteboardTopic[];
  lastUpdated: number;
}

// ── Consensus ──────────────────────────────────────────────

export interface Vote {
  agent: string;
  type: "converged" | "needs_discussion";
  timestamp: number;
  reason?: string;
}

export interface SpawnProposal {
  id: string;
  proposedBy: string;
  role: AgentRole;
  modelHint?: string;
  reason: string;
  votes: Record<string, "approve" | "reject" | "pending">;
  status: "pending" | "approved" | "rejected";
  createdAt: number;
}

export interface ConsensusState {
  votes: Vote[];
  spawnProposals: SpawnProposal[];
  openQuestions: string[];
  decisions: Decision[];
}

export interface Decision {
  id: string;
  statement: string;
  proposedBy: string;
  adopted: boolean;
  timestamp: number;
}

export type ConsensusEvent =
  | { type: "round_start"; round: number; ts: number }
  | {
      type: "vote";
      round: number;
      agent: string;
      vote: "converged" | "needs_discussion";
      reason?: string;
      ts: number;
    }
  | { type: "final_call"; round: number; ts: number }
  | {
      type: "consensus_reached";
      round: number;
      outcome: "converged" | "needs_discussion";
      voters: string[];
      summaryTs?: number;
      ts: number;
    }
  | { type: "execution_begin"; agent: string; ts: number }
  | { type: "execution_end"; agent: string; ts: number };

// ── Agent runtime ──────────────────────────────────────────

export interface AgentRuntime {
  config: AgentConfig;
  process: ChildProcess;
  /** Buffered stdout JSON lines not yet parsed */
  stdoutBuffer: string;
  /** Buffered stderr */
  stderrBuffer: string;
  /** Current streaming state */
  streaming: boolean;
  /** Last N messages for context */
  messages: RpcMessage[];
}

// ── Team session ───────────────────────────────────────────

export type TeamState =
  | "forming" // agents started, initial prompts sent
  | "active" // discussion in progress
  | "converged" // consensus reached — summary pending
  | "waiting_for_user" // agent asked user a question — all progress blocked
  | "summarizing" // first agent summarizing
  | "verifying" // other agents checking summary
  | "executing" // designated implementer has edit permission
  | "complete" // done
  | "stopped"; // human stopped

// ── Error handling contract (Phase 0 item #1) ──────────────

/** Recovery strategy classification for every error path. */
export enum RecoveryHint {
  /** Auto-retry with exponential backoff — transient failure. */
  Retry = "retry",
  /** Agent can correct its input and retry — invalid params, bad format. */
  Correct = "correct",
  /** Escalate to conductor — systemic issue, human attention needed. */
  Escalate = "escalate",
  /** Unrecoverable — session cannot continue in current state. */
  Fatal = "fatal",
}

/** Discriminated result type — convention-based in TS, compiler-enforced in Rust (Phase 1). */
export type SafeResult<T> =
  | { ok: true; value: T }
  | {
      ok: false;
      code: string;
      message: string;
      recovery: RecoveryHint;
      suggestion?: string;
    };

/** Structured error for agent-facing socket responses. */
export interface TeamError {
  code: string;
  message: string;
  recoverable: boolean;
  suggestion?: string;
}

/** Thrown by setTeamState on invalid state transitions (Phase 0 item #2). */
export class TransitionError extends Error {
  constructor(
    public readonly from: TeamState,
    public readonly to: TeamState,
  ) {
    super(`Invalid state transition: ${from} → ${to}`);
    this.name = "TransitionError";
  }
}

/** Entry in the persistent error audit log (errors.jsonl). */
export interface ErrorLogEntry {
  ts: number; // unix ms
  code: string;
  message: string;
  recovery: RecoveryHint;
  context: string; // function or operation name
  agent?: string; // affected agent, if any
  sessionId: string;
  suggestion?: string;
}

export interface TeamSession {
  id: string;
  startedAt: number;
  topic: string;
  agents: AgentConfig[];
  state: TeamState;
  whiteboardDir: string; // absolute path
  agentRuntimes: Map<string, AgentRuntime>; // keyed by agent name
  lastWhiteboardUpdate: number;
  activeAgent: string | null; // currently composing agent (simple mutex)
  designatedImplementer: string | null; // agent with edit permission during executing state
  /** Phase 3 rewiring: if true, the Rust core owns write.sock (primary). */
  rustActive?: boolean;
  /** Phase 3 rewiring: the machine's current round, from the durable mark
   * (the resync) or the real-time transition pushes (the 363 state events) —
   * never derived from the best-effort audit projection. */
  round?: number;
  /** Phase 3 rewiring: the spawned Rust child process (if primary). */
  rustCore?: import("node:child_process").ChildProcess;
  /** Monotonic timestamp for watcher suppression (process.hrtime.bigint). Immune to NTP skew. */
  watcherSuppressUntil?: bigint;
}

// ── RPC protocol (subset we care about) ────────────────────

export interface RpcCommand {
  id?: string;
  type: "prompt" | "steer" | "follow_up" | "abort" | "get_state";
  message?: string;
  streamingBehavior?: "steer" | "followUp";
}

export interface RpcResponse {
  id?: string;
  type: "response";
  command: string;
  success: boolean;
  data?: unknown;
}

export interface RpcEvent {
  type: string;
  [key: string]: unknown;
}

// Union of everything that can come from an agent's stdout
export type RpcMessage = RpcResponse | RpcEvent;

// ── Role → model tier mapping ──────────────────────────────

export const ROLE_DEFAULTS: Record<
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

// ── Agent spawn criteria (embedded in system prompt) ────────

export const SPAWN_CRITERIA = `
## When to Propose a New Teammate

You may propose spawning a new specialized agent by writing to the whiteboard:

\`\`\`
[[PROPOSE: SPAWN <role> "<reason>"]]
\`\`\`

Where \`<role>\` is one of: \`thinker\`, \`critic\`, \`executor\`.

Criteria for proposing:
1. **Substantial divergence**: A sub-problem has emerged that requires deep, focused investigation
2. **Low context overlap**: The sub-problem doesn't share much context with your current line of investigation
3. **Validation needed**: An idea needs empirical testing that a dedicated executor could perform
4. **Fresh perspective**: The team is stuck or converging too quickly — a new critic could break groupthink

Do NOT propose a spawn for trivial, quick, or closely-related tasks.
`.trim();
