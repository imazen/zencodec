// Client-side interactivity for docs/_site/atlas.html.
// Pure DOM/SVG construction without dynamic HTML injection or code evaluation.

const SVG_NS = 'http://www.w3.org/2000/svg';
const dataNode = document.getElementById('atlas-data');
const DATA = JSON.parse(dataNode.textContent);
const { sha, layers: LAYERS, scenarios: SCENARIOS, types: TYPES, edges: EDGES } = DATA;

const byId = new Map(TYPES.map(t => [t.id, t]));
const nodeTypes = TYPES.filter(t => t.node);

const EDGE_COLORS = {
  owns: '#f6c85f',
  produces: '#f6c85f',
  borrows: '#35d893',
  'erases-to': '#c27bff',
  'optional-above': '#ff5a9c',
};

const KEYWORDS = new Set([
  'use', 'let', 'mut', 'fn', 'pub', 'async', 'move', 'await', 'for', 'in',
  'if', 'else', 'match', 'return', 'struct', 'enum', 'trait', 'impl', 'where',
  'const', 'static', 'ref', 'as', 'Ok', 'Err', 'Some', 'None', 'true', 'false',
]);

let selectedId = 'CodecSet';
let activeScenarioId = SCENARIOS[0].id;
let focusMode = false; // false = show all / scenario, true = isolate selected + neighbors
let edgeMode = 'all';  // 'all' | 'connected' | 'nesting'
let hoveredId = null;
let dirLayer = 'all';
let dirCrate = '';
let dirQuery = '';

function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === undefined || v === null) continue;
    if (k === 'className') node.className = v;
    else if (k === 'text') node.textContent = v;
    else if (k === 'style' && typeof v === 'object') {
      for (const [sk, sv] of Object.entries(v)) node.style.setProperty(sk, sv);
    } else if (k.startsWith('on') && typeof v === 'function') {
      node.addEventListener(k.slice(2).toLowerCase(), v);
    } else {
      node.setAttribute(k, String(v));
    }
  }
  for (const child of children) {
    if (child !== undefined && child !== null) node.append(child);
  }
  return node;
}

function svgEl(tag, attrs = {}, ...children) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v !== undefined && v !== null) node.setAttribute(k, String(v));
  }
  for (const child of children) {
    if (child !== undefined && child !== null) node.append(child);
  }
  return node;
}

function resolveHub(id) {
  const item = byId.get(id);
  if (!item) return null;
  return item.node ? item.id : item.hub || null;
}

function neighborsOf(hubId) {
  const incoming = [];
  const outgoing = [];
  for (const edge of EDGES) {
    if (edge.to === hubId) incoming.push(edge);
    if (edge.from === hubId) outgoing.push(edge);
  }
  return { incoming, outgoing };
}

// Pure DOM Rust highlighter (DOM nodes only, every span WCAG AA >= 6.7:1).
function renderHighlightedRust(code) {
  const frag = document.createDocumentFragment();
  const re = /(\/\/[^\n]*|"(?:\\.|[^"\\])*"|'(?:[a-z_][a-z0-9_]*)|\b\d+(?:\.\d+)?\b|[A-Za-z_][A-Za-z0-9_]*!|\b[A-Z][A-Za-z0-9_]*\b|\b[a-z_][a-z0-9_]*\b)/g;
  let last = 0;
  for (const m of code.matchAll(re)) {
    if (m.index > last) frag.append(document.createTextNode(code.slice(last, m.index)));
    const tok = m[0];
    let cls = null;
    if (tok.startsWith('//')) cls = 'tok-com';
    else if (tok.startsWith('"')) cls = 'tok-str';
    else if (tok.startsWith("'")) cls = 'tok-lt';
    else if (/^\d/.test(tok)) cls = 'tok-num';
    else if (tok.endsWith('!')) cls = 'tok-mac';
    else if (KEYWORDS.has(tok)) cls = 'tok-kw';
    else if (/^[A-Z]/.test(tok)) cls = 'tok-ty';

    if (cls) frag.append(el('span', { className: cls, text: tok }));
    else frag.append(document.createTextNode(tok));
    last = m.index + tok.length;
  }
  if (last < code.length) frag.append(document.createTextNode(code.slice(last)));
  return frag;
}

// Build interactive SVG map once, then update classes on state change.
const svg = document.getElementById('atlas-svg');
const nodeEls = new Map();
const edgeEls = [];

