// The settings page shows the blocked words (one a line), saves what the operator types (by itself), and names the ones
// that come from .env (SPEECH_BLOCK_WORDS), which it cannot change. Each check prints PASS.
// Usage: node tests/web/block-words.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19048';

function settings(words, fromEnv = []) {  // the least /api/settings the page renders from
  return {
    keys: { tuqu: { set: false, masked: '', from: '' } }, providers: {}, base_urls: {},
    tuqu: { signup_url: 'https://tuqu.example/signup', keys_url: 'https://tuqu.example/keys' },
    role_groups: {}, roles: {}, role_names: {}, role_hints: {}, thinking_roles: [], needs: {}, not_for: {},
    block_words: words, block_words_env: fromEnv,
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
        return route.fulfill({ json: { code: 0, data: settings(body.block_words, ['广告']) } });
      }
      if (url.pathname === '/api/settings') return route.fulfill({ json: { code: 0, data: settings(['傻瓜', '竞品'], ['广告']) } });
      return route.fulfill({ status: 404 });
    });
    await page.goto(base + '/settings.html');
    const box = page.getByRole('textbox', { name: '屏蔽词' });
    await box.waitFor();
    await page.waitForFunction(() => document.getElementById('blockWords').value !== '');
    assert.equal(await box.inputValue(), '傻瓜\n竞品');
    console.log('PASS the saved words are shown one a line');

    assert.match(await page.locator('#blockEnv').textContent(), /广告/);
    console.log('PASS the words from .env are named');

    await box.fill('傻瓜\n  政治 \n\n笨蛋，白痴');
    await box.blur();  // saved as the focus leaves it, no button
    await page.getByText('已保存').waitFor();
    assert.deepEqual(posts.at(-1).block_words, ['傻瓜', '政治', '笨蛋', '白痴']);
    console.log('PASS what is typed is saved, a word a line or comma');

    assert.equal(await box.inputValue(), '傻瓜\n政治\n笨蛋\n白痴');
    console.log('PASS the saved list is shown back');
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
