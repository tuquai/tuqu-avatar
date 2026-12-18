// The settings page shows the VoxCPM address the speech goes to: empty with the default as its placeholder, a typed
// address saved by itself, and emptied back to the default. Each check prints PASS.
// Usage: node tests/web/voxcpm-url.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19049';
const DEFAULT = 'http://127.0.0.1:18808';

function settings(url) {  // the least /api/settings the page renders from
  return {
    keys: { tuqu: { set: false, masked: '', from: '' } }, providers: {}, base_urls: {},
    tuqu: { signup_url: 'https://tuqu.example/signup', keys_url: 'https://tuqu.example/keys' },
    role_groups: {}, roles: {}, role_names: {}, role_hints: {}, thinking_roles: [], needs: {}, not_for: {},
    block_words: [], block_words_env: [],
    voxcpm_url: url, voxcpm_url_default: DEFAULT,
  };
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const errors = [], posts = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await page.route(base + '/**', async (route) => {
      const url = new URL(route.request().url());
      if (['/settings.html', '/nav.js', '/llm.js'].includes(url.pathname)) {
        return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
      }
      if (url.pathname === '/api/settings' && route.request().method() === 'POST') {
        const body = route.request().postDataJSON();
        posts.push(body);
        return route.fulfill({ json: { code: 0, data: settings(body.voxcpm_url.replace(/\/+$/, '')) } });
      }
      if (url.pathname === '/api/settings') return route.fulfill({ json: { code: 0, data: settings('') } });
      return route.fulfill({ status: 404 });
    });
    await page.goto(base + '/settings.html');
    const box = page.getByRole('textbox', { name: '服务地址' });
    await box.waitFor();
    await page.waitForFunction(() => document.getElementById('voxcpmUrl').placeholder !== '');
    assert.equal(await box.inputValue(), '');
    assert.equal(await box.getAttribute('placeholder'), DEFAULT);
    assert.match(await page.locator('#voxcpmHint').textContent(), /留空时用默认地址 http:\/\/127\.0\.0\.1:18808/);
    console.log('PASS empty, with the default address shown');

    await box.fill(' http://192.168.1.30:18808/ ');
    await box.blur();  // saved as the focus leaves it, no button
    await page.getByText('已保存').waitFor();
    assert.equal(posts.at(-1).voxcpm_url, 'http://192.168.1.30:18808/');
    assert.equal(await box.inputValue(), 'http://192.168.1.30:18808');
    assert.match(await page.locator('#voxcpmHint').textContent(), /正在用这里填的地址/);
    console.log('PASS a typed address is saved and shown back');

    await box.fill('');
    await box.blur();
    await page.waitForFunction(() => /留空时/.test(document.getElementById('voxcpmHint').textContent));
    assert.equal(posts.at(-1).voxcpm_url, '');
    console.log('PASS emptied, it goes back to the default');
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