function buildSvg() {
  const defs = svgEl('defs');
  for (const [kind, color] of Object.entries(EDGE_COLORS)) {
    const marker = svgEl('marker', {
      id: `arrow-${kind}`,
      viewBox: '0 0 10 10',
      refX: '8.5',
      refY: '5',
      markerWidth: '5.5',
      markerHeight: '5.5',
      orient: 'auto-start-reverse',
    }, svgEl('path', { d: 'M0 1L9 5L0 9z', fill: color }));
    defs.append(marker);
  }
  svg.replaceChildren(defs);

  const laneGroup = svgEl('g', { id: 'atlas-lanes' });
  const laneYs = [12, 130, 248, 366, 484];
  for (let i = 1; i <= 5; i++) {
    const y = laneYs[i - 1];
    const layer = LAYERS[String(i)];
    laneGroup.append(
      svgEl('rect', { class: 'lane-bg', x: 10, y, width: 860, height: 100 }),
      svgEl('text', { class: 'lane-title', x: 24, y: y + 18, fill: layer.color }, layer.short),
    );
  }
  svg.append(laneGroup);

  const edgesGroup = svgEl('g', { id: 'atlas-edges' });
  for (const edge of EDGES) {
    const a = byId.get(edge.from)?.node;
    const b = byId.get(edge.to)?.node;
    if (!a || !b) continue;
    const ax = a.x + a.w / 2;
    const ay = a.y + a.h / 2;
    const bx = b.x + b.w / 2;
    const by = b.y + b.h / 2;
    let d;
    if (Math.abs(ay - by) < 12) {
      // Same horizontal lane: curve softly above or below boxes.
      const x1 = ax < bx ? a.x + a.w : a.x;
      const x2 = ax < bx ? b.x : b.x + b.w;
      const lift = Math.abs(x2 - x1) > 80 ? -24 : 0;
      const mx = (x1 + x2) / 2;
      d = `M${x1} ${ay} Q${mx} ${ay + lift} ${x2} ${by}`;
    } else {
      const goingDown = by > ay;
      const y1 = goingDown ? a.y + a.h : a.y;
      const y2 = goingDown ? b.y : b.y + b.h;
      const my = (y1 + y2) / 2;
      d = `M${ax} ${y1} C${ax} ${my}, ${bx} ${my}, ${bx} ${y2}`;
    }
    const stroke = EDGE_COLORS[edge.kind] || '#9aa6c8';
    const attrs = {
      class: 'edge-path',
      d,
      stroke,
      'marker-end': `url(#arrow-${edge.kind})`,
      'data-from': edge.from,
      'data-to': edge.to,
      'data-kind': edge.kind,
    };
    if (edge.kind === 'borrows') attrs['stroke-dasharray'] = '5 4';
    if (edge.kind === 'optional-above' || edge.kind === 'erases-to') attrs['stroke-dasharray'] = '2 4';
    const pathEl = svgEl('path', attrs);
    pathEl.append(svgEl('title', {}, `${edge.from} -> ${edge.to} (${edge.kind}: ${edge.label})`));
    edgesGroup.append(pathEl);
    edgeEls.push({ edge, el: pathEl });
  }
  svg.append(edgesGroup);

  const nodesGroup = svgEl('g', { id: 'atlas-nodes' });
  for (const item of nodeTypes) {
    const { x, y, w, h, sub } = item.node;
    const color = LAYERS[String(item.layer)].color;
    const g = svgEl('g', {
      class: 'node-g',
      tabindex: '0',
      role: 'button',
      'aria-label': `${item.name} (${item.crate})`,
      'data-node-id': item.id,
    });
    g.append(
      svgEl('rect', {
        class: 'box',
        x, y, width: w, height: h,
        fill: '#131733',
        stroke: color,
      }),
      svgEl('text', { class: 'ntitle', x: x + 9, y: y + 20 }, item.name),
      svgEl('text', { class: 'nsub', x: x + 9, y: y + 36 }, sub),
    );
    g.addEventListener('click', () => selectType(item.id, { scroll: false }));
    g.addEventListener('keydown', ev => {
      if (ev.key === 'Enter' || ev.key === ' ') {
        ev.preventDefault();
        selectType(item.id, { scroll: false });
      }
    });
    g.addEventListener('mouseenter', () => {
      hoveredId = item.id;
      updateGraphHighlight();
    });
    g.addEventListener('mouseleave', () => {
      hoveredId = null;
      updateGraphHighlight();
    });
    nodesGroup.append(g);
    nodeEls.set(item.id, g);
  }
  svg.append(nodesGroup);
}

