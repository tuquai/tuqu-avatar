const $ = id => document.getElementById(id);
const owner = location.pathname.startsWith('/setup/');
const video = $('video');
let online = false, player, lastMessages, retry, pending = false;
const editShow = owner && giftShowEditor($('roomShow'), 'gift-show');
const expectedHost = new URLSearchParams(location.hash.slice(1)).get('avatar');
for (const el of document.querySelectorAll('[data-icon]')) el.innerHTML = ICONS[el.dataset.icon] || '';
// who this viewer is to the room (its check-in), and the name they go by, kept on this phone
const remember = { get(k) { try { return localStorage.getItem(k); } catch { return null; } },
  set(k, v) { try { localStorage.setItem(k, v); } catch {} } };
let viewerId = remember.get('room.viewer');
if (!/^[a-f0-9]{16}$/.test(viewerId || '')) {
  viewerId = Array.from(crypto.getRandomValues(new Uint8Array(8)), b => b.toString(16).padStart(2, '0')).join('');
  remember.set('room.viewer', viewerId);
}
$('nick').value = remember.get('room.nick') || '';
$('nick').onchange = () => remember.set('room.nick', $('nick').value.trim());
if (owner) {
  document.body.classList.add('owner');
  $('desk').hidden = false;
  $('code').src = 'qr.png';
}
for (const b of document.querySelectorAll('[data-copy]')) {
  b.onclick = async () => {
    const field = $(b.dataset.copy);
    const hidden = field.type === 'password';
    if (hidden) field.type = 'text';
    field.select();
    try {
      if (navigator.clipboard) await navigator.clipboard.writeText(field.value);
      else if (!document.execCommand('copy')) throw Error();
      b.textContent = '已复制';
    } catch { b.textContent = '请手动复制'; }
    if (hidden) field.type = 'password';
    setTimeout(() => b.textContent = b.dataset.copy === 'viewer' ? '复制观众链接' : '复制', 1800);
  };
}
$('reveal').onclick = () => {
  const show = $('key').type === 'password';
  $('key').type = show ? 'text' : 'password';
  $('reveal').textContent = show ? '隐藏' : '显示';
};
function waiting(title, detail) {
  $('empty').hidden = false;
  $('title').textContent = title;
  $('detail').textContent = detail;
}
// compatOnly: the public entrance (自助公网直播) has no realtime playback, only HLS
let preview, correction = 0, preferCompatible = false, compatOnly = false;
let samples = [], presented = 0;
if (video.requestVideoFrameCallback) {
  const countFrame = () => {
    presented++;
    video.requestVideoFrameCallback(countFrame);
  };
  video.requestVideoFrameCallback(countFrame);
}
function frameCount() {
  if (video.requestVideoFrameCallback) return presented;
  const q = video.getVideoPlaybackQuality?.();
  return q ? q.totalVideoFrames - q.droppedVideoFrames : video.webkitDecodedFrameCount ?? video.currentTime;
}
let rtc, failTimer, mode = '', fast = false, sequence = 0;
let lastFrame = 0, lastTime = -1, audioWanted = false, stalls = 0;
// shown: a frame moved since this start. nudged: a stall is being ridden out. blocked: the browser wants a tap.
let shown = false, nudged = false, blocked = false;

function offsetText(ms) {
  return ms === 0 ? '原始同步' : (ms > 0 ? '声音延后 ' : '画面延后 ') + Math.abs(ms) + ' 毫秒';
}
function syncStatus() {
  if (!owner) return;
  $('syncStatus').textContent = !online ? '等待开播'
    : mode === 'hls' ? '兼容播放使用原始音画，校准未生效。请点「回到实时」。'
    : mode === 'rtc' && fast && rtc?.generation === preview
      ? '本页实时播放中 · ' + offsetText(correction)
      : '等待实时画面连接 · ' + offsetText(correction);
}
function label() {
  syncStatus();
  $('state').textContent = !online ? '未开播' : mode === 'rtc' ? '●  实时播放' : mode === 'hls' ? '●  兼容播放' : '连接中';
  $('state').classList.toggle('live',online);
}
function release(resource) {
  if (resource) fetch('leave',{method:'POST',keepalive:true,headers:{'Content-Type':'application/json'},
    body:JSON.stringify({resource})}).catch(()=>{ /* Media server also expires disconnected peers. */ });
}
function stop() {
  ++sequence;
  samples = [];
  lastTime = -1;
  clearTimeout(retry);
  clearTimeout(failTimer);
  player?.destroy();
  player = null;
  if (rtc) {
    const old = rtc;
    rtc = null;
    old.close();
    release(old.resource);
  }
  video.srcObject = null;
  video.removeAttribute('src');
  video.load();
  $('unmute').hidden = true;
  // public viewers have only one way to play: nothing to go back to
  $('recover').hidden = !online || compatOnly;
  mode = '';
  label();
}
function play() {
  const seq = sequence;
  video.muted = !audioWanted;
  video.play().catch(()=>{
    if (seq !== sequence) return;
    video.muted = true;
    $('unmute').textContent='点此播放';
    video.play().catch(()=>{ /* iOS may require a touch to start either track. */ });
  });
}
function reconnect() {
  if (!online) return;
  waiting('正在重新连接', compatOnly ? '直播画面马上回来' : '请确认 OBS 使用 H.264 和 AAC');
  clearTimeout(retry);
  retry = setTimeout(start, 2200);
}
async function connectRealtime() {
  const peer = rtc = new RTCPeerConnection({iceServers:[]});
  const stream = new MediaStream();
  video.srcObject = stream;
  const fallback = () => { if (rtc === peer && online) compatible(); };
  failTimer = setTimeout(fallback, 8500);
  peer.ontrack = e => {
    if (rtc !== peer) return;
    stream.addTrack(e.track);
    play();
  };
  peer.onconnectionstatechange = () => {
    if (rtc === peer && ['failed','closed'].includes(peer.connectionState)) reconnect();
  };
  peer.addTransceiver('video',{direction:'recvonly'});
  peer.addTransceiver('audio',{direction:'recvonly'});
  await peer.setLocalDescription(await peer.createOffer());
  if (peer.iceGatheringState !== 'complete') {
    await new Promise(resolve=>{
      const timeout = setTimeout(resolve, 1200);
      peer.onicegatheringstatechange = () => {
        if (peer.iceGatheringState === 'complete') {clearTimeout(timeout); resolve();}
      };
    });
  }
  if (rtc !== peer) return;
  const res = await fetch('watch',{method:'POST',headers:{'Content-Type':'application/json'},
    body:JSON.stringify({sdp:peer.localDescription.sdp}),signal:AbortSignal.timeout(7000)});
  if (!res.ok) throw Error('WHEP unavailable');
  const {sdp,resource,generation} = await res.json();
  if (rtc !== peer) return release(resource);
  peer.resource = resource;
  peer.generation = generation;
  if (generation !== preview) return reconnect();
  await peer.setRemoteDescription({type:'answer',sdp});
}
function start() {
  stop();
  if (!online) return;
  // public viewers cannot act on encoder words; the LAN page is where the owner checks OBS
  waiting('正在接收画面', compatOnly ? '通常几秒内开始播放' : '等待关键帧');
  lastFrame = Date.now();
  shown = nudged = blocked = false;
  if (preferCompatible || !window.RTCPeerConnection) return compatible();
  if (!fast) {
    failTimer = setTimeout(compatible,7500);
    return;
  }
  const current = sequence;
  $('unmute').hidden = false;
  connectRealtime().catch(()=>{ if (sequence === current && online) compatible(); });
}
function compatible() {
  stop();
  if (!online) return;
  mode = 'hls';
  label();
  lastFrame = Date.now();
  const src = 'video/index.m3u8';
  $('unmute').hidden = false;
  if (video.canPlayType('application/vnd.apple.mpegurl')) {
    video.src = src;
  } else if (window.Hls?.isSupported()) {
    // Counts of segments. The public entrance gets 1-second segments over the internet: keep 3 s of
    // buffer so a slow segment does not stall. The LAN reference plays OBS's own, longer segments.
    player = new Hls({liveSyncDurationCount:compatOnly ? 3 : 1.25,liveMaxLatencyDurationCount:compatOnly ? 8 : 2.5,
      maxLiveSyncPlaybackRate:1.1,maxBufferLength:6});
    player.on(Hls.Events.ERROR, (_, data) => { if (data.fatal) reconnect(); });
    player.loadSource(src);
    player.attachMedia(video);
  } else {
    waiting('此浏览器无法播放','请用 Safari 或 Chrome 打开');
    return;
  }
  play();
}
video.onplaying = () => {
  if (!online) return;
  if (rtc && video.srcObject && video.videoWidth) {
    clearTimeout(failTimer);
    mode = 'rtc';
    label();
  }
  $('empty').hidden = true;
  $('recover').hidden = compatOnly;
  $('unmute').textContent = video.muted ? '开启声音' : '静音';
};
video.onended = reconnect;
video.onerror = () => { if (!player && video.hasAttribute('src')) reconnect(); };
$('unmute').onclick = () => {
  audioWanted = video.paused || video.muted;
  play();
  $('unmute').textContent = audioWanted ? '静音' : '开启声音';
};
setInterval(()=>{
  if (!online || document.hidden) return;
  // The audio clock keeps advancing on some phones after video decoding stalls.
  const progress = frameCount();
  const still = Date.now()-lastFrame;
  if (progress !== lastTime) {
    if (lastTime !== -1) shown = true;
    lastTime = progress;
    lastFrame = Date.now();
    // the picture moves again, even if the browser never reported waiting and playing
    if (shown && (nudged || blocked)) $('empty').hidden = true;
    if (shown) nudged = blocked = false;
  } else if (mode && video.paused) {
    // Nothing pauses the video but a browser that only plays after a tap (WeChat, some phones).
    // Starting over cannot help: ask for the tap, which any touch on the page gives (below).
    if (!blocked && still > 2500) {
      blocked = true;
      waiting('点一下开始观看','轻触屏幕任意位置');
    }
  } else if (mode === 'hls' && shown && still > 4500 && !nudged) {
    // A slow network ran the buffer dry. Starting over would throw away what is already loading
    // and show the viewer an empty screen: jump to the newest picture and let the player catch up.
    nudged = true;
    waiting('网络较慢','正在缓冲，马上恢复');
    if (video.seekable.length) video.currentTime = Math.max(video.currentTime, video.seekable.end(video.seekable.length-1) - 1);
    play();
  } else if (still > (mode === 'rtc' ? 4500 : mode === 'hls' ? (shown ? 15000 : 8000) : 10500)) {
    // never got a picture since this start, or a stall did not clear: start over by itself
    if (mode === 'rtc' && ++stalls > 1) compatible();
    else start();
  }
  if (mode === 'hls' && video.seekable.length) {
    const edge = video.seekable.end(video.seekable.length-1);
    if (edge - video.currentTime > 7) video.currentTime = edge - 2;
  }
},1500);
// any touch counts as the tap a browser may want before it plays (see blocked above)
addEventListener('pointerdown', () => {
  if (!online || !mode || !video.paused) return;
  lastFrame = Date.now();  // give the picture its time from this tap, not from the page load
  play();
});
$('recover').onclick = () => { preferCompatible = compatOnly; stalls = 0; start(); };
$('compat').onclick = () => {
  preferCompatible = mode !== 'hls';
  stalls = 0;
  start();
};
$('listen').onclick = async () => {
  audioWanted = true;
  video.volume = 1;
  play();
  $('unmute').textContent = '静音';
  let context;
  try {
    context = new AudioContext();
    await context.resume();
    const tone = context.createOscillator();
    const gain = context.createGain();
    gain.gain.value = 0.06;
    tone.connect(gain).connect(context.destination);
    tone.onended = () => context.close();
    tone.start();
    tone.stop(context.currentTime + 0.35);
    $('listenHint').textContent = '听不到短音时，检查标签页静音和系统输出设备。能听到短音时，等主播说话再看接收峰值。';
  } catch {
    context?.close();
    $('listenHint').textContent = '浏览器未能播放试听音，请检查网站声音权限。';
  }
};
addEventListener('pagehide',stop);
addEventListener('pageshow',e=>{ if (e.persisted && online) start(); });
document.addEventListener('visibilitychange',()=>{ if (online && !document.hidden) start(); });

