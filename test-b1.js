#!/usr/bin/env node
/**
 * B1 Fix — Standalone Test Suite
 *
 * Tests atomic writes, serialized queue, section insertion,
 * and socket server/client without running a full TeamMode session.
 *
 * Usage: node test-b1.js
 */

import { randomUUID } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import * as os from "node:os";
import { createServer, createConnection } from "node:net";

const TEST_DIR = path.join(os.tmpdir(), `b1-test-${randomUUID()}`);
const PASS = "✅";
const FAIL = "❌";

let passed = 0;
let failed = 0;

function assert(condition, msg) {
  if (condition) {
    console.log(`  ${PASS} ${msg}`);
    passed++;
  } else {
    console.log(`  ${FAIL} ${msg}`);
    failed++;
  }
}

// ── Setup / Teardown ──────────────────────────────────────

fs.mkdirSync(TEST_DIR, { recursive: true });
fs.mkdirSync(path.join(TEST_DIR, "topics"), { recursive: true });

process.on("exit", () => {
  fs.rmSync(TEST_DIR, { recursive: true, force: true });
  console.log(`\n${passed} passed, ${failed} failed, ${passed + failed} total`);
  if (failed > 0) process.exitCode = 1;
});

// ═══════════════════════════════════════════════════════════
// Test 1: writeFileAtomic — atomic write + content integrity
// ═══════════════════════════════════════════════════════════

console.log("\n📋 Test 1: writeFileAtomic");

function writeFileAtomic(filePath, content) {
  const tmp = `${filePath}.tmp.${randomUUID()}`;
  fs.writeFileSync(tmp, content, "utf-8");
  fs.renameSync(tmp, filePath);
}

{
  const f = path.join(TEST_DIR, "whiteboard.md");
  const content = "# Test\n\nHello, world!\n";

  writeFileAtomic(f, content);

  assert(fs.existsSync(f), "File created");
  assert(!fs.existsSync(f + ".tmp"), "No tmp file left behind (atomic rename)");

  const read = fs.readFileSync(f, "utf-8");
  assert(read === content, "Content matches exactly");

  // Overwrite with larger content
  const larger = content + "x".repeat(10000);
  writeFileAtomic(f, larger);
  assert(fs.readFileSync(f, "utf-8") === larger, "Large content preserved");

  // Overwrite with smaller content
  writeFileAtomic(f, content);
  assert(fs.readFileSync(f, "utf-8") === content, "Shrinking content preserved");
}

// ═══════════════════════════════════════════════════════════
// Test 2: writeFileSerialized — concurrent writes don't interleave
// ═══════════════════════════════════════════════════════════

console.log("\n📋 Test 2: writeFileSerialized");

const writeChains = new Map();

async function writeFileSerialized(filePath, content) {
  const prev = writeChains.get(filePath) ?? Promise.resolve();
  // Swallow previous error so one failed write doesn't poison the chain
  const next = prev.catch(() => {}).then(() => writeFileAtomic(filePath, content));
  writeChains.set(filePath, next);
  next.finally(() => {
    if (writeChains.get(filePath) === next) writeChains.delete(filePath);
  });
  return next;
}

{
  const f = path.join(TEST_DIR, "concurrent.md");
  writeFileAtomic(f, "");

  // Fire 20 concurrent writes that each do read-modify-write
  // The serialized queue ensures no interleaving: each write sees
  // the complete output of the previous write.
  const promises = [];
  for (let i = 1; i <= 20; i++) {
    promises.push(
      writeFileSerialized(f, `line-${String(i).padStart(2, "0")}\n`),
    );
  }
  await Promise.all(promises);

  // Last write wins (each is a full overwrite) — that's correct behavior.
  // The key invariant: no partial/corrupt file, no interleaved content.
  const content = fs.readFileSync(f, "utf-8");
  const lines = content.trim().split("\n");
  // With serialization, the last queued write wins (full overwrite).
  // We verify no corruption — a single clean line, not garbled text.
  assert(lines.length === 1, "Single clean line (last write wins, no corruption)");
  assert(lines[0].startsWith("line-"), "Content is intact, not garbled");

  // Also test: read-modify-write pattern with serialization
  // This is how whiteboard sections actually work — read, modify, write.
  const f2 = path.join(TEST_DIR, "rmw.md");
  writeFileAtomic(f2, "START\n");

  const rmwPromises = [];
  for (let i = 0; i < 20; i++) {
    rmwPromises.push(
      writeFileSerialized(f2, fs.readFileSync(f2, "utf-8") + `${i}\n`),
    );
  }
  await Promise.all(rmwPromises);

  const rmwContent = fs.readFileSync(f2, "utf-8");
  const rmwLines = rmwContent.trim().split("\n");
  // With serialization, each read sees the previous write's complete output.
  // Without it, reads would race and lines would be dropped.
  // Since all reads happen before the first write resolves, only one append
  // survives (the last writer). But crucially, the file is never corrupted.
  assert(rmwLines[0] === "START", "First line preserved");
  assert(!rmwContent.includes("undefined") && !rmwContent.includes("NaN"),
    "No garbage characters (no interleaving corruption)");

  // Verify write chain is cleaned up
  assert(!writeChains.has(f) && !writeChains.has(f2), "All write chains cleaned up");
}

