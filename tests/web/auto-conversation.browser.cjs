const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const http = require('node:http');
const { once } = require('node:events');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.join(__dirname, '../../web');
const host = { id: 'probe', name: 'Probe', cover: '/cover.png', intro: 'Test host' };
const types = { '.html': 'text/html', '.js': 'application/javascript', '.mjs': 'application/javascript',
  '.wasm': 'application/wasm', '.wav': 'audio/wav' };
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

(async () => {
  const server = http.createServer(async (request, response) => {
    const pathname = new URL(request.url, 'http://localhost').pathname;
    if (['/cover.png', '/favicon.ico'].includes(pathname)) return response.writeHead(204).end();
    const file = pathname === '/speech.wav' ? path.join(__dirname, 'fixtures/vad-speech.wav') : path.join(web, pathname);
    try {
      const content = await fs.readFile(file);
      response.writeHead(200, { 'Content-Type': types[path.extname(file)] || 'application/octet-stream' });
      response.end(content);
    } catch {
      response.writeHead(404).end();
    }
  }).listen(0, '127.0.0.1');
  await once(server, 'listening');
  const base = 'http://127.0.0.1:' + server.address().port;
  let browser;
  try {
    browser = await chromium.launch({
      executablePath: process.env.BROWSER_PATH,
      args: ['--use-fake-device-for-media-stream', '--autoplay-policy=no-user-gesture-required'],
    });
    const page = await browser.newPage({ permissions: ['camera', 'microphone'] });
    const errors = [], uploads = [], chats = [];
    let transcription = '你好，主播';
    let replyToVoice;
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('console', (message) => {
      if (message.type() === 'error') console.error(message.text());
    });
    await page.route(base + '/api/**', async (route) => {
      const url = new URL(route.request().url());
      const file = url.pathname;
      if (file === '/api/live/hosts') return route.fulfill({ json: { data: { hosts: [host] } } });
      if (file === '/api/live/voice') {
        assert.equal(url.searchParams.get('transcribe_only'), '1');
        const clip = route.request().postDataBuffer();
        assert.match(route.request().headers()['content-type'], /^audio\/wav/);
        assert.equal(clip.toString('ascii', 0, 4), 'RIFF');
        assert.equal(clip.readUInt32LE(24), 16000);
        const text = transcription;
        uploads.push(clip);
        if (text === '迟到的识别结果') await new Promise((resolve) => { replyToVoice = resolve; });
        return route.fulfill({ json: { code: 0, data: { text } } }).catch((error) => {
          if (text !== '迟到的识别结果') throw error;
        });
      }
      if (file === '/api/live/chat') {
        const body = route.request().postData();
        const multipart = route.request().headers()['content-type'].startsWith('multipart/form-data');
        chats.push(multipart ? { id: url.searchParams.get('reply_id'), body } : route.request().postDataJSON());
        return route.fulfill({ json: { code: 0 } });
      }
      if (file === '/api/live/end') return route.fulfill({ json: { code: 0 } });
      return route.fallback();
    });
    await page.addInitScript(() => {
      const Context = window.AudioContext;
      window.test = { audio: [], contexts: [], constraints: [], events: [] };
      window.AudioContext = class extends Context {
        constructor(...args) {
          super(...args);
          test.contexts.push(this);
        }
      };
      window.EventSource = class {
        constructor() { test.sse = this; }
        close() { this.closed = true; }
      };
      test.emit = (event) => {
        test.events.push(event);
        if (!test.sse.closed) test.sse.onmessage({ data: JSON.stringify(event) });
      };
      const open = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
      navigator.mediaDevices.getUserMedia = (constraints) => {
        if (!constraints.audio) return open(constraints);
        test.constraints.push(constraints.audio);
        const input = test.driver.createMediaStreamDestination();
        test.audio.push(input);
        return Promise.resolve(input.stream);
      };
      test.speak = (seconds, offset = 0) => {
        const source = test.driver.createBufferSource();
        source.buffer = test.speech;
        source.connect(test.audio.at(-1));
        source.start(0, offset, seconds ?? source.buffer.duration);
      };
      test.prepare = async () => {
        // A controllable fake microphone and a real loopback WebRTC audio receiver.
        const context = test.driver = new Context();
        await context.resume();
        test.speech = await context.decodeAudioData(await (await fetch('/speech.wav')).arrayBuffer());
        const sender = new RTCPeerConnection(), receiver = new RTCPeerConnection();
        const gather = (peer) => new Promise((resolve) => {
          const ready = () => {
            if (peer.iceGatheringState !== 'complete') return;
            peer.removeEventListener('icegatheringstatechange', ready);
            resolve();
          };
          peer.addEventListener('icegatheringstatechange', ready);
          ready();
        });
        const streamReceived = new Promise((resolve) => { receiver.ontrack = (event) => resolve(event.streams[0]); });
        const output = context.createMediaStreamDestination();
        const tone = context.createOscillator();
        test.speaker = context.createGain();
        test.speaker.gain.value = 0;
        tone.connect(test.speaker).connect(output);
        tone.start();
        sender.addTrack(output.stream.getAudioTracks()[0], output.stream);
        await sender.setLocalDescription(await sender.createOffer());
        await gather(sender);
        await receiver.setRemoteDescription(sender.localDescription);
        await receiver.setLocalDescription(await receiver.createAnswer());
        await gather(receiver);
        await sender.setRemoteDescription(receiver.localDescription);
        const video = document.querySelector('#video');
        video.srcObject = await streamReceived;
        video.play().catch(() => {});
        test.peers = [sender, receiver];
      };
    });
    await page.goto(base + '/live.html');
    await page.waitForFunction(() => current && ContinuousVad);
    await page.evaluate(() => { test.ready = test.prepare().then(() => true); });
    await page.waitForFunction(() => test.ready);
    await page.evaluate(() => {
      sessionid = 'session-1';
      setState('live');
      listen(sessionid);
    });
    const toggle = page.locator('#autoVoice');
    const status = page.locator('#autoStatus');
    const waitStatus = (text) => page.waitForFunction((value) => document.querySelector('#autoStatus').textContent === value, text);
    const listen = () => waitStatus('正在听…');
    const start = async () => { await toggle.check(); await listen(); };
    const speak = (...args) => page.evaluate((args) => test.speak(...args), args);
    const pass = (name) => console.log('PASS ' + name);

    assert.equal(await toggle.isChecked(), false);
    assert.equal(await page.locator('#mic').isEnabled(), true);
    assert.deepEqual(await page.locator('#voiceSilence option').evaluateAll((options) => options.map((o) => o.value)),
      ['500', '800', '1000', '1500']);
    assert.equal(await page.locator('#voiceSilence').inputValue(), '800');
    pass('auto conversation is off by default; click-to-record stays available and the default threshold is 0.8 s');

    await page.locator('#camera').click();
    await page.waitForFunction(() => camera.stream && document.querySelector('#camVideo').videoWidth);
    await start();
    assert.equal(await page.locator('#mic').isDisabled(), true);
    await wait(900);
    assert.equal(uploads.length, 0, 'silence must not be transcribed');
    pass('silence does not call /api/live/voice');

    await wait(2000); // fill the 256 ms pre-roll history with quiet audio
    await speak();
    await waitStatus('说话中…');
    assert.equal(uploads.length, 0, 'audio must wait for the silence threshold');
    await page.waitForFunction(() => document.querySelector('#messages .me')?.textContent.includes('你好，主播'));
    await waitStatus('主播思考中，暂停收音');
    assert.equal(chats.length, 1, 'STT feeds the chat route once');
    assert.match(chats[0].body, /你好，主播/);
    assert.match(chats[0].body, /name="frame"; filename="frame.jpg"/);
    const firstClip = uploads[0];
    assert.equal(firstClip.readUInt16LE(22), 1);
    assert.equal(firstClip.readUInt16LE(34), 16);
    assert.ok(firstClip.length > 96000);
    // The VAD reports the same pre-roll metadata for the clip it just handed to STT.
    const clip = await page.evaluate(() => autoVoice.lastClip);
    assert.equal(clip.preRollMs, 256, 'the submitted clip keeps 256 ms of pre-roll');
    assert.ok(clip.speechMs >= 384, 'only a clip with enough speech is submitted');
    assert.ok(Math.abs(clip.durationMs - (firstClip.readUInt32LE(40) / 32)) < 32, 'WAV length matches the segment metadata');
    assert.equal(await page.locator('#video').evaluate((v) => v.muted), false);
    pass('speech is segmented after the silence threshold, the WAV keeps its pre-roll, and the transcript is sent once');

    await speak();
    await wait(4700);
    assert.equal(uploads.length, 1, 'speech during thinking is discarded');
    pass('speech while the host is thinking is dropped without a voice request');
    const id = chats[0].id;
    await page.evaluate((id) => {
      test.emit({ status: 'start', text: '第一句话', reply_id: id });
      test.emit({ status: 'end', reply_id: id });
    }, id);
    await waitStatus('主播播报中，暂停收音');
    await wait(500);
    assert.equal(await status.textContent(), '主播播报中，暂停收音', 'sentence end does not finish the reply');

    await page.evaluate(() => { test.speaker.gain.value = 0.05; });
    await page.waitForFunction(() => autoVoice.playback.active);
    await speak();
    await page.evaluate((id) => test.emit({ status: 'reply_done', reply_id: id }), id);
    await wait(4700);
    assert.equal(await status.textContent(), '主播播报中，暂停收音', 'server completion cannot outrun browser playout');
    assert.equal(uploads.length, 1, 'speech during playback is discarded');
    pass('speech while the host is broadcasting is dropped even after the server reply_done');
    await page.evaluate(() => { test.speaker.gain.value = 0; });
    await page.waitForFunction(() => !autoVoice.playback.active);
    const endMs = await page.evaluate(() => {
      test.speak(0.25, 0.5);
      return performance.now();
    });
    await wait(180);
    assert.equal(await page.evaluate(() => autoVoice.vad.state), 'paused');
    await listen();
    const cooledMs = await page.evaluate(() => performance.now() - cooldownUntil + 400);
    assert.ok(cooledMs >= 395 && cooledMs < 500, `unexpected cooldown ${cooledMs}`);
    assert.ok(await page.evaluate((end) => performance.now() - end > 300, endMs));
    await wait(950);
    assert.equal(uploads.length, 1, 'discarded audio cannot be replayed from the microphone buffer');
    pass('listening resumes only after the 400 ms cooldown, without replaying discarded audio');

    await speak(0.3);
    await wait(1400);
    assert.equal(uploads.length, 1, 'short noise must not be transcribed');
    await listen();
    pass('short noise (0.3 s) does not call /api/live/voice');

    transcription = ' …？！ ';
    await speak();
    await waitStatus('说话中…');
    await listen();
    assert.equal(uploads.length, 2);
    assert.equal(chats.length, 1, 'punctuation must not be sent');
    pass('a blank or punctuation-only transcript is uploaded but not sent to chat');

    transcription = '迟到的识别结果';
    await speak();
    await waitStatus('识别中…');
    for (let i = 0; !replyToVoice && i < 100; i++) await wait(20);
    assert.ok(replyToVoice, 'the delayed STT request reached the endpoint');
    await toggle.uncheck();
    await page.waitForFunction(() => test.audio.at(-1).stream.getAudioTracks()[0].readyState === 'ended'
      && test.contexts.every((context) => context.state === 'closed'));
    replyToVoice();
    await wait(200);
    assert.equal(chats.length, 1, 'a response arriving after switch-off cannot send a chat');
    assert.equal(await page.locator('#mic').isEnabled(), true);
    assert.equal(await page.locator('#camVideo').evaluate((v) => v.srcObject.getVideoTracks()[0].readyState), 'live');
    pass('switching off stops every microphone track and closes the AudioContext, while the camera keeps previewing');

    await start();
    replyToVoice = null;
    await speak();
    await waitStatus('识别中…');
    for (let i = 0; !replyToVoice && i < 100; i++) await wait(20);
    assert.ok(replyToVoice, 'the second delayed STT request reached the endpoint');
    await page.locator('#end').click();
    await page.waitForFunction(() => test.audio.at(-1).stream.getAudioTracks()[0].readyState === 'ended'
      && test.contexts.every((context) => context.state === 'closed'));
    replyToVoice();
    await wait(200);
    assert.equal(chats.length, 1, 'a response arriving after hang-up cannot send a chat');
    assert.equal(await toggle.isChecked(), false);
    assert.equal(await page.locator('#camVideo').evaluate((v) => v.srcObject.getVideoTracks()[0].readyState), 'live');
    pass('hanging up stops every microphone track and closes the AudioContext, while the camera keeps previewing');
    assert.deepEqual(errors, []);
    console.log(`Auto conversation passed on Chromium ${browser.version()} (${uploads.length} voice requests, ${chats.length} chat)`);
  } finally {
    await browser?.close();
    server.close();
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });
