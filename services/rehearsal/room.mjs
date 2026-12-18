export function selectSource(sessions, paired) {
  const candidates = sessions.filter(s => s.obs_pair);
  if (candidates.length !== 1 || (paired && candidates[0].obs_pair !== paired)) return null;
  return candidates[0];
}

// The room's free gifts and their marks. The host thanks each by name.
export const GIFTS = { '玫瑰':'🌹', '爱心':'💗', '星星':'⭐', '小蛋糕':'🍰', '棒棒糖':'🍭', '火箭':'🚀' };

export function parse(input) {
  const name = typeof input?.name === 'string' && input.name.trim() || '观众';
  if ([...name].length > 12) return null;
  if (input?.kind === 'gift' && Object.hasOwn(GIFTS, input.gift)) {
    return { kind:'gift', name, gift:input.gift, count:1 };
  }
  const text = typeof input?.text === 'string' && input.text.trim();
  if (input?.kind === 'chat' && text && [...text].length <= 100) return { kind:'chat', name, text };
  return null;
}

const COMBO_MS = 2500;      // a gift tapped again within this is the same streak
const GIFT_WINDOW = 10000, GIFT_MAX = 10;
const LIKE_WINDOW = 3000, LIKE_MAX = 30;
const VIEWER_MS = 20000, ARRIVAL_MS = 6000, AWAY_MS = 60000;
const VIEWER_ID = /^[a-f0-9]{16}$/;

/** Each blocked word replaced by ＊ of the same length, ignoring case. */
export function mask(text, words) {
  let out = text;
  for (const word of words) {
    if (!word) continue;
    const escaped = word.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    out = out.replace(new RegExp(escaped, 'gi'), (m) => '＊'.repeat([...m].length));
  }
  return out;
}

function counted(map, key, now, windowMs, max, want) {
  const w = map.get(key);
  const win = w && now - w.start < windowMs ? w : { start: now, n: 0 };
  const take = Math.max(0, Math.min(want, max - win.n));
  win.n += take;
  map.set(key, win);
  return take;
}

