<script>
  // "New memory", reachable from every view. It is written as a human author with the viewer as
  // its source; opened from a memory (inspector or graph) it can carry an edge to that memory,
  // which, being human, is a durable anchor the linker never redraws.
  import { api } from './api.js';
  import { app, go, toast } from './state.svelte.js';
  import { KINDS, GROUNDINGS } from './tags.js';

  const c = app.compose;
  let claim = $state('');
  let body = $state(c.query ? `Recall "${c.query}" didn't find this.` : '');
  let kind = $state('');
  let grounding = $state('');
  let force = $state('');
  let audience = $state('team');
  let scope = $state('');
  let negative = $state(false);
  let rel = $state(c.rel || 'supports');
  let busy = $state(false);
  let err = $state(null);
  let bundle = $state(null); // { claims, reason }
  let box = $state();

  const RELS = [
    ['supports', 'supports it'],
    ['attacks', 'disputes it'],
    ['supersedes', 'replaces it (newer version)'],
    ['adjudicates', 'rules on it (a verdict)'],
    ['none', 'no edge, just mention it'],
  ];

  $effect(() => box?.focus());

  let session = $derived(c.about ? `${c.view} of ${c.about}` : c.view);
  let scopes = $derived([app.ctx.home, ...app.ctx.tags.map((t) => t.tag)].filter((v, i, a) => v && a.indexOf(v) === i));

  function payload(text, keep = false) {
    return {
      claim: text,
      body,
      kind,
      grounding,
      force,
      audience,
      scope,
      negative,
      about: c.about,
      rel: c.about ? rel : undefined,
      view: c.view,
      keep_bundle: keep,
    };
  }

  async function save(keep = false) {
    if (!claim.trim()) return;
    busy = true;
    err = null;
    try {
      const r = await api.remember(payload(claim, keep));
      done([r]);
    } catch (e) {
      if (e.status === 422 && e.data?.claims) bundle = e.data;
      else err = e.message;
    } finally {
      busy = false;
    }
  }

  async function saveEach() {
    busy = true;
    const out = [];
    try {
      for (const cl of bundle.claims) out.push(await api.remember(payload(cl, true)));
      done(out);
    } catch (e) {
      err = e.message;
    } finally {
      busy = false;
    }
  }

  function done(rs) {
    app.compose = null;
    app.tick++;
    const r = rs[rs.length - 1];
    if (r.state === 'checking') {
      toast('Saved. It is still being checked, and shows up here once that is done.');
      return;
    }
    const note = rs.map((x) => x.note).filter(Boolean)[0];
    toast(rs.length > 1 ? `Saved ${rs.length} memories.` : `Saved as ${r.slug}${r.linked && c.about ? `, with a ${rel} edge` : ''}.${note ? ' ' + note : ''}`);
    go('library', { id: r.id });
  }

  function onKey(e) {
    if (e.key === 'Escape') app.compose = null;
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) save();
  }
</script>

<svelte:window onkeydown={onKey} />

