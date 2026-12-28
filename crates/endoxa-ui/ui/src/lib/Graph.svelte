<script>
  // The neighborhood of one memory as a graph: what points at it on the left, what it points at
  // on the right. Click a node to re-center on it. Hand-rolled SVG, no layout library: the
  // shape is always one hop, so two columns read better than a force layout.
  import { go } from './state.svelte.js';

  let { b, onadd } = $props();

  let width = $state(640);
  // Drawn at the panel's own width, so text stays at reading size instead of scaling down.
  // Too narrow for three columns (a phone), it reads downwards: what points at it above, what it
  // points at below.
  let tall = $derived(width < 480);
  let W = $derived(Math.max(280, width - 28));
  let NW = $derived(tall ? Math.floor((W - 44) / 2) : Math.min(220, Math.round(W * 0.27))); // side node width
  let CW = $derived(tall ? Math.min(300, W - 40) : Math.min(250, Math.round(W * 0.3))); // center node width
  let chars = $derived(Math.floor((NW - 20) / 6.3));
  const ROW = 82;
  const COLOR = {
    supports: '#1d7a46',
    attacks: '#b3261e',
    adjudicates: '#6b3fc9',
    supersedes: '#9a5b00',
    retracts: '#b3261e',
    depends_on: '#2c6477',
    'depends-on': '#2c6477',
    same_as: '#7a808c',
    'relates-to': '#8a7fb0',
    relates_to: '#8a7fb0',
    'same-as': '#7a808c',
    derived_from: '#7a808c',
  };
  const PRIORITY = ['adjudicates', 'retracts', 'supersedes', 'attacks', 'supports'];

  function wrap(s, n, max = 3) {
    const words = s.split(/\s+/).flatMap((w) => (w.length > n ? w.match(new RegExp(`.{1,${n - 1}}`, 'g')) : [w]));
    const lines = [];
    let cur = '';
    for (const w of words) {
      if ((cur + ' ' + w).trim().length > n) {
        if (cur) lines.push(cur);
        cur = w;
      } else cur = (cur + ' ' + w).trim();
      if (lines.length === max) break;
    }
    if (lines.length < max && cur) lines.push(cur);
    if (lines.length === max && lines.join(' ').length < s.length) lines[max - 1] = lines[max - 1].replace(/.{0,2}$/, '…');
    return lines;
  }

  // One node per neighbor. A neighbor linked both ways, or by an undirected kind (relates-to,
  // same-as), sits in a row under the center instead of on both sides.
  const UNDIRECTED = ['relates-to', 'relates_to', 'same-as', 'same_as'];
  let side = $derived.by(() => {
    const m = new Map();
    for (const e of b.edges) {
      if (e.other.id === b.id) continue;
      if (!m.has(e.other.id)) m.set(e.other.id, { dirs: new Set(), other: e.other, kinds: [], live: false, durable: false, branch: e.branch });
      const n = m.get(e.other.id);
      n.dirs.add(UNDIRECTED.includes(e.kind) ? 'both' : e.dir);
      if (!n.kinds.includes(e.kind)) n.kinds.push(e.kind);
      n.live ||= e.edge_current;
      n.durable ||= e.durable;
    }
    for (const n of m.values()) {
      n.kinds.sort((a, c) => (PRIORITY.indexOf(a) + 1 || 9) - (PRIORITY.indexOf(c) + 1 || 9));
      // A directed edge decides the side; only undirected or two-way links go in the row below.
      const directed = [...n.dirs].filter((d) => d !== 'both');
      n.dir = directed.length === 1 ? directed[0] : 'both';
    }
    const all = [...m.values()];
    return { in: all.filter((n) => n.dir === 'in'), out: all.filter((n) => n.dir === 'out'), both: all.filter((n) => n.dir === 'both') };
  });

  // Same-slug neighbors (two memories whose claims start alike) get their id shown.
  const short = (o) => (o.slug === b.slug || side.in.concat(side.out, side.both).filter((n) => n.other.slug === o.slug).length > 1 ? `${o.slug.slice(0, 18)}… ${o.id.slice(0, 8)}` : o.slug);

  let mainH = $derived(Math.max(side.in.length + side.out.length ? 200 : 150, Math.max(side.in.length, side.out.length) * ROW + 40));
  let perRow = $derived(Math.max(1, Math.floor((W - 16) / (NW + 14))));
  const ROWB = 92;
  const rows = (list) => (list.length ? Math.ceil(list.length / perRow) * ROWB + 30 : 0);
  const y = (i, len) => cy + (i - (len - 1) / 2) * ROW;

  let centerLines = $derived(wrap(b.claim, Math.floor((CW - 24) / 7), 5));
  let cH = $derived(centerLines.length * 16 + 34);
  let cx = $derived(W / 2 - CW / 2);
  let cy = $derived(tall ? rows(side.in) + cH / 2 + 10 : mainH / 2); // the center node's middle
  let outTop = $derived(cy + cH / 2); // where the rows of `out` start, when tall
  let bothTop = $derived(tall ? outTop + rows(side.out) : mainH);
  let H = $derived(bothTop + rows(side.both) + (tall ? 10 : 0));

  // Position of a node: [x, y-center].
  function pos(n, i, list) {
    if (tall || n.dir === 'both') {
      const top = n.dir === 'both' ? bothTop + 30 : n.dir === 'in' ? 0 : outTop + 30;
      const row = Math.floor(i / perRow);
      const inRow = Math.min(perRow, list.length - row * perRow);
      const span = inRow * NW + (inRow - 1) * 14;
      return [W / 2 - span / 2 + (i % perRow) * (NW + 14), top + row * ROWB + ROWB / 2 - 10];
    }
    return [n.dir === 'in' ? 8 : W - 8 - NW, y(i, list.length)];
  }

  function path(n, i, list) {
    const [nx, ny] = pos(n, i, list);
    if (tall && n.dir !== 'both') {
      const x = nx + NW / 2, half = (wrap(n.other.claim, chars).length * 15 + 26) / 2;
      const [x1, y1, x2, y2] = n.dir === 'in' ? [x, ny + half, W / 2, cy - cH / 2] : [W / 2, cy + cH / 2, x, ny - half];
      return `M${x1},${y1} C${x1},${y1 + 25} ${x2},${y2 - 25} ${x2},${y2}`;
    }
    if (n.dir === 'in') {
      const x1 = nx + NW, x2 = cx;
      return `M${x1},${ny} C${x1 + 50},${ny} ${x2 - 50},${cy} ${x2},${cy}`;
    }
    if (n.dir === 'out') {
      const x1 = cx + CW, x2 = nx;
      return `M${x1},${cy} C${x1 + 50},${cy} ${x2 - 50},${ny} ${x2},${ny}`;
    }
    const x1 = W / 2, y1 = cy + cH / 2, x2 = nx + NW / 2, y2 = ny - 34;
    return `M${x1},${y1} C${x1},${y1 + 40} ${x2},${y2 - 40} ${x2},${y2}`;
  }
  const NAMES = { adjudicates: 'verdict', supersedes: 'replaces' };
  const label = (k) => NAMES[k] || k.replace(/[_-]/g, ' ');
