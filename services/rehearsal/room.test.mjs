import test from 'node:test';
import assert from 'node:assert/strict';
import { parse, selectSource, Room } from './room.mjs';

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
