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
      if (p === '/console.html' || p.endsWith('.js') || p.endsWith('.css')) return route.fulfill({ path: path.join(web, path.basename(p)) });
      if (p === '/api/console/status') return route.fulfill({ json: { code: 0, data: status } });
      const data = { '/api/console/roles': { roles: [] }, '/api/console/live_hosts': { hosts: [], https_port: 0 },
        '/api/console/phrases': { lines: [], max: 20, fillers: [] } }[p] || {};
      return route.fulfill({ json: { code: 0, data } });
    });
    page.setDefaultTimeout(5000);
    const requests = [];
    let sessions = [{ avatar_id: 'su', sessionid: 'viewer' }];
    page.on('request', (r) => { if (r.method() === 'POST') requests.push(r); });
    await page.route('**/api/admin/sessions', (r) => r.fulfill({ json: { code: 0, data: { sessions } } }));
    await page.addInitScript(() => {
      window.sources = [];
      window.EventSource = class {
        constructor(url) { this.url = url; sources.push(this); setTimeout(() => this.onopen?.(), 0); }
        close() { this.closed = true; }
      };
    });
    let ws;
    await page.routeWebSocket('ws://localhost:21213/', (peer) => { ws = peer; });
    await page.goto(base + '/console.html');
    await page.click('#obsPanel summary');
    assert.equal(await page.locator('#obsPanel #rehearse, #obsPanel #obsLink, #obsPanel #tikShow, #obsPanel #tikStart').count(), 0,
      'setup lives on the stream page');
    assert.equal(await page.getAttribute('#obsPanel a[href="/stream.html"]', 'target'), 'lt-stream');
    for (const width of [390,1280]) {
      await page.setViewportSize({width,height:900});
      assert.ok(await page.locator('.toggles input').evaluateAll(boxes =>
        boxes.length === 3 && boxes.every(box => box.offsetWidth === 16 && box.parentNode.scrollWidth <= box.parentNode.clientWidth + 1)));
    }
    assert.equal(await page.textContent('#liveSource'), 'TikTok · TikFinity', 'TikFinity until the stream page picks another');
    console.log('PASS the live panel keeps only pairing and interaction switches, aligned at phone and desktop widths');
    requests.length = 0;
    await page.click('#pairObs');
    const pair = await page.evaluate(() => JSON.parse(localStorage.getItem('desk.obsPair')));
    assert.match(pair, /^[a-f0-9]{32}$/);
    // the stream page writes this same source into OBS
    const url = new URL(base + '/obs.html?' + new URLSearchParams({ avatar: 'su', aspect: '9:16', fit: 'cover', clean: '1', pair }));
    await page.waitForFunction(() => document.querySelector('#obsState').textContent.includes('等待'));
    assert.ok(await page.isDisabled('#btnSend'));
    sessions.push({ avatar_id: 'lu', sessionid: 'other', obs_pair: pair });
    await page.waitForFunction(() => document.querySelector('#obsState').textContent.includes('另一位主播'));
    sessions.pop();
    sessions.push({ avatar_id: 'su', sessionid: 'first', obs_pair: pair });
    await page.waitForFunction(() => !document.querySelector('#btnSend').disabled);
    await page.click('#effects button');
    assert.equal(requests.at(-1).postDataJSON().sessionid, 'first');
    sessions[1].sessionid = 'second';
    await page.waitForFunction(() => document.querySelector('#sid').textContent.includes('second'));
    const calls = [];
    await page.route('**/api/console/live-event', async (r) => {
      calls.push(r.request().postDataJSON());
      const { event } = r.request().postDataJSON();
      const first = event.kind === 'chat' && event.text.endsWith('？') ? '小雨这个问题我查一下。' : null;
      await r.fulfill({ json: { code:0, data:{result:'spoken',text:'示例回复',first} } });
    });
    await page.click('#liveStart');
    assert.equal(await page.isChecked('#liveSearch'), false);
    await page.check('#liveSearch');
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('已连接'));
    const performed = page.waitForResponse('**/api/console/live-event');
    ws.send(JSON.stringify({event:'chat',data:{nickname:'小雨',comment:'你爱听海吗？',msgId:'c'}}));
    const gift = {giftType:1,giftName:'星星',nickname:'小雨',msgId:'g',repeatCount:3};
    for (const repeatEnd of [false,true,true]) ws.send(JSON.stringify({event:'gift',data:{...gift, repeatEnd}}));
    await performed;
    assert.equal(calls[0].event.kind, 'gift');
    assert.equal(calls[0].event.count, 3);
    assert.equal(calls[0].sessionid, 'second');
    assert.equal(calls[0].pair, pair);
    assert.equal(calls[0].perform, true);
    await page.waitForFunction(() => document.querySelector('#liveLast').textContent.includes('你爱听海吗？ → 小雨这个问题我查一下。 示例回复'), null, {timeout:10000});
    assert.deepEqual(calls.map(c => c.web_search), [false, true]);
    assert.deepEqual(calls.map(c => c.event.kind), ['gift','chat']);
    await page.click('#liveStart');
    assert.equal(await page.textContent('#liveState'), '互动已关闭');
    console.log('PASS TikFinity socket, one gift with a server-side show per streak, then chat');

    // The stream page picks the source; the console follows it from localStorage.
    const pick = (source) => page.evaluate((value) => {
      localStorage.setItem('live.source', JSON.stringify(value));
      dispatchEvent(new StorageEvent('storage', { key: 'live.source' }));
    }, source);
    const until = async (ok) => {
      for (let i = 0; !ok() && i < 100; i++) await page.waitForTimeout(100);
      assert.ok(ok());
    };
    const nextCall = async (count) => {
      await until(() => calls.length >= count);
      assert.equal(calls.length, count);
      return calls.at(-1).event;
    };
    let irc;
    const sent = [];
    await page.routeWebSocket('wss://irc-ws.chat.twitch.tv/', (peer) => {
      irc = peer;
      peer.onMessage((line) => sent.push(String(line)));
    });
    await pick({ kind: 'twitch', channel: 'https://www.twitch.tv/Some_Chan' });
    assert.equal(await page.textContent('#liveSource'), 'Twitch 聊天 · #some_chan');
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
    await pick({ kind: 'local' });
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('弹幕来源改了'));
    assert.equal(await page.textContent('#liveStart'), '开启互动');
    assert.equal(await page.textContent('#liveSource'), '本机接口');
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
    await pick({ kind: 'ssn', session: 'AbC123x' });
    await page.click('#liveStart');
    await page.waitForFunction(() => document.querySelector('#liveState').textContent.includes('已连接 Social Stream Ninja'));
    ssn.send(JSON.stringify({ chatname: 'Mia', chatmessage: 'hello <b>there</b>', type: 'youtube', id: 77, userid: 'm' }));
    event = await nextCall(5);
    assert.deepEqual([event.platform, event.text], ['youtube', 'hello there']);
    await page.click('#liveStart');
    await pick({ kind: 'ssn' });
    assert.equal(await page.textContent('#liveSource'), '还没设置完整');
    assert.ok(await page.isDisabled('#liveStart'), 'no session ID, nothing to start');
    await pick({ kind: 'tikfinity' });
    console.log('PASS Twitch chat (anonymous), the local endpoint and Social Stream Ninja feed the same answers');
    await page.click('#pairObs');
    assert.ok(await page.isDisabled('#btnSend'));
    assert.deepEqual(requests.map((r) => new URL(r.url()).pathname), ['/api/console/effect', ...Array(5).fill('/api/console/live-event')]);
    console.log('PASS OBS-only pairing, control, reconnection, detach without ending the stream');

    await page.route('**/obs.html*', (r) => r.fulfill({ path: path.join(web, 'obs.html') }));
    await page.route('**/api/console/obs/offer', (r) => r.fulfill({ status: 503, json: { msg: 'PRIVATE' } }));
    const offer = page.waitForRequest('**/api/console/obs/offer');
    await page.goto(url.href, { waitUntil: 'domcontentloaded' });
    const body = (await offer).postDataJSON();
    assert.equal(body.obs_pair, pair);
    assert.equal(body.aspect, '9:16');
    assert.equal(body.fit, 'cover');
    await page.waitForFunction(() => document.querySelector('#sid').textContent.includes('重连'));
    assert.doesNotMatch(await page.innerText('body'), /PRIVATE|session|控制台/);
    assert.deepEqual(errors, []);
    console.log('PASS vertical clean source and safe reconnect screen');
  } finally { await browser.close(); }
})().catch((err) => { console.error(err); process.exitCode = 1; });
