// Run with node tests/web/link-owner.browser.cjs. No real credentials or voice requests.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');
const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19077';
const status = {
  avatars: ['moon'], default_avatar: 'moon', avatar_moods: {}, avatar_actions: {}, action_labels: {},
  custom_actions: {}, avatar_effects: {}, avatar_personas: {}, mood_labels: {}, default_engine: 'voxcpm2',
  engines: { voxcpm2: { label: 'VoxCPM', ok: true, voices: [] } }, llm: { system_prompt: '明月' }, llm_routes: {}, ai_roles: [],
};
(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
    const errors = [], chats = [];
    let published, exit, fail = false;
    page.setDefaultTimeout(5000);
    page.on('pageerror', e => errors.push(e.message));
    await page.route(base + '/**', route => {
      const req = route.request(), u = new URL(req.url()), p = u.pathname;
      assert(!req.url().includes('grant-secret'));
      if (/\.(html|m?js)$/.test(p)) return route.fulfill({ path: path.join(web, p) });
      const ok = data => route.fulfill({ json: { code: 0, data } });
      if (p === '/api/console/status') return ok(status);
      if (p === '/api/console/live_hosts') {
        if (req.method() === 'POST') {
          published = { id: 'test', ...req.postDataJSON() };
          return ok({ host: { name: published.name } });
        }
        return ok({ hosts: published ? [published] : [], can_manage_owner: true });
      }
      if (p === '/api/live/hosts') return ok({ hosts: [{ id: 'test', name: '明月', cover: '/cover' }] });
      if (p === '/api/live/voice') return ok({ text: '', owner_mode: true, owner_token: 'grant-secret' });
      if (p === '/api/live/chat') {
        chats.push(req.headers()['x-link-owner']);
        if (fail) return route.fulfill({ json: { code: -403, msg: '已失效' } });
      }
      if (p === '/api/live/owner/exit') exit = req.headers()['x-link-owner'];
      return ok({ roles: [], lines: [], fillers: [] });
    });
    await page.goto(base + '/console.html');
    await page.waitForSelector('#linkOwnerMode:enabled');
    assert.equal(await page.isChecked('#linkOwnerMode'), false);
    await page.check('#linkOwnerMode');
    assert.equal(await page.getAttribute('#linkOwnerCode', 'type'), 'text');
    await page.fill('#linkOwnerCode', '春天细雨');
    await page.click('#btnPublish');
    await page.waitForSelector('#linkList input');
    assert.equal(published.owner_code, '春天细雨');
    assert.equal(published.owner_mode, true);
    assert.equal(await page.inputValue('#linkList input'), base + '/live.html?host=test');
    await page.reload();
    await page.waitForFunction(() => document.getElementById('linkOwnerCode').value === '春天细雨');
    await page.goto(base + '/live.html?host=test');
    await page.waitForFunction(() => current !== null);
    await page.evaluate(() => { sessionid = 'sid'; setState('live'); });
    const sendText = () => page.evaluate(() => send('你好', Promise.resolve(null)));
    const talk = () => page.evaluate(() => upload(new Blob(['audio']), sessionid, Promise.resolve(null)));
    await sendText();
    assert.equal(chats.at(-1), undefined);
    await talk();
    assert(await page.isVisible('#exitOwner'));
    assert.equal(await page.evaluate(() => viewerReply), null);
    await sendText();
    assert.equal(chats.at(-1), 'grant-secret');
    await page.click('#exitOwner');
    await page.waitForSelector('#exitOwner', { state: 'hidden' });
    assert.equal(exit, 'grant-secret');
    await sendText();
    assert.equal(chats.at(-1), undefined);
    await talk();
    fail = true;
    await sendText();
    assert.equal(await page.isVisible('#exitOwner'), false);
    await talk();
    await page.evaluate(() => hangUp());
    assert.equal(await page.isVisible('#exitOwner'), false);
    // automatic conversation: the passphrase unlocks without being shown or sent as a message
    fail = false;
    await page.evaluate(() => { sessionid = 'sid2'; setState('live'); });
    const lines = () => page.$$eval('#messages li', (l) => l.length);
    const before = await lines(), sent = chats.length;
    await page.evaluate(async () => {
      autoVoice = { sid: sessionid, recognition: null, playback: { sample: () => 0, active: false },
        vad: { pause() {}, resume() {}, state: 'listening' } };
      await transcribeAutoVoice(autoVoice, new Blob(['audio']));
    });
    assert(await page.isVisible('#exitOwner'), 'auto voice unlocks');
    assert.equal(await lines(), before, 'the passphrase is not shown');
    assert.equal(chats.length, sent, 'and not sent as a message');
    // a message with a camera frame carries the token too
    await page.evaluate(() => send('看看这个', Promise.resolve(new Blob(['jpeg'], { type: 'image/jpeg' }))));
    assert.equal(chats.at(-1), 'grant-secret');
    await page.evaluate(() => { autoVoice = null; hangUp(); });
    assert.deepEqual(errors, []);
    console.log('PASS private console settings, link, voice unlock, authenticated chat, exit, revocation and disconnect');
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