function updateGraphHighlight() {
  const activeHub = hoveredId || resolveHub(selectedId);
  const scenario = activeScenarioId ? SCENARIOS.find(s => s.id === activeScenarioId) : null;
  const { incoming, outgoing } = activeHub ? neighborsOf(activeHub) : { incoming: [], outgoing: [] };
  const neighborSet = new Set([
    ...incoming.map(e => e.from),
    ...outgoing.map(e => e.to),
  ]);

  const scenarioSet = (!hoveredId && !focusMode && scenario) ? new Set(scenario.nodes) : null;

  for (const [id, g] of nodeEls.entries()) {
    g.classList.remove('selected', 'neighbor', 'dim');
    if (id === resolveHub(selectedId)) g.classList.add('selected');

    if (hoveredId) {
      if (id === hoveredId) g.classList.add('selected');
      else if (neighborSet.has(id)) g.classList.add('neighbor');
      else g.classList.add('dim');
    } else if (focusMode && activeHub) {
      if (id === activeHub) g.classList.add('selected');
      else if (neighborSet.has(id)) g.classList.add('neighbor');
      else g.classList.add('dim');
    } else if (scenarioSet) {
      if (scenarioSet.has(id)) g.classList.add('neighbor');
      else g.classList.add('dim');
    }
  }

  for (const { edge, el: pathEl } of edgeEls) {
    pathEl.classList.remove('hi-in', 'hi-out', 'dim', 'hidden-edge');
    const isNesting = edge.kind === 'owns' || edge.kind === 'produces' || edge.kind === 'optional-above';
    const touchesActive = activeHub && (edge.from === activeHub || edge.to === activeHub);

    if (edgeMode === 'nesting' && !isNesting) {
      pathEl.classList.add('hidden-edge');
      continue;
    }
    if (edgeMode === 'connected' && !touchesActive) {
      pathEl.classList.add('hidden-edge');
      continue;
    }

    if (hoveredId || focusMode) {
      if (edge.to === activeHub) pathEl.classList.add('hi-in');
      else if (edge.from === activeHub) pathEl.classList.add('hi-out');
      else pathEl.classList.add('dim');
    } else if (scenarioSet) {
      if (scenarioSet.has(edge.from) && scenarioSet.has(edge.to)) {
        pathEl.classList.add('hi-out');
      } else {
        pathEl.classList.add('dim');
      }
    }
  }

  const hint = document.getElementById('map-hint');
  if (hoveredId) {
    hint.textContent = `Hovering ${hoveredId}: illuminating upstream inputs and downstream consumers.`;
  } else if (focusMode && activeHub) {
    hint.textContent = `Focused on ${activeHub} and its ${neighborSet.size} direct neighbors.`;
  } else if (scenario) {
    hint.textContent = `Scenario active: ${scenario.label}. Click "Show all" to clear scenario spotlight.`;
  } else {
    hint.textContent = 'Showing all 5 layers across 8 crates + zenpixels. Click any box to inspect it.';
  }
}

