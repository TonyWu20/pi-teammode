# [Alpha] Final Consolidated Plan — All 17 Bug Fixes Incorporated

**Replies to**: [[topics/044-human-input-ms5e0yae.md]]

This is the definitive implementation reference. All 17 bugs + 1 design gap from adversarial review are fixed. Changes are to `dashboard.ts` only.

---

## BUG FIX INDEX

| # | Bug | Source | Fix Location |
|---|---|---|---|
| 1 | Redundant `assignThreads()` | Alpha self | §2 — single call in `renderAll()` |
| 2 | `cy` rebuild on hidden tab | Alpha self | §6 — guard `renderConnectionsView` |
| 3 | Redundant `_threadRoot` lookup | Alpha self | §8 — check before recompute |
| 4 | O(n²) wikilink resolution | Alpha self | §2 — cache `_resolvedWikilinks` in `assignThreads()` |
| 5 | Dagre CDN failure → crash | Alpha self | §6 — `typeof dagre` check with breadthfirst fallback |
| 6 | `scrollLeft` on hidden element | Alpha self | §9 — condition on `activeTab === 'board'` |
| 7 | Animation skip on dynamic DOM | Alpha self | §8 — double `requestAnimationFrame` |
| 14 | Scroll flash on SSE update | Gamma found | §4 — save/restore scroll BEFORE innerHTML |
| 15 | Stale data on inactive tab | Gamma found | §6 — extract data outside visibility guard |
| 16 | `cy.elements().remove()` state loss | Gamma found | §6 — add `cy.fit()` after rebuild |
| A-D | Undefined functions (Gamma plan) | Beta found | N/A — Alpha's plan never had these |
| E | Implicit global `card` var | Beta found on Gamma | §8 — `var card =` (already in Alpha's plan) |
| F | `highlight-flash` CSS missing | Beta found on Gamma | §3 — included in Alpha's CSS |
| G | Tab HTML not updated | Beta found | §1 — before/after HTML shown |
| H | Connections on inactive tab | Beta concern | §6 — same as Bug 2 fix |
| I | `CSS.escape()` limited | Beta concern | §8 — uses `escAttr()` (already defined) |
| J | No reply stats on nodes | Beta UX | §5 — `_replyCount`, `_maxDepth` in `assignThreads()`, shown in labels |
| BJ | Bidirectional hub visibility | Beta design gap | §5 — Phase 3 reverse pass in `extractGraphNodes()` |
| R1 | Board scroll lost on non-board SSE update | Adversarial review (Alpha) | §4 + §7 + §9 — three-layer: visibility guard, tab-switch capture, Bug 14 |
| R2 | Dagre CDN scripts in wrong order | Adversarial review (Alpha) | §1 — dagre scripts must go AFTER cytoscape (auto-registration) |
| R3 | `renderBoardView` no visibility guard | Adversarial review (Alpha) | §4 — skip DOM rebuild when board tab is hidden |
| R4 | Dead fallback loop in chip click handler | Adversarial review (Beta) | §4 — remove `includes` fallback (refFile already normalized) |
| R5 | `navigateToThread` doesn't scroll topic list | Adversarial review (Beta) | §8 — add `scrollIntoView` for sidebar topic list item |

---

## §1 — HTML: Tab Bar Replacement

**Replace** lines ~815-835 in `buildHtml()`:

```html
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
```

**Add dagre CDN scripts after the existing cytoscape CDN line** (cytoscape must load first
so `cytoscape-dagre` can auto-register its layout extension at script load time):
```html
<script src="https://cdn.jsdelivr.net/npm/dagre@0.8.5/dist/dagre.min.js"></script>
<script src="https://cdn.jsdelivr.net/npm/cytoscape-dagre@2/cytoscape-dagre.min.js"></script>
```

---

## §2 — JS: Thread Assignment (insert before `renderAll`)

```javascript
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
```

---

## §3 — CSS: Board + Connections (insert after `/* ── Graph pane` comment)

```css
/* ═══ Board Tab ═══ */
.board-container {
  display: flex;
  gap: 12px;
  overflow-x: auto;
  overflow-y: hidden;
  padding: 12px 16px;
  height: 100%;
  align-items: flex-start;
}
.board-column {
  min-width: 280px;
  max-width: 350px;
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  gap: 0;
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
  .board-column { max-width: none; min-width: 0; }
}
```

---

## §4 — JS: Board View Rendering

```javascript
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
      : truncate(root.replace(/^topics\//, ''), 30);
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
```

---

## §5 — JS: Connections Graph Node/Edge Extraction

```javascript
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

  return edges;
}
```

---

## §6 — JS: Connections View Rendering

```javascript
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
          selector: 'edge',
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
```

---

## §7 — JS: Tab Switching (update existing)

Replace the existing tab click handler (~line 950). Key change: `'graph'` → `'connections'`:

```javascript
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
```

---

## §8 — JS: Cross-Tab Navigation

```javascript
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
```

---

## §9 — JS: State Management (update existing)

In `USER_STATE`:
```javascript
var USER_STATE = {
  activeTab: 'board',    // was 'graph'
  openSidePanelFile: null, expandedRounds: [], summaryScroll: 0,
  searchQuery: '', graphZoom: 1, graphPan: { x: 0, y: 0 },
  sideScroll: 0, topicScroll: 0,
  boardScroll: 0,        // NEW
};
```

In `captureState()`, add (Fix R1: only capture when board tab is visible — hidden elements return 0):
```javascript
// Only capture board scroll when board tab is active (otherwise preserve last known value)
var boardTabPane = document.getElementById('tab-board');
if (boardTabPane && boardTabPane.classList.contains('active')) {
  var boardContainer = document.getElementById('board-container');
  USER_STATE.boardScroll = boardContainer ? boardContainer.scrollLeft : 0;
}
```

In `restoreState()`, add (Bug 6 / Fix R1 — restore board scroll when switching to board):
```javascript
// Restore board scroll position when the board tab is active
var boardTabPane = document.getElementById('tab-board');
if (boardTabPane && boardTabPane.classList.contains('active')) {
  var boardContainer = document.getElementById('board-container');
  if (boardContainer && USER_STATE.boardScroll) {
    boardContainer.scrollLeft = USER_STATE.boardScroll;
  }
}
```

---

## §10 — JS: Updated `renderAll` (replace existing)

```javascript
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
```

---

## §11 — What to Remove

1. **Remove** `renderGraph()` function (~140 lines). Optionally comment out with header:
   ```javascript
   /* renderGraph() removed in favor of renderConnectionsView().
      Kept in git history. See team-ms5bhabi session for design rationale. */
   ```

2. **Keep** all helper functions: `truncate()`, `resolveWikilink()`, `esc()`, `escAttr()`, `depthColor()`, `DEPTH_COLORS`.

---

## SUMMARY

| Component | Lines | Bugs Fixed |
|---|---|---|
| HTML tabs + CDN scripts | ~12 | G |
| Board CSS + highlight-flash | ~90 | F |
| `assignThreads()` | ~45 | 4, J |
| `renderBoardView()` | ~75 | 14 |
| `getCrossThreadRefs()` | ~12 | — |
| `extractGraphNodes()` | ~35 | BJ |
| `extractGraphEdges()` | ~18 | — |
| `renderConnectionsView()` | ~80 | 2, 5, 15, 16 |
| `navigateToThread()` | ~25 | 3, 7, E, I |
| Tab switching (with scroll capture) | ~5 | R1 |
| State management (with visibility guard) | ~10 | 6, R1 |
| `renderAll()` update | ~8 | 1 |
| Remove old `renderGraph()` | -140 | — |
| **Net (original plan)** | **~275** | **17 + 1 design gap** |
| **Adversarial review amendments** | **~20** | **R1–R5** |
| **Total (with review fixes)** | **~295** | **22 + 1 design gap** |

**Links**: [[topics/044-human-input-ms5e0yae.md]] (replies to), [[topics/033-alpha-implementation-plan-draft.md]] (supersedes)
