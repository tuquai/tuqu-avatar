import { relay, sessionPath, previewState } from './realtime.mjs';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { readFileSync, writeFileSync, existsSync } from 'node:fs';
import { networkInterfaces } from 'node:os';
import { fileURLToPath } from 'node:url';
import QRCode from 'qrcode';
import { Room, GIFTS, parse, selectSource } from './room.mjs';
import { PUBLIC_PORT, viewerName, withSlash, clientKey, sameOrigin } from './public.mjs';

process.chdir(fileURLToPath(new URL('.', import.meta.url)));
process.umask(0o077);
const dir = '../../data/rehearsal';
const addr = process.env.ROOM_IP;
const network = Object.values(networkInterfaces()).flat().find(i => i.address === addr && i.family === 'IPv4');
if (!network || network.internal || !network.cidr) throw Error('ROOM_IP must be the LAN interface address');
const origin = 'http://' + addr + ':18250';
const avatar = process.env.AVATAR_URL || 'http://127.0.0.1:18230';
const secret = dir + '/keys.json';
const token = () => randomBytes(16).toString('hex');
if (!existsSync(secret)) writeFileSync(secret, JSON.stringify({setup:token(),room:token(),key:token()}), {flag:'wx'});
const keys = JSON.parse(readFileSync(secret));
const stream = 'live/' + keys.key;
const viewer = '/r/' + keys.room + '/';
const setup = '/setup/' + keys.setup + '/';
const qr = await QRCode.toBuffer(origin + viewer, {width:420, margin:3});
const privateAddress = '127.0.0.1';
const config = {
  logLevel:'error', srt:false, moq:false,
  rtsp:true, rtspTransports:['tcp'],rtspAddress:'127.0.0.1:18253',
  webrtc:true,webrtcAddress:'127.0.0.1:18254',webrtcLocalUDPAddress:addr+':18255',
  webrtcIPsFromInterfaces:false,webrtcAdditionalHosts:[addr],
  rtmpAddress:addr + ':1935', api:true, apiAddress:privateAddress + ':18252',
  hlsAddress:privateAddress + ':18251', hlsAlwaysRemux:true, hlsVariant:'fmp4',
  // Segments kept per stream. A viewer whose network stalls resumes with the next segment it knew
  // of: with 1-second segments, 7 left 7 seconds before that segment was gone (404) and the player
  // had to start over. 24 covers a long stall; about 100 MB of memory for both streams.
  hlsSegmentDuration:'1s', hlsSegmentCount:24,
  authInternalUsers:[
    {user:'any',ips:[network.cidr],permissions:[{action:'publish',path:stream}]},
    {user:'any',ips:[addr],permissions:[{action:'read',path:stream}]},
    {user:'any',ips:[privateAddress],permissions:[{action:'api'},{action:'read',path:stream},
      {action:'read',path:'preview'},{action:'publish',path:'preview'},
      {action:'read',path:'public'},{action:'publish',path:'public'}]},
  ],
  paths:{[stream]:{source:'publisher',overridePublisher:false},preview:{source:'publisher',overridePublisher:false},
    public:{source:'publisher',overridePublisher:false}},
};
writeFileSync(dir + '/local.yml', JSON.stringify(config));
const media = spawn(dir + '/bin/mediamtx', [dir + '/local.yml'], {stdio:'inherit'});
// One encode feeds both the LAN's WebRTC (preview) and the public entrance's HLS (public): see transcodeArgs.
const transcode = relay('rtmp://'+addr+':1935/'+stream, 'rtsp://127.0.0.1:18253/preview', 'rtsp://127.0.0.1:18253/public');
let realtime = false, publicReady = false, correction = 0, format = null, cropLeft = false;
let preview = null, retiring = null;
let exiting = false;
media.on('exit', () => process.exit(exiting ? 0 : 1));
process.on('exit', () => { transcode(false); media.kill(); });
for (const signal of ['SIGTERM','SIGINT']) process.on(signal, () => { exiting = true; transcode(false); media.kill(); });

