// The live room (services/rehearsal) as a viewer and as its owner, against a mocked room server:
// host info, viewers and likes, title and notice, the board, arrivals, flying comments, gift streak
// banners, the gift panel, likes with hearts, the danmaku switch, and the owner's mute and room
// settings. Each check prints PASS.
// Usage: node tests/web/live-room.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const room = path.resolve(__dirname, '../../services/rehearsal');
const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19067';
const VIEW = '/r/' + 'a'.repeat(32) + '/', SETUP = '/setup/' + 'b'.repeat(32) + '/';
const GIFTS = { '玫瑰': '🌹', '爱心': '💗', '星星': '⭐', '小蛋糕': '🍰', '棒棒糖': '🍭', '火箭': '🚀' };

function status(over = {}) {
  return {
    live: true, realtime: false, preview: null, compatOnly: true, correction: 0, format: null, cropLeft: false,
    paired: true, interaction: true, host: '露娜', title: '露娜的晚间小舞台', notice: '每晚八点开播，弹幕提问主播都会回',
    gifts: GIFTS, viewers: 23, likes: 12345, replying: false,
    board: [{ name: '阿蓝', gifts: 9 }, { name: '小鱼', gifts: 4 }, { name: '木木', gifts: 2 }, { name: '可可', gifts: 1 }],
    arrivals: [{ name: '小鱼' }],
    messages: [
      { id: 1, name: '阿蓝', text: '晚上好', host: false, kind: 'chat' },
      { id: 2, name: '露娜', text: '阿蓝晚上好呀', host: true, kind: 'host' },
    ],
    ...over,
  };
}