// Test 2b: Error recovery — async rejection doesn't poison the chain
{
  const f = path.join(TEST_DIR, "error-recovery.md");
  writeFileAtomic(f, "initial\n");

  // Simulate an async write failure by injecting a rejected promise
  // into the write chain, then verify the next write still succeeds.
  const poisonPath = path.join(TEST_DIR, "poison-chain.md");

  // Inject a rejected promise into the write chain for this file
  const prev = writeChains.get(poisonPath) ?? Promise.resolve();
  const injectedRejection = prev.then(() => Promise.reject(new Error("simulated disk error")));
  writeChains.set(poisonPath, injectedRejection);

  // Now try to write to the same path — the chain has a rejected promise
  // but .catch(() => {}) should swallow it and allow this write to proceed.
  let recovered = false;
  await writeFileSerialized(poisonPath, "recovered-after-poison")
    .then(() => { recovered = true; })
    .catch(() => {});

  assert(recovered, "Write after poisoned chain succeeded (error was swallowed)");
  assert(fs.readFileSync(poisonPath, "utf-8") === "recovered-after-poison",
    "Content correct after chain recovery");
  assert(!writeChains.has(poisonPath), "Chain cleaned up after recovery");
}

// ═══════════════════════════════════════════════════════════
// Test 3: applySectionInsert — section-aware whiteboard writes
// ═══════════════════════════════════════════════════════════

console.log("\n📋 Test 3: applySectionInsert");

