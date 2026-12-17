// A small obs-websocket 5 client (OBS 28 and newer: Tools → WebSocket Server Settings).
// The browser talks to OBS directly, so it works when OBS runs on the computer the page is opened on,
// whichever machine serves the page.

// SHA-256 in plain JS: crypto.subtle exists only in secure contexts, and a page opened at a LAN
// address over http is not one.
const K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

export function sha256(bytes) {
  const bitLen = bytes.length * 8;
  const padded = new Uint8Array(Math.ceil((bytes.length + 9) / 64) * 64);  // + 0x80 + 64-bit length
  padded.set(bytes);
  padded[bytes.length] = 0x80;
  const view = new DataView(padded.buffer);
  view.setUint32(padded.length - 8, Math.floor(bitLen / 2 ** 32));
  view.setUint32(padded.length - 4, bitLen >>> 0);
  const h = new Uint32Array([
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
  ]);
  const w = new Uint32Array(64);
  const rotr = (x, n) => (x >>> n) | (x << (32 - n));
  for (let off = 0; off < padded.length; off += 64) {
    for (let i = 0; i < 16; i++) w[i] = view.getUint32(off + i * 4);
    for (let i = 16; i < 64; i++) {
      const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3);
      const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
    }
    let [a, b, c, d, e, f, g, hh] = h;
    for (let i = 0; i < 64; i++) {
      const t1 = (hh + (rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25)) + ((e & f) ^ (~e & g)) + K[i] + w[i]) >>> 0;
      const t2 = ((rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22)) + ((a & b) ^ (a & c) ^ (b & c))) >>> 0;
      hh = g; g = f; f = e; e = (d + t1) >>> 0; d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    [a, b, c, d, e, f, g, hh].forEach((v, i) => { h[i] = (h[i] + v) >>> 0; });
  }
  const out = new Uint8Array(32);
  const outView = new DataView(out.buffer);
  h.forEach((v, i) => outView.setUint32(i * 4, v));
  return out;
}

const base64 = (bytes) => btoa(String.fromCharCode(...bytes));
const utf8 = (text) => new TextEncoder().encode(text);

// The Identify answer to OBS's challenge: base64(sha256(base64(sha256(password + salt)) + challenge)).
export function authResponse(password, salt, challenge) {
  const secret = base64(sha256(utf8(password + salt)));
  return base64(sha256(utf8(secret + challenge)));
}

// Why a connection failed, said for someone setting up OBS for the first time.
function closeReason(code, hadHello) {
  if (code === 4009) return 'OBS 拒绝了密码：请在 OBS「工具 → WebSocket 服务器设置 → 显示连接信息」里复制密码';
  if (code === 4010) return 'OBS 的 WebSocket 版本太旧：请升级到 OBS 28 或更新版本';
  if (!hadHello) {
    return '连不上 OBS：请确认 OBS 已打开，并在「工具 → WebSocket 服务器设置」里勾选「开启 WebSocket 服务器」，端口与上面一致';
  }
  return `与 OBS 的连接断开了（${code}）`;
}

export class ObsClient {
  constructor() {
    this.ws = null;
    this.pending = new Map();
    this.next = 1;
    this.onclose = null;
  }

  // Connects and identifies; resolves with OBS's version information.
  connect(url, password = '', { timeoutMs = 6000 } = {}) {
    this.close();
    return new Promise((resolve, reject) => {
      let ws;
      try {
        ws = new WebSocket(url, 'obswebsocket.json');
      } catch (e) {
        reject(new Error('OBS 地址不对：' + e.message));
        return;
      }
      this.ws = ws;
      let hadHello = false, identified = false;
      const timer = setTimeout(() => { ws.close(); reject(new Error(closeReason(0, hadHello))); }, timeoutMs);
      ws.onmessage = (event) => {
        const msg = JSON.parse(event.data);
        if (msg.op === 0) {
          hadHello = true;
          const d = { rpcVersion: 1, eventSubscriptions: 0 };
          const auth = msg.d.authentication;
          if (auth) {
            if (!password) {
              clearTimeout(timer);
              ws.close();
              reject(new Error('OBS 开启了密码：请填写 WebSocket 服务器设置里的密码'));
              return;
            }
            d.authentication = authResponse(password, auth.salt, auth.challenge);
          }
          ws.send(JSON.stringify({ op: 1, d }));
        } else if (msg.op === 2) {
          identified = true;
          clearTimeout(timer);
          this.call('GetVersion').then(resolve, reject);
        } else if (msg.op === 7) {
          const waiting = this.pending.get(msg.d.requestId);
          if (!waiting) return;
          this.pending.delete(msg.d.requestId);
          const status = msg.d.requestStatus;
          if (status.result) waiting.resolve(msg.d.responseData || {});
          else waiting.reject(Object.assign(new Error(status.comment || `OBS 请求 ${msg.d.requestType} 失败`), { code: status.code }));
        }
      };
      ws.onerror = () => {};
      ws.onclose = (event) => {
        clearTimeout(timer);
        const reason = closeReason(event.code, hadHello);
        for (const waiting of this.pending.values()) waiting.reject(new Error(reason));
        this.pending.clear();
        if (this.ws === ws) this.ws = null;
        if (!identified) reject(new Error(reason));
        else if (this.onclose) this.onclose(reason);
      };
    });
  }

