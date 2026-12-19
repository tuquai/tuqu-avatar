// Settings page tests for host mode (API/Pi), Pi provider/model, OpenAI subscription & DeepSeek API auth,
// independent Pi tool permission toggles (including dynamically exposed tools), reload persistence without
// plaintext key prefill, and error display on invalid input or save failure.
// Usage: node tests/web/pi-settings.browser.cjs
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_PATH || 'playwright');

const web = path.resolve(__dirname, '../../web');
const base = 'http://localhost:19058';

function maskSecret(v) {
  if (!v) return '';
  return v.length > 10 ? `${v.slice(0, 3)}…${v.slice(-4)}` : '…';
}

function createServerState() {
  const state = {
    host_mode: 'api',
    pi: {
      provider: 'deepseek',
      model: 'deepseek-flash',
      tools: {
        web_search: true,
        bash: false,
        read: false,
        edit: false,
        write: false,
        custom_mcp: false,
      },
    },
    keys: {
      deepseek: '',
      openai: '',
      gemini: '',
      tuqu: '',
    },
    base_urls: {
      deepseek: 'https://api.deepseek.com/v1',
      openai: 'https://api.openai.com/v1',
      gemini: 'https://generativelanguage.googleapis.com/v1beta',
    },
    roles: {
      chat: { provider: 'deepseek', model: 'deepseek-flash', thinking: 'off' },
    },
    block_words: [],
    openaiLoggedIn: false,
    openaiAccountId: '',
    openaiError: null,
    deepseekError: null,
    login: {
      id: null,
      provider: 'openai-codex',
      state: 'idle',
      method: 'browser',
      auth_url: null,
      verification_uri: null,
      user_code: null,
      instructions: null,
      error: null,
      updated_at_ms: 0,
    },
    forceSaveFailure: null,
  };

  function piAuth() {
    const dsSet = Boolean(state.keys.deepseek);
    const dsStatus = state.deepseekError ? 'invalid' : (dsSet ? 'ready' : 'not_ready');
    const dsReady = dsSet && !state.deepseekError;
    const oaiPending = state.login.state === 'pending';
    const oaiStatus = state.openaiLoggedIn
      ? (oaiPending ? 'logging_in' : 'ready')
      : (oaiPending ? 'logging_in' : (state.openaiError ? 'invalid' : 'not_ready'));
    const oaiReady = state.openaiLoggedIn && !state.openaiError;
    return {
      active_provider: state.pi.provider,
      active_ready: state.pi.provider === 'deepseek' ? dsReady : oaiReady,
      active_message: state.pi.provider === 'deepseek'
        ? (state.deepseekError || (dsSet ? '已配置 DeepSeek API Key（来自设置）' : '未配置 DeepSeek API Key'))
        : (state.openaiError || (state.openaiLoggedIn ? '已通过 Pi OpenAI 订阅登录' : '尚未登录 OpenAI 订阅')),
      providers: {
        deepseek: {
          provider: 'deepseek',
          auth_type: 'api_key',
          status: dsStatus,
          ready: dsReady,
          source: dsSet ? 'settings' : '',
          masked: maskSecret(state.keys.deepseek),
          message: state.deepseekError || (dsSet ? '已配置 DeepSeek API Key（来自设置）' : '未配置 DeepSeek API Key，请先填写 API Key 或设置 DEEPSEEK_API_KEY。'),
          error: state.deepseekError,
        },
        'openai-codex': {
          provider: 'openai-codex',
          auth_type: 'subscription',
          status: oaiStatus,
          ready: oaiReady,
          source: state.openaiLoggedIn ? 'pi_auth' : '',
          account_id: state.openaiLoggedIn ? maskSecret(state.openaiAccountId) : '',
          expires_at: state.openaiLoggedIn ? Date.now() + 3600_000 : null,
          expired: false,
          message: state.openaiError || (oaiPending
            ? '正在进行 OpenAI 订阅登录，请在浏览器完成授权。'
            : (state.openaiLoggedIn ? '已通过 Pi OpenAI 订阅登录' : '尚未登录 OpenAI 订阅，请通过 Pi 订阅登录完成授权。')),
          error: state.openaiError,
        },
      },
      login: { ...state.login },
    };
  }

  function settingsPayload() {
    const keys = {};
    for (const [k, v] of Object.entries(state.keys)) {
      keys[k] = { set: Boolean(v), masked: maskSecret(v), from: v ? 'settings' : '' };
    }
    return {
      keys,
      block_words: state.block_words,
      block_words_env: [],
      effect_cards: [],
      host_mode: state.host_mode,
      host_modes: ['api', 'pi'],
      pi: {
        provider: state.pi.provider,
        model: state.pi.model,
        tools: { ...state.pi.tools },
      },
      pi_providers: {
        local: {
          name: '本地模型（OpenAI 兼容）',
          auth_type: 'local',
          models: ['qwen4-35b-a3b'],
        },
        deepseek: {
          name: 'DeepSeek API',
          auth_type: 'api_key',
          models: ['deepseek-flash', 'deepseek-v4-pro', 'deepseek-chat', 'deepseek-reasoner'],
        },
        'openai-codex': {
          name: 'OpenAI 订阅',
          auth_type: 'subscription',
          models: ['gpt-6-sol', 'gpt-6.1-terra', 'gpt-5.6-terra'],
        },
      },
      pi_tools: [
        { id: 'web_search', name: '网络搜索', hint: '允许 Pi 通过 SearXNG 搜索实时网络信息。', dangerous: false },
        { id: 'bash', name: '本地命令执行', hint: '允许 Pi 执行本机 shell 命令（仍受命令黑名单与审批守卫约束）。', dangerous: true },
        { id: 'read', name: '读取文件', hint: '允许 Pi 读取工作目录内的本地文件内容。', dangerous: false },
        { id: 'edit', name: '编辑文件', hint: '允许 Pi 修改已有本地文件内容。', dangerous: true },
        { id: 'write', name: '写入文件', hint: '允许 Pi 创建或覆盖本地文件。', dangerous: true },
        { id: 'custom_mcp', name: '扩展测试工具', hint: '验证前端动态展示后端开放的其他 Pi 工具权限。', dangerous: false },
      ],
      pi_auth: piAuth(),
      roles: state.roles,
      base_urls: { ...state.base_urls },
      providers: {
        deepseek: {
          name: 'DeepSeek',
          models: ['deepseek-flash', 'deepseek-chat'],
          vision: false,
          search: true,
          thinking: ['off', 'high'],
          keys_url: 'https://platform.deepseek.com/api_keys',
          base_url: 'https://api.deepseek.com/v1',
        },
      },
      role_names: { chat: '直播回复' },
      role_groups: { live: ['chat'] },
      role_hints: { chat: '直播间回复' },
      thinking_roles: ['chat'],
      needs: {},
      not_for: {},
      thinking: ['off', 'low', 'medium', 'high'],
      tuqu: { signup_url: 'https://tuqu.example/signup', keys_url: 'https://tuqu.example/keys' },
    };
  }

  return { state, piAuth, settingsPayload };
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.BROWSER_PATH });
  try {
    const page = await browser.newPage();
    const errors = [];
    const posts = [];
    // the page saves by itself: wait until it has sent everything
    const settled = async () => {
      for (let n = -1; n !== posts.length;) { n = posts.length; await page.waitForTimeout(400); }
    };
    page.on('pageerror', (e) => errors.push(e.message));

    const srv = createServerState();
    const promptGroup = { label: '主播通用规则', defaults: { 'AGENTS.md': '原始规则', 'USER.md': '观众' },
      values: { 'AGENTS.md': '原始规则', 'USER.md': '观众' }, custom: [] };
    let rejectPrompt = false;

    await page.route(base + '/**', async (route) => {
      const url = new URL(route.request().url());
      if (['/settings.html', '/nav.js', '/llm.js'].includes(url.pathname)) {
        return route.fulfill({ path: path.join(web, url.pathname.slice(1)) });
      }
      if (url.pathname === '/api/settings/pi/prompts') {
        if (route.request().method() === 'POST') {
          if (rejectPrompt) return route.fulfill({ json: { code: -1, msg: '写入失败' } });
          const { group, changes } = route.request().postDataJSON();
          assert.equal(group, 'hosts');
          for (const [k, text] of Object.entries(changes)) {
            promptGroup.values[k] = text ?? promptGroup.defaults[k];
            promptGroup.custom = text === null ? [] : [k];
          }
        }
        return route.fulfill({ json: { code: 0, data: { groups: { hosts: promptGroup } } } });
      }
      if (url.pathname === '/api/settings' && route.request().method() === 'GET') {
        return route.fulfill({ json: { code: 0, data: srv.settingsPayload() } });
      }
      if (url.pathname === '/api/settings' && route.request().method() === 'POST') {
        const body = route.request().postDataJSON();
        posts.push(body);
        if (srv.state.forceSaveFailure) {
          const err = srv.state.forceSaveFailure;
          srv.state.forceSaveFailure = null;
          if (err.status) {
            return route.fulfill({ status: err.status, body: 'internal failure' });
          }
          return route.fulfill({ json: { code: -1, msg: err.msg } });
        }
        if (body.host_mode !== undefined) {
          if (!['api', 'pi'].includes(body.host_mode)) {
            return route.fulfill({ json: { code: -1, msg: '主播运行模式只能是 api 或 pi' } });
          }
          srv.state.host_mode = body.host_mode;
        }
        if (body.pi) {
          if (!['deepseek', 'openai-codex', 'local'].includes(body.pi.provider)) {
            return route.fulfill({ json: { code: -1, msg: `不支持的 Pi 供应商：${body.pi.provider}` } });
          }
          const m = String(body.pi.model ?? '').trim();
          if (!m || /\s/.test(m) || m.length > 100) {
            return route.fulfill({ json: { code: -1, msg: 'Pi 模型格式不对' } });
          }
          srv.state.pi.provider = body.pi.provider;
          srv.state.pi.model = m;
          if (body.pi.tools) {
            for (const [k, v] of Object.entries(body.pi.tools)) {
              srv.state.pi.tools[k] = Boolean(v);
            }
          }
        }
        if (body.keys) {
          for (const [k, v] of Object.entries(body.keys)) {
            if (v === null) {
              srv.state.keys[k] = '';
              if (k === 'deepseek') srv.state.deepseekError = null;
            } else {
              const s = String(v).trim();
              if (/\s/.test(s) || s.length > 300) {
                return route.fulfill({ json: { code: -1, msg: `${k} 的 key 格式不对` } });
              }
              if (s) {
                srv.state.keys[k] = s;
                if (k === 'deepseek') srv.state.deepseekError = null;
              }
            }
          }
        }
        return route.fulfill({ json: { code: 0, data: srv.settingsPayload() } });
      }
      if (url.pathname === '/api/settings/pi/auth' && route.request().method() === 'GET') {
        return route.fulfill({ json: { code: 0, data: srv.piAuth() } });
      }
      if (url.pathname === '/api/settings/pi/auth/login' && route.request().method() === 'POST') {
        const body = route.request().postDataJSON();
        if (body.method === 'device_code') {
          srv.state.login = {
            id: 'login-device-1',
            provider: 'openai-codex',
            state: 'pending',
            method: 'device_code',
            auth_url: 'https://auth.openai.example/device',
            verification_uri: 'https://auth.openai.example/device',
            user_code: 'ABCD-9876',
            instructions: '请在浏览器打开验证页面并输入上方一次性代码完成 OpenAI 订阅登录。',
            error: null,
            updated_at_ms: Date.now(),
          };
        } else {
          srv.state.login = {
            id: 'login-browser-1',
            provider: 'openai-codex',
            state: 'pending',
            method: 'browser',
            auth_url: 'https://auth.openai.example/oauth/authorize?client_id=test',
            verification_uri: null,
            user_code: null,
            instructions: '请在浏览器打开上方登录链接完成授权；如回调未自动完成，可将最终跳转地址粘贴提交。',
            error: null,
            updated_at_ms: Date.now(),
          };
        }
        return route.fulfill({ json: { code: 0, data: srv.piAuth() } });
      }
      if (url.pathname === '/api/settings/pi/auth/submit' && route.request().method() === 'POST') {
        const body = route.request().postDataJSON();
        if (body.input === 'bad-callback') {
          return route.fulfill({ json: { code: -1, msg: 'OpenAI 订阅登录失败：state mismatch' } });
        }
        srv.state.openaiLoggedIn = true;
        srv.state.openaiAccountId = 'acct_openai_sub_99887766';
        srv.state.openaiError = null;
        srv.state.login = { ...srv.state.login, state: 'succeeded', error: null };
        return route.fulfill({ json: { code: 0, data: srv.piAuth() } });
      }
      if (url.pathname === '/api/settings/pi/auth/cancel' && route.request().method() === 'POST') {
        srv.state.login = { ...srv.state.login, state: 'cancelled', error: '已取消 OpenAI 订阅登录。' };
        return route.fulfill({ json: { code: 0, data: srv.piAuth() } });
      }
      if (url.pathname === '/api/settings/pi/auth/logout' && route.request().method() === 'POST') {
        srv.state.openaiLoggedIn = false;
        srv.state.openaiAccountId = '';
        srv.state.openaiError = null;
        srv.state.login = { ...srv.state.login, state: 'idle', error: null, auth_url: null, user_code: null };
        return route.fulfill({ json: { code: 0, data: srv.piAuth() } });
      }
      if (url.pathname === '/api/settings/pi/auth/check' && route.request().method() === 'POST') {
        const body = route.request().postDataJSON();
        if (body.provider === 'deepseek') {
          const candidate = body.key || srv.state.keys.deepseek;
          if (!candidate || candidate === 'sk-invalid-401-token') {
            srv.state.deepseekError = 'DeepSeek API Key 无效或已失效（HTTP 401）';
            const data = srv.piAuth();
            data.check = { provider: 'deepseek', ready: false, status: 'invalid', message: srv.state.deepseekError };
            return route.fulfill({ json: { code: 0, data } });
          }
          srv.state.deepseekError = null;
          const data = srv.piAuth();
          data.check = { provider: 'deepseek', ready: true, status: 'ready', message: 'DeepSeek API Key 认证有效。' };
          return route.fulfill({ json: { code: 0, data } });
        }
        const data = srv.piAuth();
        data.check = {
          provider: 'openai-codex',
          ready: srv.state.openaiLoggedIn,
          status: srv.state.openaiLoggedIn ? 'ready' : 'not_ready',
          message: srv.state.openaiLoggedIn ? 'OpenAI 订阅认证有效。' : '尚未登录 OpenAI 订阅，请先通过 Pi 订阅登录完成授权。',
        };
        return route.fulfill({ json: { code: 0, data } });
      }
      return route.fulfill({ status: 404 });
    });

    await page.goto(base + '/settings.html');
    await page.waitForSelector('#pi-tool-web_search');

    await page.locator('#pi-prompts summary').first().click({ timeout: 3000 });
    const editor = page.locator('#prompt-text');
    await editor.fill('新规则 <script>文本</script>');
    rejectPrompt = true;
    await page.click('#prompt-save');
    await page.waitForFunction(() => document.querySelector('#prompt-status').textContent.includes('写入失败'));
    assert.equal(await editor.inputValue(), '新规则 <script>文本</script>');
    rejectPrompt = false;
    await page.click('#prompt-save');
    await page.waitForFunction(() => document.querySelector('#prompt-status').textContent.includes('已保存'));
    await page.reload();
    await page.locator('#pi-prompts summary').first().click();
    await editor.waitFor();
    assert.equal(await editor.inputValue(), '新规则 <script>文本</script>');
    await page.click('#prompt-reset');
    assert.equal(await editor.inputValue(), '原始规则');
    await page.click('#prompt-save');
    await page.waitForFunction(() => document.querySelector('#prompt-status').textContent.includes('已保存'));
    assert.deepEqual(promptGroup.custom, []);
    assert.deepEqual(posts, []);
    console.log('PASS prompt save, reload, error recovery and reset are independent of normal auto-save');

    // 1. Default state rendered properly, including dynamically exposed tools
    assert.equal(await page.locator('#host-mode-api').isChecked(), true);
    assert.equal(await page.locator('#host-mode-pi').isChecked(), false);
    assert.equal(await page.locator('#pi-provider').inputValue(), 'deepseek');
    assert.equal(await page.locator('#pi-model').inputValue(), 'deepseek-flash');
    assert.equal(await page.locator('#pi-tool-web_search').isChecked(), true);
    assert.equal(await page.locator('#pi-tool-bash').isChecked(), false);
    assert.equal(await page.locator('#pi-tool-read').isChecked(), false);
    assert.equal(await page.locator('#pi-tool-edit').isChecked(), false);
    assert.equal(await page.locator('#pi-tool-write').isChecked(), false);
    assert.equal(await page.locator('#pi-tool-custom_mcp').isChecked(), false);
    assert.equal(await page.locator('#pi-deepseek-pill').textContent(), '未配置');
    console.log('PASS initial API/Pi mode, provider, model, auth status, and dynamic tools render');

    // 2. Switch to Pi mode, update DeepSeek API key via Pi panel, verify sync + check + independent tool toggles
    const secretKey = 'sk-deepseek-secret-live-9876543210';
    await page.locator('#host-mode-pi').check();
    await page.locator('#pi-deepseek-key').fill('sk-invalid-401-token');
    assert.equal(await page.locator('#key-deepseek').inputValue(), 'sk-invalid-401-token');
    await page.locator('#btn-pi-deepseek-check').click();
    await page.waitForFunction(() => document.getElementById('pi-auth-msg-deepseek').textContent.includes('401'));
    assert.equal(await page.locator('#pi-deepseek-pill').textContent(), '校验失败');

    await page.locator('#pi-deepseek-key').fill(secretKey);
    await page.locator('#btn-pi-deepseek-check').click();
    await page.waitForFunction(() => document.getElementById('pi-auth-msg-deepseek').textContent.includes('认证有效'));

    await page.locator('#pi-model-preset').selectOption('deepseek-v4-pro');
    assert.equal(await page.locator('#pi-model').inputValue(), 'deepseek-v4-pro');

    // Toggle independent Pi tools: disable web_search, enable bash + read + custom_mcp, keep edit/write off
    await page.locator('#pi-tool-web_search').uncheck();
    await page.locator('#pi-tool-bash').check();
    await page.locator('#pi-tool-read').check();
    await page.locator('#pi-tool-custom_mcp').check();

    // saved by themselves, no button
    await settled();
    await page.waitForFunction(() => document.getElementById('saveMsg').textContent.includes('已保存'));

    const savedBody = posts.at(-1);
    assert.equal(savedBody.host_mode, 'pi');
    assert.equal(savedBody.pi.provider, 'deepseek');
    assert.equal(savedBody.pi.model, 'deepseek-v4-pro');
    assert.deepEqual(savedBody.pi.tools, {
      web_search: false,
      bash: true,
      read: true,
      edit: false,
      write: false,
      custom_mcp: true,
    });
    // the key went out once, when it was filled in; the later saves leave it as it is
    assert.equal(posts.filter((b) => b.keys.deepseek === secretKey).length, 1);
    assert.equal(savedBody.keys.deepseek, undefined);

    // Key inputs must be cleared and never prefilled in plaintext
    assert.equal(await page.locator('#pi-deepseek-key').inputValue(), '');
    assert.equal(await page.locator('#key-deepseek').inputValue(), '');
    assert.match(await page.locator('#pi-deepseek-meta').textContent(), /sk-…3210/);
    assert.match(await page.locator('#state-deepseek').textContent(), /sk-…3210/);
    console.log('PASS Pi mode + DeepSeek key sync/check/save + independent tools + no plaintext prefill');

    // 3. Reload page and verify everything persists & plaintext secret never appears in DOM/inputs
    await page.reload();
    await page.waitForSelector('#pi-tool-custom_mcp');
    assert.equal(await page.locator('#host-mode-pi').isChecked(), true);
    assert.equal(await page.locator('#pi-provider').inputValue(), 'deepseek');
    assert.equal(await page.locator('#pi-model').inputValue(), 'deepseek-v4-pro');
    assert.equal(await page.locator('#pi-tool-web_search').isChecked(), false);
    assert.equal(await page.locator('#pi-tool-bash').isChecked(), true);
    assert.equal(await page.locator('#pi-tool-read').isChecked(), true);
    assert.equal(await page.locator('#pi-tool-edit').isChecked(), false);
    assert.equal(await page.locator('#pi-tool-write').isChecked(), false);
    assert.equal(await page.locator('#pi-tool-custom_mcp').isChecked(), true);
    assert.equal(await page.locator('#pi-deepseek-key').inputValue(), '');
    assert.equal(await page.locator('#key-deepseek').inputValue(), '');
    const htmlAfterReload = await page.content();
    assert.equal(htmlAfterReload.includes(secretKey), false, 'plaintext secret key leaked in DOM');
    console.log('PASS reload reads back saved choices without plaintext key prefill');

    // 4. Switch to OpenAI subscription, test browser login, callback submit, check, logout, and device code + cancel
    await page.locator('#pi-provider').selectOption('openai-codex');
    assert.equal(await page.locator('#pi-model').inputValue(), 'gpt-6-sol');
    assert.equal(await page.locator('#pi-openai-pill').textContent(), '未登录');

    await page.locator('#btn-pi-openai-browser').click();
    await page.waitForSelector('#pi-openai-login-box:not(.hidden)');
    assert.equal(
      await page.locator('#pi-openai-auth-link').getAttribute('href'),
      'https://auth.openai.example/oauth/authorize?client_id=test'
    );

    // Empty submit shows error
    await page.locator('#btn-pi-openai-submit').click();
    assert.match(await page.locator('#pi-auth-msg-openai').textContent(), /请先粘贴/);

    // Invalid callback submit shows server reason
    await page.locator('#pi-oauth-input').fill('bad-callback');
    await page.locator('#btn-pi-openai-submit').click();
    await page.waitForFunction(() => document.getElementById('pi-auth-msg-openai').textContent.includes('state mismatch'));

    // Valid callback completes login and clears callback input
    await page.locator('#pi-oauth-input').fill('http://localhost:1455/auth/callback?code=ok123');
    await page.locator('#btn-pi-openai-submit').click();
    await page.waitForFunction(() => document.getElementById('pi-openai-pill').textContent === '已登录');
    assert.equal(await page.locator('#pi-oauth-input').inputValue(), '');
    assert.match(await page.locator('#pi-openai-meta').textContent(), /acc…7766/);

    // Save OpenAI subscription provider + custom model and reload
    await page.locator('#pi-model').fill('gpt-6.1-terra');
    await page.locator('#pi-model').press('Tab');
    await settled();
    await page.waitForFunction(() => document.getElementById('saveMsg').textContent.includes('已保存'));

    await page.reload();
    await page.waitForSelector('#pi-provider');
    assert.equal(await page.locator('#pi-provider').inputValue(), 'openai-codex');
    assert.equal(await page.locator('#pi-model').inputValue(), 'gpt-6.1-terra');
    assert.equal(await page.locator('#pi-openai-pill').textContent(), '已登录');

    // Check status & logout
    await page.locator('#btn-pi-openai-check').click();
    await page.waitForFunction(() => document.getElementById('pi-auth-msg-openai').textContent.includes('认证有效'));
    await page.locator('#btn-pi-openai-logout').click();
    await page.waitForFunction(() => document.getElementById('pi-openai-pill').textContent === '未登录');

    // Device code flow + cancel
    await page.locator('#btn-pi-openai-device').click();
    await page.waitForFunction(() => document.getElementById('pi-openai-user-code').textContent === 'ABCD-9876');
    await page.locator('#btn-pi-openai-cancel').click();
    await page.locator('#pi-openai-login-box').waitFor({ state: 'hidden' });
    console.log('PASS OpenAI subscription browser/device login, submit, check, logout, cancel, and reload');

    // 5. Invalid inputs & save failures show explicit reasons on page
    await page.locator('#pi-model').fill('bad model with spaces');
    await page.locator('#pi-model').press('Tab');
    await page.waitForFunction(() => document.getElementById('saveMsg').textContent.includes('Pi 模型格式不对'));
    assert.equal(await page.locator('#saveMsg').evaluate((el) => el.classList.contains('bad')), true);

    await page.locator('#pi-model').fill('gpt-6.1-terra');
    await page.locator('#pi-provider').selectOption('deepseek');
    await page.locator('#pi-deepseek-key').fill('sk-bad key with space');
    await page.locator('#pi-deepseek-key').press('Tab');
    await page.waitForFunction(() => document.getElementById('saveMsg').textContent.includes('deepseek 的 key 格式不对'));
    await page.locator('#pi-deepseek-key').fill('');
    await page.locator('#key-deepseek').fill('');

    await page.locator('#key-deepseek').press('Tab');
    await settled();
    srv.state.forceSaveFailure = { status: 500 };
    await page.locator('#pi-tool-edit').check();
    await page.waitForFunction(() => document.getElementById('saveMsg').textContent.includes('HTTP 500'));
    assert.equal(await page.locator('#saveMsg').evaluate((el) => el.classList.contains('bad')), true);
    console.log('PASS invalid inputs and server save failures display explicit error reasons');

    await page.locator('#pi-provider').selectOption('local');
    await settled();
    assert.equal(srv.state.pi.provider, 'local');
    assert.equal(srv.state.pi.model, 'qwen4-35b-a3b');
    assert.equal(await page.locator('#pi-auth-openai').isVisible(), false);
    assert.equal(await page.locator('#pi-auth-deepseek').isVisible(), false);
    console.log('PASS local model selection saves without a subscription or API key prompt');

    assert.deepEqual(errors, []);
    console.log('PASS zero uncaught page errors');
  } finally {
    await browser.close();
  }
})().catch((e) => { console.error(e); process.exit(1); });
