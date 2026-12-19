// App-wide state: the place we're reading from, the audience we view as, the route, and the
// "new memory" dialog. Routes live in the hash so a link to a belief or a recall is shareable.

export const app = $state({
  ctx: null,
  aud: 'private',
  reach: 'here',
  view: 'library', // library | recall
  sel: null, // selected belief ref (library)
  q: '', // recall query
  compose: null, // null | { about, view, claim }
  tick: 0, // bumped after a write, so lists reload
  toast: null,
});

export function readHash() {
  const h = location.hash.replace(/^#\/?/, '');
  const [view, rest = ''] = h.split('?');
  const p = new URLSearchParams(rest);
  app.view = view === 'recall' ? 'recall' : 'library';
  if (app.view === 'library') app.sel = p.get('id') || app.sel;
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
