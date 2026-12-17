// Keep the preview local. Live turns can take a fresh JPEG. While a host is live the preview is sampled every few
// seconds (on mobile only during active observation, web/scene-change.mjs, loaded by live.html as window.SceneChange): a shake, noise or a change of exposure is
// not a change; a new scene is posted once (POST /api/live/scene) to be described ahead, and starts the host's
// observation when the viewer turned it on. A turn's JPEG carries .scene, the id of the scene it was taken in.
// iOS Safari (and every browser) only lets a page use the camera over https or on localhost: see docs/camera.md.
(function () {
  const MAX_BYTES = 190 * 1024;  // the server takes 200 KB; some room for a frame that comes out a little larger
  const LONG_SIDE = 768, MIN_LONG_SIDE = 240, QUALITY = 0.7, MIN_QUALITY = 0.35;
  const DEFAULT_INTERVAL = 2000, MIN_INTERVAL = 500;

  function interval() {
    const asked = new URLSearchParams(location.search).get('cam_interval') ?? localStorage.getItem('cameraInterval');
    const s = Number(asked);
    return asked !== null && Number.isFinite(s) && s > 0 ? Math.max(MIN_INTERVAL, s * 1000) : DEFAULT_INTERVAL;
  }
  // what to tell the viewer when getUserMedia fails; never silent
  function why(e) {
    switch (e && e.name) {
      case 'NotAllowedError': case 'SecurityError':
        return '摄像头权限被拒绝了，主播看不到你的画面。请在浏览器的网站设置里允许使用摄像头（iPhone：设置 → Safari → 摄像头 → 允许），再点一次摄像头按钮。';
      case 'NotFoundError': case 'OverconstrainedError':
        return '没有找到可用的摄像头。';
      case 'NotReadableError': case 'AbortError':
        return '摄像头打不开，可能正被别的应用占用，关掉它再试一次。';
      default:
        return '摄像头打不开：' + ((e && (e.message || e.name)) || '未知原因');
    }
  }

  // preview: a muted <video>; hooks: onChange(on, facing), onNotice(text or '' to clear)
  function Camera(preview, hooks) {
    this.preview = preview;
    this.hooks = hooks;
    this.every = interval();
    this.stream = null;
    this.facing = 'user';
    this.gen = 0;
    this.epoch = 0;
    this.observation = null;
    this.watching = null;  // {sessionid, host, tracker, timer, scene (the id last posted), count}
    this.sample = null;
  }
  Camera.prototype.on = function () { return !!this.stream; };

  Camera.prototype.start = async function (facing) {
    if (!window.isSecureContext) {
      this.hooks.onNotice('摄像头要用 https 开头的链接打开（或在本机用 localhost），请向主播要 https 链接。');
      return false;
    }
    if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {
      this.hooks.onNotice('这个浏览器不支持摄像头。');
      return false;
    }
    const gen = ++this.gen;
    const wanted = facing || this.facing;
    this.hooks.onNotice('正在打开摄像头，请在浏览器中允许访问。');
    let stream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({
        audio: false,
        video: {
          facingMode: { ideal: wanted },
          width: { ideal: this.hooks.mobile ? 640 : 1280 },
          height: { ideal: this.hooks.mobile ? 480 : 720 },
          ...(this.hooks.mobile ? { frameRate: { ideal: 10, max: 12 } } : {}),
        },
      });
    } catch (e) {
      console.error('camera failed', e);
      if (gen === this.gen) this.hooks.onNotice(why(e));
      return false;
    }
    if (gen !== this.gen) { stream.getTracks().forEach((t) => t.stop()); return false; }  // turned off while asking
    this.release();
    this.stream = stream;
    const track = stream.getVideoTracks()[0];
    const settings = track.getSettings ? track.getSettings() : {};
    this.facing = settings.facingMode || wanted;  // a laptop camera reports none: keep what was asked
    this.deviceId = settings.deviceId;
    track.onended = () => { if (this.stream === stream) { this.stop(); this.hooks.onNotice('摄像头断开了，再点一次摄像头按钮打开。'); } };
    this.preview.srcObject = stream;
    this.preview.play().catch((error) => {
      if (this.stream !== stream) return;
      console.error('camera preview failed', error);
      this.stop();
      this.hooks.onNotice('摄像头预览失败，请重新打开摄像头，或用系统浏览器打开直播间。');
    });
    this.hooks.onNotice('');
    this.hooks.onChange(true, this.facing);
    return true;
  };

  // front <-> back. iOS gives a page one camera at a time, so the one in use is let go first. A device with one
  // camera keeps the one it has and says so; if neither opens, the camera is off.
  Camera.prototype.flip = async function () {
    if (!this.stream) return;
    const before = this.deviceId, was = this.facing;
    this.gen++;
    this.release();
    this.hooks.onChange(false, was);
    const ok = (await this.start(was === 'environment' ? 'user' : 'environment')) || (await this.start(was));
    if (!ok) return;
    if (before && this.deviceId === before) this.hooks.onNotice('这台设备只有一个摄像头。');
  };

  Camera.prototype.release = function () {
    this.observe(null);
    this.watch(null);
    if (this.stream) this.stream.getTracks().forEach((t) => t.stop());
    this.stream = null;
    this.preview.srcObject = null;
  };

  Camera.prototype.stop = function () {
    this.gen++;
    this.release();
    this.hooks.onChange(false, this.facing);
  };

  // the preview at the size scene-change.mjs compares, as RGBA; null while there is no picture
  Camera.prototype.pixels = function () {
    const v = this.preview, scenes = window.SceneChange;
    if (!scenes || !this.on() || !v.videoWidth || v.readyState < 2) return null;
    if (!this.sample) {
      const canvas = document.createElement('canvas');
      canvas.width = scenes.SAMPLE_W;
      canvas.height = scenes.SAMPLE_H;
      this.sample = canvas.getContext('2d', { willReadFrequently: true });
      this.sample.imageSmoothingQuality = 'high';
    }
    this.sample.drawImage(v, 0, 0, scenes.SAMPLE_W, scenes.SAMPLE_H);
    return this.sample.getImageData(0, 0, scenes.SAMPLE_W, scenes.SAMPLE_H).data;
  };

  // {sessionid, host} of the live host to post new scenes to, or null
  Camera.prototype.watch = function (target) {
    const current = this.watching;
    if (current && target && current.sessionid === target.sessionid && current.host === target.host) return;
    if (current) clearInterval(current.timer);
    this.watching = null;
    if (!target || !this.on()) return;
    if (!window.SceneChange) { console.error('scene-change.mjs is not loaded: the camera is not watched'); return; }
    const watching = this.watching = { ...target, tracker: new window.SceneChange.SceneTracker(), scene: null, count: 0 };
    watching.timer = setInterval(() => this.tick(watching), this.every);
    this.tick(watching);
  };

  Camera.prototype.tick = async function (watching) {
    if (watching.busy || watching !== this.watching || this.hooks.deferSample?.()) return;
    const pixels = this.pixels();
    if (!pixels) return;
    const seen = watching.tracker.push(pixels);
    const active = this.observation;
    const observe = active && (seen === 'changed' || (seen === 'same' && active.waiting));
    if (seen !== 'baseline' && seen !== 'changed' && !observe) return;
    watching.busy = true;
    try {
      const blob = await this.snapshot();
      if (!blob || watching !== this.watching) return;
      if (seen === 'baseline' || seen === 'changed') {
        const scene = blob.scene = watching.scene = `${Date.now().toString(36)}-${++watching.count}`;
        const query = new URLSearchParams({ sessionid: watching.sessionid, host: watching.host, scene });
        const posted = await fetch('/api/live/scene?' + query, { method: 'POST', body: blob }).then((r) => r.json())
          .catch((e) => { console.error('scene post failed', e); return { code: -1 }; });
        if (posted.code !== 0 && watching.scene === scene) watching.scene = null;  // the server does not have it
      }
      if (observe && active === this.observation) await this.observeScene(active, blob);
    } finally {
      watching.busy = false;
    }
  };

  // the id of the scene the preview shows now, when it is the one last posted; else null
  Camera.prototype.sceneNow = function () {
    const w = this.watching, pixels = w && w.scene ? this.pixels() : null;
    return pixels && w.tracker.matches(pixels) ? w.scene : null;
  };

  // {sessionid, host} to ask the host to remark on each new scene, or null
  Camera.prototype.observe = function (target) {
    const current = this.observation;
    if (current && target && current.sessionid === target.sessionid && current.host === target.host) return;
    this.observation = null;
    if (current) {
      current.abort.abort();
      if (current.requested) {
        fetch(current.url, { method: 'DELETE', keepalive: true }).catch((e) => console.error('observation stop failed', e));
      }
    }
    if (!target || !this.on()) return;
    const epoch = ++this.epoch;
    const url = '/api/live/observe?' + new URLSearchParams({ ...target, epoch });
    this.observation = { ...target, epoch, url, abort: new AbortController(), waiting: false };
  };

  // a new scene for the host to remark on; while the host is busy it is offered again on the next samples
  Camera.prototype.observeScene = async function (active, blob) {
    try {
      active.requested = true;
      const url = active.url + (blob.scene ? '&scene=' + encodeURIComponent(blob.scene) : '');
      const result = await fetch(url, { method: 'POST', body: blob, signal: active.abort.signal }).then((r) => r.json());
      active.waiting = !(result.code === 0 && result.data.accepted);
    } catch (e) {
      if (!active.abort.signal.aborted) console.error('observation check failed', e);
    }
  };

  // the picture as a JPEG under MAX_BYTES: lower the quality first, then the size
  Camera.prototype.snapshot = async function () {
    const v = this.preview;
    if (!this.on() || !v.videoWidth || v.readyState < 2) return null;
    const canvas = document.createElement('canvas');
    const scale = Math.min(1, LONG_SIDE / Math.max(v.videoWidth, v.videoHeight));
    canvas.width = Math.round(v.videoWidth * scale);
    canvas.height = Math.round(v.videoHeight * scale);
    canvas.getContext('2d').drawImage(v, 0, 0, canvas.width, canvas.height);
    const scene = this.sceneNow();
    let image = canvas, quality = QUALITY;
    for (;;) {
      const blob = await new Promise((done) => image.toBlob(done, 'image/jpeg', quality));
      if (blob && scene) blob.scene = scene;
      if (!blob || blob.size <= MAX_BYTES) return blob;
      if (quality > MIN_QUALITY) quality = Math.max(MIN_QUALITY, quality - 0.15);
      else {
        if (Math.max(image.width, image.height) <= MIN_LONG_SIDE) return null;
        const smaller = document.createElement('canvas');
        smaller.width = Math.round(image.width * 0.75);
        smaller.height = Math.round(image.height * 0.75);
        smaller.getContext('2d').drawImage(canvas, 0, 0, smaller.width, smaller.height);
        image = smaller;
      }
    }
  };

  window.Camera = Camera;
})();
