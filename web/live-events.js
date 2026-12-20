// Comments and gifts from live platforms, turned into one shape the console queues:
//   { kind: 'chat', sender, name, id, platform, text }
//   { kind: 'gift', sender, name, id, platform, gift, count }
// Each source has its own reader: TikFinity (TikTok), Twitch chat, Social Stream Ninja, and the
// events tools post to this server (/api/live/events).
const LiveEvents = (() => {
  const text = (value, n) => typeof value === 'string' ? value.trim().slice(0, n) : '';
  const str = (value, n) => (typeof value === 'number' ? String(value) : text(value, n)).slice(0, n);
  const count = value => Math.max(1, Math.min(9999, parseInt(value, 10) || 1));

  // TikFinity Event API. Both older flat events and newer nested user/gift fields occur.
  function fromTikFinity(packet) {
    const kind = packet?.event, d = packet?.data;
    if (!d || !['chat', 'gift'].includes(kind)) return null;
    const user = d.user || d;
    const name = text(user.nickname || d.nickname || user.uniqueId, 32) || '朋友';
    const sender = String(user.userId || user.id || user.uniqueId || name).slice(0, 64);
    const id = String(d.msgId || d.common?.msgId || '').slice(0, 64);
    if (kind === 'chat') {
      const comment = text(d.comment, 160);
      return comment ? { kind, sender, name, id, platform: 'tiktok', text: comment } : null;
    }
    const type = d.giftType ?? d.gift?.type ?? d.giftDetails?.giftType;
    // A streak sends progress frames followed by a final repeatEnd frame.
    if (Number(type) === 1 && ![true, 1, '1', 'true'].includes(d.repeatEnd)) return null;
    const gift = text(d.giftName || d.giftDetails?.giftName || d.gift?.name, 32) || '礼物';
    return { kind, sender, name, id, platform: 'tiktok', gift, count: count(d.repeatCount) };
  }

  // One Twitch IRC line (no CRLF): "@tags :prefix COMMAND #channel :trailing".
  function ircLine(line) {
    const m = /^(?:@(\S+) )?(?::(\S+) )?(\S+)(?: ([^:]*?))?(?: :(.*))?$/.exec(line);
    if (!m) return null;
    const unescape = v => v.replace(/\\(.)/g, (_, c) => ({ s: ' ', ':': ';', '\\': '\\', r: '\r', n: '\n' })[c] ?? c);
    const tags = {};
    for (const part of (m[1] || '').split(';')) {
      if (!part) continue;
      const eq = part.indexOf('=');
      tags[eq < 0 ? part : part.slice(0, eq)] = eq < 0 ? '' : unescape(part.slice(eq + 1));
    }
    return { tags, login: (m[2] || '').split('!')[0], command: m[3], trailing: m[5] ?? '' };
  }

  const CHAT_BOTS = new Set(['nightbot', 'streamelements', 'streamlabs', 'moobot', 'fossabot', 'wizebot', 'sery_bot', 'soundalerts']);

  // Twitch chat read anonymously: comments, Bits (cheers) and subscriptions.
  function fromTwitch(line) {
    const m = ircLine(line);
    if (!m || !['PRIVMSG', 'USERNOTICE'].includes(m.command)) return null;
    const t = m.tags, login = t.login || m.login;
    const name = text(t['display-name'] || login, 32) || '朋友';
    const base = { sender: String(t['user-id'] || login || name).slice(0, 64), name, id: str(t.id, 64), platform: 'twitch' };
    if (m.command === 'PRIVMSG') {
      const bits = parseInt(t.bits, 10);
      if (bits > 0) return { kind: 'gift', ...base, gift: 'Bits', count: count(bits) };
      const action = /^\u0001ACTION (.*)\u0001$/.exec(m.trailing);
      const comment = text(action ? action[1] : m.trailing, 160);
      // "!command" lines are for the channel's bots, and the bots' own lines are not viewers talking.
      if (!comment || comment.startsWith('!') || CHAT_BOTS.has(login)) return null;
      return { kind: 'chat', ...base, text: comment };
    }
    switch (t['msg-id']) {
      case 'sub': case 'resub':
        return { kind: 'gift', ...base, gift: '订阅', count: 1 };
      case 'submysterygift': case 'anonsubmysterygift':
        return { kind: 'gift', ...base, gift: '订阅', count: count(t['msg-param-mass-gift-count']) };
      case 'subgift': case 'anonsubgift':
        // Each gift of a batch also arrives on its own after the batch notice: count the batch once.
        if (t['msg-param-community-gift-id']) return null;
        return { kind: 'gift', ...base, gift: '订阅', count: 1 };
      default:
        return null;  // raids, announcements and the like are not comments or gifts
    }
  }

  const plain = html => html
    .replace(/<img\b[^>]*\balt="([^"]*)"[^>]*>/gi, '$1')
    .replace(/<[^>]*>/g, '')
    .replace(/&(lt|gt|quot|#39|#039|nbsp|amp);/g, (_, e) => ({ lt: '<', gt: '>', quot: '"', '#39': "'", '#039': "'", nbsp: ' ', amp: '&' })[e]);

  // A Social Stream Ninja message (its API server, channel 4). Fields per its api.md.
  function fromSsn(data) {
    if (!data || typeof data.chatname !== 'string' || data.private || data.bot) return null;
    const name = text(plain(data.chatname), 32) || '朋友';
    const platform = text(data.type, 24).toLowerCase().replace(/[^a-z0-9_-]/g, '');
    const base = { sender: str(data.userid || data.chatname, 64), name, id: str(data.id, 64), platform };
    const donation = text(data.hasDonation, 48);
    if (donation) {
      // "3 roses" names a gift and how many; "$5.00 USD" is money, said as a tip.
      const items = /^(\d+)\s*[x×]?\s*([^\d$€£¥￥].*)$/i.exec(donation);
      return items
        ? { kind: 'gift', ...base, gift: text(items[2], 32), count: count(items[1]) }
        : { kind: 'gift', ...base, gift: '打赏', count: 1 };
    }
    if (data.event) return null;  // follows, joins, raids, viewer counts
    const message = text(data.textonly ? data.chatmessage : plain(String(data.chatmessage || '')), 160);
    if (!message) return null;
    if (platform === 'x' || platform === 'twitter') {
      // SSN's capture counter can change when a chat page resends a row.
      base.sender = str(data.userid || data.username || data.chatname, 64);
      const nativeId = str(data.meta?.messageId, 64);
      base.replayKey = JSON.stringify(['x', base.sender, nativeId, nativeId ? '' : message]);
    }
    return { kind: 'chat', ...base, text: message };
  }

  // An event this server relays from /api/live/events (already checked there).
  function fromLocal(data) {
    if (!data || !['chat', 'gift'].includes(data.kind)) return null;
    const base = { sender: str(data.sender, 64), name: text(data.name, 32) || '朋友', id: str(data.id, 64), platform: text(data.platform, 24) };
    if (data.kind === 'gift') return { kind: 'gift', ...base, gift: text(data.gift, 32) || '礼物', count: count(data.count) };
    const comment = text(data.text, 160);
    return comment ? { kind: 'chat', ...base, text: comment } : null;
  }

  class Inbox {
    seen = new Map();
    items = [];
    add({ replayKey, ...event }, now = Date.now()) {
      const { kind, sender, id, text, gift, count } = event;
      const key = replayKey || [kind, sender, id, gift, id ? '' : text || count].join('|');
      const comment = kind === 'chat' && 'text:' + text;
      for (const [k, expiry] of this.seen) if (expiry <= now) this.seen.delete(k);
      if (this.seen.has(key) || (comment && this.seen.has(comment))) return false;
      this.seen.set(key, now + (replayKey || id ? 120000 : 3000));
      if (comment) this.seen.set(comment, now + 15000);
      while (this.seen.size > 1000) this.seen.delete(this.seen.keys().next().value);
      const same = this.items.filter(item => item.kind === kind);
      if (same.length >= (comment ? 5 : 20)) this.items.splice(this.items.indexOf(same[0]), 1);
      this.items.push({ ...event, expires: now + (comment ? 30000 : 120000) });
      return true;
    }
    take(now = Date.now()) {
      this.items = this.items.filter(item => item.expires > now);
      const gift = this.items.findIndex(item => item.kind === 'gift');
      return this.items.splice(Math.max(0, gift), 1)[0];
    }
  }

  // Where comments come from. Chosen on the stream page, kept in this browser.
  const SOURCE_KEY = 'live.source';
  const SOURCES = {
    tikfinity: 'TikTok · TikFinity',
    twitch: 'Twitch 聊天',
    ssn: 'Social Stream Ninja',
    local: '本机接口',
  };
  const twitchChannel = value => {
    const name = String(value || '').trim().replace(/^(https?:\/\/)?(www\.)?twitch\.tv\//i, '').replace(/^#/, '').split(/[/?#]/)[0].toLowerCase();
    return /^[a-z0-9_]{3,25}$/.test(name) ? name : '';
  };
  const ssnSession = value => {
    const raw = String(value || '').trim();
    const fromUrl = /[?&](?:session|s)=([\w-]+)/.exec(raw);
    const id = fromUrl ? fromUrl[1] : raw;
    return /^[\w-]{4,64}$/.test(id) ? id : '';
  };
  // The saved source, or null when it is missing what it needs (a channel, a session ID).
  function readSource(storage) {
    let saved = null;
    try { saved = JSON.parse(storage.getItem(SOURCE_KEY) || 'null'); } catch {}
    const kind = SOURCES[saved?.kind] ? saved.kind : 'tikfinity';
    const channel = twitchChannel(saved?.channel), session = ssnSession(saved?.session);
    if (kind === 'twitch' && !channel) return null;
    if (kind === 'ssn' && !session) return null;
    return { kind, channel, session };
  }
  function describe(source) {
    if (!source) return '还没设置完整';
    if (source.kind === 'twitch') return SOURCES.twitch + ' · #' + source.channel;
    return SOURCES[source.kind];
  }

  return { fromTikFinity, fromTwitch, fromSsn, fromLocal, Inbox, SOURCE_KEY, SOURCES, twitchChannel, ssnSession, readSource, describe };
})();
if (typeof module !== 'undefined') module.exports = LiveEvents;
