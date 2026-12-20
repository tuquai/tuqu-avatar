const { test } = require('node:test');
const assert = require('node:assert/strict');
const L = require('../../web/live-events.js');
const { Inbox } = L;

const chat = (comment, id) => L.fromTikFinity({event:'chat', data:{nickname:'小鱼',comment,msgId:id}});
const gift = (extra = {}) => L.fromTikFinity({event:'gift',data:{
  user:{nickname:'阿蓝'},giftName:'玫瑰',repeatCount:3,msgId:'123',...extra,
}});

test('TikFinity: chat, nested user and final streak payloads', () => {
  assert.equal(chat('你好','a').text, '你好');
  assert.equal(chat('你好','a').platform, 'tiktok');
  assert.equal(gift({giftType:1, repeatEnd:0}), null);
  assert.equal(gift({giftType:1, repeatEnd:false}), null);
  assert.equal(gift({giftType:1, repeatEnd:true}).name, '阿蓝');
  assert.equal(gift({giftType:0, repeatEnd:false}).count, 3);
  assert.equal(L.fromTikFinity({event:'like',data:{}}),null);
  assert.equal(L.fromTikFinity({event:'chat',data:{comment:{}}}),null);
});

// The PRIVMSG line is as Twitch sent it to an anonymous reader (2026-12); the cheer and
// USERNOTICE lines follow Twitch's IRC tag reference.
test('Twitch: comments, cheers and subscriptions', () => {
  const msg = '@badge-info=;badges=bloom-badge/4;color=#2E8B57;display-name=ta__enjoyer;emotes=;first-msg=0;flags=;' +
    'id=78d82210-7362-4043-8777-b040ab6fe2e6;mod=0;room-id=92038375;subscriber=0;tmi-sent-ts=1797161899387;turbo=0;' +
    'user-id=1021670767;user-type= :ta__enjoyer!ta__enjoyer@ta__enjoyer.tmi.twitch.tv PRIVMSG #caedrel :hello there: friend';
  assert.deepEqual(L.fromTwitch(msg), {
    kind:'chat', sender:'1021670767', name:'ta__enjoyer', id:'78d82210-7362-4043-8777-b040ab6fe2e6',
    platform:'twitch', text:'hello there: friend',
  });
  const me = L.fromTwitch(':bob!bob@bob.tmi.twitch.tv PRIVMSG #chan :\u0001ACTION waves\u0001');
  assert.equal(me.text, 'waves');
  assert.equal(me.name, 'bob');
  const cheer = L.fromTwitch('@bits=100;display-name=Ann;id=c1;user-id=7 :ann!ann@ann.tmi.twitch.tv PRIVMSG #chan :Cheer100 nice');
  assert.deepEqual([cheer.kind, cheer.gift, cheer.count], ['gift', 'Bits', 100]);
  const sub = L.fromTwitch('@display-name=Kim\\sLee;id=s1;login=kim;msg-id=resub;user-id=8 :tmi.twitch.tv USERNOTICE #chan :Great stream');
  assert.deepEqual([sub.kind, sub.name, sub.gift, sub.count], ['gift', 'Kim Lee', '订阅', 1]);
  const batch = L.fromTwitch('@display-name=Zed;id=m1;login=zed;msg-id=submysterygift;msg-param-mass-gift-count=5;user-id=9 :tmi.twitch.tv USERNOTICE #chan');
  assert.equal(batch.count, 5);
  const inBatch = '@display-name=Zed;id=g1;login=zed;msg-id=subgift;msg-param-community-gift-id=123;user-id=9 :tmi.twitch.tv USERNOTICE #chan';
  assert.equal(L.fromTwitch(inBatch), null, 'a gift of a batch is counted by the batch notice');
  assert.equal(L.fromTwitch('@msg-id=raid;login=r :tmi.twitch.tv USERNOTICE #chan'), null);
  assert.equal(L.fromTwitch(':tmi.twitch.tv 001 justinfan1 :Welcome, GLHF!'), null);
  assert.equal(L.fromTwitch(':viewer!viewer@viewer.tmi.twitch.tv PRIVMSG #chan :!roulette 10'), null, 'bot command');
  assert.equal(L.fromTwitch(':nightbot!nightbot@nightbot.tmi.twitch.tv PRIVMSG #chan :Follow the rules'), null, 'chat bot');
  assert.equal(L.fromTwitch('PING :tmi.twitch.tv'), null);
});

