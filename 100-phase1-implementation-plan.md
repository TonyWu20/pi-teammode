# Phase 1 Implementation Plan — Revised (Post-Team Review)

**All changes in `dashboard.ts`. Zero new dependencies. ~178 lines. 14 bugs fixed (F4 dropped — `readConsensusFile()` already correct).**

**Reviewed by**: Alpha + Beta adversarial review. Session: `team-ms4k9cz0`.
**Changes from original**: F4 dropped (dead code path), graph update path fixed, conditional layout added, tab visibility uses classes not inline styles, render delegation for search-aware SSE, minor CSS/typo fixes.

---

## Implementation Order

1. Data model → 2. Search → 3. Title fix → 4. Summary wikilinks → 5. Graph layout → 6. State preservation

---

## 1. Data Model Changes

### File: `dashboard.ts` — `buildDashboardData()` and `TopicData` interface

```typescript
// ── Updated TopicData interface ──────────────────────────
interface TopicData {
  file: string;
  title: string;
  cleanTitle: string;        // NEW: [Author] prefix stripped
  numericId: string;          // NEW: leading number from filename
  author: string;
  isHuman: boolean;           // NEW: true if conductor-authored
  created: string;
  repliesTo: string | null;
  content: string;
  contentSnippet: string;     // NEW: first 500 chars for search/cards
  wikilinks: string[];
  depth: number;
}

// ── Inside buildDashboardData(), topic collection loop ───
// BEFORE the topics.push(), add:
const agentNames = session.agents.map(a => a.name);
const escapedNames = agentNames.map(n =>
  n.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
);
const agentPattern = escapedNames.length > 0
  ? new RegExp('^\\[(' + escapedNames.join('|') + ')\\]\\s*', 'i')
  : /^\[.*?\]\s*/;

const rawTitle = titleMatch?.[1] || file;
const rawAuthor = authorMatch?.[1] || "unknown";

// Content snippet: strip headers and metadata, take first 500 chars
let snippet = content
  .split('\n')
  .filter(line => !line.startsWith('#') && !line.startsWith('**'))
  .join(' ')
  .trim()
  .slice(0, 500);
if (!snippet) snippet = rawTitle;  // F11: fallback for short topics

topics.push({
  file: `topics/${file}`,
  title: rawTitle,
  cleanTitle: rawTitle.replace(agentPattern, '').trim() || file,  // F11: fallback to filename
  numericId: (file.match(/^(\d+)/) || [])[1] || '',
  author: rawAuthor,
  isHuman: /^conductor$/i.test(rawAuthor.trim()),                 // F1: case-insensitive exact match (was === "conductor")
  created: createdMatch?.[1] || "",
  repliesTo: repliesMatch?.[1] || null,
  content: content,
  contentSnippet: snippet,
  wikilinks,
  depth: 0,
});
```

**Bugs fixed**: F1 (isHuman), F5 (dynamic regex), F11 (cleanTitle fallback)

---

## 2. Vote Count Fix — DROPPED

**F4 dropped.** `readConsensusFile()` already filters votes to the current display round in the JSONL path, and the legacy path has no round concept. The `Math.max([])` → `-Infinity` bug was theoretical — it was introduced by the plan's OWN new code, not existing code. The current `converged = consensus.votes.filter(v => v.type === "converged").length` is correct for both paths.

**No changes needed for vote counting.**

---

## 3. Search

### File: `dashboard.ts` — client JS + HTML + CSS

