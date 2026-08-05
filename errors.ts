/**
 * Error handling infrastructure (Phase 0 item #1, #8).
 *
 * Every catch block must surface errors to the agent. The errors.jsonl
 * file is an audit backup — the primary surface is the socket response.
 *
 * Three-destination model:
 *   - Agent:    correctable mistake → { ok: false, ... } in response
 *   - Conductor: systemic / unrecoverable → persistent errors.jsonl
 *   - Both:     agent needs to know + human needs visibility
 *
 * Rule: If the agent can correct it, tell the agent first. Log as backup.
 */

import * as fs from "node:fs";
import * as path from "node:path";
import type { ErrorLogEntry, RecoveryHint, SafeResult, TeamError } from "./types.js";
import { RecoveryHint as RH } from "./types.js";
import * as P from "./paths.js";

// ── Persistent error log ──────────────────────────────────

/**
 * Append an error entry to the persistent audit log.
 * Uses appendFileSync — POSIX-atomic for writes ≤ PIPE_BUF.
 */
export function logError(
  cwd: string,
  sessionId: string,
  entry: Omit<ErrorLogEntry, "ts" | "sessionId">,
): void {
  const full: ErrorLogEntry = { ...entry, ts: Date.now(), sessionId };
  const line = JSON.stringify(full) + "\n";
  try {
    const logPath = P.errorsJsonlPath(cwd, sessionId);
    const dir = path.dirname(logPath);
    if (!fs.existsSync(dir)) fs.mkdirSync(dir, { recursive: true });
    fs.appendFileSync(logPath, line);
  } catch {
    // Last-resort: log to stderr so it's at least visible in the pane.
    // We cannot use the error logger here (infinite recursion risk).
    process.stderr.write(`teammode: failed to write errors.jsonl: ${line}`);
  }
}

// ── SafeResult constructors ────────────────────────────────

/** Create an ok result. */
export function ok<T>(value: T): SafeResult<T> {
  return { ok: true, value };
}

/** Create an error result with recovery hint and optional suggestion. */
export function err(
  code: string,
  message: string,
  recovery: RecoveryHint,
  suggestion?: string,
): SafeResult<never> {
  return { ok: false, code, message, recovery, suggestion };
}

// ── TeamError constructors (for socket responses) ──────────

/** Create an agent-facing recoverable error. */
export function recoverableError(code: string, message: string, suggestion?: string): TeamError {
  return { code, message, recoverable: true, suggestion };
}

/** Create an agent-facing fatal error. */
export function fatalError(code: string, message: string, suggestion?: string): TeamError {
  return { code, message, recoverable: false, suggestion };
}

// ── Error recovery classifier (Phase 0 item #8) ───────────

/**
 * Classify an unknown error into a recovery hint.
 * Every catch block should use this to tag errors with a recovery strategy.
 */
export function classifyError(err: unknown): {
  recovery: RecoveryHint;
  code: string;
  message: string;
  suggestion?: string;
} {
  if (err instanceof Error) {
    const msg = err.message;
    // Transient I/O errors → retry
    if (
      msg.includes("ENOENT") ||
      msg.includes("EAGAIN") ||
      msg.includes("EBUSY") ||
      msg.includes("ETIMEDOUT") ||
      msg.includes("ECONNRESET") ||
      msg.includes("EPIPE")
    ) {
      return { recovery: RH.Retry, code: "IO_TRANSIENT", message: msg, suggestion: "Retry the operation." };
    }
    // Permission / disk-full → escalate
    if (msg.includes("EACCES") || msg.includes("EPERM") || msg.includes("ENOSPC")) {
      return { recovery: RH.Escalate, code: "IO_PERMANENT", message: msg, suggestion: "Check disk space and file permissions." };
    }
    // Parse errors → agent can correct
    if (err instanceof SyntaxError || msg.includes("JSON") || msg.includes("parse")) {
      return { recovery: RH.Correct, code: "PARSE_ERROR", message: msg, suggestion: "Check the format of your input." };
    }
    // Default: escalate unknown errors
    return { recovery: RH.Escalate, code: "UNKNOWN", message: msg };
  }
  // Non-Error throws (strings, etc.)
  return {
    recovery: RH.Escalate,
    code: "UNKNOWN",
    message: String(err),
    suggestion: "Unexpected error type. Check the logs.",
  };
}

// ── Error + log helper ─────────────────────────────────────

/**
 * Log an error to errors.jsonl AND return a SafeResult error.
 * Use this in catch blocks that need both persistence and agent feedback.
 */
export function logAndReturn(
  cwd: string,
  sessionId: string,
  context: string,
  err: unknown,
  agent?: string,
): SafeResult<never> {
  const classified = classifyError(err);
  logError(cwd, sessionId, {
    code: classified.code,
    message: classified.message,
    recovery: classified.recovery,
    context,
    agent,
    suggestion: classified.suggestion,
  });
  return {
    ok: false,
    code: classified.code,
    message: classified.message,
    recovery: classified.recovery,
    suggestion: classified.suggestion,
  };
}
