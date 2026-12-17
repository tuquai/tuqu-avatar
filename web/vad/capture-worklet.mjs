import { FRAME_SAMPLES, SAMPLE_RATE } from './segments.mjs';

class VadCapture extends AudioWorkletProcessor {
  constructor() {
    super();
    this.ratio = sampleRate / SAMPLE_RATE;
    this.epoch = null;
    this.port.onmessage = ({ data }) => {
      this.epoch = data;
      this.frame = new Float32Array(FRAME_SAMPLES);
      this.offset = 0;
      this.remaining = this.ratio;
      this.sum = 0;
    };
  }

  process(inputs) {
    const mono = inputs[0]?.[0];
    if (this.epoch === null || !mono) return true;
    // Average each output sample's interval. Carry fractional intervals across
    // render quanta so native rates such as 44.1 kHz stay aligned over time.
    for (const sample of mono) {
      let width = 1;
      while (width >= this.remaining) {
        this.sum += sample * this.remaining;
        this.frame[this.offset++] = this.sum / this.ratio;
        if (this.offset === FRAME_SAMPLES) {
          this.port.postMessage({ epoch: this.epoch, frame: this.frame }, [this.frame.buffer]);
          this.frame = new Float32Array(FRAME_SAMPLES);
          this.offset = 0;
        }
        width -= this.remaining;
        this.remaining = this.ratio;
        this.sum = 0;
      }
      this.remaining -= width;
      this.sum += sample * width;
    }
    // The node stays on the graph and leaves its output silent.
    return true;
  }
}

registerProcessor('live-vad-capture', VadCapture);
