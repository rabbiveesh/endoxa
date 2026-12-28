<script>
  import { onMount } from 'svelte';
  import { api } from './lib/api.js';
  import { app, readHash, go, toast } from './lib/state.svelte.js';
  import Library from './lib/Library.svelte';
  import Recall from './lib/Recall.svelte';
  import Compose from './lib/Compose.svelte';

  let error = $state(null);

  onMount(async () => {
    // The sign-in page keeps the place a link pointed at, because Google's answer comes back to "/".
    const at = sessionStorage.getItem('at');
    sessionStorage.removeItem('at');
    if (at && !location.hash) history.replaceState(null, '', at);
    readHash();
    window.addEventListener('hashchange', readHash);
    try {
      app.ctx = await api.context();
      app.aud = app.ctx.audience || 'private';
      app.reach = app.ctx.hosted ? 'all' : 'here';
      if (app.ctx.start_world) app.world = app.ctx.start_world;
    } catch (e) {
      error = e.message;
    }
    return () => window.removeEventListener('hashchange', readHash);
  });

  async function signOut() {
    try {
      await api.signOut();
    } catch (e) {
      if (e.status !== 401) return toast(e.message);
    }
    location.assign('/');
  }

  function onKey(e) {
    if (e.target.closest('input, textarea, select')) return;
    if (e.key === 'n' && !app.compose) {
      e.preventDefault();
      app.compose = { view: app.view };
    }
    if (e.key === '/') {
      e.preventDefault();
      go('recall', { q: app.q });
    }
  }
</script>

<svelte:window onkeydown={onKey} />

<div class="shell">
  <header>
    <div class="brand">
      <svg width="20" height="20" viewBox="0 0 32 32" aria-hidden="true">
        <circle cx="10" cy="16" r="5" fill="#1F4FD1" />
        <circle cx="23" cy="9" r="4" fill="#1F4FD1" opacity=".55" />
        <circle cx="23" cy="23" r="4" fill="#1F4FD1" opacity=".55" />
        <path d="M14 14 L19.5 10.5 M14 18 L19.5 21.5" stroke="#1F4FD1" stroke-width="2" />
      </svg>
      <b>endoxa</b>
    </div>
    <nav>
      <a class={{ on: app.view === 'library' }} href="#/library">Library</a>
      <a class={{ on: app.view === 'recall' }} href="#/recall">Recall</a>
    </nav>
    <div class="spacer"></div>
    {#if (app.world && !app.ctx?.worlds?.length) || app.asOf}
      <span class="lenschip">
        {#if app.world && !app.ctx?.worlds?.length}<button onclick={() => (app.world = '')} title="Back to the default world">world: {app.world} ✕</button>{/if}
        {#if app.asOf}<button onclick={() => (app.asOf = '')} title="Back to now">as of {app.asOf} ✕</button>{/if}
      </span>
    {/if}
    {#if app.ctx?.worlds?.length}
      <label class={['viewas', { inworld: !!app.world }]} title="Read the store under another world's assumption: what it believes if that assumption holds">
        <span class="muted">World</span>
        <select class="field" bind:value={app.world}>
          {#each app.ctx.worlds as w (w.name)}<option value={w.default ? '' : w.name}>{w.name}{w.default ? ' (default)' : ''}</option>{/each}
        </select>
      </label>
    {/if}
    {#if app.ctx}
      <label class="viewas" title="Read the store as this audience would. It can only narrow what your configured clearance shows.">
        <span class="muted">View as</span>
        <select class="field" bind:value={app.aud}>
          <option value="private">me (private)</option>
          <option value="team">team</option>
          <option value="public">public</option>
        </select>
      </label>
      <span class="store" title={app.ctx.store}>
        {#if app.ctx.hosted}☁ hosted store{:else}{app.ctx.repo}{#if app.ctx.branch}<span class="muted"> @ {app.ctx.branch}</span>{/if}{/if}
      </span>
    {/if}
    {#if app.ctx?.signed_in}<button class="btn ghost" onclick={signOut}>Sign out</button>{/if}
    <button class="btn primary" onclick={() => (app.compose = { view: app.view })} title="New memory (n)">+ New memory</button>
  </header>

  {#if app.signedOut && app.ctx?.signed_in}
    <div class="signedout" role="alert">Your sign-in has ended. <a href="/" target="_blank">Sign in again</a> in a new tab, then carry on here.</div>
  {/if}

  <main>
    {#if error}
      <div class="empty">Can't reach the store: {error}</div>
    {:else if !app.ctx}
      <div class="empty">Loading…</div>
    {:else if app.view === 'recall'}
      <Recall />
    {:else}
      <Library />
    {/if}
  </main>

  {#if app.compose}
    <Compose />
  {/if}
  {#if app.toast}
    <div class="toast">{app.toast}</div>
  {/if}
</div>

<style>
  .shell {
    height: 100%;
    display: flex;
    flex-direction: column;
  }
  header {
    display: flex;
    align-items: center;
    gap: 16px;
    padding: 0 18px;
    height: 52px;
    background: var(--panel);
    border-bottom: 1px solid var(--line);
    flex: none;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 15px;
  }
  nav {
    display: flex;
    gap: 2px;
    margin-left: 12px;
  }
  nav a {
    color: var(--ink2);
    padding: 6px 12px;
    border-radius: 6px;
  }
  nav a:hover {
    background: var(--line2);
  }
  nav a.on {
    background: var(--accent-soft);
    color: var(--accent);
    font-weight: 600;
  }
  .spacer {
    flex: 1;
  }
  .viewas {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 13px;
  }
  .inworld select {
    border-color: var(--violet);
    color: var(--violet);
  }
  .viewas select {
    width: auto;
    padding: 4px 6px;
  }
  .lenschip {
    display: flex;
    gap: 6px;
  }
  .lenschip button {
    border: 1px solid var(--violet);
    background: var(--violet-soft);
    color: var(--violet);
    border-radius: 999px;
    padding: 3px 10px;
    font-size: 12.5px;
    font-weight: 600;
  }
  .store {
    font-size: 13px;
    padding: 4px 9px;
    border: 1px solid var(--line);
    border-radius: 999px;
    max-width: 320px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .signedout {
    flex: none;
    /* above the new-memory dialog: a save there is where you find out */
    position: relative;
    z-index: 60;
    padding: 9px 18px;
    background: var(--accent-soft);
    border-bottom: 1px solid var(--line);
  }
  main {
    flex: 1;
    min-height: 0;
  }
  @media (max-width: 820px) {
    .shell {
      height: 100dvh;
    }
    header {
      flex-wrap: wrap;
      gap: 8px;
      height: auto;
      padding: 8px 12px;
    }
    nav {
      margin-left: 0;
    }
    nav a {
      padding: 6px 9px;
    }
    .store {
      display: none;
    }
  }
  .toast {
    position: fixed;
    bottom: 20px;
    left: 50%;
    transform: translateX(-50%);
    background: var(--ink);
    color: #fff;
    padding: 9px 16px;
    border-radius: 8px;
    box-shadow: 0 6px 24px rgb(0 0 0 / 0.18);
    z-index: 50;
    max-width: 640px;
  }
</style>
