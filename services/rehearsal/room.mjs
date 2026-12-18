export function selectSource(sessions, paired) {
  const candidates = sessions.filter(s => s.obs_pair);
  if (candidates.length !== 1 || (paired && candidates[0].obs_pair !== paired)) return null;
  return candidates[0];
}

export function parse(input) {
  const name = typeof input?.name === 'string' && input.name.trim() || '观众';
  if ([...name].length > 12) return null;
  if (input?.kind === 'gift' && ['玫瑰','星星','小蛋糕'].includes(input.gift)) {
    return { kind:'gift', name, gift:input.gift, count:1 };
  }
  const text = typeof input?.text === 'string' && input.text.trim();
  if (input?.kind === 'chat' && text && [...text].length <= 100) return { kind:'chat', name, text };
  return null;
}

export class Room {
  constructor() { this.reset(); }
  reset() {
    this.items = [];
    this.messages = [];
    this.rates = new Map();
    this.pair = null;
    this.webSearch = false;
    this.generation = (this.generation || 0) + 1;
  }
  searchFor(event) { return this.webSearch && event.kind === 'chat'; }
  note(name, text, host = false) {
    this.messages.push({ name, text, host });
    if (this.messages.length > 24) this.messages.shift();
  }
  add(event, ip) {
    const now = Date.now();
    // a public room meets many addresses: forget the ones whose wait is over
    if (this.rates.size > 1000) for (const [key, until] of this.rates) if (until <= now) this.rates.delete(key);
    if (this.items.length >= 6 || (this.rates.get(ip) || 0) > now) return false;
    this.rates.set(ip, now + 4000);
    this.items.push({event, until: now + 45000});
    this.note(event.name, event.kind === 'chat' ? event.text : '送出模拟礼物 · ' + event.gift);
    return true;
  }
}
