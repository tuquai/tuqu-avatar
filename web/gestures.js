// Gestures and faces in the viewer's camera, recognised in the browser (MediaPipe Tasks Vision): a wave, a thumbs-up,
// a finger heart (one hand or two), a smile, surprise. Nothing leaves the page for this; a recognised one is posted
// to /api/vision/event and the server decides whether the host answers it (cooldowns, server/vision_routes.py).
// The library and its two models (about 27 MB, cached by the browser after the first time) come from a CDN, pinned.
(function () {
  const MP = 'https://cdn.jsdelivr.net/npm/@mediapipe/tasks-vision@1.2.3';
  const MODELS = 'https://storage.googleapis.com/mediapipe-models';
  const GESTURE_MODEL = `${MODELS}/gesture_recognizer/gesture_recognizer/float16/1/gesture_recognizer.task`;
  const FACE_MODEL = `${MODELS}/face_landmarker/face_landmarker/float16/1/face_landmarker.task`;
  const EVERY = 125;            // ms between two looks (8 a second where the device keeps up; a look takes what it takes)
  const FACE_EVERY = 2;         // the face every 2nd look: expressions last longer than a wave
  const MIN_SCORE = 0.5;        // a hand gesture's score to count (MediaPipe gives a clear open palm 0.55-0.7)
  const HOLD = 3;               // looks in a row a pose must last (thumbs-up, heart, smile, surprise)
  const REARM = 1000;           // ms a gesture must be gone before the same one counts again
  const FACE_HOLD = 1200;       // ms a smile or surprise must last: a passing smile is not a message
  // A wave: an open palm in WAVE_LOOKS looks within WAVE_WINDOW ms that moved sideways by WAVE_SPAN (of the picture's
  // width) or turned back once. A phone looks 8+ times a second and sees the swings; a slow device sees a few
  // samples of a moving palm, so the swing itself is not required.
  const WAVE_WINDOW = 1500, WAVE_LOOKS = 3, WAVE_SPAN = 0.02, WAVE_STEP = 0.01;

  const dist = (a, b) => Math.hypot(a.x - b.x, a.y - b.y);
  // a finger is folded when its tip is nearer the wrist than its middle joint
  const folded = (h, tip, pip) => dist(h[tip], h[0]) < dist(h[pip], h[0]);

  // Korean finger heart: thumb and index tips together, the other three fingers folded
  function fingerHeart(h) {
    const size = dist(h[0], h[9]);
    return dist(h[4], h[8]) < 0.35 * size && folded(h, 12, 10) && folded(h, 16, 14) && folded(h, 20, 18);
  }
  // two hands: index tips together above, thumb tips together below
  function handsHeart(a, b) {
    const size = (dist(a[0], a[9]) + dist(b[0], b[9])) / 2;
    return dist(a[8], b[8]) < 0.5 * size && dist(a[4], b[4]) < 0.5 * size;
  }
  const blend = (face, name) => (face.find((c) => c.categoryName === name) || { score: 0 }).score;

  // onEvent(kind) is called once per recognised gesture; onError(e) when the library cannot load
  function Gestures(video, onEvent, onError) {
    this.video = video;
    this.onEvent = onEvent;
    this.onError = onError || ((e) => console.error('gestures', e));
    this.running = false;
    this.ready = null;
    this.timer = null;
    this.held = {};       // kind -> looks in a row
    this.goneSince = {};  // kind -> when it was last seen gone (ms); undefined while it is up
    this.palm = [];       // [t, x] of an open palm, for the wave
    this.waveArmed = true;
    this.noPalmSince = null;
    this.lastTs = 0;
  }

  Gestures.prototype.load = function () {
    if (!this.ready) {
      this.ready = (async () => {
        const { FilesetResolver, GestureRecognizer, FaceLandmarker } = await import(`${MP}/vision_bundle.mjs`);
        const files = await FilesetResolver.forVisionTasks(`${MP}/wasm`);
        const make = async (Task, path, extra) => {
          for (const delegate of ['GPU', 'CPU']) {  // a GPU delegate fails on some phones and headless browsers
            try { return await Task.createFromOptions(files, { baseOptions: { modelAssetPath: path, delegate }, runningMode: 'VIDEO', ...extra }); }
            catch (e) { if (delegate === 'CPU') throw e; }
          }
        };
        this.hands = await make(GestureRecognizer, GESTURE_MODEL, { numHands: 2 });
        this.face = await make(FaceLandmarker, FACE_MODEL, { numFaces: 1, outputFaceBlendshapes: true });
      })();
      this.ready.catch(() => { this.ready = null; });  // the next start tries again
    }
    return this.ready;
  };

  Gestures.prototype.start = async function () {
    if (this.running) return;
    this.running = true;
    try { await this.load(); } catch (e) { this.running = false; this.onError(e); return; }
    if (!this.running) return;  // stopped while loading
    const tick = () => {
      if (!this.running) return;
      try { this.look(); } catch (e) { console.error('gestures', e); }
      this.timer = setTimeout(tick, EVERY);
    };
    tick();
  };

  Gestures.prototype.stop = function () {
    this.running = false;
    clearTimeout(this.timer);
    this.held = {}; this.goneSince = {}; this.since = {}; this.armed = {}; this.lastGone = {};
    this.palm = []; this.waveArmed = true; this.noPalmSince = null;
  };

  // a pose seen (or not) in this look; fires when it has lasted HOLD looks, unless it was up (HOLD looks or more)
  // less than REARM ms ago: a thumb held up and flickering out for a moment is one thumbs-up, not several
  // `ms`: it must also have lasted that long
  Gestures.prototype.pose = function (kind, seen, now, ms = 0) {
    this.since = this.since || {};
    if (!seen) {
      // when it went away (the first look without it), not the latest look without it: the gap is checked below
      if (this.armed?.[kind] === false && this.goneSince[kind] === undefined) this.goneSince[kind] = now;
      this.held[kind] = 0;
      return;
    }
    if (!this.held[kind]) {
      this.since[kind] = now;
      this.armed = { ...this.armed, [kind]: true };
      this.lastGone = this.lastGone || {};
      this.lastGone[kind] = this.goneSince[kind];  // how long it was away before this appearance
      this.goneSince[kind] = undefined;
    }
    this.held[kind] += 1;
    if (!this.armed[kind] || this.held[kind] < HOLD || now - this.since[kind] < ms) return;
    this.armed[kind] = false;  // once per appearance
    const gone = this.lastGone?.[kind];
    this.lastGone[kind] = undefined;
    if (gone === undefined || now - gone >= REARM) this.fire(kind, now);
  };

  Gestures.prototype.fire = function (kind, now) {
    this.fired = this.fired || {};
    this.fired[kind] = now;
    this.onEvent(kind);
  };

  Gestures.prototype.look = function () {
    const v = this.video;
    if (!v.videoWidth || v.readyState < 2) return;
    const now = performance.now();
    const ts = Math.max(this.lastTs + 1, Math.round(now));  // VIDEO mode wants rising timestamps
    this.lastTs = ts;

    const g = this.hands.recognizeForVideo(v, ts);
    const hands = g.landmarks || [];
    const names = (g.gestures || []).map((c) => (c[0] && c[0].score >= MIN_SCORE ? c[0].categoryName : 'None'));
    this.pose('thumbs_up', names.includes('Thumb_Up'), now);
    this.pose('heart', (hands.length === 2 && handsHeart(hands[0], hands[1])) || hands.some(fingerHeart), now);

    // a wave: an open palm going left and right at least WAVE_TURNS times within WAVE_WINDOW ms
    // one wave is one event: after one, the palm has to be gone for REARM ms before the next counts
    const palm = names.indexOf('Open_Palm');
    if (palm >= 0) { this.palm.push([now, hands[palm][9].x]); this.noPalmSince = null; }
    else if (this.noPalmSince == null) this.noPalmSince = now;
    if (!this.waveArmed && this.noPalmSince != null && now - this.noPalmSince >= REARM) this.waveArmed = true;
    this.palm = this.palm.filter(([t]) => now - t <= WAVE_WINDOW);
    if (this.waveArmed && this.wave()) { this.palm = []; this.waveArmed = false; this.fire('wave', now); }

    this.looks = (this.looks || 0) + 1;
    if (this.looks % FACE_EVERY) return;
    // a hand in view: its gesture is what the viewer means, a smile behind it is not a second message
    if (hands.length) { this.pose('smile', false, now); this.pose('surprise', false, now); return; }
    const f = this.face.detectForVideo(v, ts);
    const face = (f.faceBlendshapes && f.faceBlendshapes[0] && f.faceBlendshapes[0].categories) || null;
    const smile = face ? (blend(face, 'mouthSmileLeft') + blend(face, 'mouthSmileRight')) / 2 : 0;
    const surprised = !!face && blend(face, 'jawOpen') > 0.45 &&
      (blend(face, 'browInnerUp') > 0.4 || (blend(face, 'eyeWideLeft') + blend(face, 'eyeWideRight')) / 2 > 0.3);
    this.pose('smile', smile > 0.55 && !surprised, now, FACE_HOLD);
    this.pose('surprise', surprised, now, FACE_HOLD);
  };

  Gestures.prototype.wave = function () {
    if (this.palm.length < WAVE_LOOKS) return false;
    const xs = this.palm.map(([, x]) => x);
    if (Math.max(...xs) - Math.min(...xs) >= WAVE_SPAN) return true;
    let dir = 0, anchor = xs[0];
    for (const x of xs.slice(1)) {
      if (Math.abs(x - anchor) < WAVE_STEP) continue;
      const d = Math.sign(x - anchor);
      if (dir && d !== dir) return true;
      dir = d; anchor = x;
    }
    return false;
  };

  window.Gestures = Gestures;
})();
