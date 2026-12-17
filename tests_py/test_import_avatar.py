import hashlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from tools import import_avatar as imp


class PackageTest(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.root = Path(root.name)
        self.source = self.root / 'data/packages/model'
        self.source.mkdir(parents=True)
        (self.source / 'avatar.json').write_text(json.dumps(
            dict(version=1, id='model', name='主持人', prompt='主播', origin='tuqu')))
        self.neutral = self.source / 'M000_平静.mp4'
        self.neutral.write_bytes(b'clip')

    def test_no_links_unsafe_files_duplicate_ids_or_missing_neutral(self):
        for filename in ['A000_招手.mp4', 'M001_平静.mp4', 'M000_愉快.mp4',
                         'ditto_source.pkl', 'A001_挥[手.mp4', 'E001_停顿1.mp4']:
            with self.subTest(filename=filename):
                extra = self.source / filename
                extra.touch()
                with self.assertRaises(ValueError):
                    imp.inspect_package(self.source)
                extra.unlink()
        (self.source / 'A001_动.mp4').symlink_to(self.neutral)
        with self.assertRaises(ValueError):
            imp.inspect_package(self.source)
        (self.source / 'A001_动.mp4').unlink()
        self.neutral.unlink()
        with self.assertRaises(ValueError):
            imp.inspect_package(self.source)

    def test_takes_need_their_first_file_and_its_name(self):
        (self.source / 'M001_害羞.mp4').write_bytes(b'clip')
        for filename in ['A002_扭头_2.mp4', 'M001_开心_2.mp4', 'M001_害羞_1.mp4', 'M001_害羞_10.mp4']:
            with self.subTest(filename=filename):
                extra = self.source / filename
                extra.write_bytes(b'clip')
                with self.assertRaises(ValueError):
                    imp.inspect_package(self.source)
                extra.unlink()
        for filename in ['M001_害羞_2.mp4', 'M000_平静_2.mp4']:
            (self.source / filename).write_bytes(b'clip')
        _, clips, _ = imp.inspect_package(self.source)
        self.assertEqual(clips, ['M000_平静.mp4', 'M000_平静_2.mp4', 'M001_害羞.mp4', 'M001_害羞_2.mp4'])

    def video(self, size):
        subprocess.run(['ffmpeg', '-v', 'error', '-y', '-f', 'lavfi',
                        '-i', f'color=blue:s={size}:d=0.2:r=25',
                        '-c:v', 'mpeg4', self.neutral], check=True)

    def test_preview_too_small(self):
        self.video('240x320')
        with self.assertRaises(ValueError):
            imp.build(self.root, 'model')

    @patch.object(imp, 'register')
    def test_reindex_and_failure_preserve_ready_avatar(self, register):
        self.video('320x480')
        imp.build(self.root, 'model')
        self.assertFalse(imp.changed(self.root))
        avatar = self.root / 'LiveTalking/data/avatars/model'
        motion = self.root / 'motion/model'
        self.assertFalse((motion / 'tuqu-origin.sha256').exists())
        for file in ['M001_害羞.mp4', 'A001_扭头.mp4', 'E001_彩虹.mp4']:
            (self.source / file).write_bytes(self.neutral.read_bytes())
        self.assertEqual(imp.changed(self.root), ['model'])
        imp.build(self.root, 'model')
        clips = json.loads((avatar / 'clips.json').read_text())
        self.assertEqual([c['start'] for c in clips], [0, 5, 10, 15])
        self.assertTrue(clips[1]['speech'])
        self.assertEqual(clips[2]['label'], '扭头')
        self.assertFalse(clips[3]['lip_sync'])
        fx = json.loads((motion / 'pack.json').read_text())['effects']
        self.assertEqual(fx[clips[3]['emotion']]['name'], '彩虹')
        (self.source / 'A001_扭头_2.mp4').write_bytes(self.neutral.read_bytes())
        (self.source / 'M000_平静_2.mp4').write_bytes(self.neutral.read_bytes())
        imp.build(self.root, 'model')
        takes = json.loads((avatar / 'clips.json').read_text())
        self.assertEqual([(c['name'], c['idle']) for c in takes if c['emotion'] == 'neutral'],
                         [('neutral_1', True), ('neutral_2', True)])
        turn = [c for c in takes if c['label'] == '扭头']
        self.assertEqual([c['name'] for c in turn], [turn[0]['emotion'] + '_1', turn[0]['emotion'] + '_2'])
        clips = takes
        (self.source / 'E002_撒花.mp4').write_bytes(self.neutral.read_bytes())
        register.side_effect = ValueError('registration failed')
        with self.assertRaises(ValueError):
            imp.build(self.root, 'model')
        self.assertEqual(json.loads((avatar / 'clips.json').read_text()), clips)

    def test_download_identifies_itself_instead_of_python_default(self):
        # Cloudflare in front of tuqu.ai answers 403 to the default "Python-urllib/x.y" agent.
        opener = unittest.mock.MagicMock()
        with patch.object(imp.urllib.request, 'build_opener', return_value=opener):
            imp.download('a' * 64, 'M000_平静.mp4')
        request = opener.open.call_args.args[0]
        self.assertTrue(request.get_header('User-agent').startswith('TuquAvatar'))
        self.assertIn('file=M000', request.full_url)

    @patch.object(imp, 'register')
    def test_cloud_redeem_verifies_hash_and_binds_photo_rights(self, register):
        self.video('320x480')
        asset = self.neutral.read_bytes()
        photo = b'\x89PNG\r\n\x1a\n' + b'portrait'
        uid = 'b' * 24
        manifest = dict(version=1, id=uid, name='云端主播', prompt='主持',
                        files=[dict(file=self.neutral.name, sha256=hashlib.sha256(asset).hexdigest()),
                               dict(file='portrait.png', sha256=hashlib.sha256(photo).hexdigest())])
        def download(blob):
            return [io.BytesIO(b) for b in (json.dumps(manifest).encode(), asset, blob)]
        with patch.object(imp, 'download', side_effect=download(b'wrong')), self.assertRaises(ValueError):
            imp.fetch(self.root, 'a' * 64)
        with patch.object(imp, 'download', side_effect=download(photo)):
            name = imp.fetch(self.root, 'a' * 64)
        imp.build(self.root, name)
        receipt = self.root / 'motion' / name / 'tuqu-origin.sha256'
        self.assertEqual(receipt.read_text(), hashlib.sha256(photo).hexdigest())
        (self.root / 'data/packages' / name / 'portrait.png').write_bytes(photo + b'edit')
        imp.build(self.root, name)
        self.assertFalse(receipt.exists())


class RegisterFailureTest(unittest.TestCase):
    """A host with no face for Ditto is told so plainly, not with the tail of a Python traceback."""

    def failing(self, code, stderr):
        done = subprocess.CompletedProcess([], code, b'', stderr)
        return patch.object(imp.subprocess, 'run', return_value=done)

    def test_no_face_names_the_clip_and_the_reason(self):
        with patch.object(imp, '_free_speech_vram'), self.failing(imp.NO_FACE_EXIT, b'Traceback ... ValueError'):
            with self.assertRaises(ValueError) as caught:
                imp.register('model', Path('avatar'))
        message = str(caught.exception)
        self.assertIn(imp.NEUTRAL, message)
        self.assertIn('人脸', message)
        self.assertNotIn('Traceback', message)

    def test_other_failures_keep_the_tool_output(self):
        with patch.object(imp, '_free_speech_vram'), self.failing(1, b'CUDA out of memory'):
            with self.assertRaisesRegex(ValueError, 'ditto_env.sh 失败：CUDA out of memory'):
                imp.register('model', Path('avatar'))
