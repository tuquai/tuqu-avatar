// The console's motion effect buttons: an avatar with effects
// built in shows one button each under 07 动作, usable once connected; an avatar without shows none.
// Every request is mocked; the page is not connected. Each check prints PASS.
// Usage: node tests/web/console-effects.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19063';

const status = {
  avatars: ['su', 'lu'], default_avatar: 'su',
  avatar_moods: {}, avatar_actions: { su: ['wave'] }, action_labels: { wave: '挥手' }, custom_actions: {},
  avatar_effects: { su: [{ key: 'fx_abcdef', name: '呆萌抬头' }] },
  avatar_personas: {}, mood_labels: {}, default_engine: 'voxcpm2',
  engines: { voxcpm2: { label: 'VoxCPM', ok: true, voices: [] } },
  llm: { system_prompt: '' }, llm_routes: {}, ai_roles: [],
};

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await page.route(base + '/**', async (route) => {
      const p = new URL(route.request().url()).pathname;
      if (p === '/console.html' || p.endsWith('.js')) return route.fulfill({ path: path.join(web, path.basename(p)) });
      if (p === '/api/console/status') return route.fulfill({ json: { code: 0, data: status } });
      const data = { '/api/console/roles': { roles: [] }, '/api/console/live_hosts': { hosts: [], https_port: 0 },
        '/api/console/phrases': { lines: [], max: 20, fillers: [] } }[p] || {};
      return route.fulfill({ json: { code: 0, data } });
    });
    await page.goto(base + '/console.html');
    await page.waitForFunction(() => document.querySelectorAll('#effects .chip').length > 0);
    assert.equal(await page.$eval('#effectsBox', (el) => el.hidden), false);
    assert.deepEqual(await page.$$eval('#effects .chip', (els) => els.map((e) => [e.textContent, e.disabled])), [['呆萌抬头', true]]);
    console.log('PASS an avatar\'s effects are buttons, waiting for a connection');

    await page.selectOption('#avatar', 'lu');
    await page.dispatchEvent('#avatar', 'change');
    await page.waitForFunction(() => document.getElementById('effectsBox').hidden);
    console.log('PASS an avatar without effects shows none');

    assert.equal(await page.getAttribute('nav [data-key="import"]', 'href'), '/import.html');
    for (const selector of ['nav [data-key="studio"]', '#studioLink']) {
      assert.equal(await page.getAttribute(selector, 'href'), 'https://tuqu.ai/avatar/studio',
        'local avatar identifiers must stay private when opening the studio');
    }
    assert.deepEqual(errors, []);
    console.log('PASS no page errors');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
