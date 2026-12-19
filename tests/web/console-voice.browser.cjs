// The console's host voice: the host's own voices (its package's, by its name, and those made here) and
// every other saved voice to speak with, a voice cloned from an uploaded clip, and one designed from the
// persona: three voices to hear, 换一批, and the one chosen kept beside the others (并存, "<name>-2") or
// over the host's current voice (覆盖, the package's included; never a borrowed one). Then the host's lines.
// Every request is mocked; the page is not connected. Each check prints PASS.
// Usage: node tests/web/console-voice.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19064';
const WAV = 'data:audio/wav;base64,UklGRiQAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQAAAAA=';

// the service's side: the host's voices, the library, what was asked
const host = { current: null, voices: [], replacedPackage: false };
const library = [{ id: 'pkg', name: '露娜' }, { id: 'fish', name: '大肥鱼' }];
const calls = [];
const view = () => {
  const voices = [...(host.replacedPackage ? [] : [{ id: 'pkg', name: '露娜', kind: 'package' }]), ...host.voices];
  const id = host.current || 'pkg';
  return { avatar: 'luna', voice_id: id, package_voice_id: host.replacedPackage ? null : 'pkg', voices,
    voice_source: id === 'pkg' ? 'package' : host.voices.some((v) => v.id === id) ? 'local' : 'other' };
};
const status = () => ({
  avatars: ['luna'], default_avatar: 'luna',
  avatar_moods: {}, avatar_actions: {}, action_labels: {}, custom_actions: {}, avatar_effects: {},
  avatar_personas: { luna: { name: '露娜', system_prompt: '你是露娜。', ...view() } }, mood_labels: {}, default_engine: 'voxcpm2',
  engines: { voxcpm2: { label: 'VoxCPM', ok: true, defaults: { description: '' }, voices: [...library] } },
  llm: { system_prompt: '' }, llm_routes: {}, ai_roles: [],
});
let seed = 100, newId = 0;
// the host's lines: none until written; then recorded in the current voice
let lines = null, linesOn = true;
const linesView = () => {
  const of = (list) => (lines ? list : []).map((text) => ({ text, ready: true }));
  return { avatar: 'luna', voice_id: view().voice_id, fillers: of(['嗯……让我想想啊。', '好嘞好嘞。']),
    holding: of(['等我翻翻资料哦。']), catchphrases: of(['宝子们冲呀！']), fillers_on: !!lines && linesOn, progress: null };
};
function save(kind, mode) {
  const id = kind + ++newId;
  const own = view().voices.find((v) => v.id === view().voice_id);
  const over = mode === 'overwrite' && own;
  const name = over ? over.name : `露娜-${host.voices.length + 2}`;
  if (over) {
    host.voices = host.voices.filter((v) => v.id !== over.id);
    if (over.kind === 'package') host.replacedPackage = true;
    library.splice(library.findIndex((v) => v.id === over.id), 1);
  }
  host.voices.push({ id, name, kind });
  library.push({ id, name });
  host.current = id;
  return view();
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await page.route(base + '/**', async (route) => {
      const req = route.request(), p = new URL(req.url()).pathname;
      if (p === '/console.html' || p.endsWith('.js')) return route.fulfill({ path: path.join(web, path.basename(p)) });
      if (p === '/api/console/status') return route.fulfill({ json: { code: 0, data: status() } });
      if (p.startsWith('/api/console/host-voice/')) {
        const what = p.split('/').pop();
        const body = what === 'upload' ? { mode: /name="mode"\r\n\r\n(\w+)/.exec(req.postData())[1] } : req.postDataJSON();
        calls.push({ what, ...body });
        const data = {
          use: () => { host.current = body.voice_id === 'pkg' ? null : body.voice_id; return view(); },
          suggest: () => ({ description: '二十出头的年轻女性，声音清亮', text: '大家好呀，欢迎来到直播间！' }),
          sample: () => ({ seed: seed++, audio: WAV }),
          design: () => save('design', body.mode),
          upload: () => save('upload', body.mode),
        }[what]();
        return route.fulfill({ json: { code: 0, data } });
      }
      if (p.startsWith('/api/console/host-lines')) {
        const what = p.split('/').pop();
        if (what === 'audio') { calls.push({ what: 'audio', ...Object.fromEntries(new URL(req.url()).searchParams) }); return route.fulfill({ body: Buffer.from(WAV.split(',')[1], 'base64'), contentType: 'audio/wav' }); }
        if (what === 'generate') lines = true;
        if (what === 'fillers') { const b = req.postDataJSON(); calls.push({ what: 'fillers', ...b }); linesOn = b.on; }
        return route.fulfill({ json: { code: 0, data: linesView() } });
      }
      const data = { '/api/console/roles': { roles: [] }, '/api/console/live_hosts': { hosts: [], https_port: 0 },
        '/api/console/phrases': { lines: [], max: 20, fillers: [] } }[p] || {};
      return route.fulfill({ json: { code: 0, data } });
    });
    const options = () => page.$$eval('#vVoice option', (o) => o.map((x) => x.textContent));
    const groups = () => page.$$eval('#vVoice optgroup', (g) => g.map((x) => x.label));
    const overwrite = () => page.$eval('#vMode', (el) => el.querySelector('input[value="overwrite"]')?.parentElement.textContent.trim() || null);
    await page.goto(base + '/console.html');
    await page.waitForSelector('#vDesign');
    assert.deepEqual(await options(), ['露娜', '大肥鱼'], 'the package voice by its name, then every other saved voice');
    assert.deepEqual(await groups(), ['露娜的声音', '语音库里的其他声音']);
    assert.equal(await page.inputValue('#vVoice'), 'pkg');
    assert.equal(await overwrite(), '覆盖「露娜」', 'the package voice can be overwritten');
    console.log('PASS the host starts with its package voice, named, and every saved voice to choose');

    await page.click('#vDesign');
    await page.waitForFunction(() => document.querySelectorAll('#vCands audio').length === 3);
    assert.match(await page.textContent('#vBrief'), /年轻女性.*欢迎来到直播间/);
    await page.click('#vMore');
    await page.waitForFunction(() => document.querySelectorAll('#vCands audio').length === 3 && !document.getElementById('vMore').disabled);
    assert.equal(calls.filter((c) => c.what === 'sample').length, 6);
    console.log('PASS AI design: three voices of the persona\'s line, and a new batch');

    await page.click('#vCands .vcand:nth-child(2) button');
    await page.waitForFunction(() => /露娜-2/.test(document.getElementById('vMsg').textContent));
    assert.deepEqual(calls.at(-1), { what: 'design', avatar: 'luna', description: '二十出头的年轻女性，声音清亮',
      text: '大家好呀，欢迎来到直播间！', seed: 104, mode: 'keep' });
    assert.deepEqual(await options(), ['露娜', '露娜-2', '大肥鱼']);
    assert.equal(await page.inputValue('#vVoice'), 'design1', 'the new voice is used at once');
    assert.match(await page.textContent('#vMode'), /并存，叫「露娜-3」[\s\S]*覆盖「露娜-2」/);
    console.log('PASS the chosen voice is kept beside the package voice as 露娜-2 and used');

    await page.check('#vMode input[value="overwrite"]');
    await page.setInputFiles('#vDrop input', { name: 'me.wav', mimeType: 'audio/wav', buffer: Buffer.from('RIFF') });
    await page.waitForFunction(() => document.getElementById('vVoice').value === 'upload2');
    assert.equal(calls.at(-1).mode, 'overwrite');
    assert.deepEqual(await options(), ['露娜', '露娜-2', '大肥鱼'], 'the uploaded voice took 露娜-2\'s place');
    console.log('PASS an uploaded clip overwrites the current voice made here');

    await page.selectOption('#vVoice', 'fish');
    await page.waitForFunction(() => /用「大肥鱼」说话/.test(document.getElementById('vMsg').textContent));
    assert.deepEqual(calls.at(-1), { what: 'use', avatar: 'luna', voice_id: 'fish' });
    assert.equal(await overwrite(), null, 'a borrowed voice is never overwritten');
    console.log('PASS another host\'s saved voice can be used, and is not overwritten');

    await page.selectOption('#vVoice', 'pkg');
    await page.waitForFunction(() => /用「露娜」说话/.test(document.getElementById('vMsg').textContent));
    await page.check('#vMode input[value="overwrite"]');
    await page.click('#vDesign');
    await page.waitForFunction(() => document.querySelectorAll('#vCands audio').length === 3 && !document.getElementById('vMore').disabled);
    await page.click('#vCands .vcand:nth-child(1) button');
    await page.waitForFunction(() => document.getElementById('vVoice').value === 'design3');
    assert.equal(calls.at(-1).mode, 'overwrite');
    assert.deepEqual(await options(), ['露娜-2', '露娜', '大肥鱼'], 'the new voice took the package voice\'s name and place');
    console.log('PASS the package voice is overwritten and the new one keeps its name');

    await page.waitForFunction(() => /还没有套话/.test(document.getElementById('vLinesMsg').textContent));
    assert.equal(await page.isHidden('#vFillers'), true, 'no filler switch before there are fillers');
    await page.click('#vLinesMake');
    await page.waitForFunction(() => /已用当前声音录好 4 句/.test(document.getElementById('vLinesMsg').textContent));
    assert.match(await page.textContent('#vLinesList'), /垫话[\s\S]*嗯……让我想想啊。[\s\S]*查资料前[\s\S]*口头禅[\s\S]*宝子们冲呀！/);
    assert.equal(await page.isChecked('#vFillers'), true, 'fillers are on for a host that has them');
    assert.equal(await page.textContent('#vLinesMake'), '重新写一批');
    await page.uncheck('#vFillers');
    await page.waitForFunction(() => !document.getElementById('vFillers').checked);
    assert.deepEqual(calls.at(-1), { what: 'fillers', avatar: 'luna', on: false });
    await page.click('#vLinesList button.vline[data-kind="holding"]');
    await page.waitForFunction(() => document.querySelector('button.vline[data-kind="holding"]'));
    for (let i = 0; i < 20 && calls.at(-1).what !== 'audio'; i++) await page.waitForTimeout(100);
    assert.deepEqual(calls.at(-1), { what: 'audio', avatar: 'luna', kind: 'holding', i: '0' });
    console.log('PASS the host\'s lines are written, shown as recorded, heard, and the fillers turn off');

    assert.deepEqual(errors, []);
    console.log('PASS no page errors');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
