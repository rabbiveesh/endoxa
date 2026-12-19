<script>
  // The neighborhood of one memory as a graph: what points at it on the left, what it points at
  // on the right. Click a node to re-center on it. Hand-rolled SVG, no layout library: the
  // shape is always one hop, so two columns read better than a force layout.
  import { go } from './state.svelte.js';

  let { b, onadd } = $props();

  let width = $state(640);
  // Drawn at the panel's own width, so text stays at reading size instead of scaling down.
  let W = $derived(Math.max(560, width - 28));
  let NW = $derived(Math.min(220, Math.round(W * 0.27))); // side node width
  let CW = $derived(Math.min(250, Math.round(W * 0.3))); // center node width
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

  let side = $derived.by(() => {
    const m = new Map();
    for (const e of b.edges) {
      const k = `${e.dir}:${e.other.id}`;
      if (!m.has(k)) m.set(k, { dir: e.dir, other: e.other, kinds: [], live: false, durable: false, branch: e.branch });
      const n = m.get(k);
      if (!n.kinds.includes(e.kind)) n.kinds.push(e.kind);
      n.live ||= e.edge_current;
      n.durable ||= e.durable;
    }
    for (const n of m.values()) n.kinds.sort((a, c) => (PRIORITY.indexOf(a) + 1 || 9) - (PRIORITY.indexOf(c) + 1 || 9));
    return { in: [...m.values()].filter((n) => n.dir === 'in'), out: [...m.values()].filter((n) => n.dir === 'out') };
  });

  let H = $derived(Math.max(240, Math.max(side.in.length, side.out.length) * ROW + 40));
  const y = (i, len) => H / 2 + (i - (len - 1) / 2) * ROW;

  let centerLines = $derived(wrap(b.claim, Math.floor((CW - 24) / 7), 5));
  let cH = $derived(centerLines.length * 16 + 34);
  let cx = $derived(W / 2 - CW / 2);

  function path(n, i, len) {
    const ny = y(i, len);
    if (n.dir === 'in') {
      const x1 = 8 + NW, x2 = cx;
      return `M${x1},${ny} C${x1 + 50},${ny} ${x2 - 50},${H / 2} ${x2},${H / 2}`;
    }
    const x1 = cx + CW, x2 = W - 8 - NW;
    return `M${x1},${H / 2} C${x1 + 50},${H / 2} ${x2 - 50},${ny} ${x2},${ny}`;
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

    {#each ['in', 'out'] as dir (dir)}
      {#each side[dir] as n, i (n.other.id)}
        {const k = $derived(n.kinds[0])}
        <path d={path(n, i, side[dir].length)} fill="none" stroke={COLOR[k] || '#7a808c'} stroke-width={n.durable ? 2.2 : 1.5} stroke-dasharray={n.live ? '' : '4 4'} opacity={n.live ? 0.9 : 0.45} marker-end={`url(#ah-${COLOR[k] ? k : 'same_as'})`} />
      {/each}
    {/each}

    {#each ['in', 'out'] as dir (dir)}
      {#each side[dir] as n, i (n.other.id)}
        {const lines = $derived(wrap(n.other.claim, chars))}
        {const h = $derived(lines.length * 15 + 26)}
        {const nx = $derived(dir === 'in' ? 8 : W - 8 - NW)}
        {const ny = $derived(y(i, side[dir].length))}
        <g class={['node', { defeated: n.other.status === 'defeated' }]} role="button" tabindex="0" onclick={() => go('library', { id: n.other.slug })} onkeydown={(e) => e.key === 'Enter' && go('library', { id: n.other.slug })}>
          <title>{n.other.claim}</title>
          <rect x={nx} y={ny - h / 2} width={NW} height={h} rx="8" />
          <circle cx={nx + 12} cy={ny - h / 2 + 13} r="3.5" class={`dot ${n.other.status}`} />
          <text x={nx + 21} y={ny - h / 2 + 16.5} class="rel" fill={COLOR[n.kinds[0]] || '#4a505c'}>{n.kinds.map(label).join(' · ')}{n.durable ? ' ⚓' : ''}{n.branch ? ' ⎇' : ''}</text>
          {#each lines as l, j (j)}
            <text x={nx + 10} y={ny - h / 2 + 32 + j * 15} class="ntext">{l}</text>
          {/each}
        </g>
      {/each}
    {/each}

    <g class={['center', { defeated: b.status === 'defeated' }]}>
      <rect x={cx} y={H / 2 - cH / 2} width={CW} height={cH} rx="10" />
      <circle cx={cx + 13} cy={H / 2 - cH / 2 + 14} r="4" class={`dot ${b.status}`} />
      <text x={cx + 23} y={H / 2 - cH / 2 + 18} class="slug">{b.status}</text>
      {#each centerLines as l, j (j)}
        <text x={cx + 12} y={H / 2 - cH / 2 + 36 + j * 16} class="ctext">{l}</text>
      {/each}
    </g>
  </svg>

  <div class="legend">
    {#each [['supports', 'supports'], ['attacks', 'attacks'], ['adjudicates', 'verdict'], ['supersedes', 'replaces']] as [k, l] (k)}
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