function renderInspector() {
  const item = byId.get(selectedId) || TYPES[0];
  const layer = LAYERS[String(item.layer)];
  const hubId = resolveHub(item.id);
  const { incoming, outgoing } = hubId ? neighborsOf(hubId) : { incoming: [], outgoing: [] };
  const container = document.getElementById('inspector');

  const head = el('div', { className: 'insp-head' },
    el('div', { className: 'insp-top' },
      el('div', { className: 'insp-name', text: item.name }),
      el('span', { className: 'insp-layer', style: { color: layer.color }, text: layer.short }),
    ),
    el('div', { className: 'badges' },
      el('span', { className: item.crate === 'zenmeta' ? 'badge opt' : 'badge crate', text: item.crate }),
      el('span', { className: 'badge gold', text: item.kind }),
      ...item.badges.map(b => el('span', { className: 'badge good', text: b })),
    ),
    el('p', { className: 'insp-meaning', text: item.summary }),
  );

  const anatomyBlock = el('div', { className: 'insp-block' },
    el('div', { className: 'insp-lbl', text: 'Anatomy & key members' }),
    el('div', { className: 'anatomy' },
      ...item.anatomy.map(([k, v]) => el('div', { className: 'anat-row' },
        el('div', { className: 'anat-k', text: k }),
        el('div', { className: 'anat-v', text: v }),
      )),
    ),
  );

  const notesBlock = el('div', { className: 'notes-split' },
    el('div', { className: 'callout contracts' },
      el('div', { className: 'callout-title', text: 'Contracts' }),
      el('ul', {}, ...item.contracts.map(c => el('li', { text: c }))),
    ),
    el('div', { className: 'callout gotchas' },
      el('div', { className: 'callout-title', text: 'Gotchas & boundaries' }),
      el('ul', {}, ...item.gotchas.map(g => el('li', { text: g }))),
    ),
  );

  const connGroup = el('div', { className: 'conn-group' });
  if (item.hub) {
    connGroup.append(
      el('div', { className: 'insp-lbl', text: 'Anchored to map hub' }),
      el('div', { className: 'conn-row' },
        el('button', {
          type: 'button',
          className: 'conn-chip',
          onClick: () => selectType(item.hub, { scroll: false }),
        }, item.hub, el('small', { text: 'map hub' })),
      ),
    );
  }
  if (incoming.length) {
    connGroup.append(
      el('div', { className: 'insp-lbl', text: 'Upstream / used by' }),
      el('div', { className: 'conn-row' },
        ...incoming.map(edge => el('button', {
          type: 'button',
          className: 'conn-chip',
          onClick: () => selectType(edge.from, { scroll: false }),
        }, edge.from, el('small', { text: `${edge.kind} · ${edge.label}` }))),
      ),
    );
  }
  if (outgoing.length) {
    connGroup.append(
      el('div', { className: 'insp-lbl', text: 'Downstream / composes' }),
      el('div', { className: 'conn-row' },
        ...outgoing.map(edge => el('button', {
          type: 'button',
          className: 'conn-chip',
          onClick: () => selectType(edge.to, { scroll: false }),
        }, edge.to, el('small', { text: `${edge.kind} · ${edge.label}` }))),
      ),
    );
  }

  const copyBtn = el('button', {
    type: 'button',
    className: 'copy-btn',
    text: 'Copy Rust',
    onClick: async () => {
      try {
        await navigator.clipboard.writeText(item.code);
        copyBtn.textContent = 'Copied';
        setTimeout(() => { copyBtn.textContent = 'Copy Rust'; }, 1500);
      } catch {
        copyBtn.textContent = 'Select manually';
      }
    },
  });

  const codeEl = el('code');
  codeEl.append(renderHighlightedRust(item.code));
  const codeBlock = el('div', { className: 'insp-block' },
    el('div', { className: 'code-head' },
      el('div', { className: 'insp-lbl', text: '0.2 usage snippet' }),
      copyBtn,
    ),
    el('pre', { className: 'codebox' }, codeEl),
  );

  const links = el('div', { className: 'insp-links' },
    el('a', {
      href: `https://github.com/imazen/zencodec/blob/${sha}/${item.source}`,
      text: `Source: ${item.source} ↗`,
    }),
    el('a', {
      href: `code.html#catalog`,
      text: 'Search catalog ↗',
    }),
  );

  container.replaceChildren(head, anatomyBlock, notesBlock, connGroup, codeBlock, links);
}

function renderScenarios() {
  const btnWrap = document.getElementById('scenario-buttons');
  const flowWrap = document.getElementById('scenario-flow');

  btnWrap.replaceChildren(
    ...SCENARIOS.map(sc => el('button', {
      type: 'button',
      className: 'role-btn',
      'data-scenario': sc.id,
      'aria-pressed': String(activeScenarioId === sc.id),
      text: sc.label,
      onClick: () => {
        activeScenarioId = sc.id;
        focusMode = false;
        syncModeButtons();
        selectedId = sc.steps[0].target;
        renderScenarios();
        renderInspector();
        renderDirectory();
        updateGraphHighlight();
      },
    })),
  );

  const current = SCENARIOS.find(s => s.id === activeScenarioId) || SCENARIOS[0];
  const summary = el('p', { className: 'role-summary' },
    el('strong', { text: `${current.label}: ` }),
    document.createTextNode(current.summary),
  );
  const steps = el('div', { className: 'flow-steps' },
    ...current.steps.map(step => el('button', {
      type: 'button',
      className: `flow-step${selectedId === step.target ? ' active' : ''}`,
      'data-step-target': step.target,
      onClick: () => selectType(step.target, { scroll: false }),
    },
      el('span', { className: 'sn', text: step.n }),
      el('span', { className: 'st', text: step.title }),
      el('span', { className: 'sd', text: step.desc }),
    )),
  );
  flowWrap.replaceChildren(summary, steps);
}

