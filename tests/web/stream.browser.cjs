// The stream page against a mock OBS (obs-websocket 5 over Playwright's routeWebSocket): password
// handshake, one-click scene setup, local rehearsal, a platform with a fixed server, a custom one,
// the canvas switching between vertical and landscape, and stream keys never stored by the page.
// Usage: node tests/web/stream.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { createHash } = require('node:crypto');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19061';
const PASSWORD = 'obs-pass-密码';
const sha = (s) => createHash('sha256').update(s).digest('base64');

// A small OBS: the state the page's requests change.
function mockObs() {
  const obs = {
    video: { baseWidth: 1920, baseHeight: 1080, outputWidth: 1920, outputHeight: 1080 },
    scenes: ['场景'], current: '场景', inputs: {}, items: {}, transforms: {},
    service: null, streaming: false, calls: [],
  };
  const handlers = {
    GetVersion: () => ({ obsVersion: '31.0.2', obsWebSocketVersion: '5.5.4' }),
    GetVideoSettings: () => ({ ...obs.video, fpsNumerator: 60, fpsDenominator: 1 }),
    GetProfileParameter: d => ({ parameterValue: d.parameterCategory === 'Output'
      ? { DelayEnable: 'true', DelaySec: '30' }[d.parameterName] : null }),
    SetVideoSettings: (d) => { if (obs.streaming) throw [500, 'output active']; Object.assign(obs.video, d); },
    GetStreamStatus: () => ({ outputActive: obs.streaming, outputReconnecting: false, outputDuration: 61000,
      outputBytes: 1000000, outputSkippedFrames: 0, outputTotalFrames: 1830 }),
    GetRecordStatus: () => ({ outputActive: false }),
    GetSceneList: () => ({ scenes: obs.scenes.map((sceneName) => ({ sceneName })) }),
    CreateScene: (d) => { obs.scenes.push(d.sceneName); },
    SetCurrentProgramScene: (d) => { obs.current = d.sceneName; },
    GetInputSettings: (d) => { if (!obs.inputs[d.inputName]) throw [600, 'No source was found']; return { inputSettings: obs.inputs[d.inputName] }; },
    CreateInput: (d) => { obs.inputs[d.inputName] = { kind: d.inputKind, ...d.inputSettings }; obs.items[d.inputName] = 7; return { sceneItemId: 7 }; },
    SetInputSettings: (d) => { Object.assign(obs.inputs[d.inputName], d.inputSettings); },
    GetSceneItemId: (d) => ({ sceneItemId: obs.items[d.sourceName] }),
    SetSceneItemTransform: (d) => { obs.transforms[d.sceneItemId] = d.sceneItemTransform; },
    SetStreamServiceSettings: (d) => { obs.service = d; },
    StartStream: () => { if (obs.streaming) throw [500, 'already active']; obs.streaming = true; },
    StopStream: () => { obs.streaming = false; },
  };
  obs.route = (ws) => {
    const salt = 'c2FsdA==', challenge = 'Y2hhbGxlbmdl';
    ws.send(JSON.stringify({ op: 0, d: { obsWebSocketVersion: '5.5.4', rpcVersion: 1, authentication: { salt, challenge } } }));
    ws.onMessage((raw) => {
      const msg = JSON.parse(raw);
      if (msg.op === 1) {
        if (msg.d.authentication !== sha(sha(PASSWORD + salt) + challenge)) { ws.close({ code: 4009, reason: 'Authentication failed.' }); return; }
        ws.send(JSON.stringify({ op: 2, d: { negotiatedRpcVersion: 1 } }));
      } else if (msg.op === 6) {
        const { requestType, requestId, requestData } = msg.d;
        obs.calls.push(requestType);
        let responseData, requestStatus = { result: true, code: 100 };
        try { responseData = handlers[requestType](requestData || {}); } catch (e) {
          requestStatus = Array.isArray(e) ? { result: false, code: e[0], comment: e[1] } : { result: false, code: 204, comment: String(e) };
        }
        ws.send(JSON.stringify({ op: 7, d: { requestType, requestId, requestStatus, responseData } }));
      }
    });
  };
  return obs;
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    const obs = mockObs();
    const shows = {};
    const posted = [];
    const voices = [{ id: 'v-mia', name: '米娅' }, { id: 'v-luna', name: '露娜' }];
    const hosts = {
      luna: { name: '露娜', voice_id: 'v-luna', voices: [voices[1]] },
      mia: { name: '米娅', voice_id: 'v-mia', voices: [voices[0]] },
      newHost: { name: '新主播', voice_id: null, voices: [] },
    };
    const savedVoices = [];
    let rejectVoice = false;
    await page.routeWebSocket(/:4455/, (ws) => obs.route(ws));
    await page.route(base + '/**', (route) => {
      const url = new URL(route.request().url());
      if (['/stream.html', '/nav.js', '/obs-ws.mjs', '/stream-platforms.mjs', '/gift-show.js', '/gift-show.css', '/live-events.js', '/live-console.js'].includes(url.pathname)) {
        return route.fulfill({ path: path.join(web, url.pathname.slice(1)), contentType: url.pathname.endsWith('.mjs') ? 'text/javascript' : undefined });
      }
      if (url.pathname === '/api/console/status') {
        return route.fulfill({ json: { code: 0, data: { avatars: Object.keys(hosts), default_avatar: 'luna',
          avatar_personas: hosts, engines: { voxcpm2: { ok: true, voices } } } } });
      }
      if (url.pathname === '/api/console/host-voice/use') {
        const body = route.request().postDataJSON();
        savedVoices.push(body);
        if (rejectVoice) return route.fulfill({ json: { code: -1, msg: '语音库里没有这个声音' } });
        hosts[body.avatar].voice_id = body.voice_id;
        return route.fulfill({ json: { code: 0, data: { ...body, voices: hosts[body.avatar].voices } } });
      }
      if (url.pathname === '/api/console/live-event') return route.fulfill({ json: { code: 0, data: { result: 'spoken', text: '谢谢' } } });
      if (url.pathname === '/api/console/gift-show') {
        const id = url.searchParams.get('avatar');
        if (route.request().method() === 'POST') shows[id] = route.request().postDataJSON();
        const choices = id === 'mia' ? [{ kind: '动作', key: 'wave', label: '挥手' }, { kind: '表情', key: 'happy', label: '开心' }]
          : [{ kind: '动作', key: 'heart', label: '比心' }];
        return route.fulfill({ json: { code: 0, data: { choices, show: shows[id] } } });
      }
      if (url.pathname === '/api/console/obs/pair') return route.fulfill({ json: { code: 0, data: { pair: 'c'.repeat(32) } } });
      if (url.pathname === '/api/admin/sessions') return route.fulfill({ json: { code: 0, data: {
        sessions: [{ avatar_id: 'luna', sessionid: 'obs', obs_pair: 'c'.repeat(32) }],
      } } });
      if (url.pathname === '/api/stream/rehearsal') {
        return route.fulfill({ json: { code: 0, data: { server: 'rtmp://192.168.1.9:1935/live', key: 'a'.repeat(32),
          viewer: 'http://192.168.1.9:18250/r/' + 'b'.repeat(32) + '/', running: true, live: false, paired: false } } });
      }
      if (url.pathname === '/api/live/events') {
        posted.push(route.request().postDataJSON());
        return route.fulfill({ json: { code: 0, data: { accepted: 1, listening: false } } });
      }
      return route.fulfill({ status: 404 });
    });

    await page.goto(base + '/stream.html');
    await page.waitForFunction(() => document.getElementById('avatar').value === 'luna');
    assert.equal(await page.locator('#btnSetup').isDisabled(), true, 'setup needs OBS');
    assert.deepEqual(await page.locator('.card b').allTextContents(), ['抖音', '快手', 'Facebook', 'YouTube', 'TikTok', 'Twitch',
      '哔哩哔哩', 'X', '小红书', '视频号', 'Instagram', '自定义 RTMP']);
    assert.equal(await page.locator('.card svg').count(), 12, 'every platform has a mark');
    await page.waitForSelector('#giftShow [data-key="heart"]');
    assert.equal(await page.getAttribute('#giftStudio', 'href'), 'https://tuqu.ai/avatar/studio', 'no local avatar id in the studio link');
    console.log('PASS twelve platform tiles in the reference order, gift show for the default avatar');

    const voice = page.getByLabel('声音', { exact: true });
    assert.deepEqual(await voice.locator('option').allTextContents(), ['露娜', '米娅']);
    assert.equal(await voice.inputValue(), 'v-luna');
    await page.selectOption('#avatar', 'mia');
    assert.equal(await voice.inputValue(), 'v-mia');
    await page.selectOption('#avatar', 'newHost');
    assert.equal(await voice.inputValue(), '', 'no voice is selected implicitly');
    assert.ok(await voice.isEnabled());
    assert.deepEqual(await voice.locator('option:enabled').allTextContents(), ['米娅', '露娜']);
    await page.selectOption('#avatar', 'luna');
    await page.waitForSelector('#liveTest:enabled');
    await voice.selectOption('v-mia');
    await page.waitForSelector('#voiceMsg.good');
    assert.deepEqual(savedVoices, [{ avatar: 'luna', voice_id: 'v-mia' }]);
    const event = page.waitForRequest('**/api/console/live-event');
    await page.click('#liveTest');
    assert.deepEqual((await event).postDataJSON().tts, { voice_id: 'v-mia' });
    await page.reload();
    await page.waitForFunction(() => document.getElementById('avatar').value === 'luna');
    assert.equal(await voice.inputValue(), 'v-mia');
    rejectVoice = true;
    await voice.selectOption('v-luna');
    await page.waitForSelector('#voiceMsg.bad');
    assert.match(await page.textContent('#voiceMsg'), /语音库里没有这个声音/);
    assert.equal(await voice.inputValue(), 'v-mia');
    console.log('PASS each host can borrow a saved voice, use it immediately in OBS and keep it after reload or a failed change');

    // 05. the comment source: TikFinity by default, follows the platform, keeps what each needs
    const savedSource = () => page.evaluate(() => JSON.parse(localStorage.getItem('live.source') || 'null'));
    assert.equal(await page.isChecked('input[name="src"][value="tikfinity"]'), true);
    assert.match(await page.textContent('#srcSteps'), /TikFinity/);
    await page.click('.card[data-id="twitch"]');
    assert.equal(await page.isChecked('input[name="src"][value="twitch"]'), true);
    assert.match(await page.textContent('#srcFollow'), /Twitch/);
    await page.fill('#twitchChannel', 'no spaces');
    assert.match(await page.textContent('#srcMsg'), /3–25/);
    await page.fill('#twitchChannel', 'https://www.twitch.tv/Some_Chan');
    assert.match(await page.textContent('#srcMsg'), /Twitch 聊天 · #some_chan/);
    assert.deepEqual(await savedSource(), { kind: 'twitch', channel: 'some_chan', session: '' });
    await page.click('.card[data-id="instagram"]');
    assert.equal(await page.isChecked('input[name="src"][value="ssn"]'), true);
    assert.equal(await page.isHidden('#twitchRow'), true);
    await page.fill('#ssnSession', 'https://socialstream.ninja/dock.html?session=AbC123x');
    assert.deepEqual(await savedSource(), { kind: 'ssn', channel: 'some_chan', session: 'AbC123x' });
    await page.click('.card[data-id="x"]');
    assert.equal(await page.isVisible('#xBroadcast'), true);
    await page.fill('#xBroadcast', 'https://studio.x.com/producer');
    assert.ok(await page.isDisabled('#openXChat'));
    await page.fill('#xBroadcast', 'https://x.com/i/broadcasts/Hello123?s=20');
    const chatWindow = page.waitForEvent('popup');
    await page.context().route('https://x.com/**', route => route.fulfill({ body: 'chat' }));
    await page.click('#openXChat');
    const chat = await chatWindow;
    assert.equal(chat.url(), 'https://x.com/i/broadcasts/Hello123?socialstream=chat');
    await chat.close();
    assert.equal((await savedSource()).session, 'AbC123x');
    await page.click('.card[data-id="bilibili"]');
    assert.equal(await page.isHidden('#xBroadcast'), true);
    assert.equal(await page.isChecked('input[name="src"][value="local"]'), true);
    assert.equal(await page.inputValue('#localUrl'), base + '/api/live/events');
    assert.match(await page.textContent('#localExample'), /"kind":"gift"/);
    await page.click('#localTest');
    await page.waitForFunction(() => document.getElementById('srcMsg').textContent.includes('还没有开启互动'));
    assert.deepEqual(posted, [{ kind: 'chat', name: '测试观众', text: '主播你好，这是一条测试弹幕', platform: 'test' }]);
    await page.click('input[name="src"][value="twitch"] >> xpath=..');
    assert.equal(await page.inputValue('#twitchChannel'), 'some_chan', 'switching back keeps the channel');
    await page.click('.card[data-id="douyin"]');
    await page.click('input[name="src"][value="tikfinity"] >> xpath=..');
    assert.equal((await savedSource()).kind, 'tikfinity');
    await page.reload();
    await page.waitForFunction(() => document.getElementById('avatar').value === 'luna');
    assert.equal(await page.isChecked('input[name="src"][value="tikfinity"]'), true, 'the choice survives a reload');
    for (const width of [375, 1280]) {
      await page.setViewportSize({ width, height: 900 });
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), 'no sideways scroll at ' + width);
    }
    console.log('PASS the comment source follows the platform, checks the channel and session, and posts a test comment');

    // 1. a wrong password is said plainly
    await page.fill('#obsPass', 'wrong');
    await page.click('#btnObs');
    await page.waitForFunction(() => document.getElementById('obsMsg').textContent.includes('拒绝了密码'));
    console.log('PASS a wrong OBS password is explained');

    // 2. the right one connects and reads the canvas
    await page.fill('#obsPass', PASSWORD);
    await page.click('#btnObs');
    await page.waitForFunction(() => document.getElementById('obsPill').textContent === 'OBS 31.0.2');
    assert.match(await page.locator('#obsMsg').textContent(), /1920×1080/);
    await page.waitForSelector('#obsDelay:visible');
    assert.match(await page.textContent('#obsDelay'), /推流延迟.*30 秒/);
    assert.ok(!obs.calls.includes('SetProfileParameter'));
    console.log('PASS connects with the password and reads the canvas');

    // 2b. a refresh reconnects by itself, the password not remembered: it lasts for this tab
    assert.equal(await page.isChecked('#obsRemember'), false);
    await page.reload();
    await page.waitForFunction(() => document.getElementById('obsPill').textContent === 'OBS 31.0.2');
    assert.equal(await page.evaluate(() => JSON.parse(localStorage.getItem('stream.obs')).password), '', 'not kept in the browser');
    console.log('PASS a refresh reconnects OBS without remembering the password in the browser');

    // 2c. a new tab has no password: it says how to reconnect and that OBS goes on streaming
    await page.evaluate(() => sessionStorage.clear());
    await page.reload();
    await page.waitForFunction(() => document.getElementById('obsMsg').textContent.includes('要重新连接 OBS'));
    assert.match(await page.textContent('#obsMsg'), /不受影响/);
    assert.equal(await page.textContent('#obsPill'), '未连接');
    await page.fill('#obsPass', PASSWORD);
    await page.click('#btnObs');
    await page.waitForFunction(() => document.getElementById('obsPill').textContent === 'OBS 31.0.2');
    console.log('PASS without the password it explains how to reconnect, and OBS goes on');

    // 3. one-click setup: vertical canvas, own scene, paired browser source with OBS audio
    await page.selectOption('#avatar', 'mia');
    await page.waitForSelector('#giftShow [data-key="wave"]');
    for (const key of ['wave', 'happy']) await page.click(`#giftShow [data-key="${key}"]`);
    await page.click('#giftShow .save');
    await page.waitForSelector('#giftShow .save:disabled');
    assert.deepEqual(shows.mia.items, ['wave', 'happy']);
    console.log('PASS the gift show follows the chosen avatar and saves');
    await page.click('#btnSetup');
    await page.waitForFunction(() => document.getElementById('setupMsg').textContent.includes('已配置好'));
    assert.deepEqual([obs.video.baseWidth, obs.video.baseHeight, obs.video.outputWidth], [720, 1280, 720]);
    assert.equal(obs.current, '图趣千颜');
    const source = obs.inputs['图趣千颜主播'];
    assert.equal(source.kind, 'browser_source');
    assert.equal(source.reroute_audio, true);
    const src = new URL(source.url);
    assert.equal(src.pathname, '/obs.html');
    assert.equal(src.searchParams.get('avatar'), 'mia');
    assert.match(src.searchParams.get('pair'), /^[0-9a-f]{32}$/);
    assert.equal(src.searchParams.get('pair'), 'c'.repeat(32), "the server's one pairing id, whatever address this page is on");
    assert.equal(obs.transforms[7].boundsWidth, 720);
    await page.click('#btnSetup');
    await page.waitForFunction(() => document.getElementById('setupMsg').textContent.includes('已配置好'));
    assert.equal(obs.scenes.filter((s) => s === '图趣千颜').length, 1, 'set up twice: still one scene');
    assert.equal(obs.calls.filter((c) => c === 'CreateInput').length, 1, 'set up twice: the source is updated, not added again');
    console.log('PASS one-click setup makes one scene and one paired source, and can be repeated');

    // 4. local rehearsal: OBS gets the room's server and key and starts
    await page.click('#btnRehearse');
    await page.waitForFunction(() => document.getElementById('rehearseMsg').textContent.includes('已开始推流'));
    assert.deepEqual(obs.service.streamServiceSettings, { server: 'rtmp://192.168.1.9:1935/live', key: 'a'.repeat(32), use_auth: false });
    assert.equal(obs.streaming, true);
    await page.waitForFunction(() => document.getElementById('streamPill').textContent === '推流中');
    assert.match(await page.locator('#streamTarget').textContent(), /本机试播间/);
    assert.match(await page.locator('#viewerUrl').inputValue(), /:18250\/r\//);
    console.log('PASS local rehearsal points OBS at the room and starts streaming');

    // 5. a platform while streaming is refused; after stopping, YouTube switches OBS to landscape
    await page.click('.card[data-id="youtube"]');
    assert.equal(await page.getAttribute('.card[data-id="youtube"]', 'aria-pressed'), 'true');
    assert.equal(await page.locator('.card[aria-pressed="true"]').count(), 1);
    assert.equal(await page.locator('#pName').textContent(), '推流到 YouTube');
    assert.equal(await page.locator('#pServer').inputValue(), 'rtmp://a.rtmp.youtube.com/live2');
    await page.fill('#pKey', 'yt-key-secret-1234');
    await page.click('#pApply');
    await page.waitForFunction(() => document.getElementById('pMsg').textContent.includes('先点下方「停止推流」'));
    assert.equal(obs.service.streamServiceSettings.server, 'rtmp://192.168.1.9:1935/live', 'nothing changed while streaming');
    await page.click('#btnStop');
    await page.waitForFunction(() => document.getElementById('streamPill').textContent === '未推流');
    await page.fill('#pKey', 'yt-key-secret-1234');
    await page.click('#pApply');
    await page.waitForFunction(() => document.getElementById('pMsg').textContent.includes('已开始推流到YouTube'));
    assert.deepEqual([obs.video.baseWidth, obs.video.baseHeight], [1280, 720]);
    assert.equal(new URL(obs.inputs['图趣千颜主播'].url).searchParams.get('aspect'), '16:9');
    assert.deepEqual(obs.service.streamServiceSettings, { server: 'rtmp://a.rtmp.youtube.com/live2', key: 'yt-key-secret-1234', use_auth: false });
    assert.equal(await page.locator('#pKey').inputValue(), '', 'the key box is cleared once it is in OBS');
    console.log('PASS a fixed-server platform switches OBS to landscape and starts, refused while streaming');

    // 6. a custom platform keeps the page's direction, checks the address and remembers it, not the key
    await page.click('#btnStop');
    await page.waitForFunction(() => document.getElementById('streamPill').textContent === '未推流');
    await page.click('.card[data-id="custom"]');
    await page.fill('#pServer', 'http://not-rtmp');
    await page.fill('#pKey', 'k');
    await page.click('#pApplyOnly');
    assert.match(await page.locator('#pMsg').textContent(), /rtmp:\/\//);
    await page.fill('#pServer', 'rtmp://push.example.com/live');
    await page.fill('#pKey', 'custom-secret-key-999');
    await page.click('#pApplyOnly');
    await page.waitForFunction(() => document.getElementById('pMsg').textContent.includes('已填入 OBS'));
    assert.equal(obs.streaming, false, 'only filled in, not started');
    assert.deepEqual([obs.video.baseWidth, obs.video.baseHeight], [1280, 720], 'custom keeps the direction chosen above');
    const stored = await page.evaluate(() => JSON.stringify({ ...localStorage }));
    assert.match(stored, /push\.example\.com/);
    for (const secret of ['custom-secret-key-999', 'yt-key-secret-1234', 'a'.repeat(32)]) {
      assert.equal(stored.includes(secret), false, 'stream keys are not stored by the page');
    }
    console.log('PASS a custom platform validates the address and keeps the server, never the key');

    // 7. a vertical platform switches back to 9:16
    await page.click('.card[data-id="douyin"]');
    await page.fill('#pServer', 'rtmp://push.douyin.example/live');
    await page.fill('#pKey', 'dy-key');
    await page.click('#pApplyOnly');
    await page.waitForFunction(() => document.getElementById('pMsg').textContent.includes('已填入 OBS'));
    assert.deepEqual([obs.video.baseWidth, obs.video.baseHeight], [720, 1280]);
    console.log('PASS a vertical platform switches OBS back to 9:16');

    // X must keep the selected direction, including a base canvas with stale output scaling.
    obs.video.outputWidth = 1280;
    obs.video.outputHeight = 720;
    for (const [aspect, width, height, fit] of [['9:16', 720, 1280, 'cover'], ['16:9', 1280, 720, 'contain']]) {
      await page.click(`label:has(input[name="orient"][value="${aspect}"])`);
      await page.click('.card[data-id="x"]');
      await page.fill('#pServer', 'rtmp://push.example.com/x');
      await page.fill('#pKey', 'x-key');
      await page.click('#pApplyOnly');
      await page.waitForFunction(() => document.getElementById('pMsg').textContent.includes('已填入 OBS'));
      assert.deepEqual([obs.video.baseWidth, obs.video.baseHeight, obs.video.outputWidth, obs.video.outputHeight],
        [width, height, width, height]);
      const source = obs.inputs['图趣千颜主播'];
      const params = new URL(source.url).searchParams;
      assert.deepEqual([source.width, source.height, params.get('aspect'), params.get('fit')], [width, height, aspect, fit]);
    }
    console.log('PASS X follows the selected portrait or landscape layout and corrects mismatched output');

    voices.length = 0;
    await page.reload();
    await page.waitForFunction(() => document.getElementById('avatar').value === 'mia');
    await page.selectOption('#avatar', 'newHost');
    assert.ok(await voice.isDisabled());
    assert.match(await voice.textContent(), /还没有声音/);
    console.log('PASS an empty library gives guidance without blocking avatar selection');

    assert.deepEqual(errors, []);
    console.log('PASS zero uncaught page errors');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
