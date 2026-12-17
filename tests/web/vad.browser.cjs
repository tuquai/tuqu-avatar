const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const http = require('node:http');
const { once } = require('node:events');
const os = require('node:os');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.join(__dirname, '../../web');
const types = { '.mjs': 'text/javascript', '.wasm': 'application/wasm', '.onnx': 'application/octet-stream' };

async function fakeMicFile(dir) {
  // The fixture is a 48 kHz, mono PCM WAV with a standard 44-byte header.
  const wave = await fs.readFile(path.join(__dirname, 'fixtures/vad-speech.wav'));
  const samples = wave.subarray(44);
  const silence = (ms) => Buffer.alloc(ms * 96);
  const audio = Buffer.concat([
    silence(1800), samples.subarray(0, 300 * 96), silence(1700), samples, silence(1800),
  ]);
  const header = Buffer.from(wave.subarray(0, 44));
  header.writeUInt32LE(audio.length + 36, 4);
  header.writeUInt32LE(audio.length, 40);
  const file = path.join(dir, 'fake-mic.wav');
  await fs.writeFile(file, Buffer.concat([header, audio]));
  return file;
}

(async () => {
  const temp = await fs.mkdtemp(path.join(os.tmpdir(), 'live-vad-'));
  let browser;
  let server;
  try {
    const input = await fakeMicFile(temp);
    server = http.createServer(async (request, response) => {
      const pathname = new URL(request.url, 'http://localhost').pathname;
      if (pathname === '/') {
        response.writeHead(200, { 'Content-Type': 'text/html' });
        response.end(`
          <button id="start">Start</button><script type="module">
          import { ContinuousVad } from './continuous-vad.mjs';
          window.probe = { clips: [], states: [], errors: [], started: null };
          window.vad = new ContinuousVad({
            onClip(clip) { probe.clips.push(clip); },
            onState(state) { probe.states.push(state); },
            onError(error) { probe.errors.push(error.message); },
          });
          document.querySelector('button').onclick = () => {
            probe.started = vad.start();
            probe.started.catch((error) => probe.errors.push(String(error) + (error.cause ? ' (' + error.cause + ')' : '')));
          };
          </script>`);
        return;
      }
      if (pathname === '/continuous-vad.mjs' || pathname.startsWith('/vad/')) {
        try {
          const body = await fs.readFile(path.join(web, pathname));
          response.writeHead(200, { 'Content-Type': types[path.extname(pathname)] });
          response.end(body);
          return;
        } catch (error) {
          if (error.code !== 'ENOENT') console.error(error);
        }
      }
      response.writeHead(404).end();
    }).listen(0, '127.0.0.1');
    await once(server, 'listening');
    const base = 'http://127.0.0.1:' + server.address().port;
    browser = await chromium.launch({
      executablePath: process.env.BROWSER_PATH,
      args: ['--use-fake-device-for-media-stream', '--use-file-for-fake-audio-capture=' + input],
    });
    const cx = await browser.newContext({ permissions: ['microphone'] });
    const page = await cx.newPage();
    const errors = [];
    const external = [];
    const requests = new Set();
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('request', (request) => {
      const url = new URL(request.url());
      if (url.origin !== base) external.push(url.href);
      else requests.add(url.pathname);
    });
    await cx.route('**/*', (route) => {
      if (new URL(route.request().url()).origin !== base) return route.abort();
      return route.continue();
    });
    await page.addInitScript(() => {
      window.devices = { contexts: [], constraints: [], streams: [], finishOpening: null, defer: false };
      const audioContext = window.AudioContext;
      window.AudioContext = class extends audioContext {
        constructor(...args) {
          super(...args);
          devices.contexts.push(this);
        }
      };
      const open = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
      navigator.mediaDevices.getUserMedia = async (constraints) => {
        devices.constraints.push(constraints);
        if (devices.defer) await new Promise((resolve) => { devices.finishOpening = resolve; });
        const stream = await open(constraints);
        devices.streams.push(stream);
        return stream;
      };
    });

    await page.goto(base);
    await page.waitForFunction(() => window.vad);
    await page.click('#start');
    const started = await page.evaluate(() => probe.started.catch(() => probe.errors));
    assert.equal(started, true, JSON.stringify([...requests]));
    await page.waitForTimeout(3250);
    assert.equal(await page.evaluate(() => probe.clips.length), 0, 'initial silence and the 300 ms voice clip must be ignored');

    await page.waitForFunction(() => probe.clips.length === 1);
    const result = await page.evaluate(async () => {
      const { blob, ...clip } = probe.clips[0];
      return { ...clip, bytes: Array.from(new Uint8Array(await blob.arrayBuffer())), mime: blob.type };
    });
    const { bytes, ...clip } = result;
    const wav = Buffer.from(bytes);
    assert.equal(clip.reason, 'silence');
    assert.equal(clip.preRollMs, 256);
    assert.ok(clip.speechMs >= 384);
    assert.equal(clip.mime, 'audio/wav');
    assert.equal(wav.readUInt32LE(24), 16000);
    assert.equal(wav.readUInt32LE(40), clip.durationMs * 32);
    assert.ok(wav.subarray(44 + 256 * 32).some((byte) => byte !== 0));
    assert.deepEqual(await page.evaluate(() => devices.constraints[0].audio), {
      echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: 1,
    });

    await page.waitForFunction(() => vad.state === 'speaking');
    await page.evaluate(() => vad.pause());
    assert.equal(await page.evaluate(() => vad.state), 'paused');
    await page.waitForTimeout(6000); // Includes the long voice in the next loop.
    assert.equal(await page.evaluate(() => probe.clips.length), 1);
    assert.equal(await page.evaluate(() => devices.streams[0].getTracks()[0].readyState), 'live');
    await page.evaluate(() => { vad.setSilenceMs(500); vad.resume(); });
    assert.equal(await page.evaluate(() => vad.state), 'listening');
    await page.waitForFunction(() => probe.clips.length === 2);
    await page.evaluate(() => vad.stop());
    assert.deepEqual(await page.evaluate(() => [
      vad.state, devices.streams[0].getTracks()[0].readyState, devices.contexts[0].state,
    ]), ['idle', 'ended', 'closed']);

    // Cancellation while the permission/device request is pending also closes a late stream.
    await page.evaluate(() => { devices.defer = true; });
    await page.click('#start');
    await page.waitForFunction(() => devices.finishOpening);
    await page.evaluate(() => vad.stop());
    await page.evaluate(() => { devices.finishOpening(); });
    await page.waitForFunction(() => devices.streams[1]?.getTracks()[0].readyState === 'ended');
    assert.equal(await page.evaluate(() => probe.started), false);
    assert.equal(await page.evaluate(() => devices.contexts[1].state), 'closed');
    assert.deepEqual(await page.evaluate(() => probe.errors), []);
    assert.deepEqual(errors, []);
    assert.deepEqual(external, []);
    assert.ok(requests.has('/vad/vendor/ort-wasm-simd-threaded.wasm'));
    assert.ok(requests.has('/vad/vendor/silero_vad.onnx'));

    if (process.env.VAD_OUTPUT) await fs.writeFile(process.env.VAD_OUTPUT, wav);
    console.log(JSON.stringify({ chromium: browser.version(), clip, externalRequests: external.length }, null, 2));
  } finally {
    await browser?.close();
    server?.close();
    await fs.rm(temp, { recursive: true, force: true });
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });
