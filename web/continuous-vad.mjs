import { Segmenter, wavBlob } from './vad/segments.mjs';
import { loadSilero, newSileroState } from './vad/silero.mjs';

const WORKLET = new URL('./vad/capture-worklet.mjs', import.meta.url);
const MAX_QUEUED_FRAMES = 32;

export class ContinuousVad {
  #capture = null;
  #paused = false;
  #state = 'idle';
  #segmenter;
  #onClip;
  #onState;
  #onError;

  constructor({ silenceMs = 800, onClip, onState = () => {}, onError = console.error } = {}) {
    if (typeof onClip !== 'function') throw new TypeError('ContinuousVad requires onClip');
    this.#segmenter = new Segmenter(silenceMs);
    this.#onClip = onClip;
    this.#onState = onState;
    this.#onError = onError;
  }

  get state() {
    return this.#state;
  }

  #setState(state) {
    if (this.#state === state) return;
    this.#state = state;
    this.#onState(state);
  }

  setSilenceMs(ms) {
    this.#segmenter.setSilenceMs(ms);
  }

  // Call from the user's click handler so autoplay policies allow AudioContext.resume().
  start() {
    if (this.#capture) return this.#capture.starting;
    const capture = { epoch: 0, gate: null, queue: [], inference: null };
    this.#capture = capture;
    capture.starting = this.#open(capture);
    if (this.#capture === capture) this.#setState('starting');
    return capture.starting;
  }

  async #open(capture) {
    try {
      if (!navigator.mediaDevices?.getUserMedia || !globalThis.AudioContext || !globalThis.AudioWorkletNode) {
        throw new Error('Continuous microphone capture requires HTTPS and Web Audio AudioWorklet support');
      }
      const context = capture.context = new AudioContext();
      const microphone = navigator.mediaDevices.getUserMedia({
        audio: { echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: 1 },
      }).then((stream) => {
        if (this.#capture !== capture) {
          stream.getTracks().forEach((track) => track.stop());
          return;
        }
        capture.stream = stream;
        capture.trackEnded = () => this.#fail(capture, new Error('Microphone track ended'));
        for (const track of stream.getAudioTracks()) {
          track.addEventListener('ended', capture.trackEnded);
          if (track.readyState === 'ended') capture.trackEnded();
        }
      });
      const detector = loadSilero().then(async (silero) => {
        if (this.#capture !== capture) await silero.release();
        else capture.detector = silero;
      });
      const worklet = context.audioWorklet.addModule(WORKLET).catch((cause) => {
        throw new Error('Could not load the microphone AudioWorklet', { cause });
      });
      await Promise.all([microphone, detector, context.resume(), worklet]);
      if (this.#capture !== capture) return false;
      capture.source = context.createMediaStreamSource(capture.stream);
      const node = capture.node = new AudioWorkletNode(context, 'live-vad-capture', {
        channelCount: 1,
        channelCountMode: 'explicit',
      });
      node.port.onmessage = ({ data }) => this.#receive(capture, data);
      node.onprocessorerror = () => this.#fail(capture, new Error('Microphone AudioWorklet stopped'));
      capture.source.connect(node);
      node.connect(context.destination);
      this.#resetGate();
      return this.#capture === capture;
    } catch (error) {
      if (this.#capture !== capture) return false;
      await this.stop().catch(this.#onError);
      throw error;
    }
  }

  // Pause immediately, dropping the pre-roll, partial utterance and queued inference.
  pause() {
    if (this.#paused) return;
    this.#paused = true;
    this.#resetGate();
  }

  resume() {
    if (!this.#paused) return;
    this.#paused = false;
    this.#resetGate();
  }

  #resetGate() {
    const capture = this.#capture;
    if (!capture?.node) return;
    this.#segmenter.reset();
    capture.queue.length = 0;
    capture.gate = this.#paused ? null : { epoch: ++capture.epoch, state: newSileroState() };
    capture.node.port.postMessage(capture.gate?.epoch ?? null);
    this.#setState(this.#paused ? 'paused' : 'listening');
  }

  #receive(capture, { epoch, frame }) {
    if (this.#capture !== capture || epoch !== capture.gate?.epoch) return;
    if (capture.queue.length >= MAX_QUEUED_FRAMES) {
      this.#fail(capture, new Error('Speech detector could not keep up with microphone input'));
      return;
    }
    capture.queue.push(frame);
    if (!capture.inference) this.#drain(capture);
  }

  async #drain(capture) {
    try {
      while (this.#capture === capture && capture.queue.length) {
        const gate = capture.gate;
        const frame = capture.queue.shift();
        capture.inference = capture.detector.classify(frame, gate.state);
        const probability = await capture.inference;
        if (this.#capture !== capture || capture.gate !== gate) continue;
        const clip = this.#segmenter.push(frame, probability);
        this.#setState(this.#segmenter.speaking ? 'speaking' : 'listening');
        if (clip && this.#capture === capture && capture.gate === gate) {
          const { frames, ...details } = clip;
          this.#onClip({ blob: wavBlob(frames), ...details });
        }
      }
    } catch (error) {
      this.#fail(capture, error);
    } finally {
      capture.inference = null;
    }
  }

  #fail(capture, error) {
    if (this.#capture !== capture) return;
    this.stop().catch(this.#onError);
    this.#onError(error);
  }

  // Track.stop() is synchronous. The promise also waits for context/model cleanup.
  async stop() {
    const capture = this.#capture;
    this.#capture = null;
    this.#paused = false;
    this.#segmenter.reset();
    if (!capture) return;

    capture.queue.length = 0;
    for (const track of capture.stream?.getTracks() ?? []) {
      track.removeEventListener('ended', capture.trackEnded);
      track.stop();
    }
    capture.source?.disconnect();
    if (capture.node) {
      capture.node.port.close();
      capture.node.onprocessorerror = null;
      capture.node.disconnect();
    }
    const closed = capture.context?.state !== 'closed' ? capture.context?.close() : undefined;
    const released = capture.inference
      ? capture.inference.catch(() => {}).then(() => capture.detector.release())
      : capture.detector?.release();
    this.#setState('idle');
    await Promise.all([closed, released]);
  }
}
