/**
 * Whiteboard file operations.
 *
 * Manages the shared whiteboard directory:
 *   whiteboard.md        — TOC / index / status dashboard
 *   topics/              — individual discussion thread files
 *   decisions.md         — adopted decisions log
 *   consensus.json       — machine-readable consensus state
 *   summary.md           — final synthesis (written at consensus)
 */

import { randomUUID } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import {
  type ConsensusState,
  type Decision,
  type SpawnProposal,
  type TeamSession,
  type Vote,
  type WhiteboardIndex,
  type WhiteboardTopic,
  RecoveryHint,
} from "./types.ts";
import { logError, classifyError } from "./errors.ts";

// ── Atomic write utility ──────────────────────────────────

/**
 * Atomically write content to a file by writing to a temp file
 * then renaming — rename is atomic on the same filesystem.
 */
export function writeFileAtomic(filePath: string, content: string | Buffer): void {
  if (content === undefined || content === null) {
    console.error(`[teammode] writeFileAtomic: content is undefined/null, skipping write to ${filePath}`);
    return;
  }
  const tmp = `${filePath}.tmp.${randomUUID()}`;
  fs.writeFileSync(tmp, content, "utf-8");
  fs.renameSync(tmp, filePath);
}

// ── Per-file write queue (serializes concurrent writes) ─────

const writeChains = new Map<string, Promise<void>>();

/**
 * Serialize writes to the same file through a per-file promise chain.
 * Prevents interleaved writes from concurrent agent operations.
 */
export async function writeFileSerialized(
  filePath: string,
  content: string | Buffer,
): Promise<void> {
  const prev = writeChains.get(filePath) ?? Promise.resolve();
  // P1-4: Log prior error before continuing chain
  const next = prev.catch((err) => {
    // Phase 0 item #1: log prior write failure before continuing chain
    logError(process.cwd(), "conductor", {
      code: "WRITE_CHAIN_FAILED",
      message: `Prior write in serialized chain failed: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "writeFileSerialized",
    });
  }).then(() => writeFileAtomic(filePath, content));
  writeChains.set(filePath, next);
  // Clean up resolved chains to prevent memory leak
  next.finally(() => {
    if (writeChains.get(filePath) === next) writeChains.delete(filePath);
  });
  return next;
}

// ── Path helpers ───────────────────────────────────────────

function topicsDir(session: TeamSession): string {
  return path.join(session.whiteboardDir, "topics");
}

function whiteboardPath(session: TeamSession): string {
  return path.join(session.whiteboardDir, "whiteboard.md");
}

function decisionsPath(session: TeamSession): string {
  return path.join(session.whiteboardDir, "decisions.md");
}

function consensusPath(session: TeamSession): string {
  return path.join(session.whiteboardDir, "consensus.json");
}

// ── Whiteboard template (single source of truth) ───────────

export const WHITEBOARD_TEMPLATE = `# Team Discussion: {TOPIC}

**Started**: {STARTED_AT}
**Team**: {TEAM}

## Status: Forming

## Topics

_No topics yet — agents are joining..._

## Open Questions

_None yet._

## Decisions

_None yet._

## Convergence Points

_None yet._
`;

// ── Initialization ─────────────────────────────────────────

export function initWhiteboard(session: TeamSession): void {
  fs.mkdirSync(session.whiteboardDir, { recursive: true });
  fs.mkdirSync(topicsDir(session), { recursive: true });

  // Create initial whiteboard index from single-sourced template
  const initialToc = WHITEBOARD_TEMPLATE
    .replace("{TOPIC}", session.topic)
    .replace("{STARTED_AT}", new Date(session.startedAt).toISOString())
    .replace("{TEAM}", session.agents.map((a) => `${a.name} (${a.role})`).join(", "));

  writeFileAtomic(whiteboardPath(session), initialToc);
  writeFileAtomic(decisionsPath(session), "# Decisions\n\n");
  // N3: consensus.json is no longer written here — main path uses consensus.jsonl
}

// ── Reading ────────────────────────────────────────────────

export function readWhiteboard(session: TeamSession): string {
  try {
    return fs.readFileSync(whiteboardPath(session), "utf-8");
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "READ_WHITEBOARD_FAILED",
      message: `Cannot read whiteboard: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "readWhiteboard",
    });
    return "";
  }
}

export function readTopic(session: TeamSession, topicFile: string): string {
  try {
    return fs.readFileSync(
      path.join(session.whiteboardDir, topicFile),
      "utf-8",
    );
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "READ_TOPIC_FAILED",
      message: `Cannot read topic ${topicFile}: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "readTopic",
    });
    return "";
  }
}

export function readConsensus(session: TeamSession): ConsensusState {
  try {
    const raw = fs.readFileSync(consensusPath(session), "utf-8");
    return JSON.parse(raw) as ConsensusState;
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "READ_CONSENSUS_FAILED",
      message: `Cannot read legacy consensus.json: ${String(err)}`,
      recovery: RecoveryHint.Correct,
      context: "readConsensus",
      suggestion: "The consensus.jsonl file is the authoritative source.",
    });
    return { votes: [], spawnProposals: [], openQuestions: [], decisions: [] };
  }
}

export function getTopicFiles(session: TeamSession): string[] {
  try {
    return fs
      .readdirSync(topicsDir(session))
      .filter((f) => f.endsWith(".md"))
      .map((f) => `topics/${f}`);
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "READ_TOPICS_DIR_FAILED",
      message: `Cannot read topics directory: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "getTopicFiles",
    });
    return [];
  }
}