<div class="scrim" role="presentation" onclick={(e) => e.target === e.currentTarget && (app.compose = null)}>
  <div class="dlg" role="dialog" aria-modal="true" aria-label="New memory">
    <header>
      <b>New memory</b>
      <button class="btn ghost" onclick={() => (app.compose = null)} aria-label="Close">✕</button>
    </header>

    {#if c.about}
      <div class="about">
        <span class="muted">This memory</span>
        <select class="field rel" bind:value={rel}>
          {#each RELS as [v, l] (v)}<option value={v}>{l}</option>{/each}
        </select>
        <div class="aboutclaim">{c.aboutClaim || c.about}</div>
      </div>
    {/if}

    {#if bundle}
      <div class="bundle">
        <b>That reads as {bundle.claims.length} separate claims.</b>
        <p class="muted">{bundle.reason}</p>
        <ol>
          {#each bundle.claims as cl, i (i)}<li>{cl}</li>{/each}
        </ol>
        <div class="row">
          <button class="btn primary" disabled={busy} onclick={saveEach}>Save {bundle.claims.length} memories</button>
          <button class="btn" disabled={busy} onclick={() => save(true)}>Save as one anyway</button>
          <button class="btn ghost" onclick={() => (bundle = null)}>Edit</button>
        </div>
      </div>
    {:else}
      <label class="lbl" for="claim">Claim <span class="muted">one thing that's true, or that you decided</span></label>
      <textarea id="claim" class="field claim" rows="3" bind:value={claim} bind:this={box} placeholder="e.g. Backspace on an empty prompt must not close it; Ctrl-C and Esc already do."></textarea>

      <label class="lbl" for="body">Why, or where it comes from <span class="muted">optional</span></label>
      <textarea id="body" class="field" rows="3" bind:value={body}></textarea>

      <div class="grid">
        <label>
          <span class="lbl">Kind</span>
          <select class="field" bind:value={kind}>
            <option value="">let the judge pick</option>
            {#each KINDS as k (k)}<option value={k}>{k}</option>{/each}
          </select>
        </label>
        <label>
          <span class="lbl">Grounding</span>
          <select class="field" bind:value={grounding}>
            <option value="">let the judge pick</option>
            {#each GROUNDINGS as k (k)}<option value={k}>{k.replaceAll('_', ' ')}</option>{/each}
          </select>
        </label>
        <label>
          <span class="lbl">Force</span>
          <select class="field" bind:value={force}>
            <option value="">—</option>
            <option value="must">must</option>
            <option value="should">should</option>
            <option value="may">may</option>
          </select>
        </label>
        <label>
          <span class="lbl">Where it holds</span>
          <select class="field" bind:value={scope}>
            <option value="">let the judge pick</option>
            {#each scopes as s (s)}<option value={s}>{s}</option>{/each}
          </select>
        </label>
        <label>
          <span class="lbl">Who can read it</span>
          <select class="field" bind:value={audience}>
            <option value="team">team</option>
            <option value="private">only me</option>
            <option value="public">public</option>
          </select>
        </label>
        <label class="neg">
          <input type="checkbox" bind:checked={negative} />
          <span>It rules something out <span class="muted">(a dead end)</span></span>
        </label>
      </div>

      <div class="prov">
        <span class="tag human">✎ human</span>
        Written by <b>{app.ctx.author}</b> from the viewer · <span class="mono">{session}</span>
        {#if c.about && rel !== 'none'}· a durable <b>{rel}</b> edge{/if}
      </div>

      {#if err}<div class="err">{err}</div>{/if}

      <footer>
        <span class="muted small">{app.ctx.prejudge ? 'The one-claim check runs before saving.' : ''} ⌘/Ctrl+Enter saves.</span>
        <button class="btn" onclick={() => (app.compose = null)}>Cancel</button>
        <button class="btn primary" disabled={busy || !claim.trim()} onclick={() => save()}>{busy ? 'Saving…' : 'Remember'}</button>
      </footer>
    {/if}
  </div>
</div>

<style>
  .scrim {
    position: fixed;
    inset: 0;
    background: rgb(22 24 29 / 0.32);
    display: flex;
    align-items: flex-start;
    justify-content: center;
    padding-top: 8vh;
    z-index: 40;
  }
  .dlg {
    width: min(640px, 94vw);
    max-height: 86vh;
    overflow: auto;
    background: var(--panel);
    border-radius: 12px;
    box-shadow: 0 20px 60px rgb(0 0 0 / 0.25);
    padding: 14px 20px 18px;
  }
  header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 10px;
    font-size: 15px;
  }
  .about {
    background: var(--accent-soft);
    border-radius: var(--radius);
    padding: 9px 12px;
    margin-bottom: 12px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    font-size: 13px;
  }
  .rel {
    width: auto;
    padding: 3px 6px;
  }
  .aboutclaim {
    flex-basis: 100%;
    font-weight: 500;
  }
  .lbl {
    display: block;
    font-size: 12.5px;
    font-weight: 600;
    margin: 10px 0 4px;
  }
  .lbl .muted {
    font-weight: 400;
  }
  .claim {
    font-size: 15px;
  }
  textarea {
    resize: vertical;
  }
  .grid {
    display: grid;
    grid-template-columns: 1fr 1fr 1fr;
    gap: 0 12px;
  }
  .neg {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 13px;
    padding-top: 26px;
    grid-column: span 2;
  }
  .prov {
    margin-top: 14px;
    font-size: 12.5px;
    color: var(--ink2);
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    align-items: center;
  }
  .err {
    margin-top: 10px;
    color: var(--bad);
    background: var(--bad-soft);
    padding: 8px 10px;
    border-radius: 6px;
  }
  footer {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-top: 16px;
  }
  footer .small {
    flex: 1;
    font-size: 12px;
  }
  .bundle ol {
    padding-left: 20px;
  }
  .bundle li {
    margin-bottom: 4px;
  }
  .row {
    display: flex;
    gap: 8px;
  }
  @media (max-width: 820px) {
    .scrim {
      padding-top: 3vh;
    }
    .dlg {
      padding: 12px 14px 14px;
    }
    .grid {
      grid-template-columns: 1fr 1fr;
    }
    .neg {
      padding-top: 12px;
    }
    .row,
    footer {
      flex-wrap: wrap;
    }
    footer .small {
      flex-basis: 100%;
    }
    footer .btn {
      flex: 1;
      padding: 9px;
    }
  }
</style>
