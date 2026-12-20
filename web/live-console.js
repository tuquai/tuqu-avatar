// Answers live comments and thanks gifts through the avatar in OBS. The stream page mounts it:
// LiveConsole.mount({ target }) where target() is the OBS session to answer through,
// { sessionid, pair, persona, tts, name }, or null while OBS has none. Reads comments from the
// source chosen on the stream page (LiveEvents.readSource).
const LiveConsole = { mount(ctx) {
  const $ = (id) => document.getElementById(id);
  const inbox = new LiveEvents.Inbox();
  const enabled = kind => $(kind === 'chat' ? 'liveReply' : 'liveThanks').checked;
  const report = message => { $('liveState').textContent = message; };
  // One OBS pair per origin. The last tab to enable interaction takes over.
  const ownerKey = 'live.activeTab';
  const tab = Math.random().toString(36).slice(2);
  function ownsInteraction() {
    if (!active) return false;
    if (localStorage.getItem(ownerKey) === tab) return true;
    stop('另一个标签页已开启互动，本页已关闭互动。');
    return false;
  }
  addEventListener('storage', event => {
    if (event.key === ownerKey) ownsInteraction();
  });
  let active = false, connection = null, reconnect, timer, inFlight, nextAt = 0;
  let source = LiveEvents.readSource(localStorage);
  let target = null;
  let ssn, timing;
  const seconds = ms => (ms / 1000).toFixed(1) + ' 秒';
  function showTiming(end) {
    const el = $('liveTiming');
    if (!el || !timing) return;
    const { received, sent, speaking } = timing;
    const clock = new Date(received).toTimeString().slice(0, 8);
    el.hidden = false;
    el.textContent = `${clock} 收到 · 排队 ${seconds(sent - received)}`
      + (speaking ? ` · 收到后 ${seconds(speaking - received)} 检测到发声` : '')
      + (end ? ` · 回复请求 ${seconds(end - sent)}（含播放，不含平台推流延迟）` : ' · 正在回复…');
  }

  function render() {
    target = ctx.target();
    $('liveStart').disabled = (!target || !source) && !active;
    $('liveStart').textContent = active ? '关闭互动' : '开启互动';
    $('liveTest').disabled = !target || active || !!inFlight;
    if (!target) {
      inbox.items.length = 0;
      inFlight?.abort();
      report(active ? '等待 OBS 里的主播重新连上…' : '还没找到 OBS 里的主播：先在上面一键配置 OBS，等 OBS 里出现主播画面。');
      return;
    }
    if (!source && !active) report('弹幕来源还没设置完整：在上面「01 / 弹幕来源」里填好。');
    else if (!active) report(`OBS 里是 ${target.name}。模拟送礼会让主播真实出声，请在推流前测试。`);
  }

  async function respond(item, test = false) {
    const { receivedAt = Date.now(), ...event } = item;
    const to = target, controller = new AbortController();
    timing = { received: receivedAt, sent: Date.now(), sessionid: to.sessionid };
    showTiming();
    inFlight = controller;
    $('liveTest').disabled = true;
    const gift = event.kind === 'gift';
    const summary = gift ? event.name + ' 送出 ' + event.gift + ' × ' + event.count : event.name + '：' + event.text;
    $('liveLast').textContent = summary;
    try {
      const res = await fetch('/api/console/live-event', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        signal: controller.signal,
        body: JSON.stringify({ sessionid: to.sessionid, pair: to.pair, event, perform: gift, web_search: !gift && $('liveSearch').checked, persona: to.persona, tts: to.tts }),
      });
      const r = await res.json();
      if (controller.signal.aborted || to.sessionid !== target?.sessionid) return;
      if (r.code !== 0) throw new Error(r.msg || '回复失败');
      if (r.data.result === 'busy') {
        if (!test) inbox.items.unshift(item);
        $('liveLast').textContent = '主播正忙，' + (test ? '请稍后测试' : '稍后重试');
        return;
      }
      if (r.data.result !== 'spoken') {
        $('liveLast').textContent = '已跳过本条互动';
        return;
      }
      $('liveLast').textContent = summary + ' → ' + (r.data.first ? r.data.first + ' ' : '') + r.data.text;
    } catch (e) {
      if (!controller.signal.aborted) $('liveLast').textContent = '互动失败：' + e.message;
    } finally {
      if (!controller.signal.aborted) showTiming(Date.now());
      else if ($('liveTiming')) $('liveTiming').hidden = true;
      timing = null;
      inFlight = null;
      nextAt = Date.now() + 1600;
      $('liveTest').disabled = active || !target;
      if (active && source.kind === 'ssn') drain();
    }
  }

  function drain() {
    if (!active || !target || inFlight || !inbox.items.length || !ownsInteraction()) return;
    const wait = nextAt - Date.now();
    if (wait > 0) {
      if (source.kind === 'ssn') {
        clearTimeout(timer);
        timer = setTimeout(drain, wait);
      }
      return;
    }
    let event;
    while ((event = inbox.take())) {
      if (enabled(event.kind)) return respond(event);
    }
  }

  function receive(event) {
    if (!event || !active || !target || !enabled(event.kind)) return;
    const added = inbox.add({ ...event, receivedAt: Date.now() });
    if (!added && source.kind === 'ssn' && event.kind === 'chat') ssn.duplicates++;
    // Background tabs can throttle repeating timers past a comment's entire lifetime.
    if (source.kind === 'ssn') drain();
  }

  // Each source connects, says how it is doing, and calls back when it drops (to retry in 5 s).
  // close() must not call back.
  const OPEN = {
    tikfinity(onDrop) {
      report('正在连接本机 TikFinity…');
      const ws = new WebSocket('ws://localhost:21213/');
      ws.onopen = () => report('已连接 TikFinity，请确认桌面版已连接 TikTok 直播间。');
      ws.onmessage = ({ data }) => {
        if (typeof data !== 'string') return;
        try { receive(LiveEvents.fromTikFinity(JSON.parse(data))); } catch {}
      };
      ws.onclose = () => onDrop('未连上 TikFinity。请检查本机桌面版及浏览器本地网络权限');
      return () => { ws.onclose = null; ws.close(); };
    },
    twitch(onDrop) {
      const channel = source.channel;
      report('正在连接 Twitch #' + channel + ' 的聊天…');
      const ws = new WebSocket('wss://irc-ws.chat.twitch.tv:443');
      ws.onopen = () => {
        // Anonymous read-only login: Twitch accepts any justinfan nickname without a password.
        ws.send('CAP REQ :twitch.tv/tags twitch.tv/commands');
        ws.send('PASS SCHMOOPIIE');
        ws.send('NICK justinfan' + Math.floor(10000 + Math.random() * 80000));
        ws.send('JOIN #' + channel);
      };
      ws.onmessage = ({ data }) => {
        for (const line of String(data).split('\r\n')) {
          if (!line) continue;
          if (line.startsWith('PING')) { ws.send('PONG' + line.slice(4)); continue; }
          if (/ ROOMSTATE #/.test(line)) report('已连接 Twitch #' + channel + '，等待弹幕');
          receive(LiveEvents.fromTwitch(line));
        }
      };
      ws.onclose = () => onDrop('与 Twitch 聊天的连接断开了');
      return () => { ws.onclose = null; ws.close(); };
    },
    ssn(onDrop) {
      report('正在连接 Social Stream Ninja…');
      const ws = new WebSocket('wss://io.socialstream.ninja/join/' + encodeURIComponent(source.session) + '/4');
      function status() {
        const { received, fromX, tested, opens } = ssn;
        let state = received
          ? `Social Stream Ninja 已收到 ${received} 条消息，其中 X ${fromX} 条。`
          : '已连接 Social Stream Ninja 转发服务器，等待新消息。';
        if (tested) state += '已收到测试消息，转发正常。';
        if (ssn.duplicates) state += `已忽略重复弹幕 ${ssn.duplicates} 条。`;
        if (opens > 1) state += `已重连 ${opens - 1} 次。`;
        if (!target) state += '等待 OBS 里的主播重新连上。';
        if (!enabled('chat')) state += '自动回弹幕已关闭。';
        if (!enabled('gift')) state += '自动谢礼物已关闭。';
        report(state);
      }
      ws.onopen = () => {
        ssn.opens++;
        status();
        $('liveReply').onchange = $('liveThanks').onchange = status;
      };
      ws.onmessage = ({ data }) => {
        let packet;
        try { packet = JSON.parse(data); } catch { return; }
        if (packet?.meta?.testMessage === true) {
          ssn.tested = true;
          status();
          return;
        }
        const event = LiveEvents.fromSsn(packet);
        if (!event) return;
        ssn.received++;
        if (event.platform === 'x' || event.platform === 'twitter') ssn.fromX++;
        receive(event);
        if (active) status();
      };
      function clear() {
        $('liveReply').onchange = $('liveThanks').onchange = null;
        ws.onopen = ws.onmessage = ws.onclose = null;
      }
      ws.onclose = () => { clear(); onDrop('未连上 Social Stream Ninja'); };
      return () => { clear(); ws.close(); };
    },
    local(onDrop) {
      report('正在打开本机接口…');
      const es = new EventSource('/api/console/live-events');
      es.onopen = () => report('本机接口已就绪：等待工具发送到 ' + location.origin + '/api/live/events');
      es.onmessage = ({ data }) => {
        try { receive(LiveEvents.fromLocal(JSON.parse(data))); } catch {}
      };
      es.onerror = () => { es.close(); onDrop('本机接口断开了'); };
      return () => es.close();
    },
  };

  function connect() {
    if (!active) return;
    const onDrop = reason => {
      connection = null;
      if (!active) return;
      if (source.kind === 'ssn' && Date.now() - ssn.lastRetry > 10000) {
        ssn.lastRetry = Date.now();
        connect();
        return;
      }
      report(reason + '，5 秒后重试。');
      reconnect = setTimeout(connect, 5000);
    };
    try {
      connection = OPEN[source.kind](onDrop);
    } catch (e) {
      onDrop('连接失败：' + e.message);
    }
  }

  function stop(message = '互动已关闭') {
    active = false;
    $('liveSearch').checked = false;
    clearTimeout(reconnect);
    clearInterval(timer);
    connection?.();
    connection = null;
    inbox.items.length = 0;
    inFlight?.abort();
    render();
    report(message);
  }

  $('liveStart').onclick = () => {
    if (active) return stop();
    if (!target || !source) return;
    try { localStorage.setItem(ownerKey, tab); }
    catch { return report('无法保存互动状态，请检查浏览器是否允许此网站使用本地存储。'); }
    active = true;
    nextAt = 0;
    ssn = { received: 0, fromX: 0, duplicates: 0, opens: 0, lastRetry: 0, tested: false };
    render();
    connect();
    if (source.kind !== 'ssn') timer = setInterval(drain, 500);
  };
  $('liveTest').onclick = () => {
    if (!active && target && !inFlight) respond({ kind: 'gift', name: '小海星', gift: '玫瑰', count: 3 }, true);
  };
  addEventListener('pagehide', () => stop());
  render();
  return {
    // The regular OBS poll samples playback. This timestamp is later than the first audio frame.
    speaking(sessionid) {
      if (timing?.sessionid !== sessionid || timing.speaking) return;
      timing.speaking = Date.now();
      showTiming();
    },
    // the OBS session appeared, went or changed
    targetChanged: render,
    sourceChanged() {
      const next = LiveEvents.readSource(localStorage);
      if (JSON.stringify(next) === JSON.stringify(source)) return;
      source = next;
      if (active) stop('弹幕来源改了，请重新开启互动');
      else render();
    },
  };
} };
