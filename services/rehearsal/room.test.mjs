import test from 'node:test';
import assert from 'node:assert/strict';
import { parse, selectSource, Room, GIFTS } from './room.mjs';

test('only one paired source can answer and a different source cannot inherit the queue', () => {
  const s = { obs_pair:'a', sessionid:'s' };
  assert.equal(selectSource([{}, s]), s);
  assert.equal(selectSource([s, {...s}]), null);
  assert.equal(selectSource([s], 'b'), null);
});
test('viewers cannot inject an action or pick a gift price', () => {
  assert.deepEqual(parse({kind:'gift', gift:'玫瑰', name:'小鱼', count:500, action:'dance'}), {kind:'gift', name:'小鱼', gift:'玫瑰', count:1});
  assert.equal(parse({kind:'gift',gift:'其他'}), null);
  assert.equal(parse({kind:'chat',text:'   '}), null);
});
test('rate limit and erase queued comments and history between streams', () => {
  const room = new Room();
  const comment = {kind:'chat',text:'你好',name:'观众'};
  assert.ok(room.add(comment,'abc'));
  assert.equal(room.add(comment,'abc'), false);
  room.reset();
  assert.equal(room.items.length,0);
  assert.equal(room.messages.length,0);
});

test('only the operator controls search and the grant ends with the broadcast', () => {
  const room = new Room();
  const chat = parse({kind:'chat',text:'今日新闻',web_search:true});
  assert.equal(room.searchFor(chat),false);
  room.webSearch = true;
  assert.equal(room.searchFor(chat),true);
  assert.equal(room.searchFor({kind:'gift'}),false);
  room.reset();
  assert.equal(room.searchFor(chat),false);
});

// ---- a room like the mainstream ones: combos, likes, viewers, board, mute, block words, profile

test('the same gift tapped again within a moment is one combo, thanked once', () => {
  const room = new Room();
  const rose = parse({kind:'gift', gift:'玫瑰', name:'小鱼'});
  const t = 1_000_000;
  assert.ok(room.add(rose, 'a', t));
  assert.ok(room.add(rose, 'a', t + 800));
  assert.ok(room.add(rose, 'a', t + 1600));
  assert.equal(room.take(t + 2000), undefined, 'not before the streak ends');
  const job = room.take(t + 1600 + 2600);
  assert.equal(job.event.count, 3);
  assert.equal(room.messages.length, 1, 'one line that counts up');
  assert.equal(room.messages[0].count, 3);
  assert.ok(room.add(rose, 'a', t + 5000), 'after it is thanked, a new streak');
  assert.equal(room.messages.length, 2);
  assert.deepEqual(room.board(), [{name:'小鱼', gifts:4}]);
});

test('gifts are many but not endless, and other viewers are not held back', () => {
  const room = new Room();
  const star = parse({kind:'gift', gift:'星星', name:'阿蓝'});
  const t = 2_000_000;
  let accepted = 0;
  for (let i = 0; i < 30; i++) if (room.add(star, 'b', t + i * 100)) accepted++;
  assert.equal(accepted, 10, 'ten taps in ten seconds');
  assert.ok(room.add(parse({kind:'gift', gift:'火箭', name:'小鱼'}), 'c', t + 3000));
});

test('likes add up per stream, a few dozen at a time per viewer', () => {
  const room = new Room();
  const t = 3_000_000;
  assert.equal(room.like('a', 20, t), 20);
  assert.equal(room.like('a', 20, t + 500), 10, 'thirty per three seconds');
  assert.equal(room.like('a', 'x', t + 600), 0);
  assert.equal(room.like('b', 5, t + 700), 5);
  assert.equal(room.likes, 35);
  assert.equal(room.like('a', 30, t + 4000), 30);
  room.reset();
  assert.equal(room.likes, 0);
});

test('viewers are counted while they keep checking in, and arrivals are announced once', () => {
  const room = new Room();
  const t = 4_000_000;
  room.seen('a'.repeat(16), '小鱼', t);
  room.seen('b'.repeat(16), '', t + 100);
  room.seen('a'.repeat(16), '小鱼', t + 1200);
  assert.equal(room.viewers(t + 1300), 2);
  assert.deepEqual(room.arrivals(t + 1300).map(j => j.name), ['小鱼', '观众']);
  assert.equal(room.viewers(t + 25_000), 0, 'gone after twenty seconds of silence');
  room.seen('x', 'bad id', t);
  assert.equal(room.viewers(t), 0, 'only proper ids');
});

test('the owner mutes a viewer: their lines go and they cannot post again this stream', () => {
  const room = new Room();
  const t = 5_000_000;
  room.add(parse({kind:'chat', text:'广告广告', name:'坏人'}), 'bad', t);
  room.add(parse({kind:'chat', text:'你好', name:'好人'}), 'good', t);
  const id = room.messages[0].id;
  assert.equal(room.mute(id), '坏人');
  assert.deepEqual(room.messages.map(m => m.name), ['好人']);
  assert.equal(room.items.length, 1, 'their queued comment is dropped too');
  assert.equal(room.add(parse({kind:'chat', text:'再来', name:'换个名字'}), 'bad', t + 9000), 'muted');
  assert.equal(room.mute(9999), null);
  assert.ok(room.publicMessages().every(m => !('key' in m)), 'viewers never see who is who');
});

test('blocked words are masked in what the room shows', () => {
  const room = new Room();
  room.blockWords = ['坏词', 'Spam'];
  room.add(parse({kind:'chat', text:'这是坏词和SPAM', name:'坏词哥'}), 'a', 6_000_000);
  assert.equal(room.messages[0].text, '这是＊＊和＊＊＊＊');
  assert.equal(room.messages[0].name, '＊＊哥');
});

test('a room title and notice: short, plain, kept between streams', () => {
  const room = new Room();
  assert.deepEqual(room.setProfile({title:'  露娜的小舞台 ', notice:'每晚八点见'}), {title:'露娜的小舞台', notice:'每晚八点见'});
  assert.equal(room.setProfile({title:'x'.repeat(25), notice:''}), null);
  assert.equal(room.setProfile({title:'ok', notice:'y'.repeat(81)}), null);
  assert.equal(room.setProfile({title:1}), null);
  room.reset();
  assert.equal(room.profile.title, '露娜的小舞台');
});

test('the gift list is the room gifts, each with its mark', () => {
  for (const name of Object.keys(GIFTS)) assert.equal(parse({kind:'gift', gift:name}).gift, name);
  assert.ok(Object.values(GIFTS).every(mark => typeof mark === 'string' && mark.length > 0));
});
