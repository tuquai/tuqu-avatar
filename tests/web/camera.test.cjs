const { test } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const vm = require('node:vm');

function setup(getUserMedia, play = async () => {}, secure = true) {
  const window = { isSecureContext: secure };
  vm.runInNewContext(readFileSync(require.resolve('../../web/camera.js'), 'utf8'), {
    window, navigator: { mediaDevices: { getUserMedia } }, URLSearchParams,
    location: { search: '?cam_interval=2' },
  });
  const notices = [];
  const camera = new window.Camera({ play }, {
    onNotice: text => notices.push(text), onChange() {},
  });
  return { camera, notices };
}

test('LAN HTTP explains the HTTPS requirement without requesting access', async () => {
  const { camera, notices } = setup(assert.fail, undefined, false);
  await camera.start();
  assert.match(notices.at(-1), /https/i);
});

test('camera shows a pending request then explains permission denial', async () => {
  const { camera, notices } = setup(async () => { throw { name: 'NotAllowedError' }; });
  const opening = camera.start();
  assert.match(notices.at(-1) || '', /允许/);
  await opening;
  assert.match(notices.at(-1), /拒绝/);
});

test('failed video playback releases the camera and explains the missing preview', async () => {
  let stopped = false;
  const track = { stop() { stopped = true; } };
  const { camera, notices } = setup(async () => ({
    getTracks: () => [track], getVideoTracks: () => [track],
  }), async () => { throw new Error('blocked'); });
  await camera.start();
  assert.equal(stopped, true);
  assert.equal(camera.on(), false);
  assert.match(notices.at(-1), /预览/);
});

test('deferred scene checks skip pixel reads and resume on the next idle tick', async () => {
  const { camera } = setup(assert.fail);
  const watching = camera.watching = {};
  let reads = 0;
  camera.pixels = () => { reads++; return null; };
  camera.hooks.deferSample = () => true;
  await camera.tick(watching);
  assert.equal(reads, 0);
  camera.hooks.deferSample = () => false;
  await camera.tick(watching);
  assert.equal(reads, 1);
});
