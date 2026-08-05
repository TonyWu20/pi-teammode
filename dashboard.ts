/**
 * Web dashboard for monitoring team discussions in a browser.
 *
 * Serves a live-updating page at 0.0.0.0:<port> showing:
 *   - Team status & consensus progress
 *   - Topic list with clickable side-panel detail (markdown-it rendered)
 *   - Tabbed views: Graph (cytoscape.js), Summary, Questions, Decisions
 *   - Markdown rendering with [[wikilink]] support
 *
 * Uses Server-Sent Events for real-time updates when the whiteboard changes.
 */

import * as http from "node:http";
import * as fs from "node:fs";
import * as path from "node:path";
import { type TeamSession, RecoveryHint } from "./types.ts";
import { logError } from "./errors.ts";
import { writeFileAtomic } from "./whiteboard.ts";

const DEFAULT_PORT = 3456;

// Round 174-178 (Alpha 212, Gamma 310): the normalizeRepliesTo warn-once
// dedup was a per-render Set (fresh every buildDashboardData pass), so a
// broken wikilink re-warned on every render/restart — the conductor saw the
// normalize error "AGAIN". Persist the dedup module-level, keyed by session:
// warn ONCE per unmatched link per session, forever.
const unmatchedWarnsBySession = new Map<string, Set<string>>();

// Round 2 (contract 8): the orphan warning's warn-once-per-session dedup —
// the same pattern as unmatchedWarnsBySession. Without it, every dashboard
// rebuild re-warns the same orphan topics (the literal "I am flooded" —
// the 018 class).
const orphanWarnsBySession = new Map<string, Set<string>>();

// ── Helpers ─────────────────────────────────────────────────

function readConsensusFile(session: TeamSession): any {
  // Try new consensus.jsonl first (append-only event log)
  const jsonlPath = path.join(session.whiteboardDir, "consensus.jsonl");
  if (fs.existsSync(jsonlPath)) {
    try {
      const content = fs.readFileSync(jsonlPath, "utf-8");
      const lines = content.split("\n").filter(Boolean);
      const events = lines.map((l) => { try { return JSON.parse(l); } catch { return null; } }).filter(Boolean);
      // Find latest round that has events
      let maxRound = 0;
      for (const e of events) {
        if (e.round && typeof e.round === "number") maxRound = Math.max(maxRound, e.round);
      }
      // Get votes from the active round (no consensus_reached yet) or latest completed round
      const activeEvents = events.filter((e: any) => e.round === maxRound);
      const hasConsensus = activeEvents.some((e: any) => e.type === "consensus_reached");
      const displayRound = hasConsensus ? maxRound + 1 : maxRound;
      const displayEvents = events.filter((e: any) => e.round === displayRound);
      const rawVotes = displayEvents
        .filter((e: any) => e.type === "vote")
        .map((e: any) => ({ agent: e.agent, type: e.vote, reason: e.reason || "", timestamp: e.ts }));
      // Dedup: keep only latest vote per agent (matching getRoundVotes in team-manager.ts)
      const latestPerAgent = new Map<string, any>();
      for (const v of rawVotes) {
        const existing = latestPerAgent.get(v.agent);
        if (!existing || v.timestamp > existing.timestamp) {
          latestPerAgent.set(v.agent, v);
        }
      }
      const votes = [...latestPerAgent.values()];
      return { votes, spawnProposals: [], openQuestions: [], decisions: [] };
    } catch {
      logError(process.cwd(), session.id, {
        code: "DASHBOARD_CONSENSUS_JSONL_PARSE",
        message: "Failed to parse consensus.jsonl for dashboard",
        recovery: RecoveryHint.Correct,
        context: "readConsensusFile",
      });
      return { votes: [], spawnProposals: [], openQuestions: [], decisions: [] };
    }
  }

  // Fallback: legacy consensus.json
  try {
    return JSON.parse(
      fs.readFileSync(path.join(session.whiteboardDir, "consensus.json"), "utf-8"),
    );
  } catch {
    logError(process.cwd(), session.id, {
      code: "DASHBOARD_CONSENSUS_JSON_PARSE",
      message: "Failed to parse legacy consensus.json for dashboard",
      recovery: RecoveryHint.Correct,
      context: "readConsensusFile",
    });
    return { votes: [], spawnProposals: [], openQuestions: [], decisions: [] };
  }
}

function readFileContents(session: TeamSession, relativePath: string): string {
  try {
    return fs.readFileSync(path.join(session.whiteboardDir, relativePath), "utf-8");
  } catch (err) {
    logError(process.cwd(), session.id, {
      code: "DASHBOARD_READ_FILE_FAILED",
      message: `Cannot read ${relativePath}: ${String(err)}`,
      recovery: RecoveryHint.Retry,
      context: "readFileContents",
    });
    return "";
  }
}

// ── Server state ───────────────────────────────────────────

interface DashboardClient {
  id: number;
  res: http.ServerResponse;
}

let server: http.Server | null = null;
let clients: DashboardClient[] = [];
let clientIdCounter = 0;
let currentSession: TeamSession | null = null;

// ── Start / stop / notify ──────────────────────────────────

export async function startDashboard(
  session: TeamSession,
  preferredPort: number = DEFAULT_PORT,
): Promise<number> {
  currentSession = session;

  if (server) {
    return (server.address() as any)?.port || preferredPort;
  }

  const actualPort = await new Promise<number>((resolve, reject) => {
    function tryListen(port: number, isFallback: boolean) {
      server = http.createServer(requestHandler);
      server.on("error", (err: NodeJS.ErrnoException) => {
        if (err.code === "EADDRINUSE" && !isFallback) {
          console.log(`TeamMode: port ${port} in use, trying random port...`);
          server!.close();
          tryListen(0, true);
        } else {
          console.error("TeamMode dashboard error:", err);
          reject(err);
        }
      });
      server.listen(port, "0.0.0.0", () => {
        const addr = server!.address() as any;
        resolve(addr.port);
      });
    }
    tryListen(preferredPort, false);
  });

  return actualPort;
}

export function notifyDashboard(session: TeamSession): void {
  currentSession = session;
  const data = buildDashboardData(session);
  for (const client of clients) {
    sendSSE(client.res, "update", data);
  }
}

export function stopDashboard(): void {
  for (const client of clients) {
    try {
      client.res.end();
    } catch {}
  }
  clients = [];
  if (server) {
    server.close();
    server = null;
  }
  currentSession = null;
}

function sendSSE(res: http.ServerResponse, event: string, data: any): void {
  res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
}

// ── Request handler ────────────────────────────────────────

function requestHandler(
  req: http.IncomingMessage,
  res: http.ServerResponse,
): void {
  const url = req.url || "/";

  // SSE endpoint
  if (url === "/events") {
    res.writeHead(200, {
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-cache",
      Connection: "keep-alive",
      "Access-Control-Allow-Origin": "*",
    });

    const clientId = ++clientIdCounter;
    clients.push({ id: clientId, res });

    const sess = currentSession;
    if (sess) {
      sendSSE(res, "init", buildDashboardData(sess));
    }

    req.on("close", () => {
      clients = clients.filter((c) => c.id !== clientId);
    });
    return;
  }

  // HTML dashboard page
  if (url === "/" || url === "/index.html") {
    res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    res.end(buildHtml());
    return;
  }

  // Serve static files from whiteboard directory
  if (currentSession && url.startsWith("/files/")) {
    const resolved = path.resolve(currentSession.whiteboardDir, url.slice(7));
    const root = path.resolve(currentSession.whiteboardDir) + path.sep;
    if (!resolved.startsWith(root)) {
      res.writeHead(403);
      res.end("Forbidden");
      return;
    }
    if (fs.existsSync(resolved)) {
      const content = fs.readFileSync(resolved, "utf-8");
      res.writeHead(200, { "Content-Type": "text/plain; charset=utf-8" });
      res.end(content);
    } else {
      res.writeHead(404);
      res.end("Not found");
    }
    return;
  }

  res.writeHead(404);
  res.end("Not found");
}

// ── Dashboard data builder ─────────────────────────────────

