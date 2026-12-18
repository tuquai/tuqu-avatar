// The OBS browser source (obs.html, clean) says why it cannot connect, in fixed words only: the avatar
// busy with another page, or this source replaced by a later 一键配置. It sends when it was configured
// (rev) so the server can let the latest source take the avatar. Each check prints PASS.
// Usage: node tests/web/obs-source.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19064';
const pair = 'abf30898bcf5ceca149c92d7cf5998d7';
const src = `${base}/obs.html?avatar=lu&aspect=9%3A16&fit=cover&clean=1&pair=${pair}&rev=1766000000000`;

async function sourceSays(browser, reply) {
  const page = await browser.newPage();
  const errors = [], offers = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.route(base + '/**', (route) => {
    const p = new URL(route.request().url()).pathname;
    if (p === '/obs.html' || p === '/nav.js') return route.fulfill({ path: path.join(web, p.slice(1)) });
    if (p === '/api/console/obs/offer') {
      offers.push(route.request().postDataJSON());
      return route.fulfill({ json: reply });
    }
    return route.fulfill({ json: { code: 0 } });
  });
  await page.goto(src, { waitUntil: 'domcontentloaded' });
  await page.waitForFunction(() => document.querySelector('#sid').textContent !== '主播准备中');
  const text = await page.textContent('#sid');
  await page.close();
  assert.deepEqual(errors, []);
  return { text, offers };
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const busy = await sourceSays(browser, { code: -1, busy: true, msg: 'PRIVATE busy' });
    assert.equal(busy.offers[0].obs_pair, pair);
    assert.equal(busy.offers[0].obs_rev, '1766000000000');
    console.log('PASS the source sends its pairing and when it was configured');
    assert.match(busy.text, /主播正被其他页面使用/);
    assert.doesNotMatch(busy.text, /PRIVATE/);
    console.log('PASS busy: says another page holds the avatar, not the server message');

    const old = await sourceSays(browser, { code: -1, busy: true, superseded: true, msg: 'PRIVATE old' });
    assert.match(old.text, /已被更新的一键配置取代/);
    assert.doesNotMatch(old.text, /PRIVATE/);
    console.log('PASS replaced: says a later 一键配置 took over and this source can go');

    const other = await sourceSays(browser, { code: -1, msg: 'PRIVATE other' });
    assert.equal(other.text, '主播正在重连…');
    console.log('PASS any other failure: still only 「主播正在重连…」');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