async function open(browser, url, state) {
  const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
  const errors = [], posts = [], polls = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.route(base + '/**', (route) => {
    const u = new URL(route.request().url());
    const name = u.pathname.replace(/^\/(r|setup)\/[a-z]{32}\//, '');
    if (name === '') return route.fulfill({ path: path.join(room, 'index.html'), contentType: 'text/html' });
    if (['room.js', 'style.css', 'icons.js'].includes(name)) return route.fulfill({ path: path.join(room, name) });
    if (['gift-show.js', 'gift-show.css'].includes(name)) return route.fulfill({ path: path.join(web, name) });
    if (name === 'hls.js') return route.fulfill({ path: path.join(room, 'node_modules/hls.js/dist/hls.min.js') });
    if (name === 'status') { polls.push(u.searchParams); return route.fulfill({ json: state.status }); }
    if (route.request().method() === 'POST') {
      posts.push({ name, body: route.request().postDataJSON() });
      if (name === 'like') return route.fulfill({ json: { ok: true, likes: state.status.likes + route.request().postDataJSON().count } });
      return route.fulfill({ json: { ok: true } });
    }
    return route.fulfill({ status: 404, body: '' });
  });
  await page.goto(base + url, { waitUntil: 'domcontentloaded' });
  return { page, errors, posts, polls };
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const state = { status: status() };
    const { page, errors, posts, polls } = await open(browser, VIEW, state);
    await page.waitForFunction(() => document.getElementById('host').textContent === '露娜');
    assert.equal(await page.textContent('#face'), '露');
    assert.equal(await page.textContent('#likes'), '1.2万 本场点赞');
    assert.equal(await page.textContent('#viewers b'), '23');
    assert.equal(await page.textContent('#roomTitle'), '露娜的晚间小舞台');
    assert.equal(await page.textContent('#pinnedText'), '每晚八点开播，弹幕提问主播都会回');
    assert.deepEqual(await page.locator('#boardFaces em').allTextContents(), ['阿', '小', '木'], 'top three senders');
    assert.equal(await page.textContent('#arrival'), '小鱼 来了');
    assert.equal(await page.locator('#messages .host .tag').textContent(), '主播');
    assert.equal(await page.locator('#messages button.mute').count(), 0, 'viewers cannot mute');
    assert.equal(await page.locator('#stage svg').count() >= 8, true, 'icons are drawn');
    console.log('PASS host, likes, viewers, title, notice, top senders, arrivals and the host reply tag');

    const id = polls[0].get('v');
    assert.match(id, /^[a-f0-9]{16}$/);
    await page.fill('#nick', '星星眼');
    await page.dispatchEvent('#nick', 'change');
    await page.waitForFunction(() => true);
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForFunction(() => document.getElementById('nick').value === '星星眼');
    await page.waitForTimeout(1500);
    assert.equal(polls.at(-1).get('v'), id, 'the same viewer after a reload');
    assert.equal(polls.at(-1).get('n'), '星星眼');
    console.log('PASS each poll checks in with a stable viewer id and the remembered nickname');

    state.status = status({ messages: [...status().messages,
      { id: 3, name: '木木', text: '主播唱首歌吧', host: false, kind: 'chat' },
      { id: 4, name: '阿蓝', text: '送出 火箭 ×1', host: false, kind: 'gift', gift: '火箭', count: 1 }] });
    await page.waitForSelector('#danmaku .fly');
    assert.equal(await page.textContent('#danmaku .fly'), '主播唱首歌吧');
    await page.waitForSelector('#banners .banner');
    assert.match(await page.textContent('#banners .banner'), /阿蓝 送出 火箭🚀×1/);
    state.status = status({ messages: [...state.status.messages.slice(0, 3), { ...state.status.messages[3], text: '送出 火箭 ×3', count: 3 }] });
    await page.waitForFunction(() => document.querySelector('#banners .banner .x').textContent === '×3');
    assert.equal(await page.locator('#banners .banner').count(), 1, 'one banner per streak');
    console.log('PASS a new comment flies across the picture, a gift streak counts up on one banner');

    await page.click('#giftOpen');
    assert.equal(await page.isVisible('#giftSheet'), true);
    assert.deepEqual(await page.locator('#giftGrid [data-gift]').evaluateAll((b) => b.map((x) => x.dataset.gift)), Object.keys(GIFTS));
    await page.click('#giftGrid [data-gift="玫瑰"]');
    await page.click('#giftGrid [data-gift="玫瑰"]');
    assert.deepEqual(posts.filter((p) => p.name === 'send').map((p) => [p.body.kind, p.body.gift, p.body.name]),
      [['gift', '玫瑰', '星星眼'], ['gift', '玫瑰', '星星眼']]);
    await page.click('#giftSheet [data-close]');
    assert.equal(await page.isVisible('#giftSheet'), false);
    console.log('PASS the gift panel lists the room gifts and sends each tap');

    await page.click('#like');
    await page.click('#like');
    assert.ok(await page.locator('#hearts .heart').count() >= 1);
    await page.waitForFunction(() => true);
    await page.waitForTimeout(1300);
    assert.deepEqual(posts.filter((p) => p.name === 'like').map((p) => p.body.count), [2], 'taps sent together');
    console.log('PASS likes float hearts at once and are sent together');

    await page.click('#danmakuToggle');
    assert.equal(await page.getAttribute('#danmakuToggle', 'aria-pressed'), 'false');
    assert.ok(await page.evaluate(() => document.getElementById('danmaku').classList.contains('off')));
    await page.reload({ waitUntil: 'domcontentloaded' });
    await page.waitForFunction(() => document.getElementById('danmaku').classList.contains('off'));
    console.log('PASS flying comments can be turned off, and stay off');

    await page.click('#boardOpen');
    assert.deepEqual(await page.locator('#boardList .who').allTextContents(), ['阿蓝', '小鱼', '木木', '可可']);
    console.log('PASS the board lists who sent the most gifts this stream');
    assert.deepEqual(errors, []);
    await page.close();

    const ownerState = { status: { ...status({ messages: [
      { id: 7, name: '坏人', text: '加我微信', host: false, kind: 'chat', mutable: true },
      { id: 8, name: '露娜', text: '欢迎大家', host: true, kind: 'host', mutable: false }] }),
      server: 'rtmp://192.168.1.9:1935/live', key: 'c'.repeat(32), viewer: base + VIEW, tracks: [], webSearch: false, avatar: 'luna' } };
    const owner = await open(browser, SETUP, ownerState);
    await owner.page.waitForFunction(() => document.getElementById('roomTitleInput').value === '露娜的晚间小舞台');
    assert.equal(await owner.page.locator('#messages button.mute').count(), 1, 'only viewers can be muted');
    await owner.page.click('#messages button.mute');
    await owner.page.waitForFunction(() => /已禁言 坏人/.test(document.getElementById('notice').textContent));
    assert.deepEqual(owner.posts.find((p) => p.name === 'mute').body, { id: 7 });
    await owner.page.fill('#roomNoticeInput', '今晚聊旅行');
    await owner.page.click('#saveProfile');
    await owner.page.waitForFunction(() => /已保存/.test(document.getElementById('profileMsg').textContent));
    assert.deepEqual(owner.posts.find((p) => p.name === 'profile').body, { title: '露娜的晚间小舞台', notice: '今晚聊旅行' });
    assert.ok(owner.polls.every((q) => !q.get('v')), 'the owner is not counted as a viewer');
    assert.deepEqual(owner.errors, []);
    console.log("PASS the owner mutes a viewer and sets the room's title and notice");
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