// ── Writing contributions ──────────────────────────────────

let topicCounter = 0;

export function createTopic(
  session: TeamSession,
  title: string,
  content: string,
  agentName: string,
  parentTopicFile?: string,
): string {
  topicCounter++;
  const slug = title
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-|-$/g, "")
    .slice(0, 50);
  const filename = `${String(topicCounter).padStart(3, "0")}-${slug}.md`;
  const filePath = path.join(topicsDir(session), filename);
  const relativePath = `topics/${filename}`;

  const header = `# ${title}

**Author**: ${agentName}
**Created**: ${new Date().toISOString()}
${parentTopicFile ? `**Replies to**: [[${parentTopicFile}]]` : ""}

---

`;
  writeFileAtomic(filePath, header + content);

  // Update whiteboard index
  appendToWhiteboard(
    session,
    `\n- **[[${relativePath}]]** — ${title} (by ${agentName})`,
  );

  // Also write the topic reference into the parent topic if there is one
  if (parentTopicFile) {
    const parentPath = path.join(session.whiteboardDir, parentTopicFile);
    try {
      let parentContent = fs.readFileSync(parentPath, "utf-8");
      parentContent += `\n\n→ See also: [[${relativePath}]] (replied by ${agentName})`;
      writeFileAtomic(parentPath, parentContent);
    } catch {
      // Parent file might not exist — best-effort, no log needed.
    }
  }

  return relativePath;
}

export function appendToWhiteboard(
  session: TeamSession,
  text: string,
): void {
  const current = readWhiteboard(session);
  writeFileAtomic(whiteboardPath(session), current + text);
}