export class Room {
  constructor() {
    this.profile = { title: '', notice: '' };
    this.blockWords = [];
    this.seq = 0;
    this.reset();
  }
  /** A new stream: everything said, sent and counted goes; the title and notice stay. */
  reset() {
    this.items = [];
    this.messages = [];
    this.rates = new Map();
    this.giftRates = new Map();
    this.likeRates = new Map();
    this.combos = new Map();
    this.gifts = new Map();
    this.muted = new Set();
    this.present = new Map();
    this.joins = [];
    this.likes = 0;
    this.pair = null;
    this.webSearch = false;
    this.generation = (this.generation || 0) + 1;
  }
  searchFor(event) { return this.webSearch && event.kind === 'chat'; }
  note(name, text, host = false, extra = {}) {
    const message = { id: ++this.seq, name: mask(name, this.blockWords), text: mask(text, this.blockWords), host, kind: host ? 'host' : 'chat', ...extra };
    this.messages.push(message);
    if (this.messages.length > 40) this.messages.shift();
    return message;
  }
  /** What viewers see: never which line came from whom. */
  publicMessages() {
    return this.messages.map(({ key, ...m }) => m);
  }
  /** true when queued (or added to a streak), false when too much, 'muted' when the owner muted them. */
  add(event, key, now = Date.now()) {
    if (this.muted.has(key)) return 'muted';
    // a public room meets many addresses: forget the ones whose wait is over
    if (this.rates.size > 1000) for (const [k, until] of this.rates) if (until <= now) this.rates.delete(k);
    return event.kind === 'gift' ? this.addGift(event, key, now) : this.addChat(event, key, now);
  }
  addChat(event, key, now) {
    if (this.items.length >= 6 || (this.rates.get(key) || 0) > now) return false;
    this.rates.set(key, now + 4000);
    this.items.push({ event, key, until: now + 45000, readyAt: 0 });
    this.note(event.name, event.text, false, { key });
    return true;
  }
  addGift(event, key, now) {
    if (this.giftRates.size > 1000) for (const [k, w] of this.giftRates) if (now - w.start >= GIFT_WINDOW) this.giftRates.delete(k);
    const streak = key + '|' + event.gift;
    const combo = this.combos.get(streak);
    const going = combo && combo.until > now && this.items.includes(combo.job);
    if (!going && this.items.length >= 6) return false;
    if (!counted(this.giftRates, key, now, GIFT_WINDOW, GIFT_MAX, 1)) return false;
    this.gifts.set(event.name, (this.gifts.get(event.name) || 0) + 1);
    if (going) {
      combo.job.event.count = Math.min(99, combo.job.event.count + 1);
      combo.job.readyAt = combo.until = now + COMBO_MS;
      combo.message.count = combo.job.event.count;
      combo.message.text = `送出 ${event.gift} ×${combo.message.count}`;
      return true;
    }
    const job = { event: { ...event, count: 1 }, key, until: now + 45000, readyAt: now + COMBO_MS };
    this.items.push(job);
    const message = this.note(event.name, `送出 ${event.gift} ×1`, false, { kind: 'gift', gift: event.gift, count: 1, key });
    this.combos.set(streak, { job, message, until: now + COMBO_MS });
    return true;
  }
  /** The next comment or finished gift streak for the host, if any is ready. */
  take(now = Date.now()) {
    this.items = this.items.filter((job) => job.until >= now);
    const at = this.items.findIndex((job) => job.readyAt <= now);
    if (at < 0) return undefined;
    const [job] = this.items.splice(at, 1);
    return job;
  }
  like(key, count, now = Date.now()) {
    if (!Number.isInteger(count) || count < 1) return 0;
    if (this.likeRates.size > 2000) for (const [k, w] of this.likeRates) if (now - w.start >= LIKE_WINDOW) this.likeRates.delete(k);
    const took = counted(this.likeRates, key, now, LIKE_WINDOW, LIKE_MAX, Math.min(count, LIKE_MAX));
    this.likes += took;
    return took;
  }
  /** A viewer checking in (each status poll): who is watching, and who just came in. */
  seen(id, name, now = Date.now()) {
    if (typeof id !== 'string' || !VIEWER_ID.test(id)) return;
    const was = this.present.get(id);
    if (!was && this.present.size >= 5000) return;
    const shown = mask(typeof name === 'string' && name.trim() && [...name.trim()].length <= 12 ? name.trim() : '观众', this.blockWords);
    if (!was || now - was.at > AWAY_MS) {
      this.joins.push({ name: shown, at: now });
      if (this.joins.length > 5) this.joins.shift();
    }
    this.present.set(id, { name: shown, at: now });
  }
  viewers(now = Date.now()) {
    for (const [id, v] of this.present) if (now - v.at > VIEWER_MS) this.present.delete(id);
    return this.present.size;
  }
  arrivals(now = Date.now()) {
    return this.joins.filter((j) => now - j.at <= ARRIVAL_MS).map(({ name }) => ({ name }));
  }
  /** Who sent the most gifts this stream. */
  board(n = 10) {
    return [...this.gifts].sort((a, b) => b[1] - a[1]).slice(0, n).map(([name, gifts]) => ({ name, gifts }));
  }
  /** The owner mutes whoever wrote this line; their name, or null when the line is gone. */
  mute(id) {
    const line = this.messages.find((m) => m.id === id && m.key);
    if (!line) return null;
    this.muted.add(line.key);
    this.messages = this.messages.filter((m) => m.key !== line.key);
    this.items = this.items.filter((job) => job.key !== line.key);
    return line.name;
  }
  /** The owner's title and notice, checked; null when not acceptable. */
  setProfile(input) {
    const title = typeof input?.title === 'string' ? input.title.trim() : null;
    const notice = typeof input?.notice === 'string' ? input.notice.trim() : '';
    if (title === null || typeof (input?.notice ?? '') !== 'string' || [...title].length > 24 || [...notice].length > 80) return null;
    this.profile = { title, notice };
    return this.profile;
  }
}