const room = new Room();
// the owner's room title and notice, kept between streams and restarts
const profileFile = dir + '/room.json';
try { room.setProfile(JSON.parse(readFileSync(profileFile))); } catch {}
let ready = false, live = false, source = null, profile, tracks = [], busy = false, next = 0;
let interaction = true;
async function api(path, body) {
  const res = await fetch(avatar + '/api/' + path, {
    method:body ? 'POST':'GET', body:body && JSON.stringify(body),
    headers:{'Content-Type':'application/json'}, signal:AbortSignal.timeout(body ? 65000 : 3500)
  });
  const response = await res.json();
  if (response.code !== 0) throw Error('avatar request failed: ' + path + (response.msg ? ': ' + response.msg : ''));
  return response.data;
}
async function update() {
  try {
    const paths = await fetch('http://127.0.0.1:18252/v3/paths/list', {signal:AbortSignal.timeout(2000)});
    const {items} = await paths.json();
    const path = items.find(p => p.name === stream);
    preview = previewState(items.find(p => p.name === 'preview'), retiring);
    realtime = !!preview;
    if (realtime) retiring = null;
    publicReady = !!items.find(p => p.name === 'public')?.ready;
    ready = true;
    tracks = path?.tracks || [];
    const videoTrack = path?.tracks2?.find(t => t.codecProps?.width)?.codecProps;
    format = videoTrack && {width:videoTrack.width,height:videoTrack.height};
    if (!live || format?.width !== 2048 || format?.height !== 864) cropLeft = false;
    if (live && !path?.ready) room.reset();
    live = !!path?.ready;
  } catch {
    if (live) room.reset();
    ready = live = realtime = publicReady = false;
  }
  if (!exiting) transcode(live, correction);
  try {
    const current = selectSource((await api('admin/sessions')).sessions, room.pair);
    if (current && current.sessionid !== source?.sessionid) {
      const status = await api('console/status');
      const id = current.avatar_id;
      profile = status.avatar_personas[id] || {name:id};
    }
    source = current;
    if (live && current) room.pair = current.obs_pair;
  } catch { source = null; }
  setTimeout(update, 850);
}
update();

// the settings page's blocked words, masked in what the room shows
async function blockWords() {
  try {
    const settings = await api('settings');
    room.blockWords = [...(settings.block_words || []), ...(settings.block_words_env || [])].filter(w => typeof w === 'string' && w);
  } catch {}
  setTimeout(blockWords, 30000);
}
blockWords();

async function dispatch() {
  if (!live || !interaction || !source || source.speaking || busy || next > Date.now()) return;
  const job = room.take();
  if (!job) return;
  busy = true;
  const {event} = job, {sessionid,obs_pair} = source, generation = room.generation;
  const valid = () => generation === room.generation && sessionid === source?.sessionid && live && interaction;
  try {
    const result = await api('console/live-event', {
      sessionid, pair:obs_pair, event, perform:event.kind === 'gift', web_search:room.searchFor(event), persona:profile.system_prompt, tts:{voice_id:profile.voice_id},
    });
    if (!valid()) return;
    if (result.result === 'busy') room.items.unshift(job);
    else if (result.result === 'spoken') {
      room.note(profile.name || '主播',[result.first,result.text].filter(Boolean).join(' '),true);
    }
  } catch (error) {
    // Viewers get the generic note; the reason (model, login, quota) goes to the service log.
    console.warn('rehearsal interaction failed:', error.message);
    if (valid()) room.note('提示','互动没有完成，请检查主播连接和回复模型。',false,{kind:'system'});
  } finally {
    busy = false;
    next = Math.max(Date.now()+1000, next);
  }
}
setInterval(dispatch, 400);

