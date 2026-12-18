const $ = id => document.getElementById(id);
const owner = location.pathname.startsWith('/setup/');
const video = $('video');
let online = false, player, lastMessages, retry, pending = false;
const editShow = owner && giftShowEditor($('roomShow'), 'gift-show');
const expectedHost = new URLSearchParams(location.hash.slice(1)).get('avatar');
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
  $('recover').hidden = !online;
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
  waiting('正在重新连接','请确认 OBS 使用 H.264 和 AAC');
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
  waiting('正在接收画面','等待关键帧');
  lastFrame = Date.now();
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
    player = new Hls({liveSyncDurationCount:1.25,liveMaxLatencyDurationCount:2.5,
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
  $('recover').hidden = false;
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
  if (progress !== lastTime) {
    lastTime = progress;
    lastFrame = Date.now();
  } else if (Date.now()-lastFrame > (mode === 'rtc' ? 4500 : 10500)) {
    if (mode === 'rtc' && ++stalls > 1) compatible();
    else start();
  }
  if (mode === 'hls' && video.seekable.length) {
    const edge = video.seekable.end(video.seekable.length-1);
    if (edge - video.currentTime > 7) video.currentTime = edge - 2;
  }
},1500);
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

const activity = document.querySelectorAll('form button, [data-gift]');
function badge(id, ok, title) {
  $(id).classList.toggle('yes', ok);
  $(id).textContent = title;
}
function render(s) {
  $('host').textContent = s.host;
  $('stage').classList.toggle('crop',s.cropLeft);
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
  for (const el of activity) el.disabled = !online || !s.paired || !s.interaction;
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
    $('messages').replaceChildren(...s.messages.map(m => {
      const row = document.createElement('div'), author = document.createElement('strong');
      author.textContent = m.name;
      if (m.host) row.className = 'reply';
      row.append(author, document.createTextNode(m.text));
      return row;
    }));
    $('messages').scrollTop = $('messages').scrollHeight;
  }
}
async function poll() {
  try {
    const res = await fetch('status',{signal:AbortSignal.timeout(5500)});
    render(await res.json());
  } catch {
    online = false;
    stop();
    waiting('连接中断','检查手机 Wi-Fi，正在重试');
    $('state').textContent = '重连中';
    for (const el of activity) el.disabled = true;
  }
  setTimeout(poll,1200);
}
async function post(path, data) {
  const r = await fetch(path,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(data)});
  const result = await r.json();
  if (!result.ok) throw Error(result.error || '请重试');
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
  try {
    await post('send',{name:$('nick').value,kind:gift?'gift':'chat',gift,text:$('comment').value});
    if (!gift) $('comment').value = '';
    $('notice').textContent = '已发送 · 等待主播回应';
  } catch (err) { $('notice').textContent = err.message; }
}
document.querySelector('form').onsubmit = e => { e.preventDefault(); send(); };
for (const button of document.querySelectorAll('[data-gift]')) button.onclick=()=>send(button.dataset.gift);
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