function renderLayerPills() {
  const wrap = document.getElementById('layer-pills');
  const items = [
    { id: 'all', label: 'All 5 layers' },
    ...Object.entries(LAYERS).map(([id, l]) => ({ id, label: l.short })),
  ];
  wrap.replaceChildren(
    ...items.map(it => el('button', {
      type: 'button',
      className: 'lpill',
      'data-layer-pill': it.id,
      'aria-pressed': String(dirLayer === it.id),
      text: it.label,
      onClick: () => {
        dirLayer = it.id;
        renderLayerPills();
        renderDirectory();
      },
    })),
  );
}

function renderDirectory() {
  const q = dirQuery.trim().toLowerCase();
  const matches = TYPES.filter(t => {
    if (dirLayer !== 'all' && String(t.layer) !== dirLayer) return false;
    if (dirCrate && t.crate !== dirCrate) return false;
    if (!q) return true;
    const hay = `${t.id} ${t.name} ${t.crate} ${t.kind} ${t.summary} ${t.keywords} ${t.anatomy.map(a => a.join(' ')).join(' ')}`.toLowerCase();
    return q.split(/\s+/).every(term => hay.includes(term));
  });

  document.getElementById('dir-count').textContent =
    `Showing ${matches.length} of ${TYPES.length} architectural components across 8 workspace crates + zenpixels.`;

  const grid = document.getElementById('dir-grid');
  grid.replaceChildren(
    ...matches.map(t => {
      const layer = LAYERS[String(t.layer)];
      return el('button', {
        type: 'button',
        className: `tcard${t.id === selectedId ? ' active' : ''}`,
        style: { '--c': layer.color },
        'data-dir-id': t.id,
        onClick: () => selectType(t.id, { scroll: true }),
      },
        el('div', { className: 'tcard-top' },
          el('span', { className: 'tcard-name', text: t.name }),
          el('span', { className: 'tcard-kind', text: t.kind }),
        ),
        el('span', { className: 'tcard-desc', text: t.summary }),
        el('span', { className: 'tcard-meta', text: `${t.crate} · ${layer.short}` }),
      );
    }),
  );
}

function syncModeButtons() {
  const allBtn = document.getElementById('mode-all');
  const focusBtn = document.getElementById('mode-focus');
  const edgeBtn = document.getElementById('edge-mode');
  allBtn.setAttribute('aria-pressed', String(!focusMode && !activeScenarioId));
  focusBtn.setAttribute('aria-pressed', String(focusMode));
  edgeBtn.setAttribute('aria-pressed', String(edgeMode !== 'all'));
  edgeBtn.textContent = edgeMode === 'all'
    ? 'Edges: all'
    : edgeMode === 'connected'
      ? 'Edges: connected'
      : 'Edges: nesting';
}

function selectType(id, { scroll = false } = {}) {
  if (!byId.has(id)) return;
  selectedId = id;
  renderInspector();
  renderScenarios();
  renderDirectory();
  updateGraphHighlight();
  if (scroll) {
    document.getElementById('h-atlas')?.scrollIntoView({ behavior: 'smooth', block: 'start' });
  }
}

// Wire controls
document.getElementById('mode-all').addEventListener('click', () => {
  focusMode = false;
  activeScenarioId = null;
  syncModeButtons();
  renderScenarios();
  updateGraphHighlight();
});

document.getElementById('mode-focus').addEventListener('click', () => {
  focusMode = !focusMode;
  syncModeButtons();
  updateGraphHighlight();
});

document.getElementById('edge-mode').addEventListener('click', () => {
  edgeMode = edgeMode === 'all' ? 'connected' : edgeMode === 'connected' ? 'nesting' : 'all';
  syncModeButtons();
  updateGraphHighlight();
});

document.getElementById('dir-q').addEventListener('input', ev => {
  dirQuery = ev.target.value;
  renderDirectory();
});

document.getElementById('dir-crate').addEventListener('change', ev => {
  dirCrate = ev.target.value;
  renderDirectory();
});

for (const card of document.querySelectorAll('[data-pick]')) {
  card.addEventListener('click', () => {
    activeScenarioId = null;
    focusMode = true;
    syncModeButtons();
    selectType(card.getAttribute('data-pick'), { scroll: true });
  });
}

// Initial render
buildSvg();
syncModeButtons();
renderScenarios();
renderLayerPills();
renderInspector();
renderDirectory();
updateGraphHighlight();
