import { spawn } from 'node:child_process';

// output: the WebRTC preview (Opus audio). hls, when given: the same video with AAC audio for the
// public entrance's HLS. OBS often sends one keyframe every 8 seconds or more, and HLS can only cut
// segments at keyframes; this copy has one every second, so public viewers lag by seconds, not 20.
export function transcodeArgs(input, output, correction, hls = null) {
  // Keep the OBS timeline. A positive correction holds back early audio, a negative one
  // duplicates the first video frame. Both filters keep feeding real-time packets.
  const ms = Math.min(1000,Math.max(-1000,Math.round(correction)||0));
  const vf = ["scale='min(iw,1280)':'min(ih,1280)':force_original_aspect_ratio=decrease:force_divisible_by=2",'fps=30'];
  const af = ['aresample=48000:async=1000:first_pts=0'];
  if (ms > 0) af.push('adelay='+ms+':all=1');
  if (ms < 0) vf.push('tpad=start_duration='+(-ms/1000)+':start_mode=clone');
  return [
    '-nostdin','-loglevel','error','-rw_timeout','8000000','-analyzeduration','350000','-probesize','512000',
    '-threads','2','-rtmp_live','live','-i',input,'-map','0:v:0','-map','0:a:0?',
    ...(hls ? ['-map','0:a:0?'] : []),
    '-vf',vf.join(','),'-c:v','libx264','-threads','4','-pix_fmt','yuv420p','-profile:v','baseline',
    '-preset','veryfast','-tune','zerolatency','-g','30','-bf','0','-crf','21','-maxrate','3600k','-bufsize','1800k',
    '-af',af.join(','),'-c:a:0','libopus','-b:a:0','96k','-ar','48000','-ac','2',
    ...(hls ? ['-c:a:1','aac','-b:a:1','128k'] : []),
    ...(hls ? ['-f','tee',[output,hls].map((url,i) =>
      `[f=rtsp:rtsp_transport=tcp:max_delay=20000:onfail=ignore:select=\\'v,a\\:${i}\\']${url}`).join('|')]
      : ['-f','rtsp','-rtsp_transport','tcp','-muxdelay','0.02',output]),
  ];
}

export function sessionPath(location) {
  const path = new URL(location,'http://localhost').pathname;
  return /^\/preview\/whep\/[\da-f-]+$/i.test(path) ? path : null;
}

export function relay(input, output, hls = null) {
  let child, retryAt = 0, offset;
  return (live, ms) => {
    if (child && (!live || ms !== offset)) {
      if (!child.killed) child.kill('SIGTERM');
      return;
    }
    if (!live || child || Date.now() < retryAt) return;
    offset = ms;
    child = spawn(process.env.FFMPEG || 'ffmpeg',transcodeArgs(input,output,ms,hls),{stdio:['ignore','ignore','pipe']});
    child.stderr.on('data',buf=>console.error(buf.toString().replaceAll(input,'[input]').replace(/live\/[a-f0-9]{32}/g,'[stream]').slice(0,320)));
    child.on('error',e=>console.error('Preview encoder:',e.code));
    child.on('close',()=>{
      retryAt = child.killed ? 0 : Date.now()+3000;
      child = null;
    });
  };
}

// A restart can finish between two status polls. Never reuse the retiring publisher.
export function previewState(path, retiring) {
  return path?.ready && path.readyTime !== retiring ? path.readyTime || null : null;
}