const activity = () => document.querySelectorAll('form button, form input, [data-gift]');
let profileLoaded = false, lastSeen = null, lastLikes = null, giftsShown = '', banner = new Map();
const fmt = n => n >= 10000 ? (n / 10000).toFixed(n >= 100000 ? 0 : 1).replace(/\.0$/, '') + '万' : String(n);
const first = name => [...(name || '观众')][0];
function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
}
function badge(id, ok, title) {
  $(id).classList.toggle('yes', ok);
  $(id).textContent = title;
}
function render(s) {
  $('host').textContent = s.host;
  $('face').textContent = first(s.host);
  $('likes').textContent = fmt(s.likes || 0) + ' 本场点赞';
  $('viewers').querySelector('b').textContent = fmt(Math.max(1, s.viewers || 0));
  $('roomTitle').hidden = !s.title;
  $('roomTitle').textContent = s.title || '';
  if (s.title) document.title = s.title + ' · ' + s.host;
  $('pinned').hidden = !s.notice;
  $('pinnedText').textContent = s.notice || '';
  renderBoard(s.board || []);
  renderGifts(s.gifts || {});
  $('arrival').replaceChildren(...(s.arrivals || []).slice(-1).map(a => el('span', '', a.name + ' 来了')));
  $('replying').hidden = !s.replying || !online;
  $('replying').textContent = s.host + ' 正在回复…';
  if (lastLikes !== null && s.likes > lastLikes + pendingLikes) hearts(Math.min(6, s.likes - lastLikes));
  lastLikes = s.likes || 0;
  $('stage').classList.toggle('crop',!!s.cropLeft);
  if (owner) {
    $('framing').hidden = !s.live || !s.format;
    if (s.format) {
      $('dimensions').textContent = '当前 OBS 推流　'+s.format.width+' × '+s.format.height;
      $('cropLabel').hidden = s.format.width !== 2048 || s.format.height !== 864;
      $('crop').checked = s.cropLeft;
    }
  }
  compatOnly = !!s.compatOnly;
  if (compatOnly) preferCompatible = true;
  const becameReady = s.realtime && (!fast || preview !== s.preview);
  preview = s.preview;
  correction = s.correction;
  fast = s.realtime;
  if (s.live && (!online || (becameReady && !preferCompatible))) {
    online = true;
    start();
  } else if (!s.live && online) {
    online = false;
    stop();
  }
  syncStatus();
  if (!online) waiting('等待 OBS 开播','收到画面后自动播放，无需刷新');
  for (const node of activity()) node.disabled = !online || !s.paired || !s.interaction;
  $('like').disabled = !online;
  if (owner) {
    for (const name of ['server','key','viewer']) if ($(name).value !== s[name]) $(name).value = s[name];
    $('open').href = s.viewer;
    badge('paired',s.paired,s.paired ? s.host+' 已连接' : '等待 OBS 来源');
    badge('ingest',s.live,s.live ? '已收到推流' : '等待推流');
    const audio = s.live && s.tracks?.some(t=>/audio|aac|mpeg-4|opus/i.test(t));
    badge('sound',audio,audio ? '有音轨' : '等待音轨');
    $('hint').textContent = !s.paired ? '请在 OBS 打开千颜浏览器源，只保留一个已配对的主播。'
      : !s.live ? '主播就绪。请按第一步配置推流。'
      : !audio ? '未检测到音轨，请检查混音器与输出音轨。' : '手机显示「实时播放」时延迟最低。';
    if (!$('offset').dataset.edited) { $('offset').value = s.correction; showOffset(); }
    if (!profileLoaded) { profileLoaded = true; $('roomTitleInput').value = s.title || ''; $('roomNoticeInput').value = s.notice || ''; }
    if (!pending) {
      $('interaction').checked = s.interaction;
      $('webSearch').checked = !!s.webSearch;
      $('searchHint').textContent = s.webSearch
        ? '已允许弹幕联网搜索。自动互动开启时生效，可能增加等待时间和 API 费用。'
        : '开启后，主播可联网查证弹幕问题。搜索可能增加等待时间和 API 费用，礼物不触发搜索。';
      const mismatch = expectedHost && s.avatar && s.avatar !== expectedHost;
      $('sourceHint').textContent = mismatch ? 'OBS 当前连接的是 ' + s.host + '，请先把浏览器源换成控制台所选主播的地址。' : '';
      editShow(mismatch ? null : s.avatar);
    }
  }
  if (JSON.stringify(s.messages) !== lastMessages) {
    lastMessages = JSON.stringify(s.messages);
    $('messages').replaceChildren(...s.messages.map(row));
    $('messages').scrollTop = $('messages').scrollHeight;
    // what is new since the last look: flies across the picture, gift streaks get a banner
    for (const m of s.messages) {
      if (lastSeen !== null && m.id > lastSeen && m.kind === 'chat') fly(m.text, m.name === ($('nick').value.trim() || '观众') && sentRecently);
      if (m.kind === 'gift' && (lastSeen === null ? false : m.id > lastSeen || banner.has(m.id))) showBanner(m, s.gifts || {});
    }
    lastSeen = s.messages.reduce((n, m) => Math.max(n, m.id || 0), lastSeen ?? 0);
  }
}
function row(m) {
  const line = el('div', m.kind === 'host' || m.host ? 'host' : m.kind || 'chat');
  if (m.kind === 'system') { line.textContent = m.text; return line; }
  if (m.kind === 'host' || m.host) line.append(el('span', 'tag', '主播'));
  line.append(el('strong', '', m.name), el('span', '', m.text));
  if (owner && m.mutable) {
    const mute = el('button', 'mute', '禁言');
    mute.type = 'button';
    mute.onclick = async () => {
      mute.disabled = true;
      try { await post('mute', { id: m.id }); $('notice').textContent = '已禁言 ' + m.name + '，本场不能再发言'; }
      catch (err) { $('notice').textContent = err.message; mute.disabled = false; }
    };
    line.append(mute);
  }
  return line;
}
function renderBoard(board) {
  const top = board.slice(0, 3);
  $('boardFaces').replaceChildren(...top.map(b => el('em', '', first(b.name))));
  $('boardOpen').hidden = !top.length;
  $('boardList').replaceChildren(...board.map((b, i) => {
    const item = el('li');
    item.append(el('span', 'rank', String(i + 1)), el('span', 'who', b.name), el('span', 'n', b.gifts + ' 个礼物'));
    return item;
  }));
  $('boardEmpty').hidden = board.length > 0;
}
function renderGifts(gifts) {
  const key = JSON.stringify(gifts);
  if (key === giftsShown) return;
  giftsShown = key;
  $('giftGrid').replaceChildren(...Object.entries(gifts).map(([name, mark]) => {
    const tile = el('button');
    tile.type = 'button';
    tile.dataset.gift = name;
    tile.append(el('span', 'mark', mark), el('span', '', name), el('small', '', '免费'));
    tile.onclick = () => send(name);
    return tile;
  }));
}
// a gift streak: one banner per sender and gift, its count bumps as the streak goes on
function showBanner(m, gifts) {
  let b = banner.get(m.id);
  if (!b) {
    if (banner.size >= 2) { const [oldest] = banner.keys(); banner.get(oldest).node.remove(); clearTimeout(banner.get(oldest).timer); banner.delete(oldest); }
    const node = el('div', 'banner');
    const who = el('span');
    who.append(el('b', '', m.name), document.createTextNode(' 送出 ' + m.gift));
    node.append(el('span', 'face', first(m.name)), who, el('span', 'mark', gifts[m.gift] || '🎁'), el('span', 'x', '×' + m.count));
    $('banners').append(node);
    b = { node, count: m.count };
    banner.set(m.id, b);
  } else if (b.count !== m.count) {
    const x = b.node.querySelector('.x');
    x.textContent = '×' + m.count;
    x.classList.remove('bump'); void x.offsetWidth; x.classList.add('bump');
    b.count = m.count;
  }
  clearTimeout(b.timer);
  b.timer = setTimeout(() => { b.node.remove(); banner.delete(m.id); }, 4000);
}
// ---- flying comments
let danmakuOn = remember.get('room.danmaku') !== 'off', lane = 0, sentRecently = false;
function showDanmakuToggle() {
  $('danmaku').classList.toggle('off', !danmakuOn);
  $('danmakuToggle').setAttribute('aria-pressed', String(danmakuOn));
}
$('danmakuToggle').onclick = () => { danmakuOn = !danmakuOn; remember.set('room.danmaku', danmakuOn ? 'on' : 'off'); showDanmakuToggle(); };
showDanmakuToggle();
function fly(text, mine) {
  if (!danmakuOn || document.hidden || $('danmaku').childElementCount > 12) return;
  const node = el('span', 'fly' + (mine ? ' mine' : ''), text);
  node.style.top = (lane++ % 4) * 25 + '%';
  node.style.animation = `fly ${7000 + Math.random() * 2000}ms linear forwards`;
  node.onanimationend = () => node.remove();
  $('danmaku').append(node);
}
// ---- likes: hearts show at once, taps are sent together
let pendingLikes = 0, likeTimer = 0;
function hearts(n) {
  for (let i = 0; i < n; i++) setTimeout(() => {
    if ($('hearts').childElementCount > 20) return;
    const h = el('span', 'heart');
    h.innerHTML = ICONS.heart;
    h.style.setProperty('--dx', (Math.random() * 48 - 24).toFixed(0) + 'px');
    h.style.color = ['#ff4d7d', '#ffd666', '#b9f772', '#9fd3ff'][Math.floor(Math.random() * 4)];
    h.onanimationend = () => h.remove();
    $('hearts').append(h);
  }, i * 120);
}
function like() {
  if (!online) return;
  hearts(1);
  pendingLikes++;
  if (likeTimer) return;
  likeTimer = setTimeout(async () => {
    const count = Math.min(30, pendingLikes);
    pendingLikes = 0; likeTimer = 0;
    try { lastLikes = (await post('like', { count })).likes; } catch {}
  }, 1000);
}
$('like').onclick = like;
let lastTap = 0;
$('stage').addEventListener('pointerup', (e) => {
  if (e.target.closest('button, input, form, a, .sheet, header')) return;
  const now = Date.now();
  if (now - lastTap < 320) { like(); lastTap = 0; } else lastTap = now;
});
// ---- sheets
function openSheet(id) {
  for (const s of document.querySelectorAll('.sheet')) s.hidden = s.id !== id;
  $(id).querySelector('[data-close]').focus();
}
for (const b of document.querySelectorAll('[data-close]')) b.onclick = () => { b.closest('.sheet').hidden = true; };
addEventListener('keydown', (e) => { if (e.key === 'Escape') for (const s of document.querySelectorAll('.sheet')) s.hidden = true; });
$('giftOpen').onclick = () => openSheet('giftSheet');
$('boardOpen').onclick = () => openSheet('boardSheet');
$('share').onclick = async () => {
  const url = owner ? $('viewer').value : location.href.split('#')[0];
  try {
    if (navigator.share) await navigator.share({ title: document.title, url });
    else { await navigator.clipboard.writeText(url); $('notice').textContent = '直播间链接已复制'; }
  } catch (e) { if (e?.name !== 'AbortError') $('notice').textContent = '请手动复制地址栏里的链接'; }
};
async function poll() {
  try {
    const res = await fetch(owner ? 'status' : 'status?' + new URLSearchParams({ v: viewerId, n: $('nick').value.trim() }),{signal:AbortSignal.timeout(5500)});
    render(await res.json());
  } catch {
    online = false;
    stop();
    waiting('连接中断','检查手机 Wi-Fi，正在重试');
    $('state').textContent = '重连中';
    for (const node of activity()) node.disabled = true;
  }
  setTimeout(poll,1200);
}
async function post(path, data) {
  const r = await fetch(path,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(data)});
  const result = await r.json();
  if (!result.ok) throw Error(result.error || '请重试');
  return result;
}
$('interaction').onchange = $('webSearch').onchange = async () => {
  pending = true;
  const controls = [$('interaction'), $('webSearch')];
  for (const control of controls) control.disabled = true;
  const webSearch = $('webSearch').checked;
  try {
    await post('settings',{interaction:$('interaction').checked,webSearch});
    $('searchHint').textContent = webSearch ? '已允许弹幕联网搜索。' : '弹幕联网搜索已关闭。';
  } catch {
    $('notice').textContent = '互动设置未保存，请重试';
  } finally {
    pending = false;
    for (const control of controls) control.disabled = false;
  }
};
$('crop').onchange = async () => {
  try { await post('framing',{crop:$('crop').checked}); }
  catch { $('hint').textContent = '画面已变化，请重新确认推流分辨率。'; }
};
function showOffset() {
  const ms = Number($('offset').value);
  $('adjust').textContent = offsetText(ms);
}
$('offset').oninput = () => { $('offset').dataset.edited = '1'; showOffset(); };
$('reset').onclick = () => { $('offset').value = 0; $('offset').oninput(); };
$('apply').onclick = async () => {
  try {
    await post('sync',{ms:Number($('offset').value)});
    delete $('offset').dataset.edited;
    $('syncStatus').textContent = '设置已提交，等待确认播放状态。';
  } catch { $('syncStatus').textContent = '校准未保存，请重试'; }
};
async function send(gift) {
  remember.set('room.nick', $('nick').value.trim());
  try {
    await post('send',{name:$('nick').value,kind:gift?'gift':'chat',gift,text:$('comment').value});
    if (!gift) { $('comment').value = ''; sentRecently = true; setTimeout(() => { sentRecently = false; }, 3000); }
    $('notice').textContent = gift ? '' : '已发送 · 等待主播回应';
  } catch (err) { $('notice').textContent = err.message; }
}
document.querySelector('form').onsubmit = e => { e.preventDefault(); send(); };
if (owner) $('saveProfile').onclick = async () => {
  $('saveProfile').disabled = true;
  try {
    await post('profile', { title: $('roomTitleInput').value, notice: $('roomNoticeInput').value });
    $('profileMsg').textContent = '已保存，观众页马上生效';
  } catch (err) { $('profileMsg').textContent = err.message; }
  finally { $('saveProfile').disabled = false; }
};
poll();