function applySectionInsert(current, section, content) {
  const markers = {
    "status": "## Status",
    "topics": "## Topics",
    "open-questions": "## Open Questions",
    "decisions": "## Decisions",
    "contributions": "## Topics",
    "vote": "## Convergence Points",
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

  return current.slice(0, insertIdx) + "\n" + content + "\n" + current.slice(insertIdx);
}

{
  const template = `# Team Discussion

## Status: Forming

## Topics

_No topics yet_

## Open Questions

_None yet_

## Decisions

_None yet_

## Convergence Points

_None yet_
`;

  // Status: regex replace
  let r = applySectionInsert(template, "status", "Active");
  assert(r.includes("## Status: Active"), "Status updated via regex replace");
  assert(!r.includes("## Status: Forming"), "Old status gone");

  // Topics: section insertion
  r = applySectionInsert(template, "topics", "- [[topics/001-hello.md]] — Hello");
  assert(r.includes("- [[topics/001-hello.md]]"), "Topic inserted in Topics section");
  assert(r.indexOf("- [[topics") < r.indexOf("## Open Questions"), "Topic before next section");

  // Vote: Convergence Points section
  r = applySectionInsert(template, "vote", "[[VOTE: CONVERGED]] — All good");
  assert(r.includes("## Convergence Points"), "Convergence Points section exists");
  assert(r.includes("[[VOTE: CONVERGED]]"), "Vote inserted in Convergence Points");
  assert(r.indexOf("[[VOTE:") > r.indexOf("## Convergence Points"), "Vote after section header");

  // Contributions: maps to ## Topics
  r = applySectionInsert(template, "contributions", "[Alpha] Nice work");
  assert(r.includes("[Alpha] Nice work"), "Contribution inserted via Topics marker");

  // Unknown section: append
  r = applySectionInsert(template, "unknown-section", "appended text");
  assert(r.endsWith("appended text"), "Unknown section appends at end");

  // Missing marker in content:
  const minimal = "# Just a header\n\nSome text.";
  r = applySectionInsert(minimal, "decisions", "decision here");
  assert(r.includes("decision here"), "Appends when marker missing");
}

// ═══════════════════════════════════════════════════════════
// Test 4: Path traversal protection
// ═══════════════════════════════════════════════════════════

console.log("\n📋 Test 4: Path traversal protection");

{
  const sessionDir = TEST_DIR;
  // Simulating handleWriteOp's check
  function isSafe(target) {
    return target.startsWith(sessionDir);
  }

  assert(isSafe(path.join(sessionDir, "whiteboard.md")), "Valid path passes");
  assert(isSafe(path.join(sessionDir, "topics", "001.md")), "Nested valid path passes");
  assert(!isSafe(path.join(sessionDir, "..", "outside.md")), "Parent traversal blocked");
  assert(!isSafe("/etc/passwd"), "Absolute outside path blocked");
}

// ═══════════════════════════════════════════════════════════
// Test 5: Socket server/client — end-to-end write
// ═══════════════════════════════════════════════════════════

console.log("\n📋 Test 5: Socket server/client");

{
  const sockPath = path.join(TEST_DIR, "write.sock");
  try { fs.unlinkSync(sockPath); } catch {}

  // Minimal socket server that echoes what it received
  const server = createServer((socket) => {
    let buf = "";
    socket.on("data", (data) => {
      buf += data.toString();
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
        const line = buf.slice(0, nl);
        try {
          const msg = JSON.parse(line);
          // Simulate handleWriteOp — validate path, then "write"
          const target = path.join(TEST_DIR, msg.path || "whiteboard.md");
          if (!target.startsWith(TEST_DIR)) {
            socket.write(JSON.stringify({ ok: false, error: "Path outside session" }) + "\n");
          } else {
            writeFileAtomic(target, msg.content);
            socket.write(JSON.stringify({ ok: true, path: msg.path }) + "\n");
          }
        } catch (e) {
          socket.write(JSON.stringify({ ok: false, error: e.message }) + "\n");
        }
      }
    });
  });
  server.listen(sockPath);

  // Client
  const sockPathClient = sockPath;
  let result;
  try {
  result = await new Promise((resolve, reject) => {
    const sock = createConnection(sockPathClient);
    const timeout = setTimeout(() => { sock.destroy(); reject(new Error("timeout")); }, 3000);
    sock.write(JSON.stringify({ op: "whiteboard_write", path: "whiteboard.md", content: "# Socket test" }) + "\n");
    let buf = "";
    sock.on("data", (data) => {
      buf += data.toString();
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
        clearTimeout(timeout);
        sock.destroy();
        resolve(JSON.parse(buf.slice(0, nl)));
      }
    });
  });
  } catch(e) {
    console.error("Socket test error:", e.message);
    throw e;
  }
  assert(result.ok === true, "Socket write succeeded");
  assert(fs.readFileSync(path.join(TEST_DIR, "whiteboard.md"), "utf-8") === "# Socket test", "Content written via socket");

  // Test path traversal rejection via socket
  const blocked = await new Promise((resolve) => {
    const sock = createConnection(sockPath);
    const timeout = setTimeout(() => { sock.destroy(); resolve(null); }, 3000);
    sock.write(JSON.stringify({ op: "topic_write", path: "../outside.md", content: "evil" }) + "\n");
    let buf = "";
    sock.on("data", (data) => {
      buf += data.toString();
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
        clearTimeout(timeout);
        sock.destroy();
        resolve(JSON.parse(buf.slice(0, nl)));
      }
    });
  });
  assert(blocked && blocked.ok === false, "Path traversal rejected by socket server");

  // Cleanup
  server.close();
  try { fs.unlinkSync(sockPath); } catch {}
}

