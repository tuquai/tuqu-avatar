import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "tools" / "ditto_env.sh"


class DittoEnvTest(unittest.TestCase):
    """tools/ditto_env.sh finds Ditto the way run.sh does, also when run on its own."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        (self.root / "tools").mkdir()
        shutil.copy(SCRIPT, self.root / "tools" / "ditto_env.sh")
        self.env = {k: v for k, v in os.environ.items() if k not in ("DITTO_HOME", "DITTO_ROOT")}

    def tearDown(self):
        self.tmp.cleanup()

    def fake_ditto(self, home):
        python = Path(home) / ".venv" / "bin" / "python"
        python.parent.mkdir(parents=True)
        python.write_text("#!/bin/sh\n")
        python.chmod(0o755)

    def run_env(self, env=None):
        return subprocess.run(["bash", str(self.root / "tools" / "ditto_env.sh"), "sh", "-c", 'printf %s "$DITTO_ROOT"'],
                              capture_output=True, text=True, env={**self.env, **(env or {})})

    def test_ditto_home_comes_from_config_env(self):
        home = self.root / "elsewhere"
        self.fake_ditto(home)
        (self.root / "config.env").write_text(f"DITTO_HOME={home}\nPORT=8010\n")
        self.assertEqual(self.run_env().stdout, f"{home}/ditto-talkinghead")

    def test_the_environment_wins_over_config_env(self):
        home = self.root / "mine"
        self.fake_ditto(home)
        (self.root / "config.env").write_text(f"DITTO_HOME={self.root / 'other'}\n")
        self.assertEqual(self.run_env({"DITTO_HOME": str(home)}).stdout, f"{home}/ditto-talkinghead")

    def test_without_ditto_it_stops_and_says_so(self):
        res = self.run_env()
        self.assertEqual(res.returncode, 1)
        self.assertIn("setup_ditto.sh", res.stderr)


if __name__ == "__main__":
    unittest.main()
