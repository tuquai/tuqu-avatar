// Observation audio is queued by epoch. Regular replies still play through the video element.
const OBSERVATION_PLAYOUT_BUFFER = 0.12;

class ObservationPlayer {
  constructor(showCaption, onActivity = () => {}) {
    this.showCaption = showCaption;
    this.onActivity = onActivity;
    this.sources = new Set();
    this.captions = new Set();
    this.epoch = null;
    this.muted = false;
  }

  resume() {
    if (!this.context) {
      const Context = window.AudioContext || window.webkitAudioContext;
      if (!Context) return;
      this.context = new Context();
      this.output = this.context.createGain();
      this.output.connect(this.context.destination);
      this.setMuted(this.muted);
    }
    if (this.context.state !== 'running') {
      this.context.resume().catch((e) => console.error('observation audio could not start', e));
    }
  }

  close() {
    this.setEpoch(null);
    this.context?.close().catch((e) => console.error('observation audio could not close', e));
    this.context = null;
    this.output = null;
  }

  setMuted(muted) {
    this.muted = muted;
    if (this.output) this.output.gain.value = muted ? 0 : 1;
  }

  setEpoch(epoch) {
    if (this.epoch === epoch) return;
    this.epoch = epoch;
    this.nextTime = null;
    for (const source of this.sources) {
      source.stop();
      source.disconnect();
    }
    const wasPlaying = this.sources.size > 0;
    this.sources.clear();
    if (wasPlaying) this.onActivity(false);
    for (const timer of this.captions) clearTimeout(timer);
    this.captions.clear();
  }

  receive(packet) {
    const context = this.context;
    if (this.epoch === null || context?.state !== 'running' || !(packet instanceof ArrayBuffer) || packet.byteLength < 16) return;
    // Little-endian float64 epoch, uint32 sample timestamp, uint16 caption length, then 16-bit mono PCM.
    const data = new DataView(packet);
    const epoch = data.getFloat64(0, true);
    if (epoch !== this.epoch) return;
    const pts = data.getUint32(8, true);
    const captionLength = data.getUint16(12, true);
    const pcmOffset = 14 + captionLength;
    const samples = (packet.byteLength - pcmOffset) / 2;
    if (samples <= 0 || !Number.isInteger(samples)) return;

    const rate = 16000;
    const audio = context.createBuffer(1, samples, rate);
    const values = audio.getChannelData(0);
    for (let i = 0; i < samples; i++) values[i] = data.getInt16(pcmOffset + i * 2, true) / 32768;
    const now = context.currentTime;
    // Keep silence between sentences and absorb jitter within an utterance.
    const scheduled = this.nextTime === null ? now : this.nextTime + ((pts - this.nextPts) | 0) / rate;
    const start = scheduled <= now ? now + OBSERVATION_PLAYOUT_BUFFER : scheduled;
    this.nextTime = start + audio.duration;
    this.nextPts = (pts + samples) >>> 0;
    const source = context.createBufferSource();
    source.buffer = audio;
    source.connect(this.output);
    this.sources.add(source);
    if (this.sources.size === 1) this.onActivity(true);
    source.onended = () => {
      source.disconnect();
      if (this.sources.delete(source) && !this.sources.size) this.onActivity(false);
    };
    source.start(start);

    if (!captionLength) return;
    const caption = JSON.parse(new TextDecoder().decode(new Uint8Array(packet, 14, captionLength)));
    const show = () => {
      this.captions.delete(timer);
      if (this.epoch !== epoch || context.state !== 'running') return;
      const outputTime = context.getOutputTimestamp?.().contextTime;
      if (outputTime > 0 && outputTime < start) {
        timer = setTimeout(show, Math.max(4, (start - outputTime) * 1000));
        this.captions.add(timer);
      } else {
        this.showCaption(caption.id, caption.text);
      }
    };
    const latency = (context.baseLatency || 0) + (context.outputLatency || 0);
    let timer = setTimeout(show, (start - now + latency) * 1000);
    this.captions.add(timer);
  }
}