  get connected() { return !!this.ws && this.ws.readyState === WebSocket.OPEN; }

  call(requestType, requestData) {
    if (!this.connected) return Promise.reject(new Error('还没有连接 OBS'));
    const requestId = String(this.next++);
    return new Promise((resolve, reject) => {
      this.pending.set(requestId, { resolve, reject });
      this.ws.send(JSON.stringify({ op: 6, d: { requestType, requestId, requestData } }));
    });
  }

  close() {
    if (!this.ws) return;
    const ws = this.ws;
    this.ws = null;
    ws.onclose = null;
    ws.close();
  }
}

export const SCENE = '图趣千颜';
export const SOURCE = '图趣千颜主播';
const NOT_FOUND = 600;  // obs-websocket ResourceNotFound

// Sets OBS up to show the avatar: the canvas, a scene of our own, the browser source that pairs
// with the console, its audio routed through OBS, and the source fitted to the canvas.
// steps(text) reports progress. Refuses while OBS streams or records: the canvas cannot change then.
export async function setupObs(obs, { url, width, height }, steps = () => {}) {
  const [stream, record] = await Promise.all([obs.call('GetStreamStatus'), obs.call('GetRecordStatus')]);
  if (stream.outputActive || record.outputActive) {
    throw new Error('OBS 正在推流或录制：请先停止，再一键配置（推流时不能改画布）');
  }
  steps(`画布和输出设为 ${width}×${height}，30 帧`);
  await obs.call('SetVideoSettings', {
    baseWidth: width, baseHeight: height, outputWidth: width, outputHeight: height,
    fpsNumerator: 30, fpsDenominator: 1,
  });

  const { scenes } = await obs.call('GetSceneList');
  if (!scenes.some((s) => s.sceneName === SCENE)) {
    steps(`新建场景「${SCENE}」`);
    await obs.call('CreateScene', { sceneName: SCENE });
  }
  await obs.call('SetCurrentProgramScene', { sceneName: SCENE });

  const inputSettings = {
    url, width, height, reroute_audio: true, restart_when_active: false, shutdown: false,
  };
  let exists = true;
  try { await obs.call('GetInputSettings', { inputName: SOURCE }); } catch (e) {
    if (e.code !== NOT_FOUND) throw e;
    exists = false;
  }
  let sceneItemId;
  if (exists) {
    steps(`更新浏览器源「${SOURCE}」的地址`);
    await obs.call('SetInputSettings', { inputName: SOURCE, inputSettings, overlay: true });
    try {
      ({ sceneItemId } = await obs.call('GetSceneItemId', { sceneName: SCENE, sourceName: SOURCE }));
    } catch (e) {
      if (e.code !== NOT_FOUND) throw e;
      ({ sceneItemId } = await obs.call('CreateSceneItem', { sceneName: SCENE, sourceName: SOURCE }));
    }
  } else {
    steps(`添加浏览器源「${SOURCE}」，声音由 OBS 控制`);
    ({ sceneItemId } = await obs.call('CreateInput', {
      sceneName: SCENE, inputName: SOURCE, inputKind: 'browser_source', inputSettings, sceneItemEnabled: true,
    }));
  }
  steps('让主播画面适配画布');
  await obs.call('SetSceneItemTransform', {
    sceneName: SCENE, sceneItemId,
    sceneItemTransform: {
      positionX: 0, positionY: 0, alignment: 5, rotation: 0,
      boundsType: 'OBS_BOUNDS_SCALE_INNER', boundsAlignment: 0, boundsWidth: width, boundsHeight: height,
    },
  });
}

// Points OBS's stream output at server + key ("custom" service). The key is not kept anywhere else.
export async function setStreamTarget(obs, server, key) {
  await obs.call('SetStreamServiceSettings', {
    streamServiceType: 'rtmp_custom',
    streamServiceSettings: { server, key, use_auth: false },
  });
}
