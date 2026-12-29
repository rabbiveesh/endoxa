<script>
  import { api } from './api.js';
  import { app, go, lens, worldsChanged } from './state.svelte.js';
  import { tagsOf, ASPECTS, when } from './tags.js';
  import Graph from './Graph.svelte';

  let { ref } = $props();
  let b = $state(null);
  let err = $state(null);
  let tab = $state('details');

  $effect(() => {
    const o = lens();
    const r = ref;
    app.tick;
    api
      .belief(r, o)
      .then((d) => {
        b = d;
        err = null;
        // Slugs aren't unique (claims that start alike, a branch copy and its promoted twin):
        // once we know which memory this is, the URL names it by id.
        if (r !== d.id && app.sel === r) {
          app.sel = d.id;
          history.replaceState(null, '', `#/library?id=${d.id}`);
        }
      })
      .catch((e) => {
        b = null;
        err = e.status === 404 ? 'Not visible here. It may be out of scope, or hidden from this audience.' : e.message;
      });
  });

  const LABEL = {
    in: { supports: 'Supported by', attacks: 'Attacked by', supersedes: 'Superseded by', adjudicates: 'Verdict by', retracts: 'Retracted by', same_as: 'Same as', depends_on: 'Depended on by', derived_from: 'Source of' },
    out: { supports: 'Supports', attacks: 'Attacks', supersedes: 'Supersedes', adjudicates: 'Rules on', retracts: 'Retracts', same_as: 'Same as', depends_on: 'Depends on', derived_from: 'Derived from' },
  };
  const label = (e) => LABEL[e.dir]?.[e.kind.replace('-', '_')] || `${e.dir === 'in' ? '←' : '→'} ${e.kind}`;

  let groups = $derived.by(() => {
    if (!b) return [];
    const m = new Map();
    const seen = new Set();
    for (const e of b.edges) {
      const undirected = ['relates-to', 'relates_to', 'same-as', 'same_as'].includes(e.kind);
      const k = undirected ? (e.kind.startsWith('same') ? 'Same as' : 'Related to') : label(e);
      const key = `${k}|${e.other.id}`;
      if (seen.has(key)) continue; // the same link written both ways
      seen.add(key);
      if (!m.has(k)) m.set(k, []);
      m.get(k).push(e);
    }
    return [...m];
  });

  // Worlds: which ones drop this memory's defeats, and adding it to another.
  let worlds = $state([]);
  let target = $state('');
  $effect(() => {
    app.tick;
    if (!app.ctx.worlds?.length) return void (worlds = []);
    api.worlds({ aud: app.aud, reach: app.reach }).then((d) => (worlds = d.worlds)).catch(() => (worlds = []));
  });
  let defeats = $derived(b ? b.edges.filter((e) => e.dir === 'out' && ['adjudicates', 'supersedes', 'retracts', 'attacks'].includes(e.kind)) : []);
  let inWorlds = $derived(b ? worlds.filter((w) => w.suppress?.some((x) => x === b.slug || x === b.id)) : []);
  let candidates = $derived(b ? worlds.filter((w) => !w.default && !inWorlds.includes(w)) : []);
  async function suppress(name, add) {
    try {
      await api.saveWorld({ name, [add ? 'add' : 'remove']: b.slug });
      target = '';
      await worldsChanged(api);
    } catch (e) {
      err = e.message;
    }
  }

  function compose(rel) {
    app.compose = { view: tab === 'graph' ? 'graph' : 'inspector', about: b.id, aboutClaim: b.claim, rel };
  }
</script>

<svelte:window onkeydown={(e) => e.key === 'Escape' && !app.compose && !e.target.closest('input, textarea, select') && go('library', {})} />

