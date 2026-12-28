<script>
  import { untrack } from 'svelte';
  import { api } from './api.js';
  import { app, go, lens, worldsChanged } from './state.svelte.js';
  import { tagsOf, when, fmt, KINDS, GROUNDINGS } from './tags.js';
  import Inspector from './Inspector.svelte';

  let rows = $state([]);
  let hidden = $state(0);
  let later = $state(0);
  let worlds = $state([]);
  let loading = $state(true);
  let err = $state(null);

  let tab = $state('beliefs'); // beliefs | leads | recent
  let scope = $state(null);
  let branch = $state(null);
  let statuses = $state({ current: true, contested: true, defeated: false });
  let kind = $state('');
  let grounding = $state('');
  let ruledOut = $state('any'); // any | only | hide
  let text = $state('');
  let filters = $state(false); // on a narrow screen: the sidebar, in the list's place

  // A store can hold thousands, so the list is drawn as it is scrolled.
  const PAGE = 200;
  let drawn = $state(PAGE);
  function onScroll(e) {
    const el = e.currentTarget;
    if (drawn < shown.length && el.scrollTop + el.clientHeight > el.scrollHeight - 800) drawn += PAGE;
  }

  $effect(() => {
    const o = lens();
    app.tick;
    loading = true;
    api
      .beliefs(o)
      .then((d) => {
        rows = d.beliefs;
        hidden = d.hidden;
        later = d.later || 0;
        err = null;
      })
      .catch((e) => (err = e.message))
      .finally(() => (loading = false));
  });

  $effect(() => {
    const o = { aud: app.aud, reach: app.reach };
    app.tick;
    if (!app.ctx.worlds?.length) return;
    api.worlds(o).then((d) => (worlds = d.worlds)).catch(() => (worlds = []));
  });

  let newWorld = $state(null); // { name, assumption } while the form is open
  let worldErr = $state(null);
  async function createWorld() {
    worldErr = null;
    try {
      await api.saveWorld({ name: newWorld.name.trim(), assumption: newWorld.assumption.trim() });
      const n = newWorld.name.trim();
      newWorld = null;
      await worldsChanged(api);
      app.world = n;
    } catch (e) {
      worldErr = e.message;
    }
  }

  let lensed = $derived(!!(app.world || app.asOf));
  $effect(() => {
    if (!lensed && tab === 'differs') tab = 'beliefs';
  });
  let defaultWorld = $derived(app.ctx.worlds?.find((w) => w.default)?.name || 'main');
  let curWorld = $derived(worlds.find((w) => w.name === app.world));

  const inScope = (b, tag) => {
    const all = [b.scope, ...(b.also_in || [])];
    return all.some((s) => s === tag || (tag.startsWith('repo:') && s.startsWith(tag + '@')));
  };

  let scopeTags = $derived.by(() => {
    const seen = new Map();
    for (const t of app.ctx?.tags || []) seen.set(t.tag, t.source);
    if (app.reach === 'all') for (const b of rows) for (const s of [b.scope, ...(b.also_in || [])]) if (!seen.has(s) && !s.includes('@')) seen.set(s, 'in store');
    return [...seen].map(([tag, source]) => ({ tag, source, n: rows.filter((b) => inScope(b, tag)).length }));
  });

  let branches = $derived.by(() => {
    const m = new Map();
    for (const b of rows) if (b.branch) m.set(b.branch.name, { ...b.branch, n: (m.get(b.branch.name)?.n || 0) + 1 });
    return [...m.values()].sort((a, b) => a.name.localeCompare(b.name));
  });

  const isLead = (b) => ['lead', 'hypothesis'].includes(b.aspects?.kind);
  const DAY = 86400000;

  let shown = $derived.by(() => {
    const t = text.trim().toLowerCase();
    return rows.filter((b) => {
      if (tab === 'leads' && !(isLead(b) && b.status !== 'defeated')) return false;
      if (tab === 'recent' && Date.now() - new Date(b.txn_time) > 14 * DAY) return false;
      if (tab === 'differs' && !b.baseline) return false;
      if (tab === 'beliefs' && !statuses[b.status]) return false;
      if (scope && !inScope(b, scope)) return false;
      if (branch && b.branch?.name !== branch) return false;
      if (kind && (b.aspects?.kind || 'finding') !== kind) return false;
      if (grounding && b.aspects?.grounding !== grounding) return false;
      if (ruledOut === 'only' && !b.aspects?.negative) return false;
      if (ruledOut === 'hide' && b.aspects?.negative) return false;
      if (t && !(b.claim.toLowerCase().includes(t) || b.slug.includes(t))) return false;
      return true;
    });
  });

  let counts = $derived({
    current: rows.filter((b) => b.status === 'current').length,
    contested: rows.filter((b) => b.status === 'contested').length,
    defeated: rows.filter((b) => b.status === 'defeated').length,
    leads: rows.filter((b) => isLead(b) && b.status !== 'defeated').length,
    recent: rows.filter((b) => Date.now() - new Date(b.txn_time) <= 14 * DAY).length,
    differs: rows.filter((b) => b.baseline).length,
  });

  function pick(b) {
    // Clicking the open memory again closes it.
    go('library', { id: app.sel === b.slug || app.sel === b.id ? null : b.id });
  }

  // What narrows the list, so it can be shown and cleared in one place.
  let active = $derived(
    [
      scope && { label: scope, clear: () => (scope = null) },
      branch && { label: `⎇ ${branch}`, clear: () => (branch = null) },
      kind && { label: kind, clear: () => (kind = '') },
      grounding && { label: grounding.replaceAll('_', ' '), clear: () => (grounding = '') },
      ruledOut !== 'any' && { label: ruledOut === 'only' ? 'ruled out only' : 'no ruled out', clear: () => (ruledOut = 'any') },
      text.trim() && { label: `“${text.trim()}”`, clear: () => (text = '') },
    ].filter(Boolean),
  );
  function clearAll() {
    for (const a of active) a.clear();
  }

  // When the filters change and the open memory drops out of the list, close it, so the URL
  // doesn't keep pointing at something the list hides. Following an edge or a graph node to a
  // memory outside the list is fine: only a filter change closes it.
  let filterSig = $derived(JSON.stringify([tab, scope, branch, kind, grounding, ruledOut, text, statuses]));
  let lastSig = '';
  $effect(() => {
    const sig = filterSig;
    untrack(() => {
      const changed = lastSig && sig !== lastSig;
      lastSig = sig;
      if (changed) drawn = PAGE;
      if (changed && app.sel && !shown.some((b) => b.slug === app.sel || b.id === app.sel)) go('library', {});
    });
  });

  function onListKey(e) {
    if (!['ArrowDown', 'ArrowUp', 'j', 'k'].includes(e.key) || e.target.closest('input, select, textarea')) return;
    e.preventDefault();
    const i = shown.findIndex((b) => b.slug === app.sel || b.id === app.sel);
    const at = Math.max(0, Math.min(shown.length - 1, i + (e.key === 'ArrowDown' || e.key === 'j' ? 1 : -1)));
    if (at >= drawn) drawn = at + PAGE;
    if (shown[at]) pick(shown[at]);
  }
