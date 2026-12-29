<script>
  import { api } from './api.js';
  import { app, go, toast } from './state.svelte.js';
  import { tagsOf, when, fmt } from './tags.js';

  const LABELS = ['used', 'relevant', 'irrelevant', 'stale', 'wrong'];
  const VERDICTS = ['answered', 'partial', 'missed'];

  let recent = $state([]);
  let input = $state(app.q);
  let res = $state(null); // { recall, hits, mode, dropped, query, past? }
  let busy = $state(false);
  let err = $state(null);
  let labels = $state({}); // rank -> label
  let verdict = $state('');
  let rated = $state(false);
  let open = $state({}); // rank -> neighbors shown
  let ans = $state(null); // the reduced answer, from Ask
  let asking = $state(false);

  async function ask() {
    const q = input.trim();
    if (!q) return;
    asking = true;
    ans = null;
    try {
      ans = await api.ask(q, { aud: app.aud, world: app.world });
    } catch (e) {
      ans = { error: e.message, hits: [] };
    } finally {
      asking = false;
    }
  }
  const slugHref = (s) => `#/library?id=${encodeURIComponent(s)}`;

  async function loadRecent() {
    try {
      recent = (await api.recalls()).recalls;
    } catch {
      recent = [];
    }
  }

  function reset() {
    labels = {};
    verdict = '';
    rated = false;
    open = {};
  }

  async function run(q) {
    if (!q.trim()) return;
    busy = true;
    err = null;
    reset();
    try {
      const d = await api.recall(q, { aud: app.aud, limit: 10 });
      res = { ...d, query: q };
      loadRecent();
    } catch (e) {
      err = e.message;
      res = null;
    } finally {
      busy = false;
    }
  }

  // A past recall shows what it returned then, looked up by id: no new recall is logged.
  async function showPast(r) {
    reset();
    err = null;
    input = r.query;
    try {
      const all = (await api.beliefs({ aud: app.aud, reach: 'all' })).beliefs;
      const byId = new Map(all.map((b) => [b.id, b]));
      res = {
        recall: r.id,
        query: r.query,
        past: r,
        mode: null,
        dropped: 0,
        hits: r.hits.map((id, i) => ({ ...(byId.get(id) || { id, slug: id, claim: '(not visible to this audience, or since removed)', aspects: {} }), rank: i + 1, neighbors: [] })),
      };
    } catch (e) {
      err = e.message;
    }
  }

  $effect(() => {
    loadRecent();
    if (app.q) run(app.q);
  });

  function submit(e) {
    e.preventDefault();
    if (input === app.q && !res?.past) run(input);
    else go('recall', { q: input });
  }

  async function rate() {
    try {
      await api.rate({
        recall: res.recall,
        labels: Object.entries(labels).map(([rank, label]) => ({ rank: +rank, label })),
        verdict: verdict || undefined,
      });
      rated = true;
      toast('Thanks. Rating saved to the local analytics log.');
    } catch (e) {
      toast(e.message);
    }
  }

  let maxScore = $derived(Math.max(0.0001, ...(res?.hits || []).map((h) => h.score || 0)));
</script>

