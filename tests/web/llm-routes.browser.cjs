// Which way each model job goes, on the owner's pages (web/llm.js, docs/plan-llm-routing.md stage 4):
// the settings page lists every job's way for each setup (only the API, only Pi, both, neither); a job
// with no way says what to set up, with a link, before it starts; and the owner's yes or no before a job
// moves from Pi to the paid API is sent to the server. Every request is mocked. Each check prints PASS.
// Usage: node tests/web/llm-routes.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19061';

const PI = 'Pi（OpenAI 订阅 · gpt-6.1-terra）';
const API = 'API（OpenAI · gpt-5）';
const NOTHING = '还没有设置大模型。请在设置页选择 Pi 接管，或者填写 API key：/settings.html#h-host-mode、/settings.html#h-keys';
const JOBS = { host_chat: ['主播回复', true], read_script: ['照稿编排', false], role_archive: ['角色档案', false], vision: ['看画面', true] };

// what /api/llm/routes says for each setup (the server's side is tested in tests/llm_run.rs)
function routesFor(setup) {
  const out = {};
  for (const [key, [label, live]] of Object.entries(JOBS)) {
    const ways = { api: [API], pi: [PI], both: [PI, API], pi_out: [API], neither: [] }[setup];
    out[key] = {
      label, ready: ways.length > 0, via: ways[0] ? (ways[0] === PI ? 'pi' : 'api') : null,
      way: ways[0] ?? null, vision: true, backup: ways[1] ?? null,
      asks: !live && ((ways[0] === PI && ways[1] === API) || setup === 'pi_out'),
      problem: ways.length ? null : `${label}用不了：${NOTHING}`,
    };
  }
  return Object.fromEntries(Object.entries(out).reverse());  // the server's JSON is in no set order
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    const server = { setup: 'api', asks: [], answers: [], made: 0 };

    await page.route(base + '/**', async (route) => {
      const url = new URL(route.request().url());
      const method = route.request().method();
      if (['/settings.html', '/roles.html', '/nav.js', '/llm.js'].includes(url.pathname)) {
        return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
      }
      if (url.pathname === '/api/llm/routes') return route.fulfill({ json: { code: 0, data: { routes: routesFor(server.setup) } } });
      if (url.pathname === '/api/llm/asks') return route.fulfill({ json: { code: 0, data: { asks: server.asks } } });
      const answer = url.pathname.match(/^\/api\/llm\/asks\/(\d+)$/);
      if (answer && method === 'POST') {
        server.answers.push({ id: +answer[1], ...route.request().postDataJSON() });
        server.asks = server.asks.filter((a) => a.id !== +answer[1]);
        return route.fulfill({ json: { code: 0, data: { answered: +answer[1] } } });
      }
      if (url.pathname === '/api/settings') {
        return route.fulfill({ json: { code: 0, data: {
          host_mode: 'api', pi: { provider: 'openai-codex', model: 'gpt-6.1-terra', tools: {} }, keys: {}, base_urls: {},
          role_groups: {}, roles: {}, providers: [], role_names: {}, block_words: [], video_quality: 'high',
        } } });
      }
      if (url.pathname === '/api/roles') return route.fulfill({ json: { code: 0, data: { roles: [] } } });
      if (url.pathname === '/api/roles/job') return route.fulfill({ json: { code: 0, data: { job: {} } } });
      if (url.pathname === '/api/roles/make') { server.made += 1; return route.fulfill({ json: { code: 0, data: {} } }); }
      return route.fulfill({ status: 404 });
    });

    // ── the settings page: every setup ──
    for (const setup of ['api', 'pi', 'both', 'pi_out', 'neither']) {
      server.setup = setup;
      await page.goto(base + '/settings.html');
      await page.waitForFunction(() => document.querySelectorAll('#routes tr td .pill').length === 4);
      const rows = await page.$$eval('#routes tr', (trs) => trs.map((tr) => [...tr.cells].map((td) => td.textContent.trim())));
      const script = rows.find((r) => r[0] === '照稿编排');
      if (setup === 'neither') {
        assert.equal(script[1], '用不了');
        assert.match(script[2], /^还没有设置大模型/);
        const links = await page.$$eval('#routes a', (as) => as.map((a) => a.getAttribute('href')));
        assert.ok(links.includes('/settings.html#h-keys') && links.includes('/settings.html#h-host-mode'), String(links));
      } else if (setup === 'pi_out') {  // Pi takes over but is logged out
        assert.equal(script[2], `${API}（Pi 现在用不了，先问你）`);
        assert.equal(rows.find((r) => r[0] === '主播回复')[2], API, 'a live job goes on without asking');
      } else {
        assert.equal(script[1], '能用');
        assert.equal(script[2], setup === 'api' ? API : PI);
        assert.equal(script[3], setup === 'both' ? `${API}（先问你）` : '—');
      }
      if (setup === 'both') {
        assert.equal(rows.find((r) => r[0] === '看画面')[3], `${API}（自动）`, 'a live job falls back without asking');
        assert.equal(rows.find((r) => r[0] === '主播回复')[3], `${API}（自动）`);
      }
      assert.ok(!(await page.textContent('#routes')).includes('/settings.html'), 'links, not their addresses');
      assert.deepEqual(rows.map((r) => r[0]), ['主播回复', '照稿编排', '角色档案', '看画面'], 'in the jobs\' order');
      console.log(`PASS settings lists each job's way with ${setup}`);
    }

    // ── a job with no way says what to set up before it starts ──
    server.setup = 'neither';
    await page.goto(base + '/roles.html');
    await page.fill('#work', '红楼梦'); await page.fill('#role', '林黛玉'); await page.fill('#moment', '进贾府');
    await page.click('#makeForm [type=submit]');
    await page.waitForFunction(() => document.querySelector('#makeMsg a'));
    assert.match(await page.textContent('#makeMsg'), /还没有设置大模型/);
    assert.equal(server.made, 0, 'nothing is started without a way');
    console.log('PASS a role archive with no model says where to set one up, and does not start');

    // ── the owner's yes or no ──
    server.setup = 'both';
    server.asks = [{ id: 7, job: '照稿编排', reason: `照稿编排没做成：\n- ${PI}：额度用完了。\n去设置：/settings.html#h-host-mode`, since: 0 }];
    await page.waitForSelector('dialog.llm-ask[open]', { timeout: 8000 });
    assert.match(await page.textContent('dialog.llm-ask h2'), /照稿编排：改用 API 吗？/);
    assert.equal(await page.getAttribute('dialog.llm-ask p a', 'href'), '/settings.html#h-host-mode');
    await page.keyboard.press('Escape');
    assert.ok(await page.$('dialog.llm-ask[open]'), 'Esc does not answer for the owner');
    await page.click('dialog.llm-ask button.yes');
    await page.waitForFunction(() => !document.querySelector('dialog.llm-ask'));
    assert.deepEqual(server.answers, [{ id: 7, use_api: true }]);
    console.log('PASS the owner is asked before the API is used, and the yes reaches the server');

    server.asks = [{ id: 8, job: '角色档案', reason: '角色档案没做成：…', since: 0 }];
    await page.waitForSelector('dialog.llm-ask[open]', { timeout: 8000 });
    server.asks = [];  // answered in another tab
    await page.waitForFunction(() => !document.querySelector('dialog.llm-ask'), null, { timeout: 8000 });
    assert.equal(server.answers.length, 1);
    console.log('PASS a question answered elsewhere closes here without an answer');

    server.asks = [{ id: 9, job: '照稿编排', reason: '照稿编排没做成：…', since: 0 }];
    await page.waitForSelector('dialog.llm-ask[open]', { timeout: 8000 });
    await page.click('dialog.llm-ask button.no');
    await page.waitForFunction(() => !document.querySelector('dialog.llm-ask'));
    assert.deepEqual(server.answers[1], { id: 9, use_api: false });
    console.log('PASS a no reaches the server too');

    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