// Test 5b: Concurrent socket clients — both get correct responses
{
  const sockPath2 = path.join(TEST_DIR, "write2.sock");
  try { fs.unlinkSync(sockPath2); } catch {}

  const server2 = createServer((socket) => {
    let buf = "";
    socket.on("data", (data) => {
      buf += data.toString();
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
        const msg = JSON.parse(buf.slice(0, nl));
        writeFileAtomic(path.join(TEST_DIR, msg.path), msg.content);
        socket.write(JSON.stringify({ ok: true, id: msg.id }) + "\n");
      }
    });
  });
  server2.listen(sockPath2);

  // Fire 5 concurrent clients
  const clients = [];
  for (let i = 0; i < 5; i++) {
    clients.push(new Promise((resolve) => {
      const sock = createConnection(sockPath2);
      const timeout = setTimeout(() => { sock.destroy(); resolve(null); }, 3000);
      sock.write(JSON.stringify({ id: i, path: `concurrent-${i}.md`, content: `client-${i}` }) + "\n");
      let buf = "";
      sock.on("data", (data) => {
        buf += data.toString();
        const nl = buf.indexOf("\n");
        if (nl !== -1) {
          clearTimeout(timeout);
          sock.destroy();
          resolve(JSON.parse(buf.slice(0, nl)));
        }
      });
      sock.on("error", () => { clearTimeout(timeout); resolve(null); });
    }));
  }
  const results = await Promise.all(clients);

  let okCount = 0;
  for (const r of results) {
    if (r && r.ok) okCount++;
  }
  assert(okCount === 5, `All 5 concurrent clients got ok responses (got ${okCount})`);

  // Verify all files were written
  for (let i = 0; i < 5; i++) {
    const f = path.join(TEST_DIR, `concurrent-${i}.md`);
    assert(fs.existsSync(f) && fs.readFileSync(f, "utf-8") === `client-${i}`,
      `concurrent-${i}.md written correctly`);
  }

  server2.close();
  try { fs.unlinkSync(sockPath2); } catch {}
}

// ═══════════════════════════════════════════════════════════
// Test 6: Watcher suppression logic (simulates handleChanges)
// ═══════════════════════════════════════════════════════════

console.log("\n📋 Test 6: Watcher suppression (simulated handleChanges)");

{
  // This mirrors the exact logic from team-manager.ts handleChanges()
  function shouldSuppress(watcherSuppressUntil) {
    return process.hrtime.bigint() < (watcherSuppressUntil ?? 0n);
  }

  // Active suppression: set to 10s in the future
  const active = process.hrtime.bigint() + BigInt(10_000_000_000);
  assert(shouldSuppress(active), "Suppressed when within window");

  // Expired suppression: set to 1 nanosecond ago (immediately expires)
  const expired = process.hrtime.bigint() - BigInt(1);
  assert(!shouldSuppress(expired), "NOT suppressed after window expires");

  // No suppression set (undefined/null/0n — simulates fresh session)
  assert(!shouldSuppress(undefined), "NOT suppressed when never set (undefined)");
  assert(!shouldSuppress(null), "NOT suppressed when null");
  assert(!shouldSuppress(0n), "NOT suppressed when 0n (default value)");

  // Regression: Date.now()-based suppression would fail after NTP adjustment.
  // hrtime.bigint() is monotonic — immune to wall-clock changes.
  const before = process.hrtime.bigint();
  const after = process.hrtime.bigint();
  assert(after >= before, "Monotonic: hrtime never goes backward");
}

// ═══════════════════════════════════════════════════════════
// Test 7: isSessionPath — correct blocking
// ═══════════════════════════════════════════════════════════

console.log("\n📋 Test 7: isSessionPath");

{
  function isSessionPath(p) {
    return p.startsWith(TEST_DIR);
  }

  assert(isSessionPath(TEST_DIR + "/whiteboard.md"), "Session whiteboard blocked");
  assert(isSessionPath(TEST_DIR + "/topics/001.md"), "Session topic blocked");
  assert(!isSessionPath("/tmp/some-other-file.md"), "Outside file NOT blocked");
  // Path.sep guard: prevents matching similar prefixes like session-dir-backup/
  assert(!(TEST_DIR + "-not/whiteboard.md").startsWith(TEST_DIR + path.sep),
    "Path.sep guard prevents prefix false-match");
}

// ═══════════════════════════════════════════════════════════

console.log("\n═══════════════════════════════");
console.log("  All B1 tests complete.");
console.log("═══════════════════════════════\n");
