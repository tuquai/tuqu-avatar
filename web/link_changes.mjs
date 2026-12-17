// What the live console has changed since its viewer link was published (console.html, 08 个人助理链接). The console's
// own talk uses its fields at once, but a viewer's talk uses what was published (data/live_hosts.json) until
// 更新这个链接 is pressed; the console says so while they differ.

// The voice fields a published link keeps (TTS_KEYS in server/live_routes.py)
export const PUBLISHED_TTS = ['engine', 'voice_id', 'description', 'seed', 'fillers'];

const canonical = (v) => (Array.isArray(v) ? v.map(canonical)
  : v && typeof v === 'object' ? Object.fromEntries(Object.keys(v).sort().map((k) => [k, canonical(v[k])])) : v);
const same = (a, b) => JSON.stringify(canonical(a)) === JSON.stringify(canonical(b));

/** The voice fields as they reach the speech engine: a cloned voice never sends its description (tts/local.py). */
function spoken(tts = {}) {
  const kept = Object.fromEntries(PUBLISHED_TTS.filter((k) => tts[k] !== undefined).map((k) => [k, tts[k]]));
  if (kept.voice_id) delete kept.description;
  return kept;
}

/**
 * The names of what differs ('人设', '声音', '名字', '介绍'); [] when nothing does or nothing is published.
 * `now`: { persona, tts, name, intro } as the console has them. A published role speaks its own persona, so the
 * persona box does not count then.
 */
export function linkChanges(published, now) {
  if (!published) return [];
  const changed = [];
  if (!published.role && (now.persona || '').trim() !== (published.system_prompt || '')) changed.push('人设');
  if (!same(spoken(now.tts), spoken(published.tts))) changed.push('声音');
  if ((now.name || '').trim() !== (published.name || '')) changed.push('名字');
  if ((now.intro || '').trim() !== (published.intro || '')) changed.push('介绍');
  return changed;
}