// Read the remote track, even while this tab is muted. Never request a microphone.
if (owner) {
  let reading = false;
  let previous = frameCount(), since = performance.now();
  setInterval(() => {
    const count = frameCount(), now = performance.now();
    const fps = Math.round((count - previous) * 1000 / (now - since));
    previous = count;
    since = now;
    samples = samples.filter(s => now - s.time < 15000);
    const peak = Math.max(...samples.map(s => s.db));
    const audio = video.muted || !video.volume ? '本页静音' : '声音已开';
    const meter = !samples.length ? '' : ' · 15 秒接收峰值 ' + (peak <= -60 ? '≤ −60' : String(peak).replace('-', '−')) + ' dBFS';
    $('monitor').textContent = !online ? '等待开播' : (video.paused ? '暂停中' : Math.max(0,fps) + ' 帧/秒') + ' · ' + audio + meter;
    $('compat').disabled = $('listen').disabled = !online;
    $('compat').textContent = mode === 'hls' ? '回到实时播放' : '切换兼容播放';
  }, 1000);
  setInterval(async () => {
    if (reading) return;
    const peer = rtc;
    reading = true;
    let level;
    try {
      if (peer && mode === 'rtc') {
        const stats = await peer.getStats();
        level = [...stats.values()].find(s => s.type === 'inbound-rtp' && s.kind === 'audio')?.audioLevel;
      }
    } catch {
      // A closing peer no longer has receiver stats.
      level = undefined;
    } finally {
      reading = false;
    }
    if (rtc !== peer) return;
    const db = Math.round(20 * Math.log10(Math.max(level || 0, 0.001)));
    if (Number.isFinite(level)) samples.push({time:performance.now(),db});
    $('level').value = db;
    $('db').textContent = Number.isFinite(level) ? (db <= -60 ? '≤ −60' : db) + ' dBFS' : '暂无实时电平';
  }, 200);
}
