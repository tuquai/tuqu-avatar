// The viewer page shows the pictures the host sends (server/photo.py): a drawing being made, then done in place,
// and a selfie that failed, with the reason. Each check prints PASS. Usage: node tests/picture.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const zlib = require('node:zlib');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19046';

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

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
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
      if (url.pathname.startsWith('/api/console/photo/')) return route.fulfill({ body: png(64, 64), contentType: 'image/png' });
      return route.fulfill({ status: 404 });
    });
    await page.addInitScript(() => {
      window.EventSource = class { constructor() { window.events = this; } close() {} };
    });
    await page.goto(base + '/live.html');
    await page.waitForFunction(() => current !== null);
    await page.evaluate(() => { sessionid = 'test-session'; setState('live'); listen(sessionid); });
    const push = (event) => page.evaluate((e) => events.onmessage({ data: JSON.stringify(e) }), event);
    const picture = { status: 'chat', role: 'avatar', kind: 'photo', id: 'photo-1', what: 'drawing', text: '一只橘猫 坐在月亮上' };

    await push({ ...picture, state: 'pending' });
    await page.getByText('正在画：一只橘猫 坐在月亮上…').waitFor();
    console.log('PASS a drawing being made is shown as such');

    await push({ ...picture, state: 'done', url: '/api/console/photo/avatar/photo-1.png' });
    const image = page.locator('#messages li.picture img');
    await image.waitFor();
    await page.waitForFunction(() => document.querySelector('#messages li.picture img').naturalWidth === 64);
    assert.equal(await page.locator('#messages li.picture').count(), 1, 'updated in place, not added twice');
    assert.equal(await page.getByText('正在画').count(), 0);
    assert.equal(await image.getAttribute('alt'), '一只橘猫 坐在月亮上');
    console.log('PASS the finished drawing replaces it in place and loads');

    await push({ status: 'chat', role: 'avatar', kind: 'photo', id: 'photo-2', what: 'photo', text: '海边', state: 'failed',
                 error: '刚发过图，过一会儿再要吧' });
    await page.getByText('没拍成：刚发过图，过一会儿再要吧').waitFor();
    assert.equal(await page.locator('#messages li.picture').count(), 2);
    console.log('PASS a selfie that failed says why');

    const late = { status: 'chat', role: 'avatar', kind: 'photo', id: 'photo-3', what: 'photo', text: '睡衣 床边' };
    await push({ ...late, state: 'pending' });
    await page.evaluate(() => { addLine('观众', '我们聊点别的'); hostSays('好呀，聊什么？'); });
    await push({ ...late, state: 'done', url: '/api/console/photo/avatar/photo-3.png' });
    const last = await page.evaluate(() => document.querySelector('#messages').lastElementChild.dataset.id);
    assert.equal(last, 'photo-3', 'a picture that comes while the talk went on is lost up the list');
    assert.equal(await page.locator('#messages li.picture[data-id="photo-3"]').count(), 1);
    console.log('PASS a picture finished after more talk moves to the end, where it is seen');

    await push({ status: 'chat', role: 'viewer', kind: 'chat', text: '观众自己的话' });
    assert.equal(await page.getByText('观众自己的话').count(), 0, 'the viewer\'s own lines are not echoed back');
    console.log('PASS other chat-log events are left alone');
    assert.deepEqual(errors, []);
    console.log(`Pictures passed on Chromium ${browser.version()}`);
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exitCode = 1; });