{#if err}
  <div class="empty">{err} <button class="btn" onclick={() => go('library', {})}>Close</button></div>
{:else if !b}
  <div class="empty">Loading…</div>
{:else}
  <div class="head">
    <div class="tabs">
      <button class={{ on: tab === 'details' }} onclick={() => (tab = 'details')}>Details</button>
      <button class={{ on: tab === 'graph' }} onclick={() => (tab = 'graph')}>Graph</button>
    </div>
    <div class="actions">
      <button class="btn" onclick={() => compose('supports')} title="Write a memory that backs this one">+ Supports</button>
      <button class="btn" onclick={() => compose('attacks')} title="Write a memory that disputes this one">+ Disputes</button>
      <button class="btn" onclick={() => compose('supersedes')} title="Write the newer version of this memory">+ Replaces</button>
      <button class="btn ghost" onclick={() => go('library', {})} title="Close (Esc)" aria-label="Close">✕</button>
    </div>
  </div>

  {#if tab === 'graph'}
    <Graph {b} onadd={compose} />
  {:else}
    <div class="body">
      <div class="statusline">
        <span class="status {b.status}"></span>
        <b>{b.status}</b>
        <span class="muted mono">{b.slug}</span>
      </div>
      <h2 class={{ dim: b.status === 'defeated' }}>{b.claim}</h2>
      <p class="why">{b.why}</p>
      {#if b.baseline}
        <p class="flipnote">⇄ {app.asOf ? `On ${app.asOf} it was ${b.status}; now it is ${b.baseline}.` : `In ${app.world} it is ${b.status}; in the default world it is ${b.baseline}.`}</p>
      {/if}

      <div class="tags">
        {#each tagsOf(b, { all: true }) as t, i (i)}<span class="tag {t.c}">{t.t}</span>{/each}
      </div>

      {#if b.flags?.length}
        <div class="flag">
          {#each b.flags as f, i (i)}
            <div>⚑ On <span class="mono">⎇ {f.branch}</span>, <a href={`#/library?id=${f.by}`}>{f.by_slug}</a> {f.kind === 'supersedes' ? 'replaces' : f.kind === 'retracts' ? 'retracts' : 'rules against'} this. It counts here once that branch merges.</div>
          {/each}
        </div>
      {/if}

      {#if b.body}
        <div class="prose">{b.body}</div>
      {/if}

      <dl class="facts">
        <dt>Scope</dt>
        <dd><span class="mono">{b.scope}</span>{#each b.also_in || [] as s (s)}<span class="mono muted"> · also {s}</span>{/each}</dd>
        <dt>Author</dt>
        <dd>
          {#if b.author?.kind === 'human'}<span class="tag human">✎ human</span>{/if}
          {b.author?.id || 'unknown'} <span class="muted">· written {when(b.txn_time)}</span>
        </dd>
        {#if b.saved_by}
          <dt>Saved by</dt>
          <dd style="white-space: pre-line">{b.saved_by}</dd>
        {/if}
        {#if b.valid_from || b.valid_until}
          <dt>Held true</dt>
          <dd>{b.valid_from || '…'} to {b.valid_until || 'now'}</dd>
        {/if}
        {#each ASPECTS as [k, f] (k)}
          {#if f(b.aspects || {}) && !(k === 'negative' && !b.aspects.negative)}
            <dt>{k}</dt>
            <dd>{f(b.aspects)}{#if k === 'kind' && b.aspects.tagged_by}<span class="muted"> · tagged by {b.aspects.tagged_by}</span>{/if}</dd>
          {/if}
        {/each}
      </dl>

      {#if defeats.length || inWorlds.length}
        <h4 class="section-h">In a world</h4>
        <div class="worlds">
          {#each inWorlds as w (w.name)}
            <div>In <button class="link" onclick={() => (app.world = w.name)}>{w.name}</button>, the defeats this memory makes don't hold. <button class="link" onclick={() => suppress(w.name, false)}>Undo</button></div>
          {/each}
          {#if defeats.length}
            <div class="wadd">
              <span class="muted">What if its {defeats.length} defeat{defeats.length === 1 ? '' : 's'} didn't hold?</span>
              {#if candidates.length}
                <select class="field" bind:value={target}>
                  <option value="">pick a world…</option>
                  {#each candidates as w (w.name)}<option value={w.name}>{w.name}</option>{/each}
                </select>
                <button class="btn" disabled={!target} onclick={() => suppress(target, true)}>Drop them there</button>
              {:else}
                <span class="muted small">Create a world in the sidebar first.</span>
              {/if}
            </div>
          {/if}
        </div>
      {/if}

      <h4 class="section-h">Edges</h4>
      {#if !groups.length}
        <p class="muted">No edges yet. Add a memory that supports, disputes or replaces it.</p>
      {/if}
      {#each groups as [name, es] (name)}
        <div class="egroup">
          <div class="ename">{name}</div>
          {#each es as e, i (i)}
            <button class={['edge', { dead: !e.edge_current }]} onclick={() => go('library', { id: e.other.id })}>
              <span class="status {e.other.status}"></span>
              <span class="eclaim">{e.other.claim}</span>
              <span class="emeta">
                {#if e.durable}<span title="A human or authored edge: a durable anchor">⚓</span>{/if}
                {#if e.branch}<span class="tag branch">⎇ {e.branch}</span>{/if}
                {#if !e.edge_current}<span class="tag">edge withdrawn</span>{/if}
                <span class="muted">{e.author}</span>
              </span>
            </button>
          {/each}
        </div>
      {/each}
    </div>
  {/if}
{/if}

<style>
  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 8px 14px;
    border-bottom: 1px solid var(--line);
    position: sticky;
    top: 0;
    background: var(--panel);
    z-index: 2;
  }
  .tabs {
    display: flex;
    gap: 2px;
  }
  .tabs button {
    border: 0;
    background: none;
    padding: 6px 10px;
    border-radius: 6px;
    color: var(--ink2);
  }
  .tabs button.on {
    background: var(--line2);
    color: var(--ink);
    font-weight: 600;
  }
  .actions {
    display: flex;
    gap: 6px;
  }
  @media (max-width: 820px) {
    .head {
      flex-wrap: wrap;
      gap: 6px;
    }
    .statusline {
      flex-wrap: wrap;
    }
    .statusline .mono,
    .eclaim {
      overflow-wrap: anywhere;
    }
    .edge {
      flex-wrap: wrap;
    }
    .eclaim {
      flex-basis: 80%;
    }
  }
  .actions .btn {
    font-size: 12.5px;
    padding: 4px 9px;
  }
  .body {
    padding: 16px 20px 40px;
  }
  .statusline {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 12.5px;
    text-transform: capitalize;
  }
  .statusline .mono {
    text-transform: none;
    margin-left: auto;
  }
  h2 {
    font-size: 19px;
    line-height: 1.35;
    font-weight: 600;
    margin: 8px 0 6px;
  }
  h2.dim {
    color: var(--ink3);
  }
  .why {
    margin: 0 0 12px;
    color: var(--ink2);
  }
  .flipnote {
    margin: -4px 0 12px;
    color: var(--violet);
    font-size: 13px;
    font-weight: 500;
  }
  .tags {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    margin-bottom: 14px;
  }
  .flag {
    background: var(--warn-soft);
    color: var(--warn);
    padding: 9px 12px;
    border-radius: var(--radius);
    margin-bottom: 14px;
    font-size: 13px;
  }
  .prose {
    white-space: pre-wrap;
    background: #fafbfc;
    border: 1px solid var(--line2);
    border-radius: var(--radius);
    padding: 11px 13px;
    margin-bottom: 14px;
    color: var(--ink2);
  }
  .facts {
    display: grid;
    grid-template-columns: 110px 1fr;
    gap: 5px 12px;
    margin: 0 0 20px;
    font-size: 13px;
  }
  dt {
    color: var(--ink3);
  }
  dd {
    margin: 0;
  }
  .worlds {
    font-size: 13px;
    margin-bottom: 18px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .wadd {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .wadd select {
    width: auto;
    padding: 3px 6px;
  }
  .link {
    border: 0;
    background: none;
    padding: 0;
    color: var(--accent);
  }
  .small {
    font-size: 12px;
  }
  .egroup {
    margin-bottom: 12px;
  }
  .ename {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--ink2);
    margin-bottom: 4px;
  }
  .edge {
    display: flex;
    gap: 8px;
    align-items: baseline;
    width: 100%;
    text-align: left;
    border: 1px solid var(--line2);
    background: none;
    border-radius: 6px;
    padding: 7px 10px;
    margin-bottom: 4px;
    font-size: 13px;
  }
  .edge:hover {
    border-color: var(--line);
    background: #fbfcfd;
  }
  .edge.dead {
    opacity: 0.6;
  }
  .eclaim {
    flex: 1;
  }
  .emeta {
    display: flex;
    gap: 5px;
    align-items: center;
    font-size: 12px;
    flex: none;
  }
</style>
