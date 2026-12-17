// The viewer page never draws the host larger than the stream's own pixels on a desktop (the browser's
// enlarging softened the face); a phone keeps the full-width picture. Each check prints PASS.
// Usage: node tests/stage-size.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const zlib = require('node:zlib');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19047';

function png(w, h) {  // a solid image, so the page has a real picture to load
  const crc = (buf) => { let c = ~0; for (const b of buf) { c ^= b; for (let k = 0; k < 8; k++) c = (c >>> 1) ^ (0xedb88320 & -(c & 1)); } return ~c >>> 0; };
  const chunk = (type, data) => {
    const len = Buffer.alloc(4); len.writeUInt32BE(data.length);
    const body = Buffer.concat([Buffer.from(type), data]), sum = Buffer.alloc(4); sum.writeUInt32BE(crc(body));
    return Buffer.concat([len, body, sum]);
  };
  const ihdr = Buffer.alloc(13); ihdr.writeUInt32BE(w, 0); ihdr.writeUInt32BE(h, 4); ihdr[8] = 8; ihdr[9] = 2;
  const rows = Buffer.concat(Array.from({ length: h }, () => Buffer.concat([Buffer.from([0]), Buffer.alloc(w * 3, 0x80)])));
  return Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]), chunk('IHDR', ihdr),
    chunk('IDAT', zlib.deflateSync(rows)), chunk('IEND', Buffer.alloc(0))]);
}

async function stage(browser, viewport) {
  const page = await browser.newPage({ viewport });
  const errors = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.route(base + '/**', async (route) => {
    const url = new URL(route.request().url());
    if (['/live.html', '/camera.js', '/observation-player.js', '/scene-change.mjs'].includes(url.pathname)) {
      return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
    }
    if (url.pathname === '/api/live/hosts') {
      return route.fulfill({ json: { data: { hosts: [{ id: 'host', name: '测试主播', avatar: 'avatar', cover: '/cover' }] } } });
    }
    if (url.pathname === '/cover') return route.fulfill({ body: png(672, 1184), contentType: 'image/png' });
    return route.fulfill({ status: 404 });
  });
  await page.goto(base + '/live.html');
  await page.waitForFunction(() => document.getElementById('cover').naturalWidth > 0);
  await page.waitForTimeout(800);  // the cover swap
  const box = await page.locator('#stage').boundingBox();
  assert.deepEqual(errors, []);
  await page.close();
  return box;
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const desk = await stage(browser, { width: 1920, height: 1400 });
    assert.ok(desk.width <= 672.5 && desk.height <= 1184.5, `desktop stage ${desk.width}x${desk.height}`);
    assert.ok(desk.width >= 600, `desktop stage still large: ${desk.width}`);
    console.log(`PASS desktop: the stage is ${Math.round(desk.width)}x${Math.round(desk.height)}, not past 672x1184`);
    const small = await stage(browser, { width: 1280, height: 720 });
    assert.ok(small.height > 600 && small.width < 672, `small desktop stage ${small.width}x${small.height}`);
    console.log(`PASS small desktop: the stage fills the height (${Math.round(small.width)}x${Math.round(small.height)})`);
    const phone = await stage(browser, { width: 390, height: 844 });
    assert.equal(Math.round(phone.width), 390);
    console.log('PASS phone: the picture keeps the full width');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error('FAIL', e); process.exit(1); });