```javascript
// ── Search ───────────────────────────────────────────────

function escapeRegex(str) {
  return str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');  // F3
}

function searchScore(query, topic) {
  if (!query) return Infinity;
  var tokens = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (!tokens.length) return Infinity;

  var score = 0;
  for (var i = 0; i < tokens.length; i++) {
    var tok = tokens[i];
    var matched = false;
    // F6: independent if blocks, NOT else-if chain
    if (topic.file.toLowerCase().indexOf(tok) >= 0) { score += 15; matched = true; }
    if ((topic.cleanTitle || '').toLowerCase().indexOf(tok) >= 0) { score += 10; matched = true; }
    if (topic.author.toLowerCase().indexOf(tok) >= 0) { score += 5; matched = true; }
    if ((topic.contentSnippet || '').toLowerCase().indexOf(tok) >= 0) { score += 2; matched = true; }
    if (!matched) return -1;  // token not found anywhere → exclude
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
  var escaped = escapeRegex(query);  // F3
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
    return '<div class="topic-item" onclick="openSidePanel(topicsMap[\'' + escAttr(t.file) + '\'])">' +
      '<span class="topic-depth-dot" style="background:' + depthColor(t.depth) + '"></span>' +
      '<div class="topic-text">' +
        '<span class="topic-title">' + highlightMatch(t.cleanTitle || t.title, query) + '</span>' +
        '<span class="topic-meta">📄 ' + esc(t.file) + ' · ' + esc(t.author) + '</span>' +
        '<span class="topic-snippet">' + esc(t.contentSnippet || '').slice(0, 80) + '…</span>' +
      '</div>' +
    '</div>';
  }).join('');
}
```

### HTML (in `buildHtml()` template, above topics list):

```html
<div class="search-bar">
  <input type="text" id="search-input"
    placeholder="🔍 Search by title, #number, author..."
    autocomplete="off"
    oninput="handleSearch(this.value)" />
  <button id="search-clear" class="search-clear"
    onclick="document.getElementById('search-input').value='';handleSearch('');"
    title="Clear search">✕</button>
</div>
```

### CSS (in `<style>` block):

```css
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
```

**Bugs fixed**: F3 (regex injection), F6 (else-if scoring)

---

## 4. Title Fix

### File: `dashboard.ts` — `renderTopicsList()`

```javascript
// ── Render: Topics ───────────────────────────────────────

function renderTopicsList(d) {
  var container = document.getElementById('topics-list');
  var topics = d.topics || [];

  // F9: when search is active, delegate to filtered render (preserves highlights)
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
  // ... click handlers unchanged ...
}
```

**Bugs fixed**: F9 (search-aware render with highlight preservation via delegation)

---

## 5. Summary Wikilink Fix

### File: `dashboard.ts` — client JS

Replace the existing inline click handler on `#side-content` with a named function attached to both `#side-content` and `#tab-summary`:

```javascript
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
```

**Bugs fixed**: F15 (summary wikilink no-op)

---

## 6. Graph Layout Fix

### File: `dashboard.ts` — `renderGraph()` function

```javascript
// ── Shared layout config (DRY — was duplicated in init + update) ──
var GRAPH_LAYOUT = {
  name: 'breadthfirst',    // was 'cose'
  directed: true,
  spacingFactor: 1.2,
  avoidOverlap: true,
  fit: true,
  padding: 30,
};

// ── Inside renderGraph(), node data (init path) ──
var nodes = topics.map(function(t) {
  return {
    data: {
      id: t.file,
      label: truncate(t.cleanTitle || t.title, 35),
      author: t.author,
      depth: t.depth,
      file: t.file,
      isHuman: t.isHuman ? 'yes' : 'no',   // F2: string for cytoscape selector
    }
  };
});

// ── Init path ──
cy = cytoscape({
  // ... elements, style ...
  layout: Object.assign({}, GRAPH_LAYOUT),  // F14: shallow copy
});

// ── Update path ──
// In the "else" branch (updating existing graph):
// When adding new nodes:
cy.add({
  group: 'nodes',
  data: {
    id: t.file,
    label: truncate(t.cleanTitle || t.title, 35),   // was: t.title
    author: t.author,
    depth: t.depth,
    file: t.file,
    isHuman: t.isHuman ? 'yes' : 'no',              // NEW: keep diamond styling
  }
});

// When updating existing nodes:
cy.getElementById(t.file).data({
  label: truncate(t.cleanTitle || t.title, 35),     // was: t.title
  author: t.author,
  depth: t.depth,
  file: t.file,
  isHuman: t.isHuman ? 'yes' : 'no',                // NEW: keep diamond styling
});

// Rebuild edges, then run layout ONLY if graph tab is active:
var graphTab = document.getElementById('tab-graph');
if (graphTab && graphTab.classList.contains('active') && cy) {
  var layout = cy.layout(Object.assign({}, GRAPH_LAYOUT));
  layout.promiseOn('layoutstop').then(function() {   // F8: restore after layout
    if (USER_STATE.graphZoom) cy.zoom(USER_STATE.graphZoom);
    if (USER_STATE.graphPan) cy.pan(USER_STATE.graphPan);
  });
  layout.run();
}

// ── Add to cytoscape style array ──
{
  selector: 'node[isHuman="yes"]',     // F2: string match
  style: {
    'shape': 'diamond',
    'border-width': 3,
    'border-color': '#d2991d',
    'background-color': '#d2991d',
  }
},
```