const files = {
  'gift-show.js':['text/javascript', readFileSync('../../web/gift-show.js')],
  'gift-show.css':['text/css', readFileSync('../../web/gift-show.css')],
  '': ['text/html', readFileSync('index.html')],
  'room.js': ['text/javascript', readFileSync('room.js')],
  'icons.js': ['text/javascript', readFileSync('icons.js')],
  'style.css':['text/css', readFileSync('style.css')],
  'hls.js':['text/javascript',readFileSync('node_modules/hls.js/dist/hls.min.js')],
};
// isPublic: the request came in on the public entrance (自助公网直播), through cloudflared.
async function handle(req,res,isPublic=false) {
  function reply(status, body, type='application/json') {
    res.writeHead(status, {'Content-Type':type, 'Cache-Control':'no-store','Referrer-Policy':'no-referrer',
      'X-Content-Type-Options':'nosniff','X-Frame-Options':'DENY'});
    res.end(typeof body === 'string' || Buffer.isBuffer(body) ? body : JSON.stringify(body));
  }
  const url = new URL(req.url, origin);
  const slashed = withSlash(url.pathname, isPublic ? [viewer] : [viewer, setup]);
  if (slashed) {
    res.writeHead(301, {'Location':slashed + url.search, 'Cache-Control':'no-store', 'Referrer-Policy':'no-referrer'});
    return res.end();
  }
  if (isPublic && viewerName(url.pathname, viewer) === null) return reply(404,'请使用直播间链接','text/plain; charset=utf-8');
  if (url.pathname === '/health') return reply(ready ? 200 : 503,{ready,live,realtime,paired:!!source});
  const owner = !isPublic && url.pathname.startsWith(setup);
  if (!owner && !url.pathname.startsWith(viewer)) return reply(404,'请使用试播间链接','text/plain; charset=utf-8');
  const name = url.pathname.slice((owner ? setup : viewer).length);
  if (owner && name === 'gift-show' && req.method === 'GET') {
    if (!source || url.searchParams.get('avatar') !== source.avatar_id) return reply(409,{});
    return reply(200,{code:0,data:await api('console/gift-show?avatar='+encodeURIComponent(source.avatar_id))});
  }
  if (req.method === 'POST') {
    if (!sameOrigin(req,isPublic,origin) || req.headers['content-type'] !== 'application/json') return reply(403,{});
    let raw = '';
    for await (const chunk of req) { raw += chunk; if (raw.length > (name === 'watch' ? 65536 : name === 'gift-show' ? 16384 : 2048)) return reply(413,{}); }
    let input;
    try { input = JSON.parse(raw); } catch { return reply(400,{}); }
    // realtime media goes over LAN UDP, which the tunnel does not carry: public viewers play HLS
    if (name === 'watch' && !isPublic && live && realtime && typeof input?.sdp === 'string') {
      const generation = preview;
      const answer = await fetch('http://127.0.0.1:18254/preview/whep', {
        method:'POST', headers:{'Content-Type':'application/sdp'}, body:input.sdp, signal:AbortSignal.timeout(6500),
      });
      if (!answer.ok) return reply(503,{});
      return reply(200,{sdp:await answer.text(),generation,resource:sessionPath(answer.headers.get('location'))});
    }
    if (name === 'leave' && typeof input?.resource === 'string' && sessionPath(input.resource)) {
      await fetch('http://127.0.0.1:18254'+sessionPath(input.resource), {method:'DELETE',signal:AbortSignal.timeout(2000)});
      return reply(200,{ok:true});
    }
    if (owner && name === 'gift-show') {
      if (!source || url.searchParams.get('avatar') !== source.avatar_id) return reply(409,{});
      return reply(200,{code:0,data:await api('console/gift-show?avatar='+encodeURIComponent(source.avatar_id),input)});
    }
    if (owner && name === 'framing' && typeof input?.crop === 'boolean') {
      if (input.crop && (format?.width !== 2048 || format?.height !== 864)) return reply(409,{});
      cropLeft = input.crop;
      return reply(200,{ok:true});
    }
    if (owner && name === 'sync' && Number.isInteger(input?.ms) && Math.abs(input.ms) <= 1000) {
      if (input.ms !== correction) {
        retiring = preview || retiring;
        preview = null;
        realtime = false;
        correction = input.ms;
        transcode(live, correction);
      }
      return reply(200,{ok:true});
    }
    if (owner && name === 'settings' && typeof input?.interaction === 'boolean') {
      interaction = input.interaction;
      if (typeof input.webSearch === 'boolean') room.webSearch = input.webSearch;
      if (!interaction) { room.items.length = 0; room.generation++; }
      return reply(200,{ok:true});
    }
    if (owner && name === 'mute' && Number.isInteger(input?.id)) {
      const muted = room.mute(input.id);
      return muted === null ? reply(404,{error:'这条评论已经不在了'}) : reply(200,{ok:true,name:muted});
    }
    if (owner && name === 'profile') {
      const profile = room.setProfile(input);
      if (!profile) return reply(400,{error:'标题最多 24 个字，公告最多 80 个字'});
      writeFileSync(profileFile, JSON.stringify(profile));
      return reply(200,{ok:true,...profile});
    }
    if (name === 'like') {
      if (!live) return reply(409,{error:'主播开播后才能点赞'});
      room.like(clientKey(req,isPublic), input?.count);
      return reply(200,{ok:true,likes:room.likes});
    }
    if (name !== 'send' || !interaction || !live || !source) return reply(409,{error:'请等主播开播并开启互动'});
    const event = parse(input);
    if (!event) return reply(400,{error:'请检查昵称和消息长度'});
    const added = room.add(event,clientKey(req,isPublic));
    if (added === 'muted') return reply(403,{error:'你已被主播禁言'});
    if (!added) return reply(429,{error:event.kind === 'gift' ? '礼物送得太快了，歇一下再送' : '消息有点多，稍等几秒再试'});
    return reply(200,{ok:true});
  }
  if (name === 'status') {
    // each viewer's poll is its check-in: who is watching, who just came in
    if (!owner) room.seen(url.searchParams.get('v'), url.searchParams.get('n'));
    return reply(200, {
    live, realtime:realtime && !isPublic, preview:isPublic ? null : preview, compatOnly:isPublic,
    correction, format, cropLeft, paired:!!source, interaction, host:source && profile?.name || '千颜主播',
    messages:owner ? room.messages.map(({key,...m}) => ({...m, mutable:!!key})) : room.publicMessages(),
    title:room.profile.title, notice:room.profile.notice, gifts:GIFTS,
    viewers:room.viewers(), likes:room.likes, board:room.board(10), arrivals:room.arrivals(),
    replying:busy || !!source?.speaking,
    ...(owner ? {server:'rtmp://' + addr + '/live',key:keys.key,viewer:origin + viewer,tracks,webSearch:room.webSearch,
      avatar:source?.avatar_id || null} : {}),
  });
  }
  if (owner && name === 'qr.png') return reply(200, qr, 'image/png');
  if (Object.hasOwn(files,name)) return reply(200,files[name][1],files[name][0]+'; charset=utf-8');
  if (live && /^video\/[\w.-]+\.(m3u8|mp4|m4s|ts)$/.test(name)) {
    // Public viewers get the 1-second-keyframe copy when the shared encode runs; otherwise OBS's own stream.
    const path = isPublic && publicReady ? 'public' : stream;
    const upstream = await fetch('http://127.0.0.1:18251/'+path+'/'+name.slice(6)+url.search,{signal:AbortSignal.timeout(12000)});
    if (!upstream.ok) return reply(404,{});
    return reply(200,Buffer.from(await upstream.arrayBuffer()),upstream.headers.get('content-type') || 'video/mp4');
  }
  reply(404,{});
}
http.createServer((req,res)=>handle(req,res).catch(()=>{res.writeHead(502);res.end();})).listen(18250,addr);
// Loopback only: what reaches it comes through cloudflared, which the avatar service starts for 自助公网直播.
http.createServer((req,res)=>handle(req,res,true).catch(()=>{res.writeHead(502);res.end();})).listen(PUBLIC_PORT,'127.0.0.1');
