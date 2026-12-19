// The viewer's only door to the store: the JSON API `mem serve` exposes. Same calls locally
// and against a hosted store; a token (if any) rides in a cookie set by `/?token=`.

async function call(method, path, body) {
  const res = await fetch(`./api/${path}`, {
    method,
    headers: body ? { 'content-type': 'application/json' } : {},
    body: body ? JSON.stringify(body) : undefined,
    credentials: 'same-origin',
  });
  let data = null;
  try {
    data = await res.json();
  } catch {
    data = { error: `HTTP ${res.status}` };
  }
  if (!res.ok) {
    const err = new Error(data?.error || `HTTP ${res.status}`);
    err.status = res.status;
    err.data = data;
    throw err;
  }
  return data;
}

const qs = (o) =>
  Object.entries(o)
    .filter(([, v]) => v !== undefined && v !== null && v !== '')
    .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`)
    .join('&');

export const api = {
  context: () => call('GET', 'context'),
  beliefs: (o) => call('GET', `beliefs?${qs(o)}`),
  belief: (ref, o) => call('GET', `beliefs/${encodeURIComponent(ref)}?${qs(o)}`),
  recall: (q, o) => call('GET', `recall?${qs({ q, ...o })}`),
  recalls: () => call('GET', 'recalls'),
  ask: (q, o) => call('GET', `ask?${qs({ q, ...o })}`),
  worlds: (o) => call('GET', `worlds?${qs(o)}`),
  saveWorld: (body) => call('POST', 'worlds', body),
  remember: (body) => call('POST', 'remember', body),
  rate: (body) => call('POST', 'rate', body),
};