function escapeRegex(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

interface TopicData {
  file: string;
  title: string;
  cleanTitle: string;
  numericId: string;
  author: string;
  isHuman: boolean;
  created: string;
  repliesTo: string | null;
  content: string;
  contentSnippet: string;
  wikilinks: string[];
  depth: number;
}

function buildDashboardData(session: TeamSession): any {
  const consensus = readConsensusFile(session);
  const whiteboardDir = session.whiteboardDir;

  // Collect topics
  const topicsDir = path.join(whiteboardDir, "topics");
  const topics: TopicData[] = [];
  if (fs.existsSync(topicsDir)) {
    for (const file of fs
      .readdirSync(topicsDir)
      .filter((f) => f.endsWith(".md"))
      .sort()) {
      let content = readFileContents(session, `topics/${file}`);
      // P0-7: Auto-migrate stale self-referencing Links on disk
      const topicFilePath = `topics/${file}`;
      const selfRefRe = new RegExp(`\\*\\*Links\\*\\*: \\[\\[${escapeRegex(topicFilePath)}\\]\\]`);
      if (selfRefRe.test(content)) {
        content = content.replace(selfRefRe, "");
        writeFileAtomic(path.join(topicsDir, file), content);
      }
      // P2-1: Auto-heal topic files missing Author metadata header
      if (!/^\*\*Author\*\*:/m.test(content)) {
        const headingMatch = content.match(/^#{1,2}\s*\[([^\]]+)\]/m);
        if (headingMatch) {
          const agentName = headingMatch[1];
          const healed = `**Author**: ${agentName}\n**Created**: ${new Date().toISOString()}\n\n${content}`;
          writeFileAtomic(path.join(topicsDir, file), healed);
          content = healed;
        }
      }
      // Strip code blocks before metadata extraction (FP-004: regex inside code blocks)
      const contentWithoutCode = content.replace(/```[\s\S]*?```/g, '').replace(/`[^`]+`/g, '');
      const titleMatch = contentWithoutCode.match(/^#{1,2}\s+(.+)$/m);
      // P0-6: Anchor to line-start to prevent matching inside code blocks
      const authorMatch = contentWithoutCode.match(/^\*\*Author\*\*:\s*(.+)/m);
      const createdMatch = contentWithoutCode.match(/^\*\*Created\*\*:\s*(.+)/m);
      const repliesMatch = contentWithoutCode.match(/^\*\*Replies to\*\*:\s*\[\[([^\]]+)\]\]/m);
      let repliesTo: string | null = repliesMatch?.[1] || null;
      if (!repliesTo) {
        const linksMatch = contentWithoutCode.match(/^\*\*Links\*\*:\s*\[\[([^\]]+)\]\]/m);
        if (linksMatch) {
          const link = linksMatch[1];
          repliesTo = link.startsWith('topics/') ? link : `topics/${link}`;
        }
      }

      // Server-side repliesTo normalization (TODO 4): build lookup from topics
      const allTopicFiles = fs.existsSync(topicsDir)
        ? fs.readdirSync(topicsDir).filter((f: string) => f.endsWith(".md")).map((f: string) => `topics/${f}`)
        : [];
      // FP-004 fix: also include session-root .md files (summary-N.md, whiteboard.md) and project-root docs
      const sessionRoot = path.dirname(topicsDir);
      let sessionFiles: string[] = [];
      if (fs.existsSync(sessionRoot)) {
        sessionFiles = fs.readdirSync(sessionRoot)
          .filter((f: string) => f.endsWith(".md") && !f.startsWith("."))
          .map((f: string) => f);
      }
      // projectRoot = process.cwd() IS the project root for pi extensions.
      // path.resolve(sessionRoot, '..') goes to .pi/team-sessions/ — 2 levels too shallow.
      const projectRoot = process.cwd();
      const projectFiles = ["RUST_CORE_IMPLEMENTATION_PLAN.md"]
        .filter((f: string) => fs.existsSync(path.join(projectRoot, f)));
      const knownFiles = new Set([...allTopicFiles, ...sessionFiles, ...projectFiles]);
      // Round 174-178 (Alpha 212): warn once per unmatched link per session
      // — persisted module-level (was a per-render Set that re-warned on
      // every dashboard restart).
      let unmatchedWarns = unmatchedWarnsBySession.get(session.id);
      if (!unmatchedWarns) {
        unmatchedWarns = new Set<string>();
        unmatchedWarnsBySession.set(session.id, unmatchedWarns);
      }
      function normalizeRepliesTo(raw: string | null): string | null {
        if (!raw) return null;
        // Exact match
        if (knownFiles.has(raw)) return raw;
        // Try knownFiles with topics/ prefix
        const prefixed = raw.startsWith('topics/') ? raw : `topics/${raw}`;
        if (knownFiles.has(prefixed)) return prefixed;
        // Strip topics/ prefix and try bare filename.
        // Line 296 prepends topics/ to all wikilinks, but knownFiles has session files
        // (summary-N.md, whiteboard.md) and project files as bare names without prefix.
        if (raw.startsWith('topics/')) {
          const stripped = raw.slice(7);
          if (knownFiles.has(stripped)) return stripped;
          if (!stripped.endsWith('.md') && knownFiles.has(stripped + '.md')) return stripped + '.md';
        }
        // Try appending .md
        if (!raw.endsWith('.md')) {
          if (knownFiles.has(raw + '.md')) return raw + '.md';
          const withPrefixAndMd = `topics/${raw}.md`;
          if (knownFiles.has(withPrefixAndMd)) return withPrefixAndMd;
        }
        // Warn once per unmatched link, then silence
        if (!unmatchedWarns.has(raw)) {
          unmatchedWarns.add(raw);
          console.warn(`teammode: normalizeRepliesTo could not resolve "${raw}" — no exact match found`);
        }
        return null;
      }
      repliesTo = normalizeRepliesTo(repliesTo);

      // Extract wikilinks (skip directive links like VOTE:, PROPOSE:, etc.)
      const linkRegex = /\[\[([^\]]+)\]\]/g;
      const wikilinks: string[] = [];
      let match;
      while ((match = linkRegex.exec(content)) !== null) {
        const link = match[1];
        if (
          !/^(VOTE:|PROPOSE:|VERIFY:|APPROVE_SPAWN:|REJECT_SPAWN:)/i.test(link)
        ) {
          wikilinks.push(link);
        }
      }

      // Build dynamic agent name regex for cleanTitle stripping
      const agentNames = session.agents.map(a => a.name);
      const escapedNames = agentNames.map(n =>
        n.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
      );
      const agentPattern = escapedNames.length > 0
        ? new RegExp('^\\[(' + escapedNames.join('|') + ')\\]\\s*', 'i')
        : /^\[.*?\]\s*/;

      const rawTitle = titleMatch?.[1] || file;
      const rawAuthor = authorMatch?.[1]
        || ((rawTitle || '').match(/(?:^|^#{1,2}\s+)\[([^\]]+)\]/) || [])[1]
        || "unknown";

      // Content snippet: strip headers and metadata, take first 500 chars
      let snippet = content
        .split('\n')
        .filter(line => !line.startsWith('#') && !line.startsWith('**'))
        .join(' ')
        .trim()
        .slice(0, 500);
      if (!snippet) snippet = rawTitle;

      topics.push({
        file: `topics/${file}`,
        title: rawTitle,
        cleanTitle: rawTitle.replace(agentPattern, '').trim() || file,
        numericId: (file.match(/^(\d+)/) || [])[1] || '',
        author: rawAuthor,
        isHuman: /^conductor$/i.test(rawAuthor.trim()),
        created: createdMatch?.[1] || "",
        repliesTo: repliesTo,
        content: content,
        contentSnippet: snippet,
        wikilinks,
        depth: 0, // computed below
      });
    }
  }

  // Compute topic depths via BFS from root topics
  computeDepths(topics, session.id);

  // Read summary
  let summary = "";
  const summaryFile = path.join(whiteboardDir, "summary.md");
  if (fs.existsSync(summaryFile)) {
    summary = fs.readFileSync(summaryFile, "utf-8");
  }

  // Read round-specific summaries for collapsible sections
  const roundSummaries: Record<string, string> = {};
  if (fs.existsSync(whiteboardDir)) {
    for (const entry of fs.readdirSync(whiteboardDir)) {
      const match = entry.match(/^summary-(\d+)\.md$/);
      if (match) {
        roundSummaries[match[1]] = fs.readFileSync(path.join(whiteboardDir, entry), "utf-8");
      }
    }
  }

  const converged = consensus.votes.filter(
    (v: any) => v.type === "converged",
  ).length;

  return {
    id: session.id,
    topic: session.topic,
    state: session.state,
    agents: session.agents,
    converged,
    totalAgents: session.agents.length,
    topics,
    decisions: consensus.decisions,
    openQuestions: consensus.openQuestions,
    spawnProposals: consensus.spawnProposals,
    summary,
    roundSummaries,
    whiteboardDir,
    lastUpdate: Date.now(),
  };
}

function computeDepths(topics: TopicData[], sessionId: string): void {
  // Build lookup
  const byFile = new Map<string, TopicData>();
  for (const t of topics) byFile.set(t.file, t);

  // BFS from root topics (no repliesTo, repliesTo not found, or self-reference)
  const roots = topics.filter(
    (t) => !t.repliesTo || !byFile.has(t.repliesTo) || t.repliesTo === t.file,
  );
  const visited = new Set<string>();

  // Use an array-based queue
  const queue: { file: string; depth: number }[] = roots.map((r) => ({
    file: r.file,
    depth: 0,
  }));

  let qi = 0;
  while (qi < queue.length) {
    const { file, depth } = queue[qi++];
    if (visited.has(file)) continue;
    visited.add(file);
    const t = byFile.get(file);
    if (t) t.depth = depth;

    // Find children (topics that reply to this file)
    for (const child of topics) {
      if (child.repliesTo === file && !visited.has(child.file)) {
        queue.push({ file: child.file, depth: depth + 1 });
      }
    }
  }

  // Any remaining topics (cycles, etc.) get depth 0
  for (const t of topics) {
    if (!visited.has(t.file)) {
      // P1-7 + round-2 contract 8: warn about orphan topics not reached
      // by BFS — with the SAME warn-once-per-session dedup as
      // normalizeRepliesTo (the unmatchedWarnsBySession pattern). Without
      // it, every dashboard rebuild re-warns the same orphans — the
      // literal "I am flooded" (the 018 class).
      if (t.repliesTo) {
        let orphanWarns = orphanWarnsBySession.get(sessionId);
        if (!orphanWarns) {
          orphanWarns = new Set<string>();
          orphanWarnsBySession.set(sessionId, orphanWarns);
        }
        const key = `${t.file}->${t.repliesTo}`;
        if (!orphanWarns.has(key)) {
          orphanWarns.add(key);
          console.warn(`teammode: orphan topic ${t.file} — repliesTo "${t.repliesTo}" not found in thread tree`);
        }
      }
      t.depth = 0;
    }
  }
}

// ── HTML page ──────────────────────────────────────────────

function buildHtml(): string {
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Team Dashboard</title>
<!-- markdown-it -->
<script src="https://cdn.jsdelivr.net/npm/markdown-it@14/dist/markdown-it.min.js"></script>
<!-- highlight.js for code blocks -->
<link rel="stylesheet" href="https://cdnjs.cloudflare.com/ajax/libs/highlight.js/11.9.0/styles/github-dark.min.css">
<script src="https://cdnjs.cloudflare.com/ajax/libs/highlight.js/11.9.0/highlight.min.js"></script>
<!-- cytoscape.js (must load before dagre/cytoscape-dagre for auto-registration) -->
<script src="https://cdnjs.cloudflare.com/ajax/libs/cytoscape/3.28.1/cytoscape.min.js"></script>
<script src="https://cdn.jsdelivr.net/npm/dagre@0.8.5/dist/dagre.min.js"></script>
<script src="https://cdn.jsdelivr.net/npm/cytoscape-dagre@2/cytoscape-dagre.min.js"></script>
<style>
  :root {
    --bg: #0d1117;
    --surface: #161b22;
    --border: #30363d;
    --text: #c9d1d9;
    --muted: #8b949e;
    --accent: #58a6ff;
    --success: #3fb950;
    --warning: #d2991d;
    --error: #f85149;
    --tab-active-bg: #1c2333;
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
    background: var(--bg);
    color: var(--text);
    height: 100vh;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  /* ── Status bar ─────────────────────── */
  .status-bar {
    background: var(--surface);
    border-bottom: 1px solid var(--border);
    padding: 10px 16px;
    display: flex;
    gap: 16px;
    flex-wrap: wrap;
    align-items: center;
    flex-shrink: 0;
    min-height: 48px;
  }
  .status-item { display: flex; align-items: center; gap: 6px; }
  .status-dot {
    width: 8px; height: 8px; border-radius: 50%; display: inline-block;
  }
  .dot-active { background: var(--accent); }
  .dot-consensus { background: var(--warning); }
  .dot-complete { background: var(--success); }
  .dot-stopped { background: var(--muted); }
  .agent-tag {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 4px;
    padding: 2px 8px;
    font-size: 0.82em;
  }

  /* ── Main layout ────────────────────── */
  .main {
    display: flex;
    flex: 1;
    overflow: hidden;
  }

  /* ── Topics panel (left) ───────────── */
  .topics-panel {
    width: 300px;
    min-width: 240px;
    border-right: 1px solid var(--border);
    background: var(--surface);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  .topics-panel h2 {
    color: var(--accent);
    font-size: 0.95em;
    padding: 12px 14px 8px;
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }
  .topics-list {
    flex: 1;
    overflow-y: auto;
    padding: 4px 0;
  }
  .topic-item {
    padding: 8px 14px;
    cursor: pointer;
    border-left: 3px solid transparent;
    transition: background 0.15s, border-color 0.15s;
    font-size: 0.88em;
  }
  .topic-item:hover {
    background: rgba(88, 166, 255, 0.06);
  }
  .topic-item.active {
    border-left-color: var(--accent);
    background: rgba(88, 166, 255, 0.08);
  }
  .topic-item .topic-title {
    color: var(--text);
    margin-bottom: 2px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .topic-item .topic-meta {
    color: var(--muted);
    font-size: 0.78em;
    display: flex;
    gap: 8px;
  }
  .topic-depth-dot {
    display: inline-block;
    width: 7px; height: 7px;
    border-radius: 50%;
    margin-right: 4px;
    flex-shrink: 0;
    align-self: center;
  }

  /* ── Content panel (right) ─────────── */
  .content-panel {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    min-width: 0;
  }
  .tabs {
    display: flex;
    border-bottom: 1px solid var(--border);
    background: var(--surface);
    flex-shrink: 0;
  }
  .tabs button {
    background: none;
    border: none;
    color: var(--muted);
    padding: 10px 20px;
    cursor: pointer;
    font-size: 0.9em;
    border-bottom: 2px solid transparent;
    transition: color 0.15s, border-color 0.15s;
    font-family: inherit;
  }
  .tabs button:hover { color: var(--text); }
  .tabs button.active {
    color: var(--accent);
    border-bottom-color: var(--accent);
  }
  .tab-content {
    flex: 1;
    overflow: hidden;
    position: relative;
  }
  .tab-pane {
    display: none;
    position: absolute;
    inset: 0;
    overflow-y: auto;
    padding: 16px;
  }
  .tab-pane.active { display: block; }

  /* ═══ Board Tab ═══ */
  .board-container {
    display: flex;
    gap: 12px;
    overflow-x: auto;
    overflow-y: hidden;
    padding: 12px 16px;
    height: 100%;
    align-items: stretch;
  }
  .board-column {
    min-width: 280px;
    max-width: 350px;
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    gap: 0;
    overflow-y: auto;
  }
  .board-column-header {
    padding: 8px 12px;
    font-weight: 600;
    font-size: 0.85em;
    color: var(--accent);
    border-bottom: 1px solid var(--border);
    margin-bottom: 4px;
    display: flex;
    align-items: center;
    gap: 6px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .board-column-header .thread-badge {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 1px 8px;
    font-size: 0.75em;
    color: var(--muted);
    white-space: nowrap;
    flex-shrink: 0;
  }
  .board-card {
    background: var(--surface);
    border: 1px solid var(--border);
    border-left: 3px solid var(--border);
    border-radius: 0 6px 6px 0;
    padding: 10px 12px;
    margin: 0 0 4px 0;
    cursor: pointer;
    transition: background 0.15s, border-color 0.15s;
    font-size: 0.85em;
  }
  .board-card:hover {
    background: #1c2333;
    border-color: var(--muted);
  }
  .board-card.is-human {
    border-left-color: #d2991d;
    border-left-width: 4px;
    background: rgba(210, 153, 29, 0.05);
  }
  .board-card .card-title {
    color: var(--text);
    font-weight: 500;
    margin-bottom: 4px;
    line-height: 1.3;
  }
  .board-card .card-meta {
    color: var(--muted);
    font-size: 0.78em;
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
    margin-bottom: 4px;
  }
  .board-card .card-snippet {
    color: var(--muted);
    font-size: 0.75em;
    line-height: 1.4;
    overflow: hidden;
    display: -webkit-box;
    -webkit-line-clamp: 2;
    -webkit-box-orient: vertical;
    max-height: 2.8em;
  }
  .board-card .card-chips {
    display: flex;
    gap: 4px;
    flex-wrap: wrap;
    margin-top: 6px;
  }
  .board-card .card-chip {
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 3px;
    padding: 1px 6px;
    font-size: 0.7em;
    color: var(--accent);
    cursor: pointer;
    transition: background 0.15s;
  }
  .board-card .card-chip:hover {
    background: rgba(88, 166, 255, 0.15);
  }

  /* ── Highlight flash (Bug F fix) ── */
  .highlight-flash {
    animation: board-flash 2s ease-out;
  }
  @keyframes board-flash {
    0% { box-shadow: 0 0 0 4px var(--accent); background: rgba(88, 166, 255, 0.15); }
    100% { box-shadow: 0 0 0 0 transparent; background: var(--surface); }
  }

  /* ── Responsive board ── */
  @media (max-width: 900px) {
    .board-container { flex-direction: column; overflow-x: hidden; overflow-y: auto; }
    .board-column { max-width: none; min-width: 0; overflow-y: visible; }
  }

  /* ── Graph pane ────────────────────── */
  #cy-container {
    width: 100%;
    height: 100%;
    background: var(--bg);
  }

  /* ── Summary / list panes ──────────── */
  .summary-card {
    background: #0d2b1a;
    border: 1px solid var(--success);
    border-radius: 6px;
    padding: 14px 18px;
  }
  .summary-rendered {
    font-size: 0.9em;
    line-height: 1.6;
  }
  .summary-rendered h1 { font-size: 1.3em; color: var(--accent); margin: 12px 0 6px; }
  .summary-rendered h2 { font-size: 1.1em; color: var(--accent); margin: 12px 0 6px; border-bottom: 1px solid var(--border); padding-bottom: 4px; }
  .summary-rendered h3 { font-size: 1em; color: var(--text); margin: 10px 0 4px; }
  .summary-rendered p { margin: 4px 0 8px; }
  .summary-rendered ul, .summary-rendered ol { padding-left: 24px; margin: 4px 0 8px; }
  .summary-rendered li { margin: 2px 0; }
  .summary-rendered code {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 3px;
    padding: 1px 5px;
    font-size: 0.9em;
  }
  .summary-rendered pre {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 12px;
    overflow-x: auto;
    margin: 8px 0;
  }
  .summary-rendered pre code {
    background: none;
    border: none;
    padding: 0;
  }
  .summary-rendered blockquote {
    border-left: 3px solid var(--accent);
    padding-left: 12px;
    color: var(--muted);
    margin: 8px 0;
  }
  .summary-rendered table {
    border-collapse: collapse;
    width: 100%;
    margin: 8px 0;
  }
  .summary-rendered th, .summary-rendered td {
    border: 1px solid var(--border);
    padding: 6px 10px;
    text-align: left;
  }
  .summary-rendered th { background: var(--surface); }

  .question-item, .decision-item {
    padding: 8px 0;
    font-size: 0.9em;
    border-bottom: 1px solid var(--border);
  }
  .decision-item { color: var(--success); }

  .empty-state {
    color: var(--muted);
    font-style: italic;
    padding: 12px 0;
  }

  /* ── Side panel (topic detail) ─────── */
  .side-panel-overlay {
    position: fixed;
    inset: 0;
    background: rgba(0,0,0,0.4);
    z-index: 90;
    display: none;
  }
  .side-panel-overlay.open { display: block; }
  .side-panel {
    position: fixed;
    top: 0;
    right: 0;
    width: 48%;
    min-width: 420px;
    height: 100vh;
    background: var(--surface);
    border-left: 1px solid var(--border);
    transform: translateX(100%);
    transition: transform 0.28s ease;
    z-index: 100;
    display: flex;
    flex-direction: column;
    box-shadow: -4px 0 24px rgba(0,0,0,0.5);
  }
  .side-panel.open { transform: translateX(0); }
  .side-panel-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 12px 18px;
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }
  .side-panel-header h3 {
    color: var(--accent);
    font-size: 1em;
  }
  .side-panel-header .close-btn {
    background: none;
    border: 1px solid var(--border);
    color: var(--muted);
    width: 28px; height: 28px;
    border-radius: 4px;
    cursor: pointer;
    font-size: 1.1em;
    display: flex;
    align-items: center;
    justify-content: center;
    transition: color 0.15s, border-color 0.15s;
  }
  .side-panel-header .close-btn:hover {
    color: var(--text);
    border-color: var(--muted);
  }
  .side-panel-body {
    flex: 1;
    overflow-y: auto;
    padding: 16px 18px;
  }
  .side-panel-body .topic-rendered {
    font-size: 0.9em;
    line-height: 1.6;
  }
  .side-panel-body .topic-rendered h1 { font-size: 1.2em; color: var(--accent); margin-bottom: 10px; }
  .side-panel-body .topic-rendered h2 { font-size: 1.05em; color: var(--accent); margin: 12px 0 6px; }
  .side-panel-body .topic-rendered h3 { font-size: 0.95em; margin: 10px 0 4px; }
  .side-panel-body .topic-rendered p { margin: 4px 0 8px; }
  .side-panel-body .topic-rendered ul, .side-panel-body .topic-rendered ol { padding-left: 24px; margin: 4px 0 8px; }
  .side-panel-body .topic-rendered li { margin: 2px 0; }
  .side-panel-body .topic-rendered code {
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 3px;
    padding: 1px 5px;
    font-size: 0.9em;
  }
  .side-panel-body .topic-rendered pre {
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 12px;
    overflow-x: auto;
    margin: 8px 0;
  }
  .side-panel-body .topic-rendered pre code {
    background: none;
    border: none;
    padding: 0;
  }
  .side-panel-body .topic-rendered blockquote {
    border-left: 3px solid var(--accent);
    padding-left: 12px;
    color: var(--muted);
    margin: 8px 0;
  }
  .side-panel-body .topic-rendered a {
    color: var(--accent);
    text-decoration: none;
  }
  .side-panel-body .topic-rendered a:hover { text-decoration: underline; }
  .side-panel .topic-meta-row {
    color: var(--muted);
    font-size: 0.8em;
    margin-bottom: 12px;
    display: flex;
    gap: 12px;
    flex-wrap: wrap;
  }

  /* ═══ Search Bar ═══ */
  .search-bar {
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    display: flex; gap: 6px; flex-shrink: 0;
  }
  .search-bar input {
    flex: 1;
    background: var(--bg); border: 1px solid var(--border);
    border-radius: 4px; padding: 6px 10px;
    color: var(--text); font-size: 0.85em; font-family: inherit;
    outline: none; transition: border-color 0.15s;
  }
  .search-bar input:focus { border-color: var(--accent); }
  .search-bar input::placeholder { color: var(--muted); }
  .search-clear {
    background: none; border: 1px solid var(--border);
    color: var(--muted); border-radius: 4px;
    cursor: pointer; padding: 4px 8px; font-size: 0.85em;
  }
  .search-clear:hover { color: var(--text); }
  mark {
    background: rgba(88,166,255,0.25); color: var(--accent);
    border-radius: 2px; padding: 0 1px;
  }

  /* ═══ Human badge ═══ */
  .human-badge {
    margin-left: 4px; opacity: 0.75; font-size: 0.85em;
  }

  /* ── Misc ──────────────────────────── */
  .connecting { color: var(--warning); font-size: 0.8em; }
  .connected { color: var(--success); font-size: 0.8em; }
  .vote-count { font-variant-numeric: tabular-nums; }

  /* ── Responsive ────────────────────── */
  @media (max-width: 700px) {
    .topics-panel { width: 200px; min-width: 160px; }
    .side-panel { width: 100%; min-width: unset; }
  }
</style>
</head>
<body>

<!-- Status bar -->
<div class="status-bar" id="status">
  <span class="connecting" id="conn-status">Connecting...</span>
</div>

<!-- Main layout -->
<div class="main">
  <!-- Left: Topics list -->
  <div class="topics-panel">
    <h2>📋 Topics</h2>
    <div class="search-bar">
      <input type="text" id="search-input"
        placeholder="🔍 Search by title, #number, author..."
        autocomplete="off"
        oninput="handleSearch(this.value)" />
      <button id="search-clear" class="search-clear"
        onclick="document.getElementById('search-input').value='';handleSearch('');"
        title="Clear search">✕</button>
    </div>
    <div class="topics-list" id="topics-list">
      <span class="empty-state" style="padding:12px 14px;">No topics yet.</span>
    </div>
  </div>

  <!-- Right: Tabbed content -->
  <div class="content-panel">
    <div class="tabs">
      <button data-tab="board" class="active">📋 Board</button>
      <button data-tab="connections">🔗 Connections</button>
      <button data-tab="summary">📝 Summary</button>
    </div>
    <div class="tab-content">
      <div class="tab-pane active" id="tab-board">
        <div class="board-container" id="board-container">
          <span class="empty-state">No topics yet.</span>
        </div>
      </div>
      <div class="tab-pane" id="tab-connections">
        <div id="cy-container"></div>
      </div>
      <div class="tab-pane" id="tab-summary">
        <span class="empty-state">No summary yet.</span>
      </div>
    </div>
  </div>
</div>

<!-- Side panel (topic detail) -->
<div class="side-panel-overlay" id="side-overlay"></div>
<div class="side-panel" id="side-panel">
  <div class="side-panel-header">
    <h3 id="side-title">Topic</h3>
    <button class="close-btn" id="side-close">✕</button>
  </div>
  <div class="side-panel-body">
    <div class="topic-meta-row" id="side-meta"></div>
    <div class="topic-rendered" id="side-content"></div>
  </div>
</div>

<script>
// ── Init markdown-it with wikilink plugin ─────────────────
const md = window.markdownit({
  html: false,
  linkify: true,
  typographer: true,
  highlight: function(str, lang) {
    if (lang && hljs.getLanguage(lang)) {
      try {
        return hljs.highlight(str, { language: lang }).value;
      } catch (_) {}
    }
    try {
      return hljs.highlightAuto(str).value;
    } catch (_) {}
    return '';
  }
});

// Wikilink plugin: [[target]] → clickable link
md.core.ruler.after('inline', 'wikilinks', function(state) {
  state.tokens.forEach(function(blockToken) {
    if (blockToken.type === 'inline' && blockToken.children) {
      const children = blockToken.children;
      const newChildren = [];
      let i = 0;
      while (i < children.length) {
        // Look for [[ pattern across text tokens
        if (children[i].type === 'text' && children[i].content.includes('[[')) {
          const text = children[i].content;
          let lastIdx = 0;
          const regex = /\\[\\[([^\\]]+)\\]\\]/g;
          let match;
          while ((match = regex.exec(text)) !== null) {
            // Text before match
            if (match.index > lastIdx) {
              const tok = new state.Token('text', '', 0);
              tok.content = text.slice(lastIdx, match.index);
              newChildren.push(tok);
            }
            // Wikilink → link_open + text + link_close
            const href = match[1];
            const linkOpen = new state.Token('link_open', 'a', 1);
            linkOpen.attrs = [['href', '#topic:' + encodeURIComponent(href)]];
            linkOpen.attrSet('class', 'wikilink');
            newChildren.push(linkOpen);
            const linkText = new state.Token('text', '', 0);
            linkText.content = href;
            newChildren.push(linkText);
            const linkClose = new state.Token('link_close', 'a', -1);
            newChildren.push(linkClose);
            lastIdx = match.index + match[0].length;
          }
          if (lastIdx < text.length) {
            const tok = new state.Token('text', '', 0);
            tok.content = text.slice(lastIdx);
            newChildren.push(tok);
          }
        } else {
          newChildren.push(children[i]);
        }
        i++;
      }
      blockToken.children = newChildren;
    }
  });
});

function renderMd(src) {
  return md.render(src || '');
}

// ── Depth colors ──────────────────────────────────────────
const DEPTH_COLORS = [
  '#58a6ff', // 0 - blue
  '#3fb950', // 1 - green
  '#bc8cff', // 2 - purple
  '#d2991d', // 3 - yellow
  '#f0883e', // 4 - orange
  '#f85149', // 5+ - red
];
function depthColor(d) { return DEPTH_COLORS[Math.min(d, DEPTH_COLORS.length - 1)]; }

// ── State ─────────────────────────────────────────────────
let currentData = null;
let cy = null;
let activeTopic = null;
let topicsMap = {};

// ── SSE ───────────────────────────────────────────────────
const evtSource = new EventSource('/events');
var processingUpdate = false;

evtSource.addEventListener('init', function(e) {
  currentData = JSON.parse(e.data);
  renderAll(currentData, true);
});

evtSource.addEventListener('update', function(e) {
  if (processingUpdate) return;
  processingUpdate = true;
  currentData = JSON.parse(e.data);
  renderAll(currentData, false);
  processingUpdate = false;
});
evtSource.onopen = function() { document.getElementById('conn-status').textContent = '● Live'; document.getElementById('conn-status').className = 'connected'; };
evtSource.onerror = function() { document.getElementById('conn-status').textContent = '● Reconnecting...'; document.getElementById('conn-status').className = 'connecting'; };

// ── Tab switching ─────────────────────────────────────────
document.querySelectorAll('.tabs button').forEach(function(btn) {
  btn.addEventListener('click', function() {
    // Fix R1: capture board scroll BEFORE switching away (element is still visible)
    var prevActive = document.querySelector('.tabs button.active');
    if (prevActive && prevActive.getAttribute('data-tab') === 'board') {
      var bc = document.getElementById('board-container');
      if (bc) USER_STATE.boardScroll = bc.scrollLeft;
    }

    document.querySelectorAll('.tabs button').forEach(function(b) { b.classList.remove('active'); });
    btn.classList.add('active');
    var tabId = 'tab-' + btn.getAttribute('data-tab');
    document.querySelectorAll('.tab-pane').forEach(function(p) { p.classList.remove('active'); });
    var pane = document.getElementById(tabId);
    if (pane) pane.classList.add('active');
    if (btn.getAttribute('data-tab') === 'connections' && cy) {
      setTimeout(function() { cy.resize(); cy.fit(30); }, 100);
    }
  });
});

// ── Side panel ────────────────────────────────────────────
document.getElementById('side-close').addEventListener('click', closeSidePanel);
document.getElementById('side-overlay').addEventListener('click', closeSidePanel);

function openSidePanel(topic) {
  activeTopic = topic;
  document.getElementById('side-title').textContent = topic.title;
  document.getElementById('side-meta').innerHTML =
    '<span>By <strong>' + esc(topic.author) + '</strong></span>' +
    (topic.created ? '<span>' + esc(topic.created) + '</span>' : '') +
    (topic.repliesTo ? '<span>↩ ' + esc(topic.repliesTo) + '</span>' : '');
  document.getElementById('side-content').innerHTML = renderMd(topic.content);
  document.getElementById('side-panel').classList.add('open');
  document.getElementById('side-overlay').classList.add('open');

  // Highlight active topic in list
  document.querySelectorAll('.topic-item').forEach(function(el) {
    el.classList.toggle('active', el.getAttribute('data-file') === topic.file);
  });
}

function closeSidePanel() {
  document.getElementById('side-panel').classList.remove('open');
  document.getElementById('side-overlay').classList.remove('open');
  activeTopic = null;
  document.querySelectorAll('.topic-item').forEach(function(el) { el.classList.remove('active'); });
}

// ── Wikilink click handler (shared) ─────────────────────

function handleWikilinkClick(e) {
  var target = e.target;
  while (target && target !== e.currentTarget) {
    if (target.tagName === 'A' && target.getAttribute('href') && target.getAttribute('href').startsWith('#topic:')) {
      e.preventDefault();
      var topicFile = decodeURIComponent(target.getAttribute('href').slice(7));
      var topic = topicsMap[topicFile];
      if (topic) {
        openSidePanel(topic);
      } else {
        for (var key in topicsMap) {
          if (key.includes(topicFile) || topicFile.includes(key)) {
            openSidePanel(topicsMap[key]);
            return;
          }
        }
      }
      return;
    }
    target = target.parentElement;
  }
}

document.getElementById('side-content').addEventListener('click', handleWikilinkClick);
document.getElementById('tab-summary').addEventListener('click', handleWikilinkClick);

// ── State Management ────────────────────────────────────

var USER_STATE = {
  activeTab: 'board',
  openSidePanelFile: null,
  expandedRounds: [],
  summaryScroll: 0,
  searchQuery: '',
  graphZoom: 1,
  graphPan: { x: 0, y: 0 },
  sideScroll: 0,
  topicScroll: 0,
  boardScroll: 0,
};

function captureState() {
  var activeTab = document.querySelector('.tabs button.active');
  USER_STATE.activeTab = activeTab ? activeTab.getAttribute('data-tab') : 'board';

  USER_STATE.openSidePanelFile = activeTopic ? activeTopic.file : null;
  var sideContent = document.getElementById('side-content');
  USER_STATE.sideScroll = sideContent ? sideContent.scrollTop : 0;

  USER_STATE.expandedRounds = [];
  document.querySelectorAll('#tab-summary details[open]').forEach(function(d) {
    var s = d.querySelector('summary');
    if (s) {
      var match = s.textContent.match(/Round\s+(\d+)/);
      if (match) USER_STATE.expandedRounds.push(match[1]);
    }
  });
  var summaryPane = document.getElementById('tab-summary');
  if (summaryPane && summaryPane.classList.contains('active')) {
    USER_STATE.summaryScroll = summaryPane.scrollTop;
  }

  var searchInput = document.getElementById('search-input');
  USER_STATE.searchQuery = searchInput ? searchInput.value : '';

  var topicList = document.getElementById('topics-list');
  USER_STATE.topicScroll = topicList ? topicList.scrollTop : 0;

  // Only capture board scroll when board tab is visible (hidden elements return 0)
  var boardTabPane = document.getElementById('tab-board');
  if (boardTabPane && boardTabPane.classList.contains('active')) {
    var boardContainer = document.getElementById('board-container');
    USER_STATE.boardScroll = boardContainer ? boardContainer.scrollLeft : 0;
  }

  if (cy) {
    USER_STATE.graphZoom = cy.zoom();
    USER_STATE.graphPan = cy.pan();
  }
}

function restoreState() {
  var activeTab = USER_STATE.activeTab;
  document.querySelectorAll('.tabs button').forEach(function(b) {
    b.classList.toggle('active', b.getAttribute('data-tab') === activeTab);
  });
  document.querySelectorAll('.tab-pane').forEach(function(p) {
    p.classList.toggle('active', p.id === 'tab-' + activeTab);
  });

  if (USER_STATE.openSidePanelFile && topicsMap[USER_STATE.openSidePanelFile]) {
    openSidePanel(topicsMap[USER_STATE.openSidePanelFile]);
    requestAnimationFrame(function() {
      var sc = document.getElementById('side-content');
      if (sc) sc.scrollTop = USER_STATE.sideScroll || 0;
    });
  }

  var expandedRounds = USER_STATE.expandedRounds || [];
  document.querySelectorAll('#tab-summary details').forEach(function(d) {
    var s = d.querySelector('summary');
    if (s) {
      var match = s.textContent.match(/Round\s+(\d+)/);
      if (match && expandedRounds.indexOf(match[1]) >= 0) {
        d.setAttribute('open', '');
      }
    }
  });
  var summaryPane = document.getElementById('tab-summary');
  if (summaryPane && USER_STATE.summaryScroll) {
    summaryPane.scrollTop = USER_STATE.summaryScroll;
  }

  var searchInput = document.getElementById('search-input');
  if (searchInput && USER_STATE.searchQuery) {
    searchInput.value = USER_STATE.searchQuery;
    handleSearch(USER_STATE.searchQuery);
  }

  var topicList = document.getElementById('topics-list');
  if (topicList && USER_STATE.topicScroll) {
    topicList.scrollTop = USER_STATE.topicScroll;
  }

  // Restore board scroll position when the board tab is active
  var boardTabPane = document.getElementById('tab-board');
  if (boardTabPane && boardTabPane.classList.contains('active')) {
    var boardContainer = document.getElementById('board-container');
    if (boardContainer && USER_STATE.boardScroll) {
      boardContainer.scrollLeft = USER_STATE.boardScroll;
    }
  }
}

// ── Thread Assignment ────────────────────────────────────

function computeThreadRoot(file, byFile) {
  var visited = new Set();
  var current = byFile[file];
  while (current && current.repliesTo && byFile[current.repliesTo]) {
    if (visited.has(current.file)) return current.file; // cycle guard
    visited.add(current.file);
    current = byFile[current.repliesTo];
  }
  return current ? current.file : file;
}

function assignThreads(topics) {
  var byFile = {};
  topics.forEach(function(t) { byFile[t.file] = t; });

  // Normalize repliesTo to match byFile key format (topics/NNN-name.md)
  // Markdown metadata may store [[001-foo]] without topics/ prefix or .md extension
  topics.forEach(function(t) {
    if (!t.repliesTo) return;
    if (byFile[t.repliesTo]) return;
    var withPrefix = 'topics/' + t.repliesTo.replace(/^topics\\//, '');
    if (byFile[withPrefix]) { t.repliesTo = withPrefix; return; }
    if (!t.repliesTo.endsWith('.md')) {
      if (byFile[t.repliesTo + '.md']) { t.repliesTo = t.repliesTo + '.md'; return; }
      if (byFile[withPrefix + '.md']) { t.repliesTo = withPrefix + '.md'; return; }
    }
    var lower = t.repliesTo.toLowerCase();
    for (var key in byFile) {
      if (key.toLowerCase().includes(lower)) { t.repliesTo = key; return; }
    }
  });

  // Assign thread root + cache resolved wikilinks for each topic (Bug 4 fix)
  topics.forEach(function(t) {
    t._threadRoot = computeThreadRoot(t.file, byFile);
    t._resolvedWikilinks = (t.wikilinks || []).map(function(wl) {
      return resolveWikilink(wl, t.file);
    }).filter(function(f) { return f && f !== t.file && byFile[f]; });
  });

  // Compute reply stats per thread root (Bug J fix)
  var threadStats = {};
  topics.forEach(function(t) {
    var root = t._threadRoot;
    if (!threadStats[root]) threadStats[root] = { replyCount: 0, maxDepth: 0 };
    if (t.depth > 0) threadStats[root].replyCount++;
    if (t.depth > threadStats[root].maxDepth) threadStats[root].maxDepth = t.depth;
  });

  // Group by root, sort within group by depth
  var groups = {};
  topics.forEach(function(t) {
    if (!groups[t._threadRoot]) groups[t._threadRoot] = [];
    groups[t._threadRoot].push(t);
  });
  Object.keys(groups).forEach(function(root) {
    groups[root].sort(function(a, b) {
      if (a.depth !== b.depth) return a.depth - b.depth;
      return (parseInt(a.numericId) || 0) - (parseInt(b.numericId) || 0);
    });
  });

  // Sort threads: human roots first, then by reply count desc
  var sortedRoots = Object.keys(groups).sort(function(a, b) {
    var rootA = byFile[a];
    var rootB = byFile[b];
    if (rootA && rootA.isHuman && (!rootB || !rootB.isHuman)) return -1;
    if (rootB && rootB.isHuman && (!rootA || !rootA.isHuman)) return 1;
    var countA = groups[a].length;
    var countB = groups[b].length;
    return countB - countA;
  });

  return { groups: groups, sortedRoots: sortedRoots, byFile: byFile, threadStats: threadStats };
}

// ── Render All ────────────────────────────────────────────

function renderAll(d, isInit) {
  if (!isInit) captureState();

  currentData = d;
  topicsMap = {};
  (d.topics || []).forEach(function(t) { topicsMap[t.file] = t; });

  // Bug 1 fix: compute thread assignments ONCE
  var threadData = assignThreads(d.topics);

  renderStatus(d);
  renderTopicsList(d);
  renderSummary(d);
  renderBoardView(d, threadData);
  renderConnectionsView(d, isInit, threadData);

  if (!isInit) restoreState();
}

// ── Status bar ────────────────────────────────────────────
function renderStatus(d) {
  var stateClass = 'dot-active';
  if (d.state === 'complete') stateClass = 'dot-complete';
  else if (d.state === 'stopped') stateClass = 'dot-stopped';
  else if (d.state === 'consensus' || d.state === 'converged' || d.state === 'summarizing' || d.state === 'verifying') stateClass = 'dot-consensus';

  var agentsHtml = (d.agents || []).map(function(a) {
    return '<span class="agent-tag">' + esc(a.name) + ' (' + esc(a.role) + ')</span>';
  }).join(' ');

  document.getElementById('status').innerHTML =
    '<span class="status-item"><span class="status-dot ' + stateClass + '"></span><strong>' + esc(d.state) + '</strong></span>' +
    '<span class="status-item">Topic: ' + esc((d.topic || '').slice(0, 80)) + '</span>' +
    '<span class="status-item">Votes: <span class="vote-count">' + (d.converged || 0) + '/' + (d.totalAgents || 0) + '</span></span>' +
    '<span class="status-item">' + agentsHtml + '</span>' +
    '<span class="connected" id="conn-status">● Live</span>';
}

// ── Topics list ───────────────────────────────────────────
function renderTopicsList(d) {
  var container = document.getElementById('topics-list');
  var topics = d.topics || [];

  // When search is active, delegate to filtered render (preserves highlights across SSE)
  var searchInput = document.getElementById('search-input');
  if (searchInput && searchInput.value.trim()) {
    renderTopicsListFiltered(filterTopics(searchInput.value, topics), searchInput.value);
    return;
  }

  if (topics.length === 0) {
    container.innerHTML = '<span class="empty-state" style="padding:12px 14px;">No topics yet.</span>';
    return;
  }

  container.innerHTML = topics.map(function(t) {
    var dotColor = depthColor(t.depth || 0);
    var humanBadge = t.isHuman ? '<span class="human-badge" title="Human guidance">💬</span>' : '';
    return '<div class="topic-item' + (activeTopic && activeTopic.file === t.file ? ' active' : '') + '" data-file="' + escAttr(t.file) + '">' +
      '<div class="topic-title">' +
        '<span class="topic-depth-dot" style="background:' + dotColor + '"></span>' +
        esc(t.cleanTitle) + ' ' + humanBadge +
      '</div>' +
      '<div class="topic-meta">' +
        '<span class="topic-id">#' + esc(t.numericId) + '</span>' +
        '<span>· by ' + esc(t.author) + '</span>' +
        '<span>· depth ' + t.depth + '</span>' +
      '</div>' +
    '</div>';
  }).join('');

  // Click handler
  container.querySelectorAll('.topic-item').forEach(function(el) {
    el.addEventListener('click', function() {
      var file = el.getAttribute('data-file');
      var topic = topicsMap[file];
      if (topic) openSidePanel(topic);
    });
  });
}

var _lastSummaryData = null;

// ── Summary tab ───────────────────────────────────────────
function renderSummary(d) {
  var currentData = JSON.stringify({ summary: d.summary, roundSummaries: d.roundSummaries });
  if (currentData === _lastSummaryData) return;
  _lastSummaryData = currentData;

  var pane = document.getElementById('tab-summary');
  var html = '';
  if (d.summary) {
    html += '<div class="summary-card"><div class="summary-rendered">' + renderMd(d.summary) + '</div></div>';
  }
  // Round summaries as collapsible sections
  if (d.roundSummaries) {
    var rounds = Object.keys(d.roundSummaries).sort(function(a, b) { return parseInt(a) - parseInt(b); });
    for (var i = 0; i < rounds.length; i++) {
      var r = rounds[i];
      html += '<details class="summary-card" style="margin-top:8px">' +
        '<summary style="cursor:pointer;font-weight:bold;color:var(--accent);padding:8px">📋 Round ' + r + '</summary>' +
        '<div class="summary-rendered" style="padding:8px">' + renderMd(d.roundSummaries[r]) + '</div></details>';
    }
  }
  // Save open/closed state of round summary details before DOM rebuild
  var openRounds = [];
  var detailsEls = pane.querySelectorAll('details');
  for (var di = 0; di < detailsEls.length; di++) {
    if (detailsEls[di].hasAttribute('open')) {
      var sm = detailsEls[di].querySelector('summary');
      if (sm) {
        var rm = sm.textContent.match(/Round\s+(\d+)/);
        if (rm) openRounds.push(rm[1]);
      }
    }
  }

  if (!html) {
    pane.innerHTML = '<span class="empty-state">No summary yet.</span>';
  } else {
    pane.innerHTML = html;
  }

  // Restore open state of matching round details
  if (openRounds.length > 0) {
    var newDetails = pane.querySelectorAll('details');
    for (var nd = 0; nd < newDetails.length; nd++) {
      var ns = newDetails[nd].querySelector('summary');
      if (ns) {
        var nrm = ns.textContent.match(/Round\s+(\d+)/);
        if (nrm && openRounds.indexOf(nrm[1]) >= 0) {
          newDetails[nd].setAttribute('open', '');
        }
      }
    }
  }
}

/* renderGraph() removed in favor of renderBoardView() + renderConnectionsView().
   See team-ms5e6y0h session for review rationale. */

// ── Board View ───────────────────────────────────────────

function renderBoardView(d, threadData) {
  // Fix R3: skip DOM rebuild when board tab is hidden (preserves scroll,
  // avoids wasted work on every SSE update regardless of active tab)
  var boardTab = document.getElementById('tab-board');
  if (boardTab && !boardTab.classList.contains('active')) return;

  var topics = d.topics || [];
  if (topics.length === 0) {
    document.getElementById('board-container').innerHTML =
      '<span class="empty-state" style="padding:12px 14px;">No topics yet.</span>';
    return;
  }

  var groups = threadData.groups;
  var sortedRoots = threadData.sortedRoots;
  var byFile = threadData.byFile;
  var threadStats = threadData.threadStats;

  // Bug 14 fix: save scroll BEFORE innerHTML replacement
  // (Only reached when board tab is active, so scrollLeft is meaningful)
  var container = document.getElementById('board-container');
  var savedScrollLeft = container ? container.scrollLeft : 0;

  var html = '';
  for (var i = 0; i < sortedRoots.length; i++) {
    var root = sortedRoots[i];
    var threadTopics = groups[root] || [];
    var rootTopic = byFile[root];
    var rootTitle = rootTopic
      ? truncate(rootTopic.cleanTitle || rootTopic.title, 30)
      : truncate(root.replace(/^topics\\//, ''), 30);
    var isHumanThread = rootTopic && rootTopic.isHuman;
    var stats = threadStats[root] || { replyCount: 0, maxDepth: 0 };

    html += '<div class="board-column" data-thread-root="' + escAttr(root) + '">';
    html += '<div class="board-column-header">';
    if (isHumanThread) html += '💬 ';
    html += esc(rootTitle);
    html += '<span class="thread-badge">' + (stats.replyCount) + ' replies, d' + stats.maxDepth + '</span>';
    html += '</div>';

    for (var j = 0; j < threadTopics.length; j++) {
      var t = threadTopics[j];
      var depthClr = depthColor(t.depth || 0);
      var humanClass = t.isHuman ? ' is-human' : '';

      html += '<div class="board-card' + humanClass + '" data-file="' + escAttr(t.file) +
        '" style="border-left-color:' + depthClr + '">';
      html += '<div class="card-title">';
      if (t.isHuman) html += '💬 ';
      html += esc(t.cleanTitle || t.title);
      html += '</div>';
      html += '<div class="card-meta">';
      html += '<span>#' + esc(t.numericId) + '</span>';
      html += '<span>by ' + esc(t.author) + '</span>';
      html += '<span>depth ' + t.depth + '</span>';
      html += '</div>';
      if (t.contentSnippet) {
        html += '<div class="card-snippet">' + esc(t.contentSnippet).slice(0, 100) + '</div>';
      }
      // Cross-thread wikilink chips (uses cached _resolvedWikilinks)
      var crossRefs = getCrossThreadRefs(t, byFile);
      if (crossRefs.length > 0) {
        html += '<div class="card-chips">';
        for (var k = 0; k < Math.min(crossRefs.length, 3); k++) {
          var ref = crossRefs[k];
          html += '<span class="card-chip" data-ref="' + escAttr(ref.file) +
            '" title="' + escAttr(ref.cleanTitle || ref.title || '') + '">🔗 ' +
            esc(truncate(ref.cleanTitle || ref.title || ref.file, 20)) + '</span>';
        }
        if (crossRefs.length > 3) {
          html += '<span class="card-chip">+' + (crossRefs.length - 3) + ' more</span>';
        }
        html += '</div>';
      }
      html += '</div>';
    }
    html += '</div>';
  }

  container.innerHTML = html;
  // Bug 14 fix: restore scroll immediately after innerHTML
  container.scrollLeft = savedScrollLeft;

  // Click handlers
  container.querySelectorAll('.board-card').forEach(function(card) {
    card.addEventListener('click', function(e) {
      if (e.target.classList.contains('card-chip')) return;
      var file = card.getAttribute('data-file');
      var topic = topicsMap[file];
      if (topic) openSidePanel(topic);
    });
  });

  // Chip click handlers — navigate to referenced thread
  container.querySelectorAll('.card-chip[data-ref]').forEach(function(chip) {
    chip.addEventListener('click', function(e) {
      e.stopPropagation();
      var refFile = chip.getAttribute('data-ref');
      var topic = topicsMap[refFile];
      // Fix R4: refFile is already normalized by resolveWikilink(),
      // so topicsMap[refFile] always finds the topic — no fallback needed
      if (topic) navigateToThread(topic);
    });
  });
}

function getCrossThreadRefs(topic, byFile) {
  var myRoot = topic._threadRoot;
  var refs = [];
  var seen = {};
  (topic._resolvedWikilinks || []).forEach(function(target) {
    if (byFile[target] && byFile[target]._threadRoot !== myRoot && !seen[target]) {
      seen[target] = true;
      refs.push(byFile[target]);
    }
  });
  return refs;
}

// ── Connections Graph ────────────────────────────────────

function extractGraphNodes(topics) {
  var byFile = {};
  topics.forEach(function(t) { byFile[t.file] = t; });

  var visibleNodes = {};

  // Phase 1: roots always visible
  topics.forEach(function(t) {
    if (!t.repliesTo || !byFile[t.repliesTo]) {
      visibleNodes[t.file] = t;
    }
  });

  // Phase 2: non-root nodes with outgoing cross-thread wikilinks
  topics.forEach(function(t) {
    if (visibleNodes[t.file]) return;
    var hasCrossRef = (t._resolvedWikilinks || []).some(function(target) {
      return byFile[target] && byFile[target]._threadRoot !== t._threadRoot;
    });
    if (hasCrossRef) visibleNodes[t.file] = t;
  });

  // Bug BJ fix — Phase 3: also include targets of cross-thread wikilinks
  var extraNodes = {};
  Object.keys(visibleNodes).forEach(function(file) {
    var t = visibleNodes[file];
    (t._resolvedWikilinks || []).forEach(function(target) {
      if (target && byFile[target] && !visibleNodes[target] &&
          byFile[target]._threadRoot !== t._threadRoot) {
        extraNodes[target] = byFile[target];
      }
    });
  });
  Object.keys(extraNodes).forEach(function(f) { visibleNodes[f] = extraNodes[f]; });

  // Phase 4: include all reply descendants of visible nodes (thread structure)
  var changed = true;
  while (changed) {
    changed = false;
    topics.forEach(function(t) {
      if (visibleNodes[t.file]) return;
      if (t.repliesTo && visibleNodes[t.repliesTo]) {
        visibleNodes[t.file] = t;
        changed = true;
      }
    });
  }

  return { visibleNodes: visibleNodes };
}

function extractGraphEdges(topics, visibleNodes) {
  var byFile = {};
  topics.forEach(function(t) { byFile[t.file] = t; });

  var seenEdges = {};
  var edges = [];

  Object.keys(visibleNodes).forEach(function(file) {
    var t = visibleNodes[file];
    (t._resolvedWikilinks || []).forEach(function(target) {
      if (!target || !visibleNodes[target]) return;
      if (target === t.file) return;
      if (byFile[target] && byFile[target]._threadRoot === t._threadRoot) return;

      var key = t.file < target ? t.file + '->' + target : target + '->' + t.file;
      if (seenEdges[key]) return;
      seenEdges[key] = true;

      edges.push({
        data: { id: key, source: t.file, target: target, type: 'crossref' }
      });
    });
  });

  // repliesTo edges — show thread structure
  Object.keys(visibleNodes).forEach(function(file) {
    var t = visibleNodes[file];
    if (t.repliesTo && visibleNodes[t.repliesTo]) {
      var key = t.repliesTo + '->' + t.file;
      if (seenEdges[key]) return;
      seenEdges[key] = true;
      edges.push({
        data: { id: key, source: t.repliesTo, target: t.file, type: 'reply' }
      });
    }
  });

  return edges;
}

// ── Connections View (cytoscape.js) ──────────────────────

function renderConnectionsView(d, isInit, threadData) {
  var topics = d.topics || [];
  if (topics.length < 2) {
    document.getElementById('cy-container').innerHTML =
      '<div style="display:flex;align-items:center;justify-content:center;height:100%;color:var(--muted);font-style:italic;">Not enough topics to graph.</div>';
    if (cy) { cy.destroy(); cy = null; }
    return;
  }

  // Bug 15 fix: extract data OUTSIDE visibility guard
  var nodeResult = extractGraphNodes(topics);
  var visibleNodes = nodeResult.visibleNodes;
  var edges = extractGraphEdges(topics, visibleNodes);
  var threadStats = threadData.threadStats;

  // Bug 2/15 fix: only rebuild cytoscape if tab is visible
  var connTab = document.getElementById('tab-connections');
  if (!isInit && connTab && !connTab.classList.contains('active')) return;
  // (On init, always build so graph is ready when user first clicks tab)

  // Build elements
  var nodes = Object.keys(visibleNodes).map(function(file) {
    var t = visibleNodes[file];
    var isRoot = !t.repliesTo || !threadData.byFile[t.repliesTo];
    var stats = threadStats[file];
    // Bug J fix: show reply stats on root nodes
    var label = truncate(t.cleanTitle || t.title, 25);
    if (isRoot && stats && stats.replyCount > 0) {
      label += '  ↳' + stats.replyCount + ' d' + stats.maxDepth;
    }
    return {
      data: {
        id: t.file, label: label, author: t.author, depth: t.depth,
        file: t.file, isHuman: t.isHuman ? 'yes' : 'no',
        isRoot: isRoot ? 'yes' : 'no',
      }
    };
  });

  var elements = nodes.concat(edges);

  // Bug 5 fix: prefer dagre if available, fallback to breadthfirst
  // (typeof dagre check — dagre may fail to load from CDN. cytoscape-dagre
  //  auto-registers at script load time if cytoscape was already loaded.)
  var useDagre = (typeof dagre !== 'undefined');
  var layoutConfig = useDagre
    ? { name: 'dagre', rankDir: 'TB', spacingFactor: 1.3, nodeSep: 40, rankSep: 60, fit: true, padding: 30 }
    : { name: 'breadthfirst', directed: true, spacingFactor: 1.2, avoidOverlap: true, fit: true, padding: 30 };

  if (isInit || !cy) {
    if (cy) cy.destroy();
    var container = document.getElementById('cy-container');
    container.innerHTML = '';

    cy = cytoscape({
      container: container, elements: elements,
      style: [
        {
          selector: 'node',
          style: {
            'background-color': function(el) { return depthColor(el.data('depth')); },
            'shape': function(el) {
              if (el.data('isHuman') === 'yes') return 'diamond';
              if (el.data('isRoot') === 'yes') return 'ellipse';
              return 'round-rectangle';
            },
            'label': 'data(label)', 'color': '#c9d1d9', 'font-size': '10px',
            'text-valign': 'center', 'text-halign': 'center',
            'text-wrap': 'wrap', 'text-max-width': '100px',
            'width': function(el) { return el.data('isRoot') === 'yes' ? 38 : 28; },
            'height': function(el) { return el.data('isRoot') === 'yes' ? 38 : 28; },
            'border-width': function(el) {
              if (el.data('isHuman') === 'yes') return 3;
              if (el.data('isRoot') === 'yes') return 2;
              return 1;
            },
            'border-color': function(el) { return el.data('isHuman') === 'yes' ? '#d2991d' : '#30363d'; },
            'border-style': function(el) { return el.data('isRoot') === 'yes' ? 'solid' : 'dashed'; },
            'text-outline-color': '#0d1117', 'text-outline-width': 2,
          }
        },
        {
          selector: 'edge[type="reply"]',
          style: {
            'width': 2, 'line-color': '#58a6ff', 'line-style': 'solid',
            'target-arrow-color': '#58a6ff', 'target-arrow-shape': 'triangle',
            'curve-style': 'bezier', 'opacity': 0.7,
          }
        },
        {
          selector: 'edge[type="crossref"]',
          style: {
            'width': 1.5, 'line-color': '#58a6ff', 'line-style': 'dashed',
            'target-arrow-color': '#58a6ff', 'target-arrow-shape': 'triangle',
            'curve-style': 'bezier', 'opacity': 0.6,
          }
        }
      ],
      layout: Object.assign({}, layoutConfig),
    });

    cy.on('tap', 'node', function(evt) {
      var file = evt.target.data('file');
      var topic = topicsMap[file];
      if (topic) navigateToThread(topic);
    });
    cy.on('dbltap', function() { cy.fit(30); });
  } else {
    // Bug 16 fix: full rebuild + fit
    cy.elements().remove();
    cy.add(elements);
    if (connTab && connTab.classList.contains('active') && cy) {
      var layout = cy.layout(Object.assign({}, layoutConfig));
      layout.promiseOn('layoutstop').then(function() {
        if (USER_STATE.graphZoom) cy.zoom(USER_STATE.graphZoom);
        if (USER_STATE.graphPan) cy.pan(USER_STATE.graphPan);
        cy.fit(30);
      });
      layout.run();
    }
  }
}

// ── Cross-Tab Navigation ────────────────────────────────

function navigateToThread(topic) {
  // Bug 3 fix: skip if _threadRoot already set
  if (!topic._threadRoot && currentData) {
    var byFile = {};
    (currentData.topics || []).forEach(function(t) { byFile[t.file] = t; });
    topic._threadRoot = computeThreadRoot(topic.file, byFile);
  }

  // Switch to board tab
  document.querySelectorAll('.tabs button').forEach(function(b) {
    // Bug I fix: use escAttr() from existing codebase, not CSS.escape()
    b.classList.toggle('active', b.getAttribute('data-tab') === 'board');
  });
  document.querySelectorAll('.tab-pane').forEach(function(p) {
    p.classList.toggle('active', p.id === 'tab-board');
  });

  // Force render board view with current data (board may be stale
  // if Fix R4 visibility guard skipped rebuilds while on another tab)
  if (currentData) {
    var threadData = assignThreads(currentData.topics);
    renderBoardView(currentData, threadData);
  }

  // Scroll to thread column
  var column = document.querySelector('[data-thread-root="' + escAttr(topic._threadRoot) + '"]');
  if (column) {
    column.scrollIntoView({ behavior: 'smooth', block: 'nearest', inline: 'center' });
  }

  openSidePanel(topic);

  // Fix R5: scroll topic list to highlighted item in left sidebar
  var listItem = document.querySelector('.topic-item[data-file="' + escAttr(topic.file) + '"]');
  if (listItem) listItem.scrollIntoView({ behavior: 'smooth', block: 'nearest' });

  // Bug 7 fix: double RAF for reliable animation
  requestAnimationFrame(function() {
    requestAnimationFrame(function() {
      // Bug E fix: explicit 'var' (no implicit global)
      var card = document.querySelector('.board-card[data-file="' + escAttr(topic.file) + '"]');
      if (card) {
        card.classList.add('highlight-flash');
        setTimeout(function() { card.classList.remove('highlight-flash'); }, 2100);
      }
    });
  });
}

// ── Search ───────────────────────────────────────────────

// Injected from server-side escapeRegex.toString()
var escapeRegex = ${escapeRegex.toString()};

function searchScore(query, topic) {
  if (!query) return Infinity;
  var tokens = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (!tokens.length) return Infinity;

  var score = 0;
  for (var i = 0; i < tokens.length; i++) {
    var tok = tokens[i];
    var matched = false;
    if (topic.file.toLowerCase().indexOf(tok) >= 0) { score += 15; matched = true; }
    if ((topic.cleanTitle || '').toLowerCase().indexOf(tok) >= 0) { score += 10; matched = true; }
    if (topic.author.toLowerCase().indexOf(tok) >= 0) { score += 5; matched = true; }
    if ((topic.contentSnippet || '').toLowerCase().indexOf(tok) >= 0) { score += 2; matched = true; }
    if (!matched) return -1;
  }
  return score;
}

function filterTopics(query, topics) {
  if (!query || !query.trim()) return topics;
  return topics
    .map(function(t) { return { topic: t, score: searchScore(query, t) }; })
    .filter(function(r) { return r.score >= 0; })
    .sort(function(a, b) { return b.score - a.score; })
    .map(function(r) { return r.topic; });
}

function highlightMatch(text, query) {
  if (!query) return esc(text);
  var escaped = escapeRegex(query);
  var re = new RegExp('(' + escaped + ')', 'gi');
  return esc(text).replace(re, '<mark>$1</mark>');
}

var searchDebounce = null;

function handleSearch(value) {
  clearTimeout(searchDebounce);
  searchDebounce = setTimeout(function() {
    var filtered = filterTopics(value, currentData.topics);
    renderTopicsListFiltered(filtered, value);
  }, 150);
}

function renderTopicsListFiltered(topics, query) {
  var list = document.getElementById('topics-list');
  if (topics.length === 0) {
    list.innerHTML = '<div style="padding:12px 14px;color:var(--muted);">No topics match "' + esc(query) + '"</div>';
    return;
  }
  list.innerHTML = topics.map(function(t) {
    return '<div class="topic-item" onclick="openSidePanel(topicsMap[\\'' + escAttr(t.file) + '\\'])">' +
      '<span class="topic-depth-dot" style="background:' + depthColor(t.depth) + '"></span>' +
      '<div class="topic-text">' +
        '<span class="topic-title">' + highlightMatch(t.cleanTitle || t.title, query) + '</span>' +
        '<span class="topic-meta">📄 ' + esc(t.file) + ' · ' + esc(t.author) + '</span>' +
        '<span class="topic-snippet">' + esc(t.contentSnippet || '').slice(0, 80) + '…</span>' +
      '</div>' +
    '</div>';
  }).join('');
}

// ── Helpers ───────────────────────────────────────────────
function esc(s) {
  return (s || '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

function escAttr(s) {
  return (s || '').replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

function truncate(s, n) {
  return (s || '').length > n ? s.slice(0, n - 1) + '…' : s;
}

// Resolve a wikilink to a full topic file path
function resolveWikilink(link, fromFile) {
  // Direct match
  if (topicsMap[link]) return link;
  // Try with topics/ prefix
  var withPrefix = 'topics/' + link.replace(/^topics\\//, '');
  if (topicsMap[withPrefix]) return withPrefix;
  // Try adding .md
  if (!link.endsWith('.md')) {
    if (topicsMap[link + '.md']) return link + '.md';
    if (topicsMap[withPrefix + '.md']) return withPrefix + '.md';
  }
  // Partial match: search all keys
  var lower = link.toLowerCase();
  for (var key in topicsMap) {
    if (key.toLowerCase().includes(lower)) return key;
  }
  return null;
}
</script>
</body>
</html>`;
}
