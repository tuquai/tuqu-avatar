import { FRAME_SAMPLES, SAMPLE_RATE } from './segments.mjs';

const CONTEXT_SAMPLES = 64;
const STATE_SHAPE = [2, 1, 128];

export function newSileroState() {
  return {
    audio: new Float32Array(CONTEXT_SAMPLES + FRAME_SAMPLES),
    recurrent: new Float32Array(256),
  };
}

export async function loadSilero() {
  const ort = await import('./vendor/ort.wasm.min.mjs');
  // One WASM thread works without cross-origin isolation.
  ort.env.wasm.numThreads = 1;
  ort.env.wasm.wasmPaths = new URL('./vendor/', import.meta.url).href;
  const model = new URL('./vendor/silero_vad.onnx', import.meta.url);
  const session = await ort.InferenceSession.create(model.href, { executionProviders: ['wasm'] });
  const rate = new ort.Tensor('int64', BigInt64Array.of(BigInt(SAMPLE_RATE)), []);
  return {
    async classify(frame, state) {
      state.audio.set(frame, CONTEXT_SAMPLES);
      const { output, stateN } = await session.run({
        input: new ort.Tensor('float32', state.audio, [1, state.audio.length]),
        state: new ort.Tensor('float32', state.recurrent, STATE_SHAPE),
        sr: rate,
      });
      state.audio.copyWithin(0, FRAME_SAMPLES);
      state.recurrent = stateN.data;
      return output.data[0];
    },
    release: () => session.release(),
  };
}