export function updateWhiteboardStatus(
  session: TeamSession,
  status: string,
): void {
  let content = readWhiteboard(session);
  content = content.replace(/## Status:.*/, `## Status: ${status}`);
  writeFileAtomic(whiteboardPath(session), content);
}

// ── Consensus operations ───────────────────────────────────

export function writeConsensus(
  session: TeamSession,
  state: ConsensusState,
): void {
  writeFileAtomic(consensusPath(session), JSON.stringify(state, null, 2));
}

export function recordVote(
  session: TeamSession,
  vote: Vote,
): ConsensusState {
  const state = readConsensus(session);
  // Replace previous vote from same agent
  state.votes = state.votes.filter((v) => v.agent !== vote.agent);
  state.votes.push(vote);
  writeConsensus(session, state);
  return state;
}

export function addOpenQuestion(
  session: TeamSession,
  question: string,
): ConsensusState {
  const state = readConsensus(session);
  if (!state.openQuestions.includes(question)) {
    state.openQuestions.push(question);
    writeConsensus(session, state);

    // Update whiteboard
    let wb = readWhiteboard(session);
    if (!wb.includes("## Open Questions")) {
      wb += "\n## Open Questions\n";
    }
    wb += `\n- ${question}`;
    writeFileAtomic(whiteboardPath(session), wb);
  }
  return state;
}

export function resolveOpenQuestion(
  session: TeamSession,
  question: string,
): ConsensusState {
  const state = readConsensus(session);
  state.openQuestions = state.openQuestions.filter((q) => q !== question);
  writeConsensus(session, state);
  return state;
}

export function adoptDecision(
  session: TeamSession,
  decision: Decision,
): ConsensusState {
  const state = readConsensus(session);
  state.decisions.push(decision);

  // Also write to decisions.md — read-merge-write atomically
  const existing = fs.existsSync(decisionsPath(session))
    ? fs.readFileSync(decisionsPath(session), "utf-8")
    : "# Decisions\n\n";
  const line = `- **${decision.statement}** (proposed by ${decision.proposedBy}, adopted ${new Date(decision.timestamp).toISOString()})\n`;
  writeFileAtomic(decisionsPath(session), existing + line);

  writeConsensus(session, state);
  return state;
}

// ── Spawn proposals ────────────────────────────────────────

export function proposeSpawn(
  session: TeamSession,
  proposal: SpawnProposal,
): ConsensusState {
  const state = readConsensus(session);
  state.spawnProposals.push(proposal);
  writeConsensus(session, state);
  return state;
}

export function voteOnSpawn(
  session: TeamSession,
  proposalId: string,
  voterName: string,
  vote: "approve" | "reject",
): ConsensusState {
  const state = readConsensus(session);
  const proposal = state.spawnProposals.find((p) => p.id === proposalId);
  if (proposal) {
    proposal.votes[voterName] = vote;
    // Check if majority approves
    const agents = session.agents.map((a) => a.name);
    const approvals = agents.filter((a) => proposal.votes[a] === "approve").length;
    if (approvals > agents.length / 2) {
      proposal.status = "approved";
    }
    // If majority rejects or all voted and not majority
    const rejections = agents.filter((a) => proposal.votes[a] === "reject").length;
    if (rejections > agents.length / 2) {
      proposal.status = "rejected";
    }
  }
  writeConsensus(session, state);
  return state;
}

// ── Content parsing ────────────────────────────────────────

export function parseVotes(text: string): Vote[] {
  const votes: Vote[] = [];
  const regex =
    /\[\[VOTE:\s*(CONVERGED|NEEDS_DISCUSSION)\]\]\s*(?:—|--)\s*(.+?)(?:\n|$)/gi;
  let match;
  while ((match = regex.exec(text)) !== null) {
    votes.push({
      agent: "", // filled by caller from context
      type: match[1].toLowerCase() as "converged" | "needs_discussion",
      timestamp: Date.now(),
      reason: match[2].trim(),
    });
  }
  return votes;
}

export function parseSpawnProposals(text: string): Omit<SpawnProposal, "id" | "votes" | "status" | "createdAt">[] {
  const proposals: Omit<SpawnProposal, "id" | "votes" | "status" | "createdAt">[] = [];
  const regex =
    /\[\[PROPOSE:\s*SPAWN\s+(\w+)\s+"([^"]+)"\]\]/gi;
  let match;
  while ((match = regex.exec(text)) !== null) {
    proposals.push({
      proposedBy: "", // filled by caller
      role: match[1] as SpawnProposal["role"],
      modelHint: undefined,
      reason: match[2],
    });
  }
  return proposals;
}

/** @deprecated N4: Use team_summary_write tool with structured heading format instead. */
export function parseVerifyVotes(text: string): { agent: string; approved: boolean; reason?: string }[] {
  const results: { agent: string; approved: boolean; reason?: string }[] = [];
  const regex =
    /\[\[VERIFY:\s*(APPROVED|REVISION_NEEDED)\]\]\s*(?:—|--)\s*(.+?)(?:\n|$)/gi;
  let match;
  while ((match = regex.exec(text)) !== null) {
    results.push({
      agent: "", // filled by caller
      approved: match[1] === "APPROVED",
      reason: match[2].trim(),
    });
  }
  return results;
}

// ── Tree-awareness helpers ─────────────────────────────────

/**
 * Build a map of topic links for the "check the tree" reminder.
 */
export function buildTopicLinkMap(session: TeamSession): Map<string, string[]> {
  const map = new Map<string, string[]>();
  const files = getTopicFiles(session);
  for (const file of files) {
    const content = readTopic(session, file);
    const linkRegex = /\[\[([^\]]+)\]\]/g;
    const links: string[] = [];
    let match;
    while ((match = linkRegex.exec(content)) !== null) {
      links.push(match[1]);
    }
    map.set(file, links);
  }
  return map;
}

/**
 * Build a whiteboard index from the directory.
 */
export function buildIndex(session: TeamSession): WhiteboardIndex {
  const topics: WhiteboardTopic[] = [];
  const files = getTopicFiles(session);
  for (const file of files) {
    const content = readTopic(session, file);
    const titleMatch = content.match(/^#\s+(.+)$/m);
    const authorMatch = content.match(/\*\*Author\*\*:\s*(.+)/);
    const createdMatch = content.match(/\*\*Created\*\*:\s*(.+)/);
    const parentMatch = content.match(/\*\*Replies to\*\*:\s*\[\[([^\]]+)\]\]/);

    topics.push({
      id: file.replace(/\.[^.]+$/, ""),
      file,
      title: titleMatch?.[1] ?? file,
      createdBy: authorMatch?.[1] ?? "unknown",
      createdAt: createdMatch ? new Date(createdMatch[1]).getTime() : Date.now(),
      parentTopicId: parentMatch?.[1] ?? undefined,
    });
  }
  return { topics, lastUpdated: Date.now() };
}

/**
 * Read the full summary.md file.
 */
export function readSummary(session: TeamSession): string {
  try {
    return fs.readFileSync(
      path.join(session.whiteboardDir, "summary.md"),
      "utf-8",
    );
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "READ_SUMMARY_FAILED",
      message: `Cannot read summary: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "readSummary",
    });
    return "";
  }
}
