/**
 * Path helpers — where all team session data lives.
 */

import * as path from "node:path";
import * as os from "node:os";
import * as fs from "node:fs";
import { CONFIG_DIR_NAME } from "@earendil-works/pi-coding-agent";

/** Project-local team sessions directory */
export function teamSessionsDir(cwd: string): string {
  return path.join(cwd, CONFIG_DIR_NAME, "team-sessions");
}

/** Rust-activation marker (Round 39-41): presence = force-on PIN (round 2 —
 * the default is capability-based; the marker is an explicit override for
 * edge cases). `/team rust on` writes it, `/team rust off` deletes it. */
export function rustMarkerPath(cwd: string): string {
  return path.join(teamSessionsDir(cwd), ".rust-active");
}

/** Rust opt-out marker (round 2, contract 6): presence = force-off — the
 * emergency escape hatch. `/team rust off` writes it, `/team rust on`
 * deletes it. Exactly one explicit marker exists at any time. */
export function rustOffPath(cwd: string): string {
  return path.join(teamSessionsDir(cwd), ".rust-off");
}

/** One team session directory */
export function sessionDir(cwd: string, sessionId: string): string {
  return path.join(teamSessionsDir(cwd), sessionId);
}

/** Whiteboard index file */
export function whiteboardPath(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "whiteboard.md");
}

/** Topics subdirectory */
export function topicsDir(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "topics");
}

/** Decisions log */
export function decisionsPath(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "decisions.md");
}

/** Consensus state (machine-readable) — legacy */
export function consensusPath(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "consensus.json");
}

/** Consensus event log (append-only) */
export function consensusJsonlPath(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "consensus.jsonl");
}

/** Summary file */
export function summaryPath(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "summary.md");
}

/** Agent inbox (JSON array of messages) */
export function inboxPath(
  cwd: string,
  sessionId: string,
  agentName: string,
): string {
  return path.join(
    sessionDir(cwd, sessionId),
    "inboxes",
    `${sanitize(agentName)}.json`,
  );
}

/** Agent runtime status (heartbeat, health) */
export function runtimeStatusPath(
  cwd: string,
  sessionId: string,
  agentName: string,
): string {
  return path.join(
    sessionDir(cwd, sessionId),
    "runtime",
    `${sanitize(agentName)}.json`,
  );
}

/** Session config (JSON — team metadata) */
export function configPath(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "config.json");
}

/** Persistent error audit log (append-only JSONL) */
export function errorsJsonlPath(cwd: string, sessionId: string): string {
  return path.join(sessionDir(cwd, sessionId), "errors.jsonl");
}

/** Agent PID file — track process for cleanup */
export function pidPath(
  cwd: string,
  sessionId: string,
  agentName: string,
): string {
  return path.join(sessionDir(cwd, sessionId), `${sanitize(agentName)}.pid`);
}

function sanitize(name: string): string {
  return name.replace(/[^a-zA-Z0-9_-]/g, "_");
}

/** Ensure all directories exist for a session */
export function ensureDirs(cwd: string, sessionId: string): void {
  const dirs = [
    sessionDir(cwd, sessionId),
    topicsDir(cwd, sessionId),
    path.join(sessionDir(cwd, sessionId), "inboxes"),
    path.join(sessionDir(cwd, sessionId), "runtime"),
  ];
  for (const d of dirs) {
    if (!fs.existsSync(d)) fs.mkdirSync(d, { recursive: true });
  }
}
