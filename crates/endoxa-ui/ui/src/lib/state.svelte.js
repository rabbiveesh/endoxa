// App-wide state: the place we're reading from, the audience we view as, the route, and the
// "new memory" dialog. Routes live in the hash so a link to a belief or a recall is shareable.

export const app = $state({
  ctx: null,
  aud: 'private',
  reach: 'here',
  world: '', // read in this world (worlds.json); '' = the default
  asOf: '', // relive: read the store as it stood at this date; '' = now
  view: 'library', // library | recall
  sel: null, // selected belief ref (library)
  q: '', // recall query
  compose: null, // null | { about, view, claim }
  tick: 0, // bumped after a write, so lists reload
  toast: null,
  signedOut: false, // the last call was refused for want of a sign-in
});

export function readHash() {
  const h = location.hash.replace(/^#\/?/, '');
  const [view, rest = ''] = h.split('?');
  const p = new URLSearchParams(rest);
  app.view = view === 'recall' ? 'recall' : 'library';
  if (app.view === 'library') app.sel = p.get('id');
  if (app.view === 'recall') app.q = p.get('q') || '';
}

export function go(view, params = {}) {
  const p = new URLSearchParams(Object.entries(params).filter(([, v]) => v));
  const s = p.toString();
  location.hash = `#/${view}${s ? '?' + s : ''}`;
}

export function toast(msg) {
  app.toast = msg;
  setTimeout(() => {
    if (app.toast === msg) app.toast = null;
  }, 4000);
}

/// The lens every read goes through: audience, reach, world and time.
export const lens = () => ({ aud: app.aud, reach: app.reach, world: app.world, as_of: app.asOf });

/// After a worlds.json change: refresh the context (it lists the worlds) and every list.
export async function worldsChanged(api) {
  try {
    const ctx = await api.context();
    app.ctx = { ...app.ctx, worlds: ctx.worlds };
  } catch {}
  app.tick++;
}