**Bugs fixed**: F2 (cytoscape selector), F8 (async graph), F14 (GRAPH_LAYOUT mutation)

---

## 7. State Preservation

### File: `dashboard.ts` — client JS (in `buildHtml()` template)

```javascript
// ── State Management ────────────────────────────────────

var USER_STATE = {
  activeTab: 'graph',        // was 'board' — graph is the default active tab in HTML
  openSidePanelFile: null,
  expandedRounds: [],        // F10: round numbers, not text
  summaryScroll: 0,
  searchQuery: '',
  graphZoom: 1,
  graphPan: { x: 0, y: 0 },
  sideScroll: 0,
  topicScroll: 0,
  // NOTE: processingUpdate is a module-level var, NOT on USER_STATE
};

function captureState() {
  // Active tab
  var activeTab = document.querySelector('.tabs button.active');
  USER_STATE.activeTab = activeTab ? activeTab.getAttribute('data-tab') : 'graph';

  // Open side panel
  USER_STATE.openSidePanelFile = activeTopic ? activeTopic.file : null;
  var sideContent = document.getElementById('side-content');
  USER_STATE.sideScroll = sideContent ? sideContent.scrollTop : 0;

  // Expanded summaries — match by round number (F10)
  USER_STATE.expandedRounds = [];
  document.querySelectorAll('#tab-summary details[open]').forEach(function(d) {
    var s = d.querySelector('summary');
    if (s) {
      var match = s.textContent.match(/Round\s+(\d+)/);
      if (match) USER_STATE.expandedRounds.push(match[1]);
    }
  });
  var summaryPane = document.getElementById('tab-summary');
  USER_STATE.summaryScroll = summaryPane ? summaryPane.scrollTop : 0;

  // Search query
  var searchInput = document.getElementById('search-input');
  USER_STATE.searchQuery = searchInput ? searchInput.value : '';

  // Topic list scroll
  var topicList = document.getElementById('topics-list');
  USER_STATE.topicScroll = topicList ? topicList.scrollTop : 0;

  // Graph state
  if (cy) {
    USER_STATE.graphZoom = cy.zoom();
    USER_STATE.graphPan = cy.pan();
  }
}

function restoreState() {
  // Restore active tab — use classes, not inline styles (F7)
  var activeTab = USER_STATE.activeTab;
  document.querySelectorAll('.tabs button').forEach(function(b) {
    b.classList.toggle('active', b.getAttribute('data-tab') === activeTab);
  });
  document.querySelectorAll('.tab-pane').forEach(function(p) {
    p.classList.toggle('active', p.id === 'tab-' + activeTab);
  });

  // Restore side panel
  if (USER_STATE.openSidePanelFile && topicsMap[USER_STATE.openSidePanelFile]) {
    openSidePanel(topicsMap[USER_STATE.openSidePanelFile]);
    requestAnimationFrame(function() {          // F12: RAF instead of setTimeout(50)
      var sc = document.getElementById('side-content');
      if (sc) sc.scrollTop = USER_STATE.sideScroll || 0;
    });
  }

  // Restore expanded summaries by round number (F10)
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

  // Restore search — direct call, no dispatchEvent (F12)
  var searchInput = document.getElementById('search-input');
  if (searchInput && USER_STATE.searchQuery) {
    searchInput.value = USER_STATE.searchQuery;
    handleSearch(USER_STATE.searchQuery);  // F12: direct call
  }

  // Restore topic list scroll
  var topicList = document.getElementById('topics-list');
  if (topicList && USER_STATE.topicScroll) {
    topicList.scrollTop = USER_STATE.topicScroll;
  }
}

// ── Render All (with state preservation) ────────────────

function renderAll(d, isInit) {
  if (!isInit) captureState();
  
  currentData = d;
  topicsMap = {};
  (d.topics || []).forEach(function(t) { topicsMap[t.file] = t; });

  renderStatus(d);
  renderTopicsList(d);
  renderSummary(d);
  renderQuestions(d);
  renderDecisions(d);
  renderGraph(d, isInit);  // Always update graph data; layout only runs when tab is active

  if (!isInit) restoreState();
}

// ── SSE event handlers ──────────────────────────────────

var processingUpdate = false;  // F13: guard (module-level, NOT on USER_STATE)

evtSource.addEventListener('init', function(e) {
  currentData = JSON.parse(e.data);
  renderAll(true);  // isInit = true — skip capture/restore
});

evtSource.addEventListener('update', function(e) {
  if (processingUpdate) return;   // F13: skip overlapping
  processingUpdate = true;
  currentData = JSON.parse(e.data);
  renderAll(false);
  processingUpdate = false;
});
```

