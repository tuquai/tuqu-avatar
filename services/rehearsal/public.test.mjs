import test from 'node:test';
import assert from 'node:assert/strict';
import { viewerName, withSlash, clientKey, sameOrigin } from './public.mjs';
import { Room } from './room.mjs';

const viewer = '/r/room123/';
const setup = '/setup/secret456/';
const req = (headers, address = '127.0.0.1') => ({ headers, socket: { remoteAddress: address } });

test('the public entrance serves the viewer page only: never the owner page or health', () => {
  assert.equal(viewerName('/r/room123/', viewer), '');
  assert.equal(viewerName('/r/room123/status', viewer), 'status');
  assert.equal(viewerName('/r/room123/video/index.m3u8', viewer), 'video/index.m3u8');
  assert.equal(viewerName(setup, viewer), null);
  assert.equal(viewerName(setup + 'status', viewer), null);
  assert.equal(viewerName('/health', viewer), null);
  assert.equal(viewerName('/r/other/', viewer), null);
});

test('each public viewer is counted by the address Cloudflare saw, the LAN by the socket', () => {
  assert.equal(clientKey(req({ 'cf-connecting-ip': '203.0.113.7' }), true), '203.0.113.7');
  assert.equal(clientKey(req({}), true), '127.0.0.1');
  assert.equal(clientKey(req({ 'cf-connecting-ip': '203.0.113.7' }, '192.168.1.5'), false), '192.168.1.5',
    'on the LAN the header is anyone\'s to write');
  assert.equal(clientKey(req({ 'cf-connecting-ip': 'x'.repeat(100) }), true), '127.0.0.1');
});

test('a post is accepted from the page it came from: the public domain over https, the LAN origin', () => {
  const lan = 'http://192.168.1.21:18250';
  assert.ok(sameOrigin(req({ origin: 'https://live.example.com', host: 'live.example.com' }), true, lan));
  assert.ok(!sameOrigin(req({ origin: 'https://evil.example', host: 'live.example.com' }), true, lan));
  assert.ok(!sameOrigin(req({ origin: 'http://live.example.com', host: 'live.example.com' }), true, lan));
  assert.ok(!sameOrigin(req({ origin: lan, host: 'live.example.com' }), true, lan));
  assert.ok(sameOrigin(req({ origin: lan, host: '192.168.1.21:18250' }), false, lan));
  assert.ok(!sameOrigin(req({ origin: 'https://live.example.com', host: 'live.example.com' }), false, lan));
});

test('many viewers each wait their own turn, and old entries do not pile up', () => {
  const room = new Room();
  const comment = { kind: 'chat', text: '你好', name: '观众' };
  assert.ok(room.add(comment, '203.0.113.1'));
  assert.ok(room.add(comment, '203.0.113.2'), 'another viewer is not held back by the first');
  assert.equal(room.add(comment, '203.0.113.1'), false);
  for (let i = 0; i < 5000; i++) room.rates.set('old' + i, Date.now() - 1);
  room.add(comment, '203.0.113.3');
  assert.ok(room.rates.size < 100, 'expired rate entries are dropped');
});

test('a room link that lost its trailing slash is sent to the room, nothing else is', () => {
  assert.equal(withSlash('/r/room123', [viewer]), viewer);
  assert.equal(withSlash('/setup/secret456', [viewer, setup]), setup);
  assert.equal(withSlash('/setup/secret456', [viewer]), null, 'the public entrance never points at the owner page');
  assert.equal(withSlash('/r/room12', [viewer]), null);
  assert.equal(withSlash('/', [viewer]), null);
  assert.equal(withSlash('/r/room123/', [viewer]), null);
});
