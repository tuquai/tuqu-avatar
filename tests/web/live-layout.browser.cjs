// The personal-assistant page (live.html) on a computer: the host's name in the panel's head stays
// readable once a chat starts and the sound and end buttons join it. The page's requests are faked.
// Each check prints PASS.
// Usage: node tests/web/live-layout.browser.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19065';
const hosts = [
  { id: 'a', avatar: 'a', name: '露娜', intro: '', cover: '/cover.png' },
  { id: 'b', avatar: 'b', name: '陈知夏助理', intro: '', cover: '/cover.png' },
];
const pixel = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==', 'base64');

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    for (const width of [1440, 1024, 375]) {
      const origin = width === 375 ? 'http://192.168.1.21:19065' : base;
      const page = await browser.newPage({ viewport: { width, height: 800 } });
      const errors = [];
      page.on('pageerror', (e) => errors.push(e.message));
      await page.route(origin + '/**', (route) => {
        const p = new URL(route.request().url()).pathname;
        if (p === '/live.html' || /\.(m?js)$/.test(p)) {
          const file = path.join(web, p);
          return fs.existsSync(file) ? route.fulfill({ path: file }) : route.fulfill({ status: 404, body: '' });
        }
        if (p === '/api/live/hosts') return route.fulfill({ json: { code: 0, data: { hosts, https_port: 19075 } } });
        if (p === '/cover.png') return route.fulfill({ body: pixel, contentType: 'image/png' });
        return route.fulfill({ json: { code: 0, data: {} } });
      });
      await page.goto(origin + '/live.html?host=b#room');
      await page.waitForFunction(() => document.getElementById('whoName').textContent === '陈知夏助理');
      if (width === 375) {
        await page.click('#camera');
        assert.ok(await page.isVisible('#camNotice'));
        assert.equal(await page.getAttribute('#camNotice a', 'href'), 'https://192.168.1.21:19075/live.html?host=b#room');
        assert.deepEqual(errors, []);
        console.log('PASS mobile HTTP shows a camera notice and preserves the room in its HTTPS link');
        await page.close();
        continue;
      }
      const name = () => page.$eval('#whoName', (b) => ({ shown: b.clientWidth, needs: b.scrollWidth, title: b.title }));
      assert.equal((await name()).title, '陈知夏助理', 'the whole name on hover');
      let n = await name();
      assert.ok(n.shown >= n.needs, `before the chat at ${width}px: ${JSON.stringify(n)}`);
      await page.evaluate(() => setState('live'));
      n = await name();
      assert.ok(n.shown >= n.needs, `in the chat at ${width}px: ${JSON.stringify(n)}`);
      assert.equal(await page.isVisible('#openHosts span'), false, 'switching hosts is an icon while chatting');
      assert.equal(await page.getAttribute('#openHosts', 'title'), '选择主播');
      assert.deepEqual(errors, []);
      console.log(`PASS a five-character host name is shown whole at ${width}px, before and in a chat`);
      await page.close();
    }
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
