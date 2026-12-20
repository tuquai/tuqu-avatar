// Live interaction on the stream page (05 弹幕与礼物): it finds the avatar in OBS by the server's
// pairing id, with no pairing step, and answers each comment source through it with that avatar's
// persona and voice. The preview page no longer pairs. Then the clean OBS source. Each check prints PASS.
// Usage: node tests/web/obs.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19063';
const PAIR = 'abf30898bcf5ceca149c92d7cf5998d7';

const status = {
  avatars: ['su', 'lu'], default_avatar: 'su',
  avatar_moods: {}, avatar_actions: { su: ['wave'] }, action_labels: { wave: '挥手' }, custom_actions: {},
  avatar_effects: {}, mood_labels: {}, default_engine: 'voxcpm2',
  avatar_personas: { su: { name: '苏苏', system_prompt: '你是苏苏', voice_id: 'v-su' }, lu: { name: '露娜', system_prompt: '你是露娜', voice_id: 'v-lu' } },
  engines: { voxcpm2: { label: 'VoxCPM', ok: true, voices: [] } },
  llm: { system_prompt: '' }, llm_routes: {}, ai_roles: [],
};

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const context = await browser.newContext();
    const page = await context.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    let sessions = [];
    let finishSpeech;
    const calls = [];
    await context.route(base + '/**', async (route) => {
      const url = new URL(route.request().url());
      const p = url.pathname;
      if (/^\/[a-z0-9-]+\.(html|m?js|css)$/.test(p)) return route.fulfill({ path: path.join(web, p.slice(1)) });
      if (p === '/api/console/status') return route.fulfill({ json: { code: 0, data: status } });
      if (p === '/api/console/obs/pair') return route.fulfill({ json: { code: 0, data: { pair: PAIR } } });
      if (p === '/api/admin/sessions') return route.fulfill({ json: { code: 0, data: { sessions } } });
      if (p === '/api/console/gift-show') return route.fulfill({ json: { code: 0, data: { choices: [], show: null } } });
      if (p === '/api/console/live-event') {
        calls.push(route.request().postDataJSON());
        const { event } = route.request().postDataJSON();
        if (event.platform === 'x') {
          sessions[1].speaking = true;
          await new Promise(resolve => { finishSpeech = resolve; });
          sessions[1].speaking = false;
        }
        const first = event.kind === 'chat' && event.text.endsWith('？') ? '小雨这个问题我查一下。' : null;
        return route.fulfill({ json: { code: 0, data: { result: 'spoken', text: '示例回复', first } } });
      }
      if (['/api/console/roles', '/api/console/live_hosts', '/api/console/phrases', '/api/settings', '/api/llm/asks'].includes(p)) {
        const data = { '/api/console/roles': { roles: [] }, '/api/console/live_hosts': { hosts: [], https_port: 0 },
          '/api/console/phrases': { lines: [], max: 20, fillers: [] } }[p] || {};
        return route.fulfill({ json: { code: 0, data } });
      }
      return route.fulfill({ status: 404 });
    });
    page.setDefaultTimeout(8000);
    await page.addInitScript(() => {
      window.sources = [];
      window.EventSource = class {
        constructor(url) { this.url = url; sources.push(this); setTimeout(() => this.onopen?.(), 0); }
        close() { this.closed = true; }
      };
    });
    let ws;
    await page.routeWebSocket('ws://localhost:21213/', (peer) => { ws = peer; });
    await page.routeWebSocket(/:4455/, (peer) => peer.close());

    // The preview page has no pairing left, only a pointer to the stream page.
    await page.goto(base + '/console.html');
    assert.equal(await page.locator('#pairObs, #obsPanel, #liveStart').count(), 0);
    assert.equal(await page.getAttribute('a[href="/stream.html"][target="lt-stream"]', 'href'), '/stream.html');
    console.log('PASS the preview page no longer pairs OBS and points to the stream page');

    await page.goto(base + '/stream.html', { waitUntil: 'domcontentloaded' });
    await page.waitForFunction(() => /还没找到 OBS 里的主播/.test(document.getElementById('liveState').textContent));
    assert.ok(await page.isDisabled('#liveStart'), 'nothing to answer through yet');
    assert.ok(await page.isDisabled('#liveTest'));
    sessions = [{ avatar_id: 'lu', sessionid: 'viewer' }, { avatar_id: 'lu', sessionid: 'first', obs_pair: PAIR }];
    await page.waitForFunction(() => /OBS 里是 露娜/.test(document.getElementById('liveState').textContent));
    assert.ok(!(await page.isDisabled('#liveStart')));
    console.log('PASS it finds the avatar in OBS by the pairing id, with no pairing step');

    sessions[1].sessionid = 'second';
    await page.waitForTimeout(2500);
    await page.click('#liveStart');
    assert.equal(await page.isChecked('#liveSearch'), false);
    await page.check('#liveSearch');
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('已连接'));
    const performed = page.waitForResponse('**/api/console/live-event');
    ws.send(JSON.stringify({ event: 'chat', data: { nickname: '小雨', comment: '你爱听海吗？', msgId: 'c' } }));
    const gift = { giftType: 1, giftName: '星星', nickname: '小雨', msgId: 'g', repeatCount: 3 };
    for (const repeatEnd of [false, true, true]) ws.send(JSON.stringify({ event: 'gift', data: { ...gift, repeatEnd } }));
    await performed;
    assert.equal(calls[0].event.kind, 'gift');
    assert.equal(calls[0].event.count, 3);
    assert.equal(calls[0].sessionid, 'second', 'follows the source reconnecting');
    assert.equal(calls[0].pair, PAIR);
    assert.equal(calls[0].perform, true);
    assert.equal(calls[0].persona, '你是露娜', "the OBS avatar's persona, not the avatar picked above");
    assert.deepEqual(calls[0].tts, { voice_id: 'v-lu' });
    await page.waitForFunction(() => document.querySelector('#liveLast').textContent.includes('你爱听海吗？ → 小雨这个问题我查一下。 示例回复'), null, { timeout: 10000 });
    assert.deepEqual(calls.map((c) => c.web_search), [false, true]);
    await page.click('#liveStart');
    assert.equal(await page.textContent('#liveState'), '互动已关闭');
    console.log('PASS TikFinity: one gift per streak with a show, then chat, through the OBS avatar');

    const until = async (ok) => {
      for (let i = 0; !ok() && i < 100; i++) await page.waitForTimeout(100);
      assert.ok(ok());
    };
    const nextCall = async (count) => {
      await until(() => calls.length >= count);
      assert.equal(calls.length, count);
      return calls.at(-1).event;
    };
    const pick = (kind) => page.click(`input[name="src"][value="${kind}"] >> xpath=..`);
    let irc;
    const sent = [];
    await page.routeWebSocket('wss://irc-ws.chat.twitch.tv/', (peer) => {
      irc = peer;
      peer.onMessage((line) => sent.push(String(line)));
    });
    await pick('twitch');
    await page.fill('#twitchChannel', 'https://www.twitch.tv/Some_Chan');
    await page.click('#liveStart');
    await until(() => sent.includes('JOIN #some_chan'));
    assert.ok(sent.some((l) => /^NICK justinfan\d+$/.test(l)), 'anonymous read-only login');
    irc.send('@room-id=1 :tmi.twitch.tv ROOMSTATE #some_chan\r\nPING :tmi.twitch.tv');
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('已连接 Twitch #some_chan'));
    await until(() => sent.includes('PONG :tmi.twitch.tv'));
    const line = '@display-name=Ann;id=t1;user-id=7 :ann!ann@ann.tmi.twitch.tv PRIVMSG #some_chan :';
    irc.send(line + '!dice\r\n' + line.replace('t1', 't2') + 'how are you?');
    let event = await nextCall(3);
    assert.deepEqual([event.platform, event.name, event.text], ['twitch', 'Ann', 'how are you?'], 'bot command skipped');

    // Changing the source while on stops interaction rather than reading two places.
    await pick('local');
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('弹幕来源改了'));
    assert.equal(await page.textContent('#liveStart'), '开启互动');
    await page.click('#liveStart');
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('/api/live/events'));
    await page.evaluate(() => sources.find((s) => s.url === '/api/console/live-events' && !s.closed)
      .onmessage({ data: JSON.stringify({ kind: 'gift', name: '阿蓝', sender: 'u1', id: 'd1', gift: '小心心', count: 9, platform: 'douyin' }) }));
    event = await nextCall(4);
    assert.deepEqual([event.platform, event.gift, event.count], ['douyin', '小心心', 9]);
    await page.click('#liveStart');
    assert.ok(await page.evaluate(() => sources.filter((s) => s.url === '/api/console/live-events').every((s) => s.closed)));

    let ssn;
    await page.routeWebSocket('wss://io.socialstream.ninja/join/AbC123x/4', (peer) => { ssn = peer; });
    await pick('ssn');
    await page.fill('#ssnSession', 'AbC123x');
    // A background tab can receive socket messages while interval callbacks are suspended.
    await page.evaluate(() => {
      window.originalInterval = window.setInterval;
      window.setInterval = () => 0;
    });
    await page.click('#liveStart');
    await page.evaluate(() => { window.setInterval = window.originalInterval; });
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('已连接 Social Stream Ninja'));
    assert.match(await page.textContent('#liveState'), /等待.*新消息/);
    ssn.send(JSON.stringify({ chatname: 'Test', chatmessage: 'sample', type: 'youtube', meta: { testMessage: true } }));
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('收到测试消息'));
    assert.equal(calls.length, 4, 'SSN test packets check the connection without speaking on stream');
    await page.uncheck('#liveReply');
    ssn.send(JSON.stringify({ chatname: 'X viewer', chatmessage: 'hello', type: 'x', id: 75 }));
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('X 1 条'));
    assert.match(await page.textContent('#liveState'), /自动回弹幕已关闭/);
    assert.match(await page.textContent('#liveState'), /X.*1 条/);
    await page.check('#liveReply');
    ssn.send(JSON.stringify({ chatname: 'X viewer', chatmessage: '新消息', type: 'x', id: 76 }));
    await page.waitForFunction(() => document.querySelector('#liveTiming').textContent.includes('检测到发声'));
    finishSpeech();
    await page.waitForFunction(() => document.querySelector('#liveLast').textContent.includes('新消息 →'));
    event = await nextCall(5);
    assert.deepEqual([event.platform, event.text], ['x', '新消息']);
    assert.match(await page.textContent('#liveState'), /X.*2 条/);
    assert.match(await page.textContent('#liveTiming'), /排队.*秒.*回复.*秒/);
    await ssn.close();
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('重连 1 次'), null, { timeout: 3000 });
    assert.match(await page.textContent('#liveState'), /X 2 条/);
    await page.evaluate(() => {
      const now = Date.now;
      Date.now = () => now() + 90000;
    });
    ssn.send(JSON.stringify({ chatname: 'X viewer', chatmessage: '新消息', type: 'x', id: 177 }));
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('X 3 条'));
    assert.match(await page.textContent('#liveState'), /已忽略重复弹幕 1 条/);
    assert.equal(calls.length, 5, 'a delayed replay after reconnect must not make a second request');
    ssn.send(JSON.stringify({ chatname: 'Mia', chatmessage: 'hello <b>there</b>', type: 'youtube', id: 77, userid: 'm' }));
    event = await nextCall(6);
    assert.deepEqual([event.platform, event.text], ['youtube', 'hello there']);
    const other = await context.newPage();
    let otherSsn;
    await other.routeWebSocket('wss://io.socialstream.ninja/join/AbC123x/4', peer => { otherSsn = peer; });
    await other.goto(base + '/stream.html');
    await other.click('#liveStart');
    await other.waitForFunction(() => document.querySelector('#liveState').textContent.includes('已连接 Social Stream Ninja'));
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('另一个标签页'), null, { timeout: 2000 });
    assert.equal(await page.textContent('#liveStart'), '开启互动');
    otherSsn.send(JSON.stringify({ chatname: 'Mia', chatmessage: 'next', type: 'youtube', id: 78 }));
    assert.equal((await nextCall(7)).text, 'next');
    await other.close();
    console.log('PASS the newly enabled tab takes over interaction from the previous tab');
    await page.fill('#ssnSession', '');
    await page.waitForFunction(() => document.getElementById('liveStart').disabled, null, { timeout: 3000 });
    console.log('PASS Twitch chat (anonymous), the local endpoint and Social Stream Ninja feed the same answers');

    sessions = [];
    await page.waitForFunction(() => /还没找到 OBS 里的主播/.test(document.getElementById('liveState').textContent));
    assert.ok(await page.isDisabled('#liveTest'));
    console.log('PASS without the avatar in OBS it waits and says why');

    await page.route('**/api/console/obs/offer', (r) => r.fulfill({ status: 503, json: { msg: 'PRIVATE' } }));
    const offer = page.waitForRequest('**/api/console/obs/offer');
    const url = new URL(base + '/obs.html?' + new URLSearchParams({ avatar: 'su', aspect: '9:16', fit: 'cover', clean: '1', pair: PAIR }));
    await page.goto(url.href, { waitUntil: 'domcontentloaded' });
    const body = (await offer).postDataJSON();
    assert.equal(body.obs_pair, PAIR);
    assert.equal(body.aspect, '9:16');
    assert.equal(body.fit, 'cover');
    await page.waitForFunction(() => document.querySelector('#sid').textContent.includes('重连'));
    assert.doesNotMatch(await page.innerText('body'), /PRIVATE|session|控制台/);
    assert.deepEqual(errors, []);
    console.log('PASS vertical clean source and safe reconnect screen');
  } finally { await browser.close(); }
})().catch((err) => { console.error(err); process.exitCode = 1; });