</script>

<svelte:window onkeydown={onListKey} />

<div class={['lib', { filters, open: !!app.sel }]}>
  <aside>
    <button class="btn primary narrow done" onclick={() => (filters = false)}>Show {shown.length} {shown.length === 1 ? 'memory' : 'memories'}</button>
    <div class="group">
      <h4 class="section-h">Reading</h4>
      <div class="seg">
        <button class={{ on: app.reach === 'here' }} disabled={app.ctx.hosted} onclick={() => (app.reach = 'here')} title="What a read from this repo and branch sees">Here</button>
        <button class={{ on: app.reach === 'all' }} onclick={() => (app.reach = 'all')} title="Every belief in the store">Whole store</button>
      </div>
    </div>

    <div class="group">
      <h4 class="section-h">Worlds</h4>
      {#if app.ctx.worlds?.length}
        <button class={['row', { on: !app.world }]} onclick={() => (app.world = '')} title="The default world: what the store believes">
          <span>{defaultWorld} <span class="muted">(default)</span></span>
        </button>
        {#each worlds.filter((w) => !w.default) as w (w.name)}
          <button class={['row', { on: app.world === w.name }]} onclick={() => (app.world = app.world === w.name ? '' : w.name)} title={w.assumption}>
            <span>{w.name}</span><span class="n">{w.flips.length} flip{w.flips.length === 1 ? '' : 's'}</span>
          </button>
        {/each}
      {:else if !newWorld}
        <p class="muted small">No worlds yet. A world is an assumption under which some defeats don't hold, so you can read, and ask, as if they hadn't happened.</p>
      {/if}
      {#if newWorld}
        <input class="field" placeholder="name, e.g. no-ollama" bind:value={newWorld.name} />
        <textarea class="field" rows="3" placeholder="What holds in this world that the store doesn't assume" bind:value={newWorld.assumption}></textarea>
        {#if worldErr}<p class="err small">{worldErr}</p>{/if}
        <div class="asof">
          <button class="btn primary" disabled={!newWorld.name.trim() || !newWorld.assumption.trim()} onclick={createWorld}>Create</button>
          <button class="btn ghost" onclick={() => (newWorld = null)}>Cancel</button>
        </div>
        <p class="muted small">Then open a memory whose defeats you want to drop and use "In a world" in its details.</p>
      {:else}
        <button class="btn ghost addw" onclick={() => (newWorld = { name: '', assumption: '' })}>+ New world</button>
      {/if}
    </div>

    <div class="group">
      <h4 class="section-h">Relive</h4>
      <div class="asof">
        <input type="date" class="field" bind:value={app.asOf} title="Read the store as it stood at the end of this day" />
        {#if app.asOf}<button class="btn ghost" onclick={() => (app.asOf = '')} title="Back to now">✕</button>{/if}
      </div>
    </div>

    <div class="group">
      <h4 class="section-h">Scopes</h4>
      <button class={['row', { on: !scope }]} onclick={() => (scope = null)}><span>All in view</span><span class="n">{rows.length}</span></button>
      {#each scopeTags as s (s.tag)}
        <button class={['row', { on: scope === s.tag }]} onclick={() => (scope = scope === s.tag ? null : s.tag)} title={`active because: ${s.source}`}>
          <span class="mono">{s.tag}</span><span class="n">{s.n}</span>
        </button>
      {/each}
    </div>

    {#if branches.length}
      <div class="group">
        <h4 class="section-h">Other branches</h4>
        {#each branches as br (br.name)}
          <button class={['row', { on: branch === br.name }]} onclick={() => (branch = branch === br.name ? null : br.name)} title="Beliefs from another branch count for less until it merges">
            <span class="mono" title={br.name}>⎇ {br.name}</span><span class="n" title={`${br.status}: counts ×${fmt(br.weight)} here`}>×{fmt(br.weight)}</span>
          </button>
        {/each}
      </div>
    {/if}

    <div class="group">
      <h4 class="section-h">Status</h4>
      {#each ['current', 'contested', 'defeated'] as s (s)}
        <label class="check"><input type="checkbox" bind:checked={statuses[s]} /><span class="status {s}"></span>{s}<span class="n">{counts[s]}</span></label>
      {/each}
    </div>

    <div class="group">
      <h4 class="section-h">Aspects</h4>
      <select class="field" bind:value={kind}>
        <option value="">any kind</option>
        {#each KINDS as k (k)}<option value={k}>{k}</option>{/each}
      </select>
      <select class="field" bind:value={grounding}>
        <option value="">any grounding</option>
        {#each GROUNDINGS as k (k)}<option value={k}>{k.replaceAll('_', ' ')}</option>{/each}
      </select>
      <select class="field" bind:value={ruledOut}>
        <option value="any">ruled out: show</option>
        <option value="only">ruled out only</option>
        <option value="hide">hide ruled out</option>
      </select>
    </div>

    {#if hidden}
      <p class="muted small">{hidden} hidden from this audience.</p>
    {/if}
  </aside>

  <section class="list">
    <div class="tabs">
      <button class="narrow" onclick={() => (filters = true)}>☰ Filters</button>
      <button class={{ on: tab === 'beliefs' }} onclick={() => (tab = 'beliefs')}>Beliefs</button>
      <button onclick={() => (tab = 'leads')}>Open leads <span class={['n', { on: tab === 'leads' }]}>{counts.leads}</span></button>
      <button onclick={() => (tab = 'recent')}>Recent <span class={['n', { on: tab === 'recent' }]}>{counts.recent}</span></button>
      <div class="spacer"></div>
      <input class="field filter" placeholder="Filter…" bind:value={text} />
    </div>
    {#if active.length}
      <div class="chips">
        <span class="muted">Showing</span>
        {#each active as a (a.label)}<button class="chip" onclick={a.clear} title="Remove this filter">{a.label} ✕</button>{/each}
        <button class="link" onclick={clearAll}>Clear all</button>
      </div>
    {/if}
    {#if lensed}
      <div class="banner">
        {#if app.world}
          <div><b>World: {app.world}.</b> {curWorld?.assumption || ''}</div>
        {/if}
        {#if app.asOf}
          <div><b>Reliving {app.asOf}.</b> {rows.length} memories existed then{#if later}; {later} were written later{/if}.</div>
        {/if}
        <div class="muted">{counts.differs} {counts.differs === 1 ? 'memory reads' : 'memories read'} differently than {app.asOf ? 'now' : `in ${defaultWorld}`}.{#if counts.differs && tab !== 'differs'} <button class="link" onclick={() => (tab = 'differs')}>Show them</button>{/if}</div>
      </div>
    {/if}
    <div class="items" onscroll={onScroll}>
      {#if loading && !rows.length}
        <div class="empty">Loading…</div>
      {:else if err}
        <div class="empty">{err}</div>
      {:else if !shown.length}
        <div class="empty">
          {#if tab === 'leads' && !active.length}No open leads. Leads come from plans (<span class="mono">mem plan</span>) or from memories marked lead or hypothesis.{:else if active.length}Nothing matches {active.map((a) => a.label).join(' + ')}. <button class="link" onclick={clearAll}>Clear filters</button>{:else}Nothing matches.{/if}
        </div>
      {:else}
        {#each shown.slice(0, drawn) as b (b.id)}
          <button class={['item', { sel: app.sel === b.slug || app.sel === b.id, dim: b.status === 'defeated' }]} onclick={() => pick(b)}>
            <div class="top">
              <span class="status {b.status}" title={b.status}></span>
              <span class="claim">{b.claim}</span>
            </div>
            <div class="meta">
              {#if b.aspects?.kind && b.aspects.kind !== 'finding'}<span class="tag kind">{b.aspects.kind}</span>{/if}
              {#each tagsOf(b) as t, i (i)}<span class="tag {t.c}">{t.t}</span>{/each}
              {#if b.baseline}<span class="tag flip" title="Its status in the normal reading">⇄ {b.baseline} {app.asOf ? 'now' : `in ${defaultWorld}`}</span>{/if}
              {#if b.author?.kind === 'human'}<span class="tag human">✎ {b.author.id}</span>{/if}
              <span class="mono muted">{b.scope}</span>
              <span class="muted when">{when(b.txn_time)}</span>
            </div>
          </button>
        {/each}
      {/if}
    </div>
  </section>

  <section class="insp">
    {#if app.sel}
      <Inspector ref={app.sel} />
    {:else}
      <div class="empty">Pick a memory to inspect it: its edges, why it stands or fell, and its neighborhood as a graph.</div>
    {/if}
  </section>
</div>

<style>
  .lib {
    display: grid;
    grid-template-columns: 240px minmax(380px, 1fr) minmax(420px, 1.1fr);
    height: 100%;
  }
  aside {
    border-right: 1px solid var(--line);
    background: var(--panel);
    padding: 14px 12px;
    overflow: auto;
  }
  .group {
    margin-bottom: 18px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .seg {
    display: flex;
    border: 1px solid var(--line);
    border-radius: 6px;
    overflow: hidden;
  }
  .seg button {
    flex: 1;
    border: 0;
    background: none;
    padding: 5px;
    font-size: 13px;
  }
  .seg button.on {
    background: var(--accent-soft);
    color: var(--accent);
    font-weight: 600;
  }
  .row {
    display: flex;
    justify-content: space-between;
    gap: 6px;
    border: 0;
    background: none;
    text-align: left;
    padding: 4px 7px;
    border-radius: 5px;
    font-size: 13px;
  }
  .row span:first-child {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .row:hover {
    background: var(--line2);
  }
  .row.on {
    background: var(--accent-soft);
    color: var(--accent);
  }
  .n {
    color: var(--ink3);
    font-size: 12px;
    flex: none;
  }
  .check {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 13px;
    padding: 2px 7px;
  }
  .check .n {
    margin-left: auto;
  }
  .small {
    font-size: 12px;
  }
  .addw {
    align-self: flex-start;
    font-size: 12.5px;
    padding: 3px 7px;
  }
  .err {
    color: var(--bad);
    margin: 0;
  }
  textarea.field {
    resize: vertical;
    font-size: 13px;
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    padding: 7px 14px;
    border-bottom: 1px solid var(--line);
    background: #fbfcfd;
    font-size: 12.5px;
  }
  .chip {
    border: 1px solid var(--accent);
    background: var(--accent-soft);
    color: var(--accent);
    border-radius: 999px;
    padding: 1px 9px;
    font-size: 12px;
  }
  .asof {
    display: flex;
    gap: 4px;
  }
  .banner {
    padding: 9px 14px;
    background: var(--violet-soft);
    border-bottom: 1px solid var(--line);
    font-size: 13px;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .link {
    border: 0;
    background: none;
    padding: 0;
    color: var(--accent);
  }
  :global(.tag.flip) {
    background: var(--violet-soft);
    color: var(--violet);
    font-weight: 600;
  }
  .list {
    display: flex;
    flex-direction: column;
    min-height: 0;
    border-right: 1px solid var(--line);
  }
  .tabs {
    display: flex;
    align-items: center;
    gap: 2px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--line);
    background: var(--panel);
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
  .spacer {
    flex: 1;
  }
  .filter {
    width: 180px;
    padding: 4px 8px;
  }
  .items {
    overflow: auto;
    flex: 1;
  }
  .item {
    display: block;
    width: 100%;
    text-align: left;
    border: 0;
    border-bottom: 1px solid var(--line2);
    background: none;
    padding: 10px 14px;
  }
  .item:hover {
    background: #fbfcfd;
  }
  .item.sel {
    background: var(--accent-soft);
    box-shadow: inset 3px 0 0 var(--accent);
  }
  .item.dim .claim {
    color: var(--ink3);
    text-decoration: line-through;
    text-decoration-color: #c5c9d0;
  }
  .top {
    display: flex;
    gap: 8px;
    align-items: baseline;
  }
  .claim {
    flex: 1;
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    align-items: center;
    margin: 6px 0 0 16px;
    font-size: 12px;
  }
  .when {
    margin-left: auto;
  }
  .insp {
    min-height: 0;
    overflow: auto;
    background: var(--panel);
  }
  .narrow {
    display: none;
  }
  @media (max-width: 1040px) {
    .lib {
      grid-template-columns: 210px minmax(0, 1fr) minmax(0, 1.1fr);
    }
  }
  /* One thing at a time: the list, or its filters, or the open memory. */
  @media (max-width: 820px) {
    .lib {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: minmax(0, 1fr);
    }
    .lib > aside,
    .lib > .insp,
    .lib.filters > .list,
    .lib.open > .list {
      display: none;
    }
    .lib.filters:not(.open) > aside,
    .lib.open > .insp {
      display: block;
    }
    aside,
    .list {
      border-right: 0;
    }
    .narrow {
      display: block;
    }
    .done {
      width: 100%;
      margin-bottom: 14px;
      padding: 9px;
    }
    .tabs {
      flex-wrap: wrap;
    }
    .tabs .spacer {
      display: none;
    }
    .filter {
      width: 100%;
      margin-top: 6px;
    }
    .row,
    .check {
      padding-top: 8px;
      padding-bottom: 8px;
    }
  }
</style>
