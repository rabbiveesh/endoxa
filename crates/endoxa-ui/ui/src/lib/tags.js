// Which aspect tags change how a belief should be read. Mirrors the CLI's recall line: kinds
// other than finding, shaky grounding, must/should, time bounds, context, ruled out, a
// non-team audience, and where it comes from (another branch, a ⚑ contest).

const nice = (s) => (s || '').replaceAll('_', ' ');

export function tagsOf(b, { all = false } = {}) {
  const a = b.aspects || {};
  const t = [];
  if (all && a.kind) t.push({ t: a.kind, c: 'kind' });
  if (a.grounding && (all || !['measured', 'read_in_code', 'observed', 'root_caused', 'told_by_user'].includes(a.grounding)))
    t.push({ t: nice(a.grounding), c: 'ground' });
  if (a.force === 'must' || a.force === 'should') t.push({ t: a.force, c: 'force' });
  if (a.temporality === 'until') t.push({ t: `until ${a.until || '…'}`, c: 'time' });
  if (a.temporality === 'snapshot') t.push({ t: `as of ${a.as_of || '?'}`, c: 'time' });
  if (a.temporality === 'historical') t.push({ t: 'historical', c: 'time' });
  if (a.negative) t.push({ t: 'ruled out', c: 'neg' });
  if (a.context) t.push({ t: a.context, c: 'ctx' });
  if (a.audience && a.audience !== 'team') t.push({ t: a.audience, c: 'aud' });
  if (b.branch) t.push({ t: `⎇ ${b.branch.name} ×${fmt(b.branch.weight)}`, c: 'branch' });
  if (b.flags?.length) t.push({ t: `⚑ changed on ${b.flags.map((f) => f.branch).join(', ')}`, c: 'flag' });
  return t;
}

export const fmt = (n) => (Math.round(n * 100) / 100).toString();

export const ASPECTS = [
  ['kind', (a) => a.kind],
  ['grounding', (a) => nice(a.grounding)],
  ['force', (a) => a.force],
  ['temporality', (a) => (a.temporality === 'until' ? `until ${a.until || '…'}` : a.temporality === 'snapshot' ? `snapshot, ${a.as_of || '?'}` : a.temporality)],
  ['generality', (a) => nice(a.generality)],
  ['audience', (a) => a.audience],
  ['context', (a) => a.context],
  ['negative', (a) => (a.negative ? 'yes, ruled out' : 'no')],
];

export const KINDS = ['finding', 'decision', 'rule', 'preference', 'procedure', 'warning', 'pointer', 'plan', 'lead', 'hypothesis', 'event', 'status'];
export const GROUNDINGS = ['measured', 'observed', 'root_caused', 'read_in_code', 'inferred', 'hypothesis', 'told_by_user', 'mined'];

export function when(iso) {
  if (!iso) return '';
  const d = new Date(iso);
  if (isNaN(d)) return iso.slice(0, 10);
  const mins = (Date.now() - d) / 60000;
  if (mins < 1) return 'just now';
  if (mins < 60) return `${Math.round(mins)} min ago`;
  if (mins < 60 * 24) return `${Math.round(mins / 60)} h ago`;
  return iso.slice(0, 10);
}
