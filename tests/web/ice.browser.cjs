// The viewer page connects through the STUN/TURN servers the server hands out (/api/live/ice), so viewers
// outside the LAN get picture and sound through a TURN relay; a server without them leaves the browser's
// defaults. Each check prints PASS. Usage: node tests/ice.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19047';
const TURN = { urls: ['turns:turn.example:443?transport=tcp'], username: 'u', credential: 'p' };

async function peerConfig(browser, ice) {
  const page = await browser.newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.route(base + '/**', async (route) => {
    const url = new URL(route.request().url());
    if (['/live.html', '/camera.js', '/observation-player.js', '/scene-change.mjs'].includes(url.pathname)) {
      return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
    }
    if (url.pathname === '/api/live/hosts') {
      return route.fulfill({ json: { data: { hosts: [{ id: 'host', name: '测试主播', avatar: 'avatar', cover: '/cover' }] } } });
    }
    if (url.pathname === '/api/live/ice' && ice) return route.fulfill({ json: { code: 0, data: { iceServers: ice } } });
    return route.fulfill({ status: 404 });
  });
  await page.addInitScript(() => {
    window.EventSource = class { constructor() {} close() {} };
    const Real = window.RTCPeerConnection;
    window.RTCPeerConnection = function (config) {
      window.peerConfig = config || null;
      return new Real(config);
    };
  });
  await page.goto(base + '/live.html');
  await page.waitForFunction(() => current !== null);
  await page.evaluate(() => { connect(); });
  await page.waitForFunction(() => window.peerConfig !== undefined);
  const config = await page.evaluate(() => window.peerConfig);
  assert.deepEqual(errors, []);
  await page.close();
  return config;
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const given = await peerConfig(browser, [{ urls: ['stun:stun.example:3478'] }, TURN]);
    assert.deepEqual(given.iceServers, [{ urls: ['stun:stun.example:3478'] }, TURN]);
    console.log('PASS the page connects through the servers it was given');

    const none = await peerConfig(browser, null);
    assert.deepEqual(none.iceServers, []);
    console.log('PASS without /api/live/ice the page connects as before');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