<div class="rc">
  <aside>
    <h4 class="section-h">Recent recalls</h4>
    {#if !recent.length}
      <p class="muted small">None yet. Recalls from the CLI, hooks and this page show up here.</p>
    {/if}
    {#each recent as r (r.id)}
      <button class={['past', { on: res?.recall === r.id }]} onclick={() => showPast(r)}>
        <span class="q">{r.query}</span>
        <span class="pm">
          <span class="tag">{r.via}</span>
          {r.hits.length} hit{r.hits.length === 1 ? '' : 's'} · {when(r.at)}
        </span>
      </button>
    {/each}
  </aside>

  <section class="main">
    <form onsubmit={submit} class="search">
      <input class="field big" placeholder="What do you want to recall?" bind:value={input} />
      <button class="btn primary" disabled={busy}>{busy ? 'Recalling…' : 'Recall'}</button>
      <button type="button" class="btn" disabled={asking || !input.trim()} onclick={ask} title="Reduce what's recalled into one answer, with citations and conflicts (uses the ask model)">{asking ? 'Asking…' : 'Ask'}</button>
    </form>
    {#if app.ctx.worlds?.length}
      <div class="worldpick">
        <span class="muted">Ask in world</span>
        <select class="field" bind:value={app.world}>
          <option value="">{app.ctx.worlds.find((w) => w.default)?.name || 'default'}</option>
          {#each app.ctx.worlds.filter((w) => !w.default) as w (w.name)}<option value={w.name}>{w.name}</option>{/each}
        </select>
        {#if app.world}<span class="muted small">{app.ctx.worlds.find((w) => w.name === app.world)?.assumption}</span>{/if}
      </div>
    {/if}

    {#if asking}
      <div class="answer muted">Reducing {app.world ? `in world ${app.world}` : 'the neighborhood'} with {app.ctx.ask_model}…</div>
    {:else if ans}
      <div class="answer">
        <div class="ahead">
          <b>Answer</b>
          {#if ans.world}<span class="tag flip">world {ans.world.name}</span>{/if}
          <span class="muted small">{ans.model}{ans.mode === 'lexical' ? ' · word match' : ''}</span>
          <span class="spacer"></span>
          <button class="btn ghost" onclick={() => (ans = null)} aria-label="Close">✕</button>
        </div>
        {#if ans.answer}
          <p class="atext">{ans.answer}</p>
        {:else if ans.note}
          <p class="muted">{ans.note}</p>
        {:else}
          <p class="muted">No answer: {ans.error}. Here's what it would have reduced:</p>
        {/if}
        {#if ans.cited?.length}
          <div class="cites">Cites {#each [...new Set(ans.cited)] as c, i (i)}<a class="tag" href={slugHref(c)}>{c}</a>{/each}</div>
        {/if}
        {#each ans.conflicts || [] as c, i (i)}<div class="warn">⚠ {c}</div>{/each}
        {#each ans.edge_conflicts || [] as [a, b2], i (i)}
          <div class="warn">⚠ Open conflict: <a href={slugHref(a)}>{a}</a> attacks <a href={slugHref(b2)}>{b2}</a>, and both stand.</div>
        {/each}
        {#if ans.gaps}<div class="muted small">Gaps: {ans.gaps}</div>{/if}
        {#if ans.hits?.length}
          <details open={!ans.answer}>
            <summary class="muted small">From {ans.hits.length} memories</summary>
            <ol class="ahits">
              {#each ans.hits as h (h.rank)}<li><a href={slugHref(h.id)}>{h.claim}</a></li>{/each}
            </ol>
          </details>
        {/if}
      </div>
    {/if}

    {#if err}
      <div class="empty">{err}</div>
    {:else if res}
      <div class="summary">
        {#if res.past}
          <span>Recall <span class="mono">{res.recall}</span> from {when(res.past.at)}, via {res.past.via}.</span>
          <button class="btn ghost" onclick={() => go('recall', { q: res.query })}>Run it again</button>
        {:else}
          <span>{res.hits.length} hit{res.hits.length === 1 ? '' : 's'}{#if res.dropped}, {res.dropped} below the bar{/if}</span>
          {#if res.mode === 'lexical'}<span class="tag ground" title="Embeddings weren't reachable, so this matched words instead of meaning">word match (no embeddings)</span>{/if}
          <span class="mono muted">{res.recall}</span>
        {/if}
        <span class="spacer"></span>
        <button class="btn" onclick={() => (app.compose = { view: 'recall', query: res.query })} title="Remember something this recall should have found">+ Remember what's missing</button>
      </div>

      {#if !res.hits.length}
        <div class="empty">Nothing found. If you know the answer, remember it so the next recall finds it.</div>
      {/if}

      {#each res.hits as h (h.rank)}
        <div class={['hit', { dim: h.status === 'defeated' }]}>
          <div class="rank">{h.rank}</div>
          <div class="hb">
            <button class="claim" onclick={() => go('library', { id: h.id })}>{h.claim}</button>
            <div class="meta">
              {#if h.aspects?.kind && h.aspects.kind !== 'finding'}<span class="tag kind">{h.aspects.kind}</span>{/if}
              {#each tagsOf(h) as t, i (i)}<span class="tag {t.c}">{t.t}</span>{/each}
              {#if h.contested_by?.length}<span class="tag">contested by {h.contested_by.join(', ')}</span>{/if}
              {#if h.dups}<span class="tag">+{h.dups} same</span>{/if}
              <span class="mono muted">{h.scope}</span>
              {#if h.score != null}
                <span class="score" title={`similarity ${fmt(h.score)}`}><i style:width={`${(h.score / maxScore) * 100}%`}></i></span>
                <span class="muted mono">{fmt(h.score)}</span>
              {/if}
            </div>
            {#if h.neighbors?.length}
              <button class="nb" onclick={() => (open[h.rank] = !open[h.rank])}>{open[h.rank] ? '▾' : '▸'} {h.neighbors.length} neighbor{h.neighbors.length === 1 ? '' : 's'}</button>
              {#if open[h.rank]}
                <div class="nbs">
                  {#each h.neighbors as n, i (i)}
                    <a href={`#/library?id=${n.id || n.slug}`}><span class="muted">{n.dir === 'in' ? '←' : '→'} {n.kind.replace(/[_-]/g, ' ')}</span> <span class="mono">{n.slug}</span></a>
                  {/each}
                </div>
              {/if}
            {/if}
          </div>
          <div class="labels">
            {#each LABELS as l (l)}
              <button class={['lb', l, { on: labels[h.rank] === l }]} disabled={rated} onclick={() => (labels[h.rank] = labels[h.rank] === l ? undefined : l)}>{l}</button>
            {/each}
          </div>
        </div>
      {/each}

      {#if res.hits.length}
        <div class="rate">
          <span class="muted">Did this recall answer the question?</span>
          {#each VERDICTS as v (v)}
            <button class={['lb', { on: verdict === v }]} disabled={rated} onclick={() => (verdict = verdict === v ? '' : v)}>{v}</button>
          {/each}
          <button class="btn" disabled={rated || (!verdict && !Object.values(labels).some(Boolean))} onclick={rate}>{rated ? 'Rated' : 'Save rating'}</button>
        </div>
      {/if}
    {:else}
      <div class="empty">Search the memory the way an agent would: same ranking, same scope, same audience.<br />Pick a past recall on the left to see what it returned and rate it.</div>
    {/if}
  </section>
</div>

<style>
  .rc {
    display: grid;
    grid-template-columns: 280px 1fr;
    height: 100%;
  }
  aside {
    border-right: 1px solid var(--line);
    background: var(--panel);
    padding: 14px 10px;
    overflow: auto;
  }
  .small {
    font-size: 12px;
  }
  .past {
    display: block;
    width: 100%;
    text-align: left;
    border: 0;
    background: none;
    padding: 8px 9px;
    border-radius: 6px;
    margin-bottom: 2px;
  }
  .past:hover {
    background: var(--line2);
  }
  .past.on {
    background: var(--accent-soft);
  }
  .q {
    display: block;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .pm {
    display: flex;
    gap: 6px;
    align-items: center;
    font-size: 12px;
    color: var(--ink3);
    margin-top: 3px;
  }
  .main {
    overflow: auto;
    padding: 20px 28px 40px;
    max-width: 1000px;
  }
  .search {
    display: flex;
    gap: 8px;
    margin-bottom: 14px;
  }
  .big {
    font-size: 15px;
    padding: 9px 12px;
  }
  .worldpick {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: -4px 0 12px;
    font-size: 13px;
  }
  .worldpick select {
    width: auto;
    padding: 3px 6px;
  }
  .answer {
    background: var(--panel);
    border: 1px solid var(--accent);
    box-shadow: 0 0 0 3px var(--accent-soft);
    border-radius: var(--radius);
    padding: 12px 14px;
    margin-bottom: 16px;
  }
  .ahead {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .atext {
    font-size: 15px;
    line-height: 1.5;
    margin: 8px 0;
    white-space: pre-wrap;
  }
  .cites {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    align-items: center;
    font-size: 12.5px;
    color: var(--ink2);
    margin-bottom: 6px;
  }
  .warn {
    background: var(--warn-soft);
    color: var(--warn);
    border-radius: 6px;
    padding: 6px 9px;
    font-size: 13px;
    margin: 4px 0;
  }
  .ahits {
    margin: 6px 0 0;
    padding-left: 20px;
    font-size: 13px;
  }
  .ahits a {
    color: var(--ink);
  }
  .summary {
    display: flex;
    align-items: center;
    gap: 10px;
    margin-bottom: 10px;
    font-size: 13px;
  }
  .spacer {
    flex: 1;
  }
  .hit {
    display: grid;
    grid-template-columns: 26px 1fr auto;
    gap: 10px;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 11px 12px;
    margin-bottom: 8px;
  }
  .hit.dim .claim {
    color: var(--ink3);
  }
  .rank {
    font-weight: 600;
    color: var(--ink3);
    text-align: center;
  }
  .claim {
    border: 0;
    background: none;
    padding: 0;
    text-align: left;
    font-size: 14.5px;
  }
  .claim:hover {
    color: var(--accent);
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    align-items: center;
    margin-top: 6px;
    font-size: 12px;
  }
  .score {
    width: 60px;
    height: 5px;
    background: var(--line2);
    border-radius: 3px;
    overflow: hidden;
    display: inline-block;
  }
  .score i {
    display: block;
    height: 100%;
    background: var(--accent);
  }
  .nb {
    border: 0;
    background: none;
    padding: 0;
    margin-top: 6px;
    font-size: 12.5px;
    color: var(--ink2);
  }
  .nbs {
    display: flex;
    flex-direction: column;
    gap: 2px;
    margin: 4px 0 0 14px;
    font-size: 12.5px;
  }
  .labels {
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .lb {
    border: 1px solid var(--line);
    background: var(--panel);
    border-radius: 999px;
    font-size: 11.5px;
    padding: 2px 9px;
    color: var(--ink2);
  }
  .lb.on {
    background: var(--accent);
    color: #fff;
    border-color: var(--accent);
  }
  .lb.on.irrelevant,
  .lb.on.stale,
  .lb.on.wrong {
    background: var(--bad);
    border-color: var(--bad);
  }
  .labels {
    flex-direction: row;
    flex-wrap: wrap;
    max-width: 200px;
    justify-content: flex-end;
    align-content: flex-start;
  }
  .rate {
    display: flex;
    align-items: center;
    gap: 6px;
    margin-top: 14px;
    font-size: 13px;
  }
  @media (max-width: 820px) {
    /* The recent recalls go under the search, and the page scrolls as one. */
    .rc {
      display: flex;
      flex-direction: column-reverse;
      justify-content: flex-end;
      overflow: auto;
    }
    aside {
      border-right: 0;
      border-top: 1px solid var(--line);
      overflow: visible;
    }
    .main {
      overflow: visible;
      padding: 14px 14px 24px;
    }
    .search,
    .summary,
    .worldpick,
    .rate {
      flex-wrap: wrap;
    }
    .search .btn {
      flex: 1;
      padding: 9px;
    }
    .hit {
      grid-template-columns: 20px minmax(0, 1fr);
    }
    .labels {
      grid-column: 2;
      max-width: none;
      justify-content: flex-start;
    }
    .lb {
      padding: 5px 11px;
    }
    .claim {
      overflow-wrap: anywhere;
    }
  }
</style>
