const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19045';
const output = process.argv[2];
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

(async () => {
  const browser = await chromium.launch({
    executablePath: process.env.BROWSER_PATH,
    args: ['--use-fake-device-for-media-stream', '--use-fake-ui-for-media-stream',
      ...(process.env.FAKE_MIC_AUDIO ? ['--use-file-for-fake-audio-capture=' + path.resolve(process.env.FAKE_MIC_AUDIO)] : [])],
  });
  try {
    const page = await browser.newPage({ permissions: ['microphone'] });
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    page.on('console', (message) => {
      if (message.type() === 'error' && message.text().includes('microphone failed')) console.error(message.text());
    });
    const observed = [];
    const cancellations = [];
    const turns = [];
    const legacyVisionRequests = [];
    const scenes = [];
    let hold = false;
    await page.route(base + '/**', async (route) => {
      const request = route.request();
      const url = new URL(request.url());
      switch (url.pathname) {
        case '/live.html':
        case '/camera.js':
        case '/scene-change.mjs':
        case '/observation-player.js':
          return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
        case '/api/live/hosts':
          return route.fulfill({ json: { data: { hosts: [{ id: 'host', name: '测试主播', avatar: 'avatar', cover: '/cover' }] } } });
        case '/api/live/observe': {
          const epoch = Number(url.searchParams.get('epoch'));
          if (request.method() === 'DELETE') {
            cancellations.push(epoch);
          } else {
            observed.push({ epoch, jpeg: request.postDataBuffer() });
            if (hold) {
              await sleep(1000);
              return route.fulfill({ json: { code: 0, data: { accepted: true } } }).catch(() => {});
            }
          }
          return route.fulfill({ json: { code: 0, data: { accepted: true } } });
        }
        case '/api/live/scene':
          scenes.push(url.searchParams.get('scene'));
          return route.fulfill({ json: { code: 0, data: null } });
        case '/api/live/chat':
        case '/api/live/voice': {
          const data = request.postDataBuffer();
          const start = data.indexOf(Buffer.from([0xff, 0xd8, 0xff]));
          const end = data.indexOf(Buffer.from([0xff, 0xd9]), start);
          assert.ok(start >= 0 && end > start);
          turns.push({ path: url.pathname, scene: url.searchParams.get('scene'), jpeg: data.subarray(start, end + 2) });
          return route.fulfill({ json: { code: 0, data: { text: '你能看到什么？' } } });
        }
        default:
          if (url.pathname.startsWith('/api/vision/')) legacyVisionRequests.push(url.pathname);
          return route.fulfill({ status: 404 });
      }
    });
    await page.addInitScript(() => {
      const getUserMedia = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
      navigator.mediaDevices.getUserMedia = async (constraints) => {
        if (!constraints.video) return getUserMedia(constraints);
        const canvas = document.createElement('canvas');
        canvas.width = 320;
        canvas.height = 240;
        const context = canvas.getContext('2d');
        window.scene = (color, inset = 0) => {
          context.fillStyle = color;
          context.fillRect(inset, inset, inset ? 15 : 320, inset ? 15 : 240);
        };
        scene('#c40b0b');
        return canvas.captureStream(10);
      };
      window.EventSource = class {
        constructor() { window.events = this; }
        close() {}
      };
    });
    await page.goto(base + '/live.html');
    await page.waitForFunction(() => current !== null);
    await page.evaluate(() => {
      window.checks = [];
      const tick = camera.tick.bind(camera);
      camera.tick = (watching) => {
        checks.push(performance.now());
        return tick(watching);
      };
      window.reply = (epoch, id, text) => {
        const caption = new TextEncoder().encode(JSON.stringify({ id, text }));
        const packet = new ArrayBuffer(14 + caption.length + 640);
        const data = new DataView(packet);
        data.setFloat64(0, epoch, true);
        data.setUint16(12, caption.length, true);
        new Uint8Array(packet, 14).set(caption);
        observations.receive(packet);
      };
      observationChannel = { readyState: 'open' };
      sessionid = 'test-session';
      setState('live');
      listen(sessionid);
    });
    const toggle = page.getByRole('checkbox', { name: '主播主动观察' });
    await page.locator('#camera').click();
    await page.waitForFunction(() => document.querySelector('#camVideo').readyState >= 2);
    assert.equal(await toggle.isChecked(), false);
    await toggle.focus();
    await page.keyboard.press('Space');
    assert.equal(await toggle.isChecked(), true);
    await page.waitForFunction(() => checks.length >= 3, null, { timeout: 6000 });
    assert.equal(observed.length, 0);
    await page.evaluate(() => scene('#ffffff', 15));
    await page.waitForFunction(() => checks.length >= 4, null, { timeout: 4000 });
    assert.equal(observed.length, 0, 'a tiny patch must not prompt a reply');
    await page.evaluate(() => scene('#164bcc'));
    await page.waitForRequest((r) => r.url().includes('/observe') && r.method() === 'POST');
    await page.waitForFunction(() => !camera.watching.busy);
    assert.equal(observed.length, 1);
    const first = observed[0].epoch;
    await page.evaluate((epoch) => reply(epoch, 'first', '我看到蓝色。'), first);
    await page.getByText('我看到蓝色。').waitFor();
    assert.equal(await page.getByText('我看到蓝色。').count(), 1);
    const checksAtChange = await page.evaluate(() => checks.length);
    await page.waitForFunction((count) => checks.length >= count + 2, checksAtChange);
    assert.equal(observed.length, 1, 'a stable changed scene must not repeat');
    hold = true;
    await page.evaluate(() => scene('#16af27'));
    await page.waitForRequest((r) => r.url().includes('/observe') && r.method() === 'POST');
    await page.waitForFunction(() => camera.observation.requested);
    assert.equal(observed.length, 2);
    await Promise.all([
      page.waitForResponse((r) => r.url().includes('/observe') && r.request().method() === 'DELETE'),
      toggle.uncheck(),
    ]);
    assert.deepEqual(cancellations, [first]);
    await page.evaluate((epoch) => reply(epoch, 'stale', '已经取消的观察。'), first);
    assert.equal(await page.getByText('已经取消的观察。').count(), 0);
    const scenesBefore = scenes.length;
    await page.evaluate(() => scene('#e1aa0b'));
    await sleep(4250);
    assert.equal(observed.length, 2, 'no observation while disabled');
    assert.ok(scenes.length > scenesBefore, 'a new scene is still described ahead while the host is live');

    const input = page.getByRole('textbox', { name: '消息' });
    await input.fill('你能看到什么？');
    await Promise.all([page.waitForResponse((r) => r.url().includes('/api/live/chat')), input.press('Enter')]);
    await page.evaluate(() => events.onmessage({ data: JSON.stringify({ status: 'start', text: '我看到黄色。' }) }));
    assert.equal(await page.getByText('我看到黄色。').count(), 1);
    const mic = page.locator('#mic');
    await mic.click();
    await page.waitForFunction(() => !!rec && rec.startedAt !== null, null, { timeout: 5000 });
    await page.evaluate(() => scene('#9637c5'));
    await sleep(800);
    await Promise.all([page.waitForResponse((r) => r.url().includes('/api/live/voice')), mic.click()]);

    const colors = [];
    for (const { jpeg } of [observed[0], ...turns]) {
      colors.push(await page.evaluate(async (encoded) => {
        const data = Uint8Array.from(atob(encoded), (c) => c.charCodeAt(0));
        const image = await createImageBitmap(new Blob([data], { type: 'image/jpeg' }));
        const canvas = document.createElement('canvas');
        const ctx = canvas.getContext('2d');
        ctx.drawImage(image, 0, 0);
        return [...ctx.getImageData(50, 50, 1, 1).data].slice(0, 3);
      }, jpeg.toString('base64')));
    }
    const near = (actual, expected) => actual.every((value, i) => Math.abs(value - expected[i]) <= 5);
    assert.ok(near(colors[0], [22, 75, 204]), 'observation captured the blue scene');
    assert.ok(near(colors[1], [225, 170, 11]), 'text captured the new yellow scene while disabled');
    assert.ok(near(colors[2], [150, 55, 197]), 'voice captured the new purple scene while disabled');
    assert.equal(turns[0].scene, scenes[scenes.length - 1], 'the text turn names the yellow scene described ahead');
    assert.equal(turns[1].scene, null, 'the voice turn was taken in a scene not described yet');
    await toggle.check();
    await page.evaluate((epoch) => reply(epoch, 'stale-after-resume', '已经取消的观察。'), first);
    await sleep(250);
    assert.equal(await page.getByText('已经取消的观察。').count(), 0);
    const checks = await page.evaluate(() => window.checks);
    const intervals = checks.slice(1).map((time, i) => Math.round(time - checks[i]));
    assert.ok(intervals.every((ms) => ms >= 1900 && ms <= 2100), intervals.join(', '));
    assert.deepEqual(legacyVisionRequests, [], 'live page must use the cancellable observation route');
    assert.deepEqual(errors, []);
    const result = { browser: browser.version(), intervals, scenesPosted: scenes.length,
      sceneOfTextTurn: turns[0].scene, sceneOfVoiceTurn: turns[1].scene,
      offDurationMs: 4250, observationRequests: observed.length, cancellations, colors,
      responsesBeforeChange: 0, responsesAfterChange: 1, responsesAfterDisable: 0 };
    console.log(JSON.stringify(result, null, 2));
    if (output) {
      fs.mkdirSync(output, { recursive: true });
      fs.writeFileSync(path.join(output, 'browser.json'), JSON.stringify(result, null, 2) + '\n');
      fs.writeFileSync(path.join(output, 'blue.jpg'), observed[0].jpeg);
      fs.writeFileSync(path.join(output, 'yellow.jpg'), turns[0].jpeg);
    }
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exitCode = 1; });
