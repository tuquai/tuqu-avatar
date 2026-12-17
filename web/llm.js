// Model routing on the owner's pages (console, studio, roles, settings), never on a viewer's:
//  - llm.text(el, text): an explanation from the server, its settings links made clickable;
//  - llm.routes(): which way each job goes now ({job: {label, ready, via, way, backup, asks, problem}});
//  - llm.check(job, el): false, with what to set up shown in el, when the job has no way to go;
//  - the owner's yes or no, in a dialog, before a job they started moves from Pi to the paid API.
(() => {
  const PLACES = {
    '/settings.html#h-host-mode': 'Pi 接管设置',
    '/settings.html#h-keys': 'API key 设置',
    '/settings.html#h-roles': '模型设置',
  };
  const LINK = /\/settings\.html#[\w-]+/g;

  function text(el, message) {
    el.replaceChildren();
    el.style.whiteSpace = 'pre-line';
    let at = 0;
    for (const m of String(message ?? '').matchAll(LINK)) {
      el.append(message.slice(at, m.index));
      const a = document.createElement('a');
      a.href = m[0]; a.target = 'lt-settings'; a.className = 'llm-link'; a.textContent = PLACES[m[0]] || '设置页';
      el.append(a);
      at = m.index + m[0].length;
    }
    el.append(String(message ?? '').slice(at));
  }

  async function get(url) {
    const r = await fetch(url, { cache: 'no-store' });
    const body = await r.json();
    if (body.code !== 0) throw new Error(body.msg || `HTTP ${r.status}`);
    return body.data;
  }

  async function routes() { return (await get('/api/llm/routes')).routes; }

  async function check(job, el) {
    let route;
    try { route = (await routes())[job]; } catch { return true; }  // the server will say why itself
    if (!route || route.ready) return true;
    if (el) text(el, route.problem);
    return false;
  }

  // ── the owner's yes or no ──
  const style = document.createElement('style');
  style.textContent = `
.llm-ask { max-width: 480px; background: #151816; color: #e7ebe3; border: 1px solid #ffb020; border-radius: 6px;
  padding: 20px 24px; font: 14px/1.6 "Noto Sans SC", "PingFang SC", sans-serif; }
.llm-ask::backdrop { background: #0008; }
.llm-ask h2 { margin: 0 0 8px; font-size: 16px; color: #ffb020; }
.llm-ask p { margin: 0 0 16px; color: #c9cfc5; }
.llm-ask a { color: #c6f432; }
.llm-link { color: #c6f432; font-weight: 600; text-decoration: underline; text-underline-offset: 3px; }
.llm-link:hover { color: #e4ff8a; }
.llm-ask .row { display: flex; gap: 8px; justify-content: flex-end; }
.llm-ask button { background: #1b1f1c; color: #e7ebe3; border: 1px solid #3a423c; border-radius: 4px; padding: 8px 14px; cursor: pointer; font: inherit; }
.llm-ask button.yes { background: #c6f432; color: #10140a; border-color: #c6f432; font-weight: 600; }`;
  document.head.appendChild(style);

  const open = new Map();  // ask id -> its dialog

  function ask(item) {
    const dialog = document.createElement('dialog');
    dialog.className = 'llm-ask';
    dialog.innerHTML = '<h2></h2><p></p><div class="row"><button class="no">不用了</button><button class="yes">改用 API（按次计费）</button></div>';
    dialog.querySelector('h2').textContent = `${item.job}：改用 API 吗？`;
    text(dialog.querySelector('p'), item.reason);
    const answer = async (useApi) => {
      dialog.querySelectorAll('button').forEach((b) => { b.disabled = true; });
      try {
        await fetch(`/api/llm/asks/${item.id}`, { method: 'POST', headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ use_api: useApi }) });
      } finally { dialog.close(); }
    };
    dialog.querySelector('.yes').onclick = () => answer(true);
    dialog.querySelector('.no').onclick = () => answer(false);
    dialog.addEventListener('cancel', (e) => e.preventDefault());  // Esc does not answer for the owner
    dialog.addEventListener('close', () => dialog.remove());
    document.body.append(dialog);
    dialog.showModal();
    open.set(item.id, dialog);
  }

  async function poll() {
    if (document.visibilityState === 'visible') {
      try {
        const asks = (await get('/api/llm/asks')).asks;
        const waiting = new Set(asks.map((a) => a.id));
        for (const [id, dialog] of open) {  // answered in another tab, or timed out
          if (!waiting.has(id)) { if (dialog.open) dialog.close(); open.delete(id); }
        }
        for (const item of asks) if (!open.has(item.id)) ask(item);
      } catch { /* the server is restarting: try again next time */ }
    }
    setTimeout(poll, 3000);
  }

  window.llm = { text, routes, check };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', poll);
  else poll();
})();
