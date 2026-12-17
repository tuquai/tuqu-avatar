// Tap the received audio without changing the video element's output route.
export class PlaybackMonitor {
  constructor(onActivity) {
    this.onActivity = onActivity;
    const Context = window.AudioContext || window.webkitAudioContext;
    this.context = new Context();
    this.analyser = this.context.createAnalyser();
    this.analyser.fftSize = 1024;
    this.samples = new Float32Array(this.analyser.fftSize);
    this.active = false;
  }

  start() {
    this.timer = setInterval(() => this.sample(), 16);
    return this.context.resume();
  }

  attach(track) {
    this.source?.disconnect();
    this.source = this.context.createMediaStreamSource(new MediaStream([track]));
    this.source.connect(this.analyser);
  }

  sample() {
    if (!this.source || this.context.state !== 'running') return this.active;
    this.analyser.getFloatTimeDomainData(this.samples);
    const active = this.samples.some((value) => Math.abs(value) >= 0.001);
    if (this.active !== active) {
      this.active = active;
      this.onActivity(active, this.context.outputLatency || 0);
    }
    return active;
  }

  stop() {
    clearInterval(this.timer);
    this.source?.disconnect();
    return this.context.close();
  }
}
