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

test('public HLS gets its own lower-rate 1-second-keyframe video with AAC audio', () => {
  const args = transcodeArgs('in','rtsp://h/preview',0,'rtsp://h/public');
  assert.match(args[args.indexOf('-filter_complex')+1], /split=2\[rt\]\[pub\]$/);
  assert.equal(args[args.indexOf('-g')+1],'30');
  assert.equal(args[args.indexOf('-maxrate:v:0')+1],'3600k','the LAN preview keeps its quality');
  assert.equal(args[args.indexOf('-maxrate:v:1')+1],'1500k');
  assert.equal(args[args.indexOf('-c:a:0')+1],'libopus');
  assert.equal(args[args.indexOf('-c:a:1')+1],'aac');
  const outputs = args.at(-1).split('|');
  assert.match(outputs[0], /select=\\'v\\:0,a\\:0\\'.*\]rtsp:\/\/h\/preview$/);
  assert.match(outputs[1], /select=\\'v\\:1,a\\:1\\'.*\]rtsp:\/\/h\/public$/);
  assert.ok(outputs.every(o => o.includes('onfail=ignore')),'one output failing does not stop the other');
});
test('calibration applies to both copies', () => {
  assert.match(transcodeArgs('in','o',-200,'p').join(' '), /tpad=start_duration=0.2:start_mode=clone,split=2/);
});
test('without a public output the preview is sent alone', () => {
  const args = transcodeArgs('in','rtsp://h/preview',0);
  assert.ok(!args.includes('tee') && !args.includes('aac'));
  assert.equal(args.at(-1),'rtsp://h/preview');
});