test('Social Stream Ninja: chat with markup, gifts, tips and events', () => {
  const c = L.fromSsn({chatname:'Mia', chatmessage:'hi <img src="x.png" alt=":)"> &amp; bye', type:'youtube', id:5, userid:'u5'});
  assert.deepEqual(c, {kind:'chat', sender:'u5', name:'Mia', id:'5', platform:'youtube', text:'hi :) & bye'});
  assert.equal(L.fromSsn({chatname:'Mia', chatmessage:'<b>x</b>', textonly:true}).text, '<b>x</b>');
  const roses = L.fromSsn({chatname:'Lu', chatmessage:'', hasDonation:'3 roses', type:'tiktok'});
  assert.deepEqual([roses.kind, roses.gift, roses.count], ['gift', 'roses', 3]);
  const tip = L.fromSsn({chatname:'Lu', chatmessage:'thanks!', hasDonation:'$5.00 USD', type:'youtube'});
  assert.deepEqual([tip.kind, tip.gift, tip.count], ['gift', '打赏', 1]);
  assert.equal(L.fromSsn({chatname:'Lu', event:'follow', chatmessage:'followed'}), null);
  assert.equal(L.fromSsn({chatname:'Bot', bot:true, chatmessage:'spam'}), null);
  assert.equal(L.fromSsn({chatname:'Lu', private:true, chatmessage:'dm'}), null);
  assert.equal(L.fromSsn({action:'clear'}), null);
});

test('X replay with a new relay ID is scoped to the same account and expires', () => {
  const q = new Inbox();
  const packet = { type: 'x', username: 'viewer', chatname: 'Viewer', chatmessage: 'say &#039;hi&#039;' };
  q.add(L.fromSsn({ ...packet, id: 1 }), 0);
  assert.equal(q.take(0).text, "say 'hi'");
  q.add(L.fromSsn({ ...packet, id: 2, type: 'twitter', chatmessage: "say 'hi'", textonly: true }), 90000);
  assert.equal(q.take(90000), undefined);
  q.add(L.fromSsn({ ...packet, id: 3, username: 'another' }), 91000);
  assert.equal(q.take(91000).sender, 'another');
  q.add(L.fromSsn({ ...packet, id: 4 }), 121000);
  assert.equal(q.take(121000).sender, 'viewer');
});

test('X native message IDs distinguish new requests from delayed deliveries', () => {
  const q = new Inbox();
  const comment = (id, messageId) => L.fromSsn({ type: 'x', id, chatname: 'A', chatmessage: 'hi', meta: { messageId } });
  q.add(comment(4, 'a'), 0);
  assert.ok(q.take(0));
  q.add(comment(5, 'a'), 90000);
  assert.equal(q.take(90000), undefined);
  q.add(comment(6, 'b'), 91000);
  assert.ok(q.take(91000));
});

test('local events keep only the chat and gift fields', () => {
  assert.deepEqual(L.fromLocal({kind:'gift', name:'阿蓝', sender:'u', id:'1', gift:'小心心', count:120000, platform:'douyin', extra:1}),
    {kind:'gift', sender:'u', name:'阿蓝', id:'1', platform:'douyin', gift:'小心心', count:9999});
  assert.equal(L.fromLocal({kind:'chat', text:'  '}), null);
  assert.equal(L.fromLocal({kind:'like'}), null);
});

test('the saved source needs a channel for Twitch and a session for Social Stream Ninja', () => {
  const storage = value => ({ getItem: () => value === undefined ? null : JSON.stringify(value) });
  assert.deepEqual(L.readSource(storage()), {kind:'tikfinity', channel:'', session:''});
  assert.equal(L.readSource(storage({kind:'twitch', channel:'a b'})), null);
  assert.equal(L.readSource(storage({kind:'twitch', channel:'https://www.twitch.tv/Caedrel?x=1'})).channel, 'caedrel');
  assert.equal(L.readSource(storage({kind:'ssn'})), null);
  assert.equal(L.readSource(storage({kind:'ssn', session:'https://socialstream.ninja/dock.html?session=AbC123x'})).session, 'AbC123x');
  assert.equal(L.readSource({ getItem: () => '{broken' }).kind, 'tikfinity');
  assert.equal(L.describe(L.readSource(storage({kind:'twitch', channel:'#chan_1'}))), 'Twitch 聊天 · #chan_1');
});

test('deduplicate replays, serve gifts first and discard stale comments', () => {
  const q=new Inbox();
  q.add(chat('你好','1'),0);
  q.add(chat('你好','2'),20);
  q.add(gift(),30);
  q.add(gift(),40);
  assert.equal(q.take(50).kind,'gift');
  assert.equal(q.take(60).text,'你好');
  assert.equal(q.take(70),undefined);
  q.add(chat('过时的问题','9'),100);
  assert.equal(q.take(60000),undefined);
});
