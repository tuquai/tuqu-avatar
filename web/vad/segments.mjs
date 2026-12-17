export const SAMPLE_RATE = 16000;
export const FRAME_SAMPLES = 512;
const FRAME_MS = FRAME_SAMPLES * 1000 / SAMPLE_RATE;
const MIN_SPEECH_FRAMES = 12; // 384 ms of positively classified frames
const PRE_ROLL_FRAMES = 8; // 256 ms
const TAIL_FRAMES = 4; // Keep 128 ms after the last speech frame for STT.
const MAX_FRAMES = Math.floor(30000 / FRAME_MS);
const SPEECH_THRESHOLD = 0.5;
const SILENCE_THRESHOLD = 0.35;

export class Segmenter {
  #history = [];
  #clip = null;
  #silenceFrames;

  constructor(silenceMs = 800) {
    this.setSilenceMs(silenceMs);
  }

  setSilenceMs(ms) {
    if (!Number.isFinite(ms) || ms < 500 || ms > 1500) {
      throw new RangeError('Silence threshold must be 500–1500 ms');
    }
    this.#silenceFrames = Math.ceil(ms / FRAME_MS);
  }

  get speaking() {
    return this.#clip !== null;
  }

  reset() {
    this.#history = [];
    this.#clip = null;
  }

  push(frame, probability) {
    if (!this.#clip) {
      if (probability < SPEECH_THRESHOLD) {
        if (this.#history.length === PRE_ROLL_FRAMES) this.#history.shift();
        this.#history.push(frame);
        return null;
      }
      this.#clip = {
        frames: this.#history,
        preRollMs: this.#history.length * FRAME_MS,
        speechFrames: 0,
        quietFrames: 0,
      };
      this.#history = [];
    }

    const clip = this.#clip;
    clip.frames.push(frame);
    if (probability >= SPEECH_THRESHOLD) clip.speechFrames++;
    clip.quietFrames = probability < SILENCE_THRESHOLD ? clip.quietFrames + 1 : 0;
    const silent = clip.quietFrames >= this.#silenceFrames;
    if (!silent && clip.frames.length < MAX_FRAMES) return null;

    this.#clip = null;
    if (silent) this.#history = clip.frames.slice(-PRE_ROLL_FRAMES);
    if (clip.speechFrames < MIN_SPEECH_FRAMES) return null;

    clip.frames.length -= Math.max(0, clip.quietFrames - TAIL_FRAMES);
    return {
      frames: clip.frames,
      preRollMs: clip.preRollMs,
      speechMs: clip.speechFrames * FRAME_MS,
      durationMs: clip.frames.length * FRAME_MS,
      reason: silent ? 'silence' : 'limit',
    };
  }
}

export function wavBlob(frames) {
  const dataBytes = frames.length * FRAME_SAMPLES * 2;
  const view = new DataView(new ArrayBuffer(44 + dataBytes));
  // RIFF/WAVE header, mono 16-bit PCM.
  view.setUint32(0, 0x52494646);
  view.setUint32(4, 36 + dataBytes, true);
  view.setUint32(8, 0x57415645);
  view.setUint32(12, 0x666d7420);
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true);
  view.setUint16(22, 1, true);
  view.setUint32(24, SAMPLE_RATE, true);
  view.setUint32(28, SAMPLE_RATE * 2, true);
  view.setUint16(32, 2, true);
  view.setUint16(34, 16, true);
  view.setUint32(36, 0x64617461);
  view.setUint32(40, dataBytes, true);
  let offset = 44;
  for (const frame of frames) {
    for (const sample of frame) {
      view.setInt16(offset, Math.round(Math.max(-1, Math.min(1, sample)) * 32767), true);
      offset += 2;
    }
  }
  return new Blob([view.buffer], { type: 'audio/wav' });
}
