// The viewer sends pictures and files with a message, and sees the host's file work (server/work.py) and picture
// edits come back. The API is stubbed in the page, so nothing is uploaded and no credits are spent.
// Each check prints PASS. Usage: node tests/attachments.browser.cjs [--screenshot /path/to/shot.png]
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const zlib = require('node:zlib');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19047';
const shotIdx = process.argv.indexOf('--screenshot');
const screenshot = shotIdx >= 0 ? process.argv[shotIdx + 1] : null;

function png(w, h) {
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

const RESULT = '## 合同要点\n\n| 条款 | 内容 |\n|---|---|\n| 付款 | **30 天**内 |\n\n- 违约金 5%\n\n<img src=x onerror="window.hacked=1">';

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage({ viewport: { width: 420, height: 900 }, acceptDownloads: true });
    const errors = [];
    const chats = [];
    let release = null;  // holds the upload of slow.txt until released
    page.on('pageerror', (e) => errors.push(e.message));
    await page.route(base + '/**', async (route) => {
      const url = new URL(route.request().url());
      if (['/live.html', '/camera.js', '/observation-player.js', '/scene-change.mjs', '/markdown.mjs'].includes(url.pathname)) {
        return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
      }
      if (url.pathname === '/api/live/hosts') {
        return route.fulfill({ json: { data: { hosts: [{ id: 'host', name: '测试主播', avatar: 'avatar', cover: '/cover' }] } } });
      }
      if (url.pathname === '/api/live/attach') {
        const body = route.request().postDataBuffer().toString('latin1');
        const name = Buffer.from(body.match(/filename="([^"]+)"/)[1], 'latin1').toString('utf8');
        if (name === 'slow.txt') await new Promise((r) => { release = r; });
        if (name.endsWith('.exe')) return route.fulfill({ json: { code: -1, msg: '还不支持 .exe 文件' } });
        const image = name.endsWith('.png');
        const id = image ? 'a'.repeat(24) : (name === 'slow.txt' ? 'c' : 'b').repeat(24);
        return route.fulfill({ json: { code: 0, data: image
          ? { id, kind: 'image', name, width: 64, height: 48, url: `/api/live/attachment/${id}` }
          : { id, kind: 'file', name, chars: 12345, pages: 3, url: `/api/live/attachment/${id}` } } });
      }
      if (url.pathname.startsWith('/api/live/attachment/') || url.pathname.startsWith('/api/console/photo/')) {
        return route.fulfill({ body: png(64, 48), contentType: 'image/png' });
      }
      if (url.pathname === '/api/live/chat') {
        chats.push(JSON.parse(route.request().postData()));
        return route.fulfill({ json: { code: 0 } });
      }
      return route.fulfill({ status: 404 });
    });
    await page.addInitScript(() => {
      window.EventSource = class { constructor() { window.events = this; } close() {} };
    });
    await page.goto(base + '/live.html');
    await page.waitForFunction(() => current !== null && window.markdownHtml);
    await page.evaluate(() => { sessionid = 'test-session'; setState('live'); listen(sessionid); });
    const push = (event) => page.evaluate((e) => events.onmessage({ data: JSON.stringify(e) }), event);

    // 1. pick a picture, a file and one that cannot be used
    assert.equal(await page.locator('#attach').isDisabled(), false);
    await page.setInputFiles('#files', [
      { name: '发票.png', mimeType: 'image/png', buffer: png(64, 48) },
      { name: '合同.docx', mimeType: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document', buffer: Buffer.from('doc') },
      { name: 'setup.exe', mimeType: 'application/octet-stream', buffer: Buffer.from('MZ') },
    ]);
    await page.locator('#attached li.failed').waitFor();
    assert.deepEqual(await page.locator('#attached li').evaluateAll((els) => els.map((e) => [e.className, e.querySelector('small').textContent])),
      [['ready', ''], ['ready', '3 页，1.2 万字'], ['failed', '还不支持 .exe 文件']]);
    assert.equal(await page.locator('#attached li img').count(), 1, 'the picture has a preview');
    console.log('PASS picked pictures and files go up at once; one that cannot be used says why');

    // 2. sending waits for an upload still going
    await page.setInputFiles('#files', [{ name: 'slow.txt', mimeType: 'text/plain', buffer: Buffer.from('x') }]);
    await page.locator('#attached li.uploading').waitFor();
    await page.fill('#text', '总结一下');
    assert.equal(await page.locator('#send').isDisabled(), true, 'not while a file is going up');
    while (!release) await page.waitForTimeout(20);
    release();
    await page.waitForFunction(() => !document.querySelector('#attached li.uploading'));
    assert.equal(await page.locator('#send').isDisabled(), false);
    await page.locator('#attached li', { hasText: 'slow.txt' }).getByRole('button').click();
    await page.locator('#attached li', { hasText: 'setup.exe' }).getByRole('button').click();
    assert.equal(await page.locator('#attached li').count(), 2);
    console.log('PASS sending waits for uploads, and an attachment can be taken off');

    // 3. the message carries them
    await page.click('#send');
    await page.waitForFunction(() => !document.querySelector('#attached li'));
    while (!chats.length) await page.waitForTimeout(20);
    assert.deepEqual(chats[0].attachments, ['a'.repeat(24), 'b'.repeat(24)]);
    assert.equal(chats[0].text, '总结一下');
    const mine = page.locator('#messages li.me').last();
    assert.equal(await mine.locator('.files img').count(), 1);
    assert.equal(await mine.locator('.files a.file').textContent(), '合同.docx');
    console.log('PASS the message carries its attachments and shows them');

    // 4. attachments alone are a message
    await page.setInputFiles('#files', [{ name: '图.png', mimeType: 'image/png', buffer: png(64, 48) }]);
    await page.waitForFunction(() => document.querySelector('#attached li.ready'));
    assert.equal(await page.locator('#send').isDisabled(), false, 'no words needed');
    await page.click('#send');
    while (chats.length < 2) await page.waitForTimeout(20);
    assert.equal(chats[1].text, '');
    console.log('PASS a picture alone can be sent');

    // 5. the host's file work: being done, then the result in place
    const job = { status: 'chat', role: 'avatar', kind: 'work', id: 'work-1', text: '总结一下', files: ['合同.docx'] };
    await push({ ...job, state: 'pending' });
    await page.getByText('正在处理《合同.docx》：总结一下…').waitFor();
    await push({ status: 'start', text: '好的我看看。' });
    await push({ ...job, state: 'done', result: RESULT });
    const work = page.locator('#messages li.work');
    await work.locator('table').waitFor();
    assert.equal(await work.count(), 1, 'updated in place');
    assert.equal(await work.locator('h4').textContent(), '合同要点');
    assert.equal(await work.locator('td strong').textContent(), '30 天');
    assert.equal(await work.locator('img').count(), 0, 'the model cannot add markup');
    assert.equal(await page.evaluate(() => window.hacked), undefined);
    await push({ status: 'start', text: '做好了，结果在聊天里。' });
    assert.equal(await page.locator('#messages li', { hasText: '做好了，结果在聊天里。' }).textContent(),
      '测试主播：做好了，结果在聊天里。', 'what the host says about it is a new bubble');
    console.log('PASS file work shows as being done, then its result as formatted text');

    const [download] = await Promise.all([page.waitForEvent('download'), work.getByRole('button', { name: '下载 .md' }).click()]);
    assert.equal(download.suggestedFilename(), '总结一下.md');
    assert.equal(fs.readFileSync(await download.path(), 'utf8'), RESULT);
    console.log('PASS the result downloads as Markdown');
    if (screenshot) await page.screenshot({ path: screenshot, fullPage: true });

    // 6. failures and picture edits say what happened
    await push({ ...job, id: 'work-2', state: 'failed', error: '还没有 DeepSeek 的 API key：在设置页填写' });
    await page.getByText('没做成：还没有 DeepSeek 的 API key：在设置页填写').waitFor();
    await push({ status: 'chat', role: 'avatar', kind: 'photo', id: 'photo-1', what: 'edit', text: '背景换成白色', state: 'pending' });
    await page.getByText('正在改图：背景换成白色…').waitFor();
    await push({ status: 'chat', role: 'avatar', kind: 'photo', id: 'photo-1', what: 'edit', text: '背景换成白色', state: 'done',
                 url: '/api/console/photo/avatar/photo-1.png' });
    await page.locator('#messages li.picture img').waitFor();
    await push({ status: 'chat', role: 'avatar', kind: 'photo', id: 'photo-2', what: 'duo', text: '海边 两人比耶', state: 'pending' });
    await page.getByText('正在拍合影：海边 两人比耶…').waitFor();
    await push({ status: 'chat', role: 'avatar', kind: 'photo', id: 'photo-3', what: 'effect', text: '证件照 (ID Photo) · 蓝底', state: 'pending' });
    await page.getByText('正在做：证件照 (ID Photo) · 蓝底…').waitFor();
    console.log('PASS a failed job says why, an edited picture comes back like a photo, and a group photo says what it is');

    // 7. a new chat starts with nothing attached
    await page.setInputFiles('#files', [{ name: 'a.png', mimeType: 'image/png', buffer: png(8, 8) }]);
    await page.waitForFunction(() => document.querySelector('#attached li.ready'));
    await page.evaluate(() => hangUp());
    assert.equal(await page.locator('#attached li').count(), 0);
    console.log('PASS ending the chat drops what was attached');

    assert.deepEqual(errors, []);
    console.log(`Attachments passed on Chromium ${browser.version()}`);
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exitCode = 1; });