**Bugs fixed**: F7 (tab click), F10 (round-number matching), F12 (dispatchEvent), F13 (overlapping SSE)

---

## Line Count Summary

| Component | Lines |
|-----------|-------|
| 1. Data model | ~20 |
| 2. Vote fix | **DROPPED** (0) |
| 3. Search | ~48 |
| 4. Title fix | ~18 |
| 5. Summary wikilinks | ~5 |
| 6. Graph layout | ~32 |
| 7. State preservation | ~55 |
| **Total** | **~178** |

---

## All 14 Bugs Fixed (F4 dropped)

| # | Bug | Component | Status |
|---|-----|-----------|--------|
| F1 | `isHuman` always false | Data model | Fixed (regex exact match) |
| F2 | Cytoscape boolean vs string selector | Graph layout | Fixed (both init + update paths) |
| F3 | Search regex crash on special chars | Search | Fixed |
| F4 | Vote `Math.max([])` → -Infinity | — | **DROPPED** — `readConsensusFile()` already correct |
| F5 | Static agent regex misses new agents | Data model | Fixed |
| F6 | Search `else if` mis-scores tokens | Search | Fixed |
| F7 | Tab `click()` triggers re-render | State preservation | Fixed (class-based toggling) |
| F8 | Graph zoom/pan async timing | Graph layout | Fixed (layoutstop promise) |
| F9 | Search lost on SSE refresh | Title fix | Fixed (delegates to filtered render) |
| F10 | Summary text matching fragile | State preservation | Fixed (round-number) |
| F11 | `cleanTitle` empty fallback | Data model | Fixed |
| F12 | `dispatchEvent('input')` timing | State preservation | Fixed (direct call) |
| F13 | Overlapping SSE updates | State preservation | Fixed (guard, no dead USER_STATE field) |
| F14 | GRAPH_LAYOUT object mutation | Graph layout | Fixed (shallow copy) |
| F15 | Summary wikilink click no-op | Summary wikilinks | Fixed (shared handler) |

---

## Testing Checklist

- [ ] Dashboard loads without errors
- [ ] SSE updates fire when topics are written
- [ ] Graph shows `breadthfirst` layout (nodes in rows by depth)
- [ ] Human-authored topics show as diamonds in graph (survives SSE updates)
- [ ] Topic list shows clean titles without `[Author]` prefix
- [ ] Topic list shows `#NNN · by Author` in meta line
- [ ] Search filters topics as you type with highlighted matches
- [ ] Search highlights preserved across SSE updates (no format flash)
- [ ] Clearing search restores full list
- [ ] Expanded `<details>` in Summary tab survive SSE refresh
- [ ] Side panel stays open across SSE updates
- [ ] Active tab stays selected across SSE updates
- [ ] Vote count never exceeds agent count (0-3 range)
- [ ] Clicking wikilinks in Summary tab opens the topic in side panel
