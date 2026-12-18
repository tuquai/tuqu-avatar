// The settings page's Cloudflare token (自助公网直播): saved like the other keys, checked against
// Cloudflare, and the guide it links to renders. Each check prints PASS.
// Usage: node tests/web/cloudflare-token.browser.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const docs = path.resolve(__dirname, '../../docs');
const base = 'http://localhost:19065';

function settings(cloudflare) {  // the least /api/settings the page renders from
  return {
    keys: { tuqu: { set: false, masked: '', from: '' }, cloudflare }, providers: {}, base_urls: {},
    tuqu: { signup_url: 'https://tuqu.example/signup', keys_url: 'https://tuqu.example/keys' },
    role_groups: {}, roles: {}, role_names: {}, role_hints: {}, thinking_roles: [], needs: {}, not_for: {},
    block_words: [], block_words_env: [], voxcpm_url: '', voxcpm_url_default: 'http://127.0.0.1:18808',
  };
}
const unset = { set: false, masked: '', from: '' };
const saved = { set: true, masked: 'cfut…wxyz', from: 'settings' };

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const errors = [], posts = [];
    let check = { ok: true, zones: [{ id: 'z1', name: 'example.com' }, { id: 'z2', name: 'show.cn' }], problems: [] };
    page.on('pageerror', (e) => errors.push(e.message));
    await page.route(base + '/**', async (route) => {
      const url = new URL(route.request().url());
      if (['/settings.html', '/nav.js', '/llm.js', '/guide.html', '/markdown.mjs'].includes(url.pathname)) {
        return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
      }
      if (url.pathname === '/docs/cloudflare-tunnel.md') {
        return route.fulfill({ body: fs.readFileSync(path.join(docs, 'cloudflare-tunnel.md')), contentType: 'text/markdown; charset=utf-8' });
      }
      if (url.pathname === '/api/settings' && route.request().method() === 'POST') {
        posts.push(route.request().postDataJSON());
        return route.fulfill({ json: { code: 0, data: settings(saved) } });
      }
      if (url.pathname === '/api/settings') return route.fulfill({ json: { code: 0, data: settings(unset) } });
      if (url.pathname === '/api/settings/cloudflare/check') return route.fulfill({ json: { code: 0, data: check } });
      return route.fulfill({ status: 404 });
    });
    await page.goto(base + '/settings.html');
    await page.waitForFunction(() => document.getElementById('state-cloudflare').textContent === '未设置');
    const guide = await page.getAttribute('a[href*="cloudflare-tunnel"]', 'href');
    assert.equal(guide, '/guide.html?doc=cloudflare-tunnel');
    assert.match(await page.textContent('#h-cf + .lead'), /Account → Cloudflare Tunnel → Edit.*Zone → DNS → Edit.*Zone → Zone → Read/s);
    console.log('PASS the section names the three permissions and links the guide');

    await page.fill('#key-cloudflare', 'cfut_secret_token');
    await page.click('#cfCheck');
    await page.waitForFunction(() => /token 可用/.test(document.getElementById('cfResult').textContent));
    assert.ok(posts.some((p) => p.keys.cloudflare === 'cfut_secret_token'));
    assert.match(await page.textContent('#cfResult'), /example\.com、show\.cn/);
    assert.equal(await page.textContent('#state-cloudflare'), 'cfut…wxyz');
    assert.equal(await page.inputValue('#key-cloudflare'), '');
    console.log('PASS a typed token is saved, checked, and its domains listed');

    check = { ok: false, zones: [], problems: ['token 缺少 Zone → Zone → Read 权限，列不出你的域名'] };
    await page.click('#cfCheck');
    await page.waitForFunction(() => /Zone → Zone → Read/.test(document.getElementById('cfResult').textContent));
    console.log('PASS a missing permission is shown as Cloudflare named it');

    await page.goto(base + guide);
    await page.waitForFunction(() => document.getElementById('title').textContent.includes('Cloudflare API token'));
    assert.ok(await page.locator('#doc table').count() >= 2);
    assert.match(await page.textContent('#doc'), /Create token/);
    console.log('PASS the guide renders with its tables and steps');
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
