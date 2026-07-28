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
import type { TeamSession } from "./types.ts";

const DEFAULT_PORT = 3456;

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
      const votes = displayEvents
        .filter((e: any) => e.type === "vote")
        .map((e: any) => ({ agent: e.agent, type: e.vote, reason: e.reason || "", timestamp: e.ts }));
      return { votes, spawnProposals: [], openQuestions: [], decisions: [] };
    } catch {
      return { votes: [], spawnProposals: [], openQuestions: [], decisions: [] };
    }
  }

  // Fallback: legacy consensus.json
  try {
    return JSON.parse(
      fs.readFileSync(path.join(session.whiteboardDir, "consensus.json"), "utf-8"),
    );
  } catch {
    return { votes: [], spawnProposals: [], openQuestions: [], decisions: [] };
  }
}

function readFileContents(session: TeamSession, relativePath: string): string {
  try {
    return fs.readFileSync(path.join(session.whiteboardDir, relativePath), "utf-8");
  } catch {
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

interface TopicData {
  file: string;
  title: string;
  author: string;
  created: string;
  repliesTo: string | null;
  content: string;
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
      const content = readFileContents(session, `topics/${file}`);
      const titleMatch = content.match(/^#\s+(.+)$/m);
      const authorMatch = content.match(/\*\*Author\*\*:\s*(.+)/);
      const createdMatch = content.match(/\*\*Created\*\*:\s*(.+)/);
      const repliesMatch = content.match(/\*\*Replies to\*\*:\s*\[\[([^\]]+)\]\]/);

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

      topics.push({
        file: `topics/${file}`,
        title: titleMatch?.[1] || file,
        author: authorMatch?.[1] || "unknown",
        created: createdMatch?.[1] || "",
        repliesTo: repliesMatch?.[1] || null,
        content: content,
        wikilinks,
        depth: 0, // computed below
      });
    }
  }

  // Compute topic depths via BFS from root topics
  computeDepths(topics);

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

function computeDepths(topics: TopicData[]): void {
  // Build lookup
  const byFile = new Map<string, TopicData>();
  for (const t of topics) byFile.set(t.file, t);

  // BFS from root topics (no repliesTo or repliesTo not found)
  const roots = topics.filter(
    (t) => !t.repliesTo || !byFile.has(t.repliesTo),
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
    if (!visited.has(t.file)) t.depth = 0;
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
<!-- cytoscape.js -->
<script src="https://cdnjs.cloudflare.com/ajax/libs/cytoscape/3.28.1/cytoscape.min.js"></script>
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
    <div class="topics-list" id="topics-list">
      <span class="empty-state" style="padding:12px 14px;">No topics yet.</span>
    </div>
  </div>

  <!-- Right: Tabbed content -->
  <div class="content-panel">
    <div class="tabs">
      <button data-tab="graph" class="active">🔗 Graph</button>
      <button data-tab="summary">📝 Summary</button>
      <button data-tab="questions">❓ Questions</button>
      <button data-tab="decisions">✅ Decisions</button>
    </div>
    <div class="tab-content">
      <div class="tab-pane active" id="tab-graph">
        <div id="cy-container"></div>
      </div>
      <div class="tab-pane" id="tab-summary">
        <span class="empty-state">No summary yet.</span>
      </div>
      <div class="tab-pane" id="tab-questions">
        <span class="empty-state">No open questions.</span>
      </div>
      <div class="tab-pane" id="tab-decisions">
        <span class="empty-state">No decisions yet.</span>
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
evtSource.addEventListener('init', function(e) { currentData = JSON.parse(e.data); renderAll(true); });
evtSource.addEventListener('update', function(e) { currentData = JSON.parse(e.data); renderAll(false); });
evtSource.onopen = function() { document.getElementById('conn-status').textContent = '● Live'; document.getElementById('conn-status').className = 'connected'; };
evtSource.onerror = function() { document.getElementById('conn-status').textContent = '● Reconnecting...'; document.getElementById('conn-status').className = 'connecting'; };

// ── Tab switching ─────────────────────────────────────────
document.querySelectorAll('.tabs button').forEach(function(btn) {
  btn.addEventListener('click', function() {
    document.querySelectorAll('.tabs button').forEach(function(b) { b.classList.remove('active'); });
    btn.classList.add('active');
    var tabId = 'tab-' + btn.getAttribute('data-tab');
    document.querySelectorAll('.tab-pane').forEach(function(p) { p.classList.remove('active'); });
    document.getElementById(tabId).classList.add('active');
    // Re-layout cytoscape when switching to graph tab
    if (btn.getAttribute('data-tab') === 'graph' && cy) {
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

// Handle wikilink clicks (delegated)
document.getElementById('side-content').addEventListener('click', function(e) {
  var target = e.target;
  while (target && target !== this) {
    if (target.tagName === 'A' && target.getAttribute('href') && target.getAttribute('href').startsWith('#topic:')) {
      e.preventDefault();
      var topicFile = decodeURIComponent(target.getAttribute('href').slice(7));
      var topic = topicsMap[topicFile];
      if (topic) {
        openSidePanel(topic);
      } else {
        // Try partial match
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
});

// ── Render all ────────────────────────────────────────────
function renderAll(isInit) {
  var d = currentData;
  if (!d) return;

  // Build topics map
  topicsMap = {};
  if (d.topics) {
    d.topics.forEach(function(t) { topicsMap[t.file] = t; });
  }

  renderStatus(d);
  renderTopicsList(d);
  renderSummary(d);
  renderQuestions(d);
  renderDecisions(d);
  renderGraph(d, isInit);

  // If side panel open, refresh content for active topic
  if (activeTopic && topicsMap[activeTopic.file]) {
    openSidePanel(topicsMap[activeTopic.file]);
  }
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
  if (topics.length === 0) {
    container.innerHTML = '<span class="empty-state" style="padding:12px 14px;">No topics yet.</span>';
    return;
  }
  container.innerHTML = topics.map(function(t) {
    var dotColor = depthColor(t.depth || 0);
    return '<div class="topic-item' + (activeTopic && activeTopic.file === t.file ? ' active' : '') + '" data-file="' + escAttr(t.file) + '">' +
      '<div class="topic-title"><span class="topic-depth-dot" style="background:' + dotColor + '"></span>' + esc(t.title) + '</div>' +
      '<div class="topic-meta"><span>' + esc(t.author) + '</span><span>depth ' + t.depth + '</span></div>' +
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

// ── Summary tab ───────────────────────────────────────────
function renderSummary(d) {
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
  if (!html) {
    pane.innerHTML = '<span class="empty-state">No summary yet.</span>';
  } else {
    pane.innerHTML = html;
  }
}

// ── Questions tab ─────────────────────────────────────────
function renderQuestions(d) {
  var pane = document.getElementById('tab-questions');
  var qs = d.openQuestions || [];
  if (qs.length === 0) {
    pane.innerHTML = '<span class="empty-state">No open questions.</span>';
    return;
  }
  pane.innerHTML = qs.map(function(q) {
    return '<div class="question-item">❓ ' + esc(q) + '</div>';
  }).join('');
}

// ── Decisions tab ─────────────────────────────────────────
function renderDecisions(d) {
  var pane = document.getElementById('tab-decisions');
  var decs = d.decisions || [];
  if (decs.length === 0) {
    pane.innerHTML = '<span class="empty-state">No decisions yet.</span>';
    return;
  }
  pane.innerHTML = decs.map(function(dc) {
    return '<div class="decision-item">✅ ' + esc(dc.statement) + ' <span style="color:var(--muted);font-size:0.8em">(by ' + esc(dc.proposedBy) + ')</span></div>';
  }).join('');
}

// ── Graph (cytoscape.js) ──────────────────────────────────
function renderGraph(d, isInit) {
  var topics = d.topics || [];
  if (topics.length === 0) {
    document.getElementById('cy-container').innerHTML =
      '<div style="display:flex;align-items:center;justify-content:center;height:100%;color:var(--muted);font-style:italic;">No topics to graph yet.</div>';
    if (cy) { cy.destroy(); cy = null; }
    return;
  }

  // Build elements
  var nodes = topics.map(function(t) {
    return {
      data: {
        id: t.file,
        label: truncate(t.title, 35),
        author: t.author,
        depth: t.depth,
        file: t.file,
      }
    };
  });

  // Edges: repliesTo + wikilinks
  var seenEdges = {};
  var edges = [];

  topics.forEach(function(t) {
    // repliesTo edge
    if (t.repliesTo && topicsMap[t.repliesTo]) {
      var key = t.repliesTo + '->' + t.file;
      if (!seenEdges[key]) {
        seenEdges[key] = true;
        edges.push({
          data: {
            id: key,
            source: t.repliesTo,
            target: t.file,
            type: 'reply'
          }
        });
      }
    }
    // wikilink edges
    (t.wikilinks || []).forEach(function(link) {
      var targetFile = resolveWikilink(link, t.file);
      if (targetFile && targetFile !== t.file) {
        var key2 = t.file + '->' + targetFile;
        var rkey2 = targetFile + '->' + t.file;
        if (!seenEdges[key2] && !seenEdges[rkey2]) {
          seenEdges[key2] = true;
          edges.push({
            data: {
              id: key2,
              source: t.file,
              target: targetFile,
              type: 'crossref'
            }
          });
        }
      }
    });
  });

  var elements = nodes.concat(edges);

  if (isInit || !cy) {
    if (cy) cy.destroy();
    var container = document.getElementById('cy-container');
    container.innerHTML = '';

    cy = cytoscape({
      container: container,
      elements: elements,
      style: [
        {
          selector: 'node',
          style: {
            'background-color': function(el) { return depthColor(el.data('depth')); },
            'label': 'data(label)',
            'color': '#c9d1d9',
            'font-size': '10px',
            'text-valign': 'center',
            'text-halign': 'center',
            'text-wrap': 'wrap',
            'text-max-width': '100px',
            'width': function(el) { return 28 + (el.data('depth') || 0) * 4; },
            'height': function(el) { return 28 + (el.data('depth') || 0) * 4; },
            'border-width': 2,
            'border-color': '#30363d',
            'text-outline-color': '#0d1117',
            'text-outline-width': 2,
          }
        },
        {
          selector: 'edge[type="reply"]',
          style: {
            'width': 2,
            'line-color': '#58a6ff',
            'target-arrow-color': '#58a6ff',
            'target-arrow-shape': 'triangle',
            'curve-style': 'bezier',
            'opacity': 0.7,
          }
        },
        {
          selector: 'edge[type="crossref"]',
          style: {
            'width': 1,
            'line-color': '#8b949e',
            'line-style': 'dashed',
            'target-arrow-color': '#8b949e',
            'target-arrow-shape': 'triangle',
            'curve-style': 'bezier',
            'opacity': 0.5,
          }
        },
        {
          selector: 'node:selected',
          style: {
            'border-color': '#f0c6c6',
            'border-width': 3,
          }
        }
      ],
      layout: {
        name: 'cose',
        idealEdgeLength: 80,
        nodeOverlap: 20,
        refresh: 20,
        fit: true,
        padding: 30,
        randomize: false,
        componentSpacing: 60,
        nodeRepulsion: 4000,
        edgeElasticity: 100,
        nestingFactor: 5,
        gravity: 80,
        numIter: 1000,
        initialTemp: 200,
        coolingFactor: 0.95,
        minTemp: 1.0,
      },
    });

    // Click node → open topic detail
    cy.on('tap', 'node', function(evt) {
      var node = evt.target;
      var file = node.data('file');
      var topic = topicsMap[file];
      if (topic) openSidePanel(topic);
    });

    // Double-click → fit to view
    cy.on('dbltap', function() {
      cy.fit(30);
    });
  } else {
    // Update existing graph
    // Remove nodes that no longer exist
    var currentIds = new Set(topics.map(function(t) { return t.file; }));
    cy.nodes().forEach(function(node) {
      if (!currentIds.has(node.id())) cy.remove(node);
    });
    // Add new nodes
    topics.forEach(function(t) {
      if (!cy.getElementById(t.file).length) {
        cy.add({
          group: 'nodes',
          data: {
            id: t.file,
            label: truncate(t.title, 35),
            author: t.author,
            depth: t.depth,
            file: t.file,
          }
        });
      } else {
        // Update existing node data
        cy.getElementById(t.file).data({
          label: truncate(t.title, 35),
          author: t.author,
          depth: t.depth,
          file: t.file,
        });
      }
    });
    // Rebuild edges
    cy.edges().remove();
    edges.forEach(function(e) { cy.add({ group: 'edges', data: e.data }); });
    // Re-layout
    cy.layout({
      name: 'cose',
      idealEdgeLength: 80,
      nodeOverlap: 20,
      refresh: 20,
      fit: true,
      padding: 30,
      randomize: false,
      componentSpacing: 60,
      nodeRepulsion: 4000,
      edgeElasticity: 100,
      nestingFactor: 5,
      gravity: 80,
      numIter: 500,
      initialTemp: 200,
      coolingFactor: 0.95,
      minTemp: 1.0,
    }).run();
  }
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
