// The 口播视频 page: connect a host, have the script split into cues, edit them, record the reading and
// get its video. WebRTC, the event stream and every request are faked; nothing is spoken.
// Each check prints PASS.
// Usage: node tests/web/video.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19064';

const status = {
  avatars: ['su', 'lu'], default_avatar: 'su',
  avatar_personas: { su: { name: '苏苏', voice_id: 'v-su' }, lu: { name: '小陆' } },
  engines: { voxcpm2: { ok: true, voices: [{ id: 'v-su', name: '苏苏' }], defaults: { description: '温柔女声' } } },
};
const directed = {
  script: '[开心]大家好，欢迎来到直播间！[比心]谢谢大家的支持。[停顿0.8]今天给大家介绍新品。',
  problem: null,
  moods: ['平静', '开心'],
  actions: ['比心', '招手', '动效:下雪'],
  cues: [
    { text: '大家好，欢迎来到直播间！', mood: '开心', actions: [], pause: null },
    { text: '谢谢大家的支持。', mood: '开心', actions: ['比心'], pause: null },
    { text: '今天给大家介绍新品。', mood: '开心', actions: [], pause: 0.8 },
  ],
};

// A peer connection and an event stream the test drives (window.__push sends an SSE event).
function fakes() {
  window.RTCPeerConnection = class {
    constructor() { this.iceGatheringState = 'complete'; this.connectionState = 'connected'; this.localDescription = null; }
    addEventListener() {}
    addTransceiver() {}
    async createOffer() { return { sdp: 'offer', type: 'offer' }; }
    async setLocalDescription(d) { this.localDescription = d; }
    async setRemoteDescription() {}
    close() {}
  };
  window.EventSource = class {
    constructor(url) { this.url = url; window.__sse = this; }
    close() {}
  };
  window.__push = (ev) => window.__sse.onmessage({ data: JSON.stringify(ev) });
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage({ viewport: { width: 1300, height: 900 } });
    const errors = [], posts = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await page.addInitScript(fakes);
    await page.route(base + '/**', async (route) => {
      const req = route.request(), p = new URL(req.url()).pathname;
      if (p === '/video.html' || p.endsWith('.js')) return route.fulfill({ path: path.join(web, path.basename(p)) });
      if (req.method() === 'POST') posts.push({ path: p, body: JSON.parse(req.postData() || '{}') });
      if (p === '/api/console/status') return route.fulfill({ json: { code: 0, data: status } });
      if (p === '/offer') return route.fulfill({ json: { sdp: 'answer', type: 'answer', sessionid: 'sid-1' } });
      if (p === '/api/console/direct') return route.fulfill({ json: { code: 0, data: directed } });
      if (p === '/human') return route.fulfill({ json: { code: 0, data: { read_id: 'r1' } } });
      return route.fulfill({ json: { code: 0, data: {} } });
    });
    await page.goto(base + '/video.html');
    await page.waitForFunction(() => document.getElementById('avatar').options.length === 2);
    assert.equal(await page.inputValue('#voice'), 'v-su', 'the host speaks in its own voice');
    assert.equal(await page.isHidden('#descBox'), true);
    assert.equal(await page.getAttribute('nav [data-key="video"]', 'aria-current'), 'page');
    console.log('PASS the host and its own voice are chosen');

    await page.fill('#script', '大家好，欢迎来到直播间！谢谢大家的支持。今天给大家介绍新品。');
    assert.equal(await page.isDisabled('#btnDirect'), true, 'nothing is split before a host is connected');
    await page.click('#btnConnect');
    await page.waitForFunction(() => !document.getElementById('btnDirect').disabled);
    assert.deepEqual(posts.find((x) => x.path === '/offer').body.avatar, 'su');
    console.log('PASS connecting takes the host over');

    await page.click('#btnDirect');
    await page.waitForSelector('.cue[data-i="2"]');
    assert.deepEqual(posts.find((x) => x.path === '/api/console/direct').body,
      { sessionid: 'sid-1', text: '大家好，欢迎来到直播间！谢谢大家的支持。今天给大家介绍新品。', plain: false });
    const rows = await page.$$eval('.cue[data-i]', (els) => els.map((row) => [...row.querySelectorAll('input, select')].map((el) => el.value)));
    assert.deepEqual(rows, [
      ['', '开心', '', '大家好，欢迎来到直播间！'],
      ['', '开心', '比心', '谢谢大家的支持。'],
      ['0.8', '开心', '', '今天给大家介绍新品。'],
    ]);
    assert.deepEqual(await page.$$eval('.cue[data-i="0"] select:nth-of-type(2) option', (os) => os.map((o) => o.textContent)),
      ['无', '比心', '招手', '✦ 下雪'], 'effects are offered with the actions');
    console.log('PASS the AI cues are rows of pause, mood, action and words');

    // edit: a pause before the first, another action on the second, drop the third, add one
    await page.fill('.cue[data-i="0"] input[type=number]', '0.5');
    await page.selectOption('.cue[data-i="1"] select:nth-of-type(2)', '动效:下雪');
    await page.selectOption('.cue[data-i="1"] select:nth-of-type(1)', '平静');
    await page.click('.cue[data-i="2"] button[title="删掉这句"]');
    await page.click('#btnAdd');
    await page.fill('.cue[data-i="2"] .text', '下次见！');
    await page.selectOption('.cue[data-i="2"] select:nth-of-type(2)', '招手');
    await page.click('#btnRecord');
    await page.waitForFunction(() => document.getElementById('btnStop').disabled === false);
    const human = posts.find((x) => x.path === '/human').body;
    assert.equal(human.text, '[停顿0.5][开心]大家好，欢迎来到直播间！[平静][动效:下雪]谢谢大家的支持。[招手]下次见！');
    assert.equal(human.type, 'echo');
    assert.equal(human.record, true);
    assert.equal(human.tts.voice_id, 'v-su');
    assert.equal(await page.isDisabled('#btnRecord'), true, 'one take at a time');
    console.log('PASS the edited cues are read as one tagged script and recorded');

    await page.evaluate(() => window.__push({ status: 'start', text: '谢谢大家的支持。', read: true, read_id: 'r1' }));
    assert.deepEqual(await page.$$eval('.cue[data-i]', (els) => els.map((r) => r.classList.contains('now'))), [false, true, false]);
    console.log('PASS the sentence being read is marked');

    await page.evaluate(() => window.__push({ status: 'read_video', id: 'r1', url: '/api/console/read_video/r1', seconds: 9.4 }));
    await page.waitForSelector('#take video');
    assert.equal(await page.getAttribute('#take video', 'src'), '/api/console/read_video/r1');
    assert.equal(await page.getAttribute('#take a', 'href'), '/api/console/read_video/r1');
    assert.match(await page.getAttribute('#take a', 'download'), /^苏苏-口播-\d{8}-\d{4}\.mp4$/);
    assert.equal(await page.isDisabled('#btnRecord'), false);
    console.log('PASS the finished take plays on the page and downloads');

    await page.click('#btnPlain');
    await page.waitForFunction(() => document.querySelectorAll('.cue[data-i]').length === 3);
    assert.equal(posts.filter((x) => x.path === '/api/console/direct').pop().body.plain, true);
    console.log('PASS splitting without AI asks for a plain split');

    assert.deepEqual(errors, []);
    console.log('PASS no page errors');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
