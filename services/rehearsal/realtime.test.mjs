import test from 'node:test';
import assert from 'node:assert/strict';
import { transcodeArgs, sessionPath } from './realtime.mjs';

test('WebRTC uses zero-B-frame H264 and Opus, with no artificial delay by default', () => {
  const args = transcodeArgs('rtsp://localhost/source','rtsp://localhost/fast',0);
  assert.ok(args.includes('libopus') && args.includes('zerolatency'));
  assert.equal(args[args.indexOf('-bf')+1],'0');
  assert.doesNotMatch(args.join(' '), /adelay|tpad/);
});
test('only the early track is held back, with a bounded correction', () => {
  const args = offset => transcodeArgs('in','out',offset).join(' ');
  assert.match(args(150), /adelay=150/);
  assert.match(args(-200), /tpad=start_duration=0.2/);
  assert.doesNotMatch(args(999999), /999999/);
});
test('only delete a WHEP session on the local preview path', () => {
  assert.equal(sessionPath('/preview/whep/0123-ab'),'/preview/whep/0123-ab');
  assert.equal(sessionPath('/other/whep/0123-ab'),null);
  assert.equal(sessionPath('https://example.org/preview/whep/../..'),null);
});

test('a calibration change waits for a different ready publisher even if polling missed the gap', async () => {
  const {previewState} = await import('./realtime.mjs');
  const old = {ready:true, readyTime:'first'};
  assert.equal(previewState(old,'first'),null);
  assert.equal(previewState({...old,ready:false},null),null);
  assert.equal(previewState({...old,readyTime:'second'},'first'),'second');
});
