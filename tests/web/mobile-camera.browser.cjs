const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

(async () => {
  const browser = await chromium.launch({
    executablePath: process.env.BROWSER_PATH,
    args: ['--use-fake-device-for-media-stream'],
  });
  try {
    const page = await browser.newPage({
      viewport: { width: 375, height: 667 }, hasTouch: true, isMobile: true, permissions: ['camera'],
    });
    const base = 'https://room.test';
    await page.route(base + '/**', route => {
      const p = new URL(route.request().url()).pathname;
      if (p === '/live.html' || /\.m?js$/.test(p)) {
        return route.fulfill({ path: path.join(__dirname, '../../web', p) });
      }
      return route.fulfill({ json: { code: 0, data: { hosts: [{ id: 'a', name: '主播', avatar: 'a' }] } } });
    });
    await page.goto(base + '/live.html');
    await page.waitForFunction(() => current && window.SceneChange);
    await page.evaluate(() => { sessionid = 'phone'; setState('live'); });
    await page.click('#camera');
    await page.waitForFunction(() => camera.preview.videoWidth > 0);
    const settings = await page.evaluate(() => camera.stream.getVideoTracks()[0].getSettings());
    assert.ok(settings.width <= 640 && settings.height <= 480 && settings.frameRate <= 12);
    assert.equal(await page.evaluate(() => !!camera.watching), false);
    assert.ok(await page.evaluate(async () => (await camera.snapshot()).size > 0));
    await page.check('#observeCamera');
    assert.equal(await page.evaluate(() => !!camera.watching), true);
    await page.uncheck('#observeCamera');
    assert.equal(await page.evaluate(() => !!camera.watching), false);
    console.log('PASS mobile capture, on-demand snapshots and optional scene watching');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exit(1); });
