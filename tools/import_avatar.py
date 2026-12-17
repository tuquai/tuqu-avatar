"""Install Tuqu Avatar v1 packages. No package code, serialized models or URLs are accepted."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import uuid

TOOLS = Path(__file__).resolve().parent
API = 'https://tuqu.ai/api/avatar/import'
ID = re.compile(r'[\w-]{1,64}')
# A clip; `_2` to `_9` after its name are more takes of it (the same tag, played in turn).
CLIP = re.compile(r'([MAE])([0-9]{3})_([\u4e00-\u9fffA-Za-z0-9]{1,12})(?:_([2-9]))?\.mp4')
NEUTRAL = 'M000_平静.mp4'
MB = 1024 * 1024
MAX_PACKAGE = 500 * MB
MAX_MANIFEST = 128 * 1024
# tools/ditto_register.py exits with this when the first frame has no face (it runs in Ditto's venv).
NO_FACE_EXIT = 3


def check(ok, message):
    if not ok:
        raise ValueError(message)


def dump(path, obj):
    path.write_text(json.dumps(obj, ensure_ascii=False, indent=2), encoding='utf8')


def read(path):
    return json.loads(path.read_text(encoding='utf8'))


def digest(path):
    with path.open('rb') as f:
        h = hashlib.sha256()
        for chunk in iter(lambda: f.read(MB), b''):
            h.update(chunk)
        return h.hexdigest()


def limit(file):
    if file == 'portrait.png' or file == 'voice.wav':
        return 16 * MB
    match = CLIP.fullmatch(file)
    check(match, f'文件名不符合规范：{file}')
    kind, num, label, _ = match.groups()
    check(num != '000' or (kind, label) == ('M', '平静'), '000 仅用于 ' + NEUTRAL)
    check(not re.match(r'停顿\d', label), '标签不能与停顿指令重复')
    return 64 * MB


def stamp(source):
    check(not source.is_symlink() and source.is_dir(), '包目录不能是链接')
    files = {}
    for f in sorted(source.iterdir()):
        check(not f.is_symlink() and f.is_file(), f'只接受普通文件：{f.name}')
        info = f.stat()
        files[f.name] = [info.st_size, info.st_mtime_ns, info.st_ctime_ns]
        check(len(files) <= 99, '单包最多 99 个文件')
    return files


def inspect_package(source):
    files = stamp(source)
    check('avatar.json' in files and files['avatar.json'][0] <= MAX_MANIFEST, '缺少或超出限制的 avatar.json')
    meta = read(source / 'avatar.json')
    check(isinstance(meta, dict) and meta.get('version') == 1 and meta.get('id') == source.name,
          '版本必须为 1，id 必须与目录名一致')
    for key, length in [('name', 64), ('prompt', 16000)]:
        value = meta.get(key)
        check(isinstance(value, str) and value.strip() and len(value) <= length, f'请检查 {key} 字段')
    check(NEUTRAL in files, '缺少 ' + NEUTRAL)
    check(sum(s[0] for s in files.values()) <= MAX_PACKAGE, '单包不能超过 500 MiB')
    numbers, labels, clips = set(), set(), []
    for file, stats in files.items():
        if file == 'avatar.json':
            continue
        check(0 < stats[0] <= limit(file), f'文件为空或过大：{file}')
        match = CLIP.fullmatch(file)
        if match:
            kind, num, label, take = match.groups()
            if take:
                check(f'{kind}{num}_{label}.mp4' in files, f'{file} 缺少第一段 {kind}{num}_{label}.mp4')
            else:
                check(kind + num not in numbers and label not in labels, f'编号或名称重复：{file}')
                numbers.add(kind + num)
                labels.add(label)
            clips.append(file)
    clips.sort(key=lambda f: ('MAE'.index(f[0]), f[:4], int(CLIP.fullmatch(f).group(4) or 1)))
    if 'portrait.png' in files:
        with (source / 'portrait.png').open('rb') as f:
            check(f.read(8) == b'\x89PNG\r\n\x1a\n', 'portrait.png 格式错误')
    return meta, clips, files


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        raise ValueError('拒绝跟随下载重定向')


def download(ticket, file=None):
    params = {'ticket': ticket}
    if file:
        params['file'] = file
    url = API + '?' + urllib.parse.urlencode(params)
    # Cloudflare in front of tuqu.ai answers 403 to urllib's default "Python-urllib/x.y" agent.
    request = urllib.request.Request(url, headers={'User-Agent': 'TuquAvatar-Importer/1.0'})
    try:
        return urllib.request.build_opener(NoRedirect).open(request, timeout=180)
    except urllib.error.HTTPError as exc:
        raise ValueError(f'图趣返回 {exc.code}，请重新获取导入链接') from None


def install(pairs, backup):
    """Replace each generated tree/file, rolling back already swapped items on failure."""
    saved = []
    try:
        for src, dst in pairs:
            dst.parent.mkdir(parents=True, exist_ok=True)
            check(not dst.is_symlink(), '安装路径不能是链接')
            prior = backup / str(len(saved)) if dst.exists() else None
            if prior:
                dst.rename(prior)
            saved.append((src, dst, prior))
            if src is not None:
                src.rename(dst)
    except BaseException:
        for src, dst, prior in reversed(saved):
            if dst.exists():
                dst.rename(src)
            if prior:
                prior.rename(dst)
        raise


def staging_dir(root):
    d = root / 'data/.staging'
    d.mkdir(parents=True, exist_ok=True)
    return d


def fetch(root, ticket):
    check(re.fullmatch('[0-9a-f]{64}', ticket), '无效的导入凭证')
    with download(ticket) as reply:
        raw = reply.read(MAX_MANIFEST + 1)
    check(len(raw) <= MAX_MANIFEST, '清单过大')
    manifest = json.loads(raw)
    check(isinstance(manifest, dict) and re.fullmatch('[a-f0-9]{24}', manifest.get('id', '')), '无效的图趣编号')
    name = 'tuqu_' + manifest['id']
    files = manifest.get('files')
    check(isinstance(files, list) and 1 <= len(files) <= 98, '无效文件清单')
    total, signatures = 0, {}
    with tempfile.TemporaryDirectory(dir=staging_dir(root)) as tmp:
        stage = Path(tmp)
        source = stage / name
        source.mkdir()
        for entry in files:
            file = entry['file']
            size_limit = limit(file)
            check(file not in signatures, '云端包中存在重复文件')
            with download(ticket, file) as response, (source / file).open('xb') as out:
                for data in iter(lambda: response.read(MB), b''):
                    total += len(data)
                    check(out.tell() + len(data) <= size_limit and total <= MAX_PACKAGE, '素材过大')
                    out.write(data)
            signatures[file] = digest(source / file)
            check(signatures[file] == entry['sha256'], f'{file} 校验失败')
        check('portrait.png' in signatures, '云端包缺少立绘')
        dump(source / 'avatar.json', {**manifest, 'id': name})
        inspect_package(source)
        dump(stage / 'receipt', signatures)
        install([(source, root / 'data/packages' / name),
                 (stage / 'receipt', root / 'data/package-receipts' / name)], stage)
    return name


def changed(root, retry=True):
    packages = root / 'data/packages'
    if not packages.is_dir():
        return []
    dirty = []
    for source in sorted(packages.iterdir()):
        if not ID.fullmatch(source.name) or source.is_symlink() or not source.is_dir():
            continue
        state = root / 'LiveTalking/data/avatars' / source.name / 'package.json'
        try:
            failure = root / 'data/package-errors' / source.name
            if not retry and failure.exists() and read(failure) == stamp(source):
                continue
            if not state.exists() or read(state)['stamp'] != stamp(source):
                dirty.append(source.name)
        except (ValueError, OSError, KeyError, TypeError):
            dirty.append(source.name)
    return dirty


class StepFailed(ValueError):
    def __init__(self, message, returncode):
        super().__init__(message)
        self.returncode = returncode


def run(args, timeout=120):
    res = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout)
    if res.returncode:
        raise StepFailed(f'{Path(args[0]).name} 失败：' + (res.stderr or res.stdout)[-600:].decode(errors='replace'),
                         res.returncode)
    return res.stdout


def decode(path, frames, start, size):
    opts = ['-v', 'error', '-protocol_whitelist', 'file', '-f', 'mp4', '-i', str(path)]
    info = json.loads(run(['ffprobe', *opts, '-select_streams', 'v:0', '-show_entries',
                           'stream=width,height,codec_name', '-of', 'json'], 20))
    check(info.get('streams'), f'{path.name} 没有视频轨')
    stream = info['streams'][0]
    w, h = stream['width'], stream['height']
    check(min(w, h) >= 320 and max(w, h) <= 4096 and w*h <= 8847360,
          f'{path.name} 短边最小 320，长边最大 4096，最多 8847360 像素')
    if not size:
        # Retain portrait and landscape proportions while bounding Ditto's in-memory working set.
        factor = min(1, 1920 / max(w, h))
        size = (int(w*factor/2)*2, int(h*factor/2)*2)
    width, height = size
    check(abs((w/h) / (width/height) - 1) <= .03, f'{path.name} 宽高比与平静素材不一致')
    max_frames = min(750, 6000 - start)
    run(['ffmpeg', '-nostdin', '-xerror', '-noautorotate', *opts, '-map', '0:v:0', '-an',
         '-vf', f'fps=25,scale={width}:{height}', '-q:v', '2', '-frames:v', str(max_frames+1),
         '-start_number', str(start), str(frames / '%08d.jpg')], 600)
    end = len(list(frames.glob('*.jpg')))
    check(start < end <= start + max_frames, f'{path.name} 为空、超过 30 秒或总长超过 240 秒')
    return size, end


def _gpu_free_mb():
    try:
        out = subprocess.check_output(
            ['nvidia-smi', '--query-gpu=memory.free', '--format=csv,noheader,nounits'],
            stderr=subprocess.DEVNULL, timeout=5,
        )
        return int(out.splitlines()[0].strip())
    except Exception:
        return None


def _free_speech_vram():
    """Yield VoxCPM's ~5.1 GB VRAM only when free GPU VRAM is tight (<4.5 GB) for Ditto registration
    (~2.8 GB). On 12 GB+ GPUs with plenty of free VRAM, keeping VoxCPM warm saves a model reload."""
    free_mb = _gpu_free_mb()
    if free_mb is not None and free_mb >= 4500:
        return
    base = (os.environ.get('VOXCPM_URL') or 'http://127.0.0.1:18808').rstrip('/')
    req = urllib.request.Request(base + '/api/free', b'', method='POST')
    try:
        with urllib.request.build_opener(NoRedirect).open(req, timeout=10) as res:
            res.read()
    except Exception:
        pass


def register(name, avatar):
    _free_speech_vram()
    try:
        run([TOOLS / 'ditto_env.sh', 'python', TOOLS / 'ditto_register.py', name, '--path', avatar], 3600)
    except StepFailed as exc:
        if exc.returncode != NO_FACE_EXIT:
            raise
        raise ValueError(f'{NEUTRAL} 的第一帧检测不到人脸。主播需要清晰的真人正脸，'
                         'Ditto 无法驱动动物或没有人脸的形象，请更换素材后重新导入') from None
    for file in ['ditto_source.pkl', 'ditto_crops.npy']:
        check((avatar / file).is_file(), 'Ditto 注册未完成')


def save_voice(path, label):
    # Decode to bounded mono PCM locally before sending it to the configured speech service.
    wav = run(['ffmpeg', '-v', 'error', '-nostdin', '-protocol_whitelist', 'file', '-f', 'wav',
               '-i', path, '-t', '30', '-ac', '1', '-ar', '24000', '-f', 'wav', 'pipe:1'])
    boundary = uuid.uuid4().hex
    body = (f'--{boundary}\r\nContent-Disposition: form-data; name="name"\r\n\r\n{label}\r\n'
            f'--{boundary}\r\nContent-Disposition: form-data; name="reference_audio"; filename="voice.wav"\r\n'
            'Content-Type: audio/wav\r\n\r\n').encode() + wav + f'\r\n--{boundary}--\r\n'.encode()
    base = (os.environ.get('VOXCPM_URL') or 'http://127.0.0.1:18808').rstrip('/')
    req = urllib.request.Request(base + '/api/voices', body, {'Content-Type': f'multipart/form-data; boundary={boundary}'})
    with urllib.request.build_opener(NoRedirect).open(req, timeout=900) as res:
        return json.load(res)['id']


def build(root, name):
    check(ID.fullmatch(name), '无效目录名')
    source = root / 'data/packages' / name
    meta, clips, files = inspect_package(source)
    target = root / 'LiveTalking/data/avatars' / name
    state = target / 'package.json'
    check(not target.exists() or state.is_file(), '已有同名主播，请修改目录名和 id')
    previous = read(state) if state.exists() else {}
    motion = root / 'motion' / name
    check(not motion.is_symlink(), '安装路径不能是链接')
    with tempfile.TemporaryDirectory(dir=staging_dir(root)) as tmp:
        stage = Path(tmp)
        avatar = stage / 'avatar'
        frames = avatar / 'full_imgs'
        frames.mkdir(parents=True)
        layout, effects, size, end = [], {}, None, 0
        for file in clips:
            kind, number, label, take = CLIP.fullmatch(file).groups()
            start = end
            size, end = decode(source / file, frames, start, size)
            prefix = hashlib.sha256(name.encode()).hexdigest()[:12]
            neutral = kind + number == 'M000'
            key = 'neutral' if neutral else f'pkg_{prefix}_{kind}{number}'
            if kind == 'E':
                effects[key] = {'name': label}
            layout.append(dict(name=f'{key}_{take or 1}', emotion=key, label=label, start=start, end=end,
                               idle=neutral, speech=kind == 'M', lip_sync=kind != 'E'))
        for filename in ['clips.json', 'layout.json']:
            dump(avatar / filename, layout)
        dump(stage / 'pack.json', {'effects': effects})
        register(name, avatar)
        persona = {'name': meta['name'], 'system_prompt': meta['prompt']}
        if 'voice.wav' in files:
            voice = digest(source / 'voice.wav')
            if previous.get('voice') == voice:
                persona['voice_id'] = previous['voice_id']
            else:
                persona['voice_id'] = save_voice(source / 'voice.wav', meta['name'])
        else:
            voice = None
        dump(avatar / 'persona.json', persona)
        dump(avatar / 'package.json', dict(stamp=files, voice=voice, voice_id=persona.get('voice_id')))
        receipt = root / 'data/package-receipts' / name
        portrait = None
        proof = None
        if 'portrait.png' in files:
            portrait = stage / 'reference.png'
            portrait.write_bytes((source / 'portrait.png').read_bytes())
            if receipt.exists():
                known = read(receipt)
                if known.get('portrait.png') == digest(portrait) and known.get(NEUTRAL) == digest(source / NEUTRAL):
                    proof = stage / 'tuqu-origin.sha256'
                    proof.write_text(known['portrait.png'])
        check(files == stamp(source), '素材在导入时发生了变化，请重试')
        install([(stage / 'pack.json', motion / 'pack.json'), (portrait, motion / 'reference.png'),
                 (proof, motion / 'tuqu-origin.sha256'), (avatar, target)], stage)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', type=Path, default=TOOLS.parent)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--fetch', action='store_true')
    mode.add_argument('--changed', action='store_true')
    mode.add_argument('--watch', action='store_true')
    mode.add_argument('--build')
    options = parser.parse_args()
    try:
        root = options.root.resolve()
        if options.fetch:
            result = fetch(root, sys.stdin.read(65).strip())
        elif options.changed or options.watch:
            result = changed(root, retry=options.changed)
        else:
            check(ID.fullmatch(options.build), '无效目录名')
            failure = root / 'data/package-errors' / options.build
            before = stamp(root / 'data/packages' / options.build)
            try:
                build(root, options.build)
            except Exception:
                failure.parent.mkdir(parents=True, exist_ok=True)
                dump(failure, before)
                raise
            failure.unlink(missing_ok=True)
            result = options.build
        print(json.dumps(result))
    except Exception as exc:
        sys.exit(f'导入失败：{exc}')
