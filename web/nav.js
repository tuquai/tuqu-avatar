// The nav bar shared by every page: <script src="/nav.js"></script>, first thing in <body>.
// Each page lives in its own tab ("lt-console", "lt-studio", ...): a link focuses that tab when it is
// already open instead of reloading it, so going to the settings never drops the console's live stream.
// data-overlay: float over the page and fade out when the mouse rests (obs.html). Inside OBS
// (window.obsstudio) or with ?clean=1 there is no bar, so it is never captured on stream.
(() => {
  const script = document.currentScript;
  const overlay = script && script.hasAttribute('data-overlay');
  if (overlay && (window.obsstudio || new URLSearchParams(location.search).has('clean'))) return;

  const PAGES = [
    { key: 'console', href: '/console.html', label: '预览' },
    { key: 'video', href: '/video.html', label: '口播视频' },
    { key: 'stream', href: '/stream.html', label: '直播控制台' },
    { key: 'studio', href: 'https://tuqu.ai/avatar/studio', label: '主播生成器 ↗' },
    { key: 'import', href: '/import.html', label: '导入主播' },
    { key: 'roles', href: '/roles.html', label: '角色扮演' },
    { key: 'integrations', href: '/integrations.html', label: '连接器' },
    { key: 'settings', href: '/settings.html', label: '设置' },
  ];
  const path = location.pathname;
  const here = PAGES.find((p) => path === p.href);
  if (here) window.name = 'lt-' + here.key;

  const style = document.createElement('style');
  style.textContent = `
.lt-nav { display: flex; align-items: center; gap: 4px; padding: 0 16px; height: 40px; overflow-x: auto;
  background: #0a0c0b; border-bottom: 1px solid #2a2f2b; font: 500 13px/1 "Noto Sans SC", "PingFang SC", sans-serif; }
.lt-nav b { color: #e7ebe3; font-weight: 700; letter-spacing: .04em; margin-right: 12px; white-space: nowrap; }
.lt-nav a { color: #8b948a; text-decoration: none; padding: 8px 12px; border-radius: 4px; white-space: nowrap;
  transition: color 200ms, background 200ms; }
.lt-nav a:hover, .lt-nav a:focus-visible { color: #e7ebe3; background: #ffffff0d; outline: none; }
.lt-nav a[aria-current] { color: #c6f432; background: #c6f43214; }
.lt-nav.overlay { position: fixed; top: 0; left: 0; right: 0; z-index: 99; transition: opacity 400ms; }
.lt-nav.overlay.rest { opacity: 0; pointer-events: none; }`;
  document.head.appendChild(style);

  const nav = document.createElement('nav');
  nav.className = 'lt-nav' + (overlay ? ' overlay' : '');
  nav.setAttribute('aria-label', '页面');
  nav.innerHTML = '<b>图趣千颜</b>' + PAGES.map((p) =>
    `<a href="${p.href}" data-key="${p.key}"${p === here ? ' aria-current="page"' : ''}>${p.label}</a>`).join('');
  document.body.prepend(nav);

  nav.addEventListener('click', (e) => {
    const a = e.target.closest('a');
    if (!a || e.ctrlKey || e.metaKey || e.shiftKey || e.button) return;
    e.preventDefault();
    if (a.hasAttribute('aria-current')) return;
    if (a.origin !== location.origin) {
      window.open(a.href, '_blank', 'noopener,noreferrer');
      return;
    }
    const tab = window.open('', 'lt-' + a.dataset.key);
    if (!tab) { location.href = a.href; return; }  // popups blocked: go there in this tab
    try {
      if (tab.location.href === 'about:blank') tab.location.href = a.href;
      else tab.focus();
    } catch { tab.location.href = a.href; }
  });

  if (overlay) {
    let timer;
    const wake = () => { nav.classList.remove('rest'); clearTimeout(timer); timer = setTimeout(() => nav.classList.add('rest'), 3000); };
    document.addEventListener('mousemove', wake);
    wake();
  }
})();