</script>

<div class="wrap" bind:clientWidth={width}>
  {#if !b.edges.length}
    <p class="muted hint">No edges yet. This memory stands alone; if you know something that backs it or disputes it, add it.</p>
  {/if}
  <svg viewBox={`0 0 ${W} ${H}`} width={W} height={H} role="img" aria-label="Neighborhood graph">
    <defs>
      {#each Object.entries(COLOR) as [k, c] (k)}
        <marker id={`ah-${k}`} viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
          <path d="M0,0 L10,5 L0,10 z" fill={c} />
        </marker>
      {/each}
    </defs>

    {#each ['in', 'out', 'both'] as dir (dir)}
      {#each side[dir] as n, i (n.other.id)}
        {const k = $derived(n.kinds[0])}
        <path d={path(n, i, side[dir])} fill="none" stroke={COLOR[k] || '#7a808c'} stroke-width={n.durable ? 2.2 : 1.5} stroke-dasharray={n.live ? '' : '4 4'} opacity={n.live ? 0.9 : 0.45} marker-end={dir === 'both' ? undefined : `url(#ah-${COLOR[k] ? k : 'same_as'})`} />
      {/each}
    {/each}

    {#each ['in', 'out', 'both'] as dir (dir)}
      {#each side[dir] as n, i (n.other.id)}
        {const lines = $derived(wrap(n.other.claim, chars))}
        {const h = $derived(lines.length * 15 + 26)}
        {const nx = $derived(pos(n, i, side[dir])[0])}
        {const ny = $derived(pos(n, i, side[dir])[1])}
        <g class={['node', { defeated: n.other.status === 'defeated' }]} role="button" tabindex="0" onclick={() => go('library', { id: n.other.id })} onkeydown={(e) => e.key === 'Enter' && go('library', { id: n.other.id })}>
          <title>{short(n.other)}: {n.other.claim}</title>
          <rect x={nx} y={ny - h / 2} width={NW} height={h} rx="8" />
          <circle cx={nx + 12} cy={ny - h / 2 + 13} r="3.5" class={`dot ${n.other.status}`} />
          <text x={nx + 21} y={ny - h / 2 + 16.5} class="rel" fill={COLOR[n.kinds[0]] || '#4a505c'}>{dir === 'both' && !n.kinds.some((x) => UNDIRECTED.includes(x)) ? '↔ ' : ''}{n.kinds.map(label).join(' · ')}{n.durable ? ' ⚓' : ''}{n.branch ? ' ⎇' : ''}</text>
          {#each lines as l, j (j)}
            <text x={nx + 10} y={ny - h / 2 + 32 + j * 15} class="ntext">{l}</text>
          {/each}
        </g>
      {/each}
    {/each}

    <g class={['center', { defeated: b.status === 'defeated' }]}>
      <rect x={cx} y={cy - cH / 2} width={CW} height={cH} rx="10" />
      <circle cx={cx + 13} cy={cy - cH / 2 + 14} r="4" class={`dot ${b.status}`} />
      <text x={cx + 23} y={cy - cH / 2 + 18} class="slug">{b.status}</text>
      {#each centerLines as l, j (j)}
        <text x={cx + 12} y={cy - cH / 2 + 36 + j * 16} class="ctext">{l}</text>
      {/each}
    </g>
  </svg>

  <div class="legend">
    {#each [['supports', 'supports'], ['attacks', 'attacks'], ['adjudicates', 'verdict'], ['supersedes', 'replaces'], ['relates-to', 'related (below)']] as [k, l] (k)}
      <span><i style:background={COLOR[k]}></i>{l}</span>
    {/each}
    <span><i class="dash"></i>edge withdrawn</span>
    <span>⚓ durable (human or authored)</span>
  </div>

  <div class="add">
    <span class="muted">See something wrong or missing?</span>
    <button class="btn" onclick={() => onadd('supports')}>Add a supporting memory</button>
    <button class="btn" onclick={() => onadd('attacks')}>Dispute it</button>
    <button class="btn" onclick={() => onadd('adjudicates')}>Rule on it</button>
  </div>
</div>

<style>
  .wrap {
    padding: 14px 14px 30px;
  }
  .hint {
    margin: 0 6px 8px;
  }
  svg {
    display: block;
    margin: 0 auto;
  }
  .node rect {
    fill: #fff;
    stroke: var(--line);
  }
  .node {
    cursor: pointer;
    outline: none;
  }
  .node:hover rect,
  .node:focus rect {
    stroke: var(--accent);
    fill: #fbfcff;
  }
  .node.defeated .ntext {
    fill: var(--ink3);
    text-decoration: line-through;
  }
  .center rect {
    fill: var(--accent-soft);
    stroke: var(--accent);
    stroke-width: 1.5;
  }
  .center.defeated rect {
    fill: #f1f2f4;
    stroke: #b9bec7;
  }
  .slug {
    font: 10.5px var(--mono);
    fill: var(--ink3);
  }
  .ntext {
    font-size: 12px;
    fill: var(--ink);
  }
  .ctext {
    font-size: 13px;
    font-weight: 600;
    fill: var(--ink);
  }
  .rel {
    font-size: 10.5px;
    font-weight: 700;
  }
  .dot.current {
    fill: var(--good);
  }
  .dot.defeated {
    fill: #b9bec7;
  }
  .dot.contested {
    fill: var(--warn);
  }
  .legend {
    display: flex;
    flex-wrap: wrap;
    gap: 14px;
    justify-content: center;
    font-size: 12px;
    color: var(--ink2);
    margin-top: 12px;
  }
  .legend span {
    display: flex;
    align-items: center;
    gap: 5px;
  }
  .legend i {
    width: 16px;
    height: 3px;
    border-radius: 2px;
    display: inline-block;
  }
  .legend i.dash {
    background: repeating-linear-gradient(90deg, #7a808c 0 4px, transparent 4px 7px);
  }
  .add {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    justify-content: center;
    margin-top: 18px;
    padding-top: 14px;
    border-top: 1px dashed var(--line);
  }
  .add .btn {
    font-size: 12.5px;
  }
</style>
