import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


class VoiceLaunchTest(unittest.TestCase):
    def test_standalone_voice_joins_avatar_mps_and_uses_saved_voices(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            root = Path(directory)
            shutil.copy(Path(__file__).resolve().parents[1] / "run.sh", root)
            python = root / "services/voxcpm/.venv/bin/python"
            python.parent.mkdir(parents=True)
            python.write_text('#!/bin/sh\necho "$CUDA_MPS_PIPE_DIRECTORY $VOXCPM_VOICES_DIR $VOXCPM_STABLE_VOICE"\n')
            python.chmod(0o755)
            control = root / "nvidia-cuda-mps-control"
            control.write_text('#!/bin/sh\nread command && test "$command" = get_server_list\n')
            control.chmod(0o755)
            result = subprocess.run(["bash", "./run.sh", "voice"], cwd=root, check=True,
                                    env={"PATH": f"{root}:{os.defpath}"}, capture_output=True, text=True)
            self.assertEqual(result.stdout.strip(), f"{root}/data/mps/pipe {root}/data/voices 1")
