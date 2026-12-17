// Run against a local rehearsal with a synthetic feed. Never send a chat or change the shared relay.
const assert = require('node:assert/strict');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');
(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    page.setDefaultTimeout(20000);
    await page.goto(process.env.REHEARSAL_SETUP);
    await page.waitForFunction(() => document.querySelector('video').videoWidth);
    assert.ok(await page.locator('#monitor').count(), 'operator monitor missing');
    assert.equal(await page.isChecked('#webSearch'), false);
    const forbidden = await page.evaluate(async () => {
      const url = new URL('settings', document.querySelector('#viewer').value);
      const res = await fetch(url, { method:'POST', headers:{'Content-Type':'application/json'},
        body:JSON.stringify({ interaction:true, webSearch:true }) });
      return res.ok;
    });
    assert.equal(forbidden, false);
    for (const checked of [true, false]) {
      const saved = page.waitForResponse(r => r.url().endsWith('/settings'));
      await page.setChecked('#webSearch', checked);
      assert.ok((await saved).ok());
      await page.reload();
      await page.waitForFunction(value => document.querySelector('#host').textContent &&
        document.querySelector('#webSearch').checked === value, checked);
    }
    await page.waitForFunction(() => document.querySelector('video').videoWidth);
    await page.click('#listen');
    await page.waitForFunction(() => /[1-9]\d* 帧.*声音已开.*峰值 −?\d+ dBFS/.test(document.querySelector('#monitor').textContent));
    console.log(await page.textContent('#monitor'));
    await page.click('#compat');
    await page.waitForFunction(() => document.querySelector('#state').textContent.includes('兼容') &&
      document.querySelector('video').currentTime > 0 && !document.querySelector('video').muted);
    await page.click('#recover');
    await page.waitForFunction(() => document.querySelector('#state').textContent.includes('实时') &&
      document.querySelector('video').currentTime > 0 && !document.querySelector('video').muted);
    console.log('PASS compatible and realtime playback with audio enabled');
  } finally { await browser.close(); }
})().catch(e => { console.error(e.message); process.exitCode = 1; });
