// The stream page's 自助公网直播: closed until the rehearsal room and the Cloudflare token are ready
// (saying which is missing), then a subdomain + one of the token's domains starts it and shows the
// public link; Cloudflare's refusal is shown as it came. Each check prints PASS.
// Usage: node tests/web/public-live.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19066';
const ROOM = '0123456789abcdef0123456789abcdef';

function status(over = {}) {
  return {
    running: false, connected: false, hostname: null, url: null, last_error: null, log: [],
    token_set: true, cloudflared: true, room: { set_up: true, running: true, live: true }, idle_minutes: 10,
    ...over,
  };
}

async function open(browser, state) {
  const page = await browser.newPage();
  const errors = [], starts = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.route(base + '/**', (route) => {
    const p = new URL(route.request().url()).pathname;
    if (/^\/[a-z0-9-]+\.(html|m?js|css)$/.test(p)) return route.fulfill({ path: path.join(web, p.slice(1)) });
    if (p === '/api/stream/public') return route.fulfill({ json: { code: 0, data: state.status } });
    if (p === '/api/settings/cloudflare/check') return route.fulfill({ json: { code: 0, data: state.check } });
    if (p === '/api/stream/public/start') {
      starts.push(route.request().postDataJSON());
      return route.fulfill({ json: state.start });
    }
    if (p === '/api/stream/public/stop') {
      state.status = status();
      return route.fulfill({ json: { code: 0, data: state.status } });
    }
    if (p === '/api/stream/rehearsal') {
      return route.fulfill({ json: { code: 0, data: { server: 'rtmp://127.0.0.1:1935/live', key: 'k', viewer: `http://127.0.0.1:18250/r/${ROOM}/`, running: true, live: true, paired: true } } });
    }
    return route.fulfill({ status: 404 });
  });
  await page.goto(base + '/stream.html', { waitUntil: 'domcontentloaded' });
  return { page, errors, starts };
}

const zones = { ok: true, zones: [{ id: 'z1', name: 'example.com' }, { id: 'z2', name: 'show.cn' }], problems: [] };

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    {
      const { page, errors } = await open(browser, { status: status({ room: { set_up: false, running: false, live: false } }), check: zones });
      await page.waitForFunction(() => /本机试播还没有配置好/.test(document.getElementById('pubBlocked').textContent));
      assert.ok(await page.isDisabled('#pubStart'));
      assert.ok(await page.isDisabled('#pubSub'));
      assert.deepEqual(errors, []);
      await page.close();
      console.log('PASS without the rehearsal room it cannot start, and says so');
    }
    {
      const { page } = await open(browser, { status: status({ token_set: false }), check: zones });
      await page.waitForFunction(() => /Cloudflare API token/.test(document.getElementById('pubBlocked').textContent));
      assert.equal(await page.getAttribute('#pubBlocked a[href^="/guide.html"]', 'href'), '/guide.html?doc=cloudflare-tunnel');
      assert.ok(await page.isDisabled('#pubStart'));
      await page.close();
      console.log('PASS without a token it links the settings and the guide');
    }
    {
      const state = { status: status(), check: zones, start: { code: 0, data: status({ running: true, connected: true, hostname: 'live.show.cn', url: `https://live.show.cn/r/${ROOM}/` }) } };
      const { page, errors, starts } = await open(browser, state);
      await page.waitForFunction(() => document.querySelectorAll('#pubZone option').length === 2);
      assert.ok(await page.isDisabled('#pubStart'), 'no subdomain yet');
      await page.fill('#pubSub', 'Live-');
      assert.equal(await page.inputValue('#pubSub'), 'live-');
      assert.match(await page.textContent('#pubPreview'), /不能以连字符开头或结尾/);
      assert.ok(await page.isDisabled('#pubStart'));
      await page.fill('#pubSub', 'live');
      await page.selectOption('#pubZone', 'z2');
      assert.match(await page.textContent('#pubPreview'), /https:\/\/live\.show\.cn\//);
      state.status = state.start.data;
      await page.click('#pubStart');
      await page.waitForFunction(() => !document.getElementById('pubUrlRow').classList.contains('hidden'));
      assert.deepEqual(starts, [{ sub: 'live', zone: 'z2' }]);
      assert.equal(await page.inputValue('#pubUrl'), `https://live.show.cn/r/${ROOM}/`);
      assert.match(await page.textContent('#pubMsg'), /公网直播中/);
      assert.ok(await page.isVisible('#pubStop'));
      await page.click('#pubStop');
      await page.waitForFunction(() => document.getElementById('pubUrlRow').classList.contains('hidden'));
      assert.match(await page.textContent('#pubMsg'), /已停止/);
      assert.deepEqual(errors, []);
      await page.close();
      console.log('PASS a subdomain and a domain start it, show the public link, and stop it');
    }
    {
      const refusal = 'www.example.com 已经有一条 DNS 记录（A → 198.51.100.4），可能是你在用的网站。为了不覆盖它，请换一个二级域名';
      const { page } = await open(browser, { status: status(), check: zones, start: { code: -1, msg: refusal } });
      await page.waitForFunction(() => document.querySelectorAll('#pubZone option').length === 2);
      await page.fill('#pubSub', 'www');
      await page.click('#pubStart');
      await page.waitForFunction(() => document.getElementById('pubMsg').classList.contains('bad'));
      assert.equal(await page.textContent('#pubMsg'), refusal);
      assert.ok(!(await page.isDisabled('#pubStart')), 'can try another name');
      await page.close();
      console.log('PASS a refused name is explained and another can be tried');
    }
    {
      const { page } = await open(browser, { status: status({ last_error: 'OBS 断流超过 10 分钟，公网直播已自动关闭' }), check: zones });
      await page.waitForFunction(() => /断流/.test(document.getElementById('pubMsg').textContent));
      await page.close();
      console.log('PASS an automatic close says why');
    }
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
