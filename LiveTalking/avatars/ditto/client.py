"""LiveTalking's side of the Ditto worker: starts avatars/ditto/worker.py in Ditto's venv and talks
to it over pipes (avatars/ditto/protocol.py). One stream: only the session holding `owner` steps."""
import os
import subprocess
import threading
import time

from avatars.ditto import protocol

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
ENV_SH = os.path.join(REPO, "tools", "ditto_env.sh")
WORKER = os.path.join(REPO, "LiveTalking", "avatars", "ditto", "worker.py")
SAMPLES_PER_FRAME = 640
RESTART_WAIT = 10.0  # s between restarts of a worker that keeps dying
STALE_OWNER = 15.0   # s without a step after which the lip-sync session counts as gone (> a restart)
HOLD_AFTER_SPEECH = 2.0  # s: a session that spoke this recently keeps the lip-sync


class LipSyncOwner:
    """The one session whose audio feeds the Ditto stream. The stream is continuous: two sessions
    feeding it in turn would mix their audio (measured: lip r 0.71 -> 0.2-0.3, mouth 400 ms off).
    The session that speaks gets it: a session with speech in its audio takes it from one that has
    not spoken for HOLD_AFTER_SPEECH s (the console speaks to its own session, not to an OBS page
    opened before it). It also passes on when its session ends (release) or stops stepping for
    STALE_OWNER s."""

    def __init__(self, log=print, clock=time.monotonic):
        self.log = log
        self.clock = clock
        self.lock = threading.Lock()
        self.session = None
        self.seen = 0.0             # last claim of the holder
        self.spoke = float("-inf")  # last claim of the holder with speech

    def claim(self, session, speaking):
        """True if `session` is (now) the lip-synced one; call it before every step, with whether
        the audio fed in this step has speech."""
        with self.lock:
            now = self.clock()
            if self.session is not session:
                free = self.session is None or now - self.seen >= STALE_OWNER
                if not (free or (speaking and now - self.spoke >= HOLD_AFTER_SPEECH)):
                    return False
                self.log(f"ditto: lip-sync now on session {id(session):x}")
                self.session, self.spoke = session, float("-inf")
            self.seen = now
            if speaking:
                self.spoke = now
            return True

    def release(self, session):
        with self.lock:
            if self.session is session:
                self.session = None


class DittoClient:
    def __init__(self, avatar_path, log=print):
        self.avatar_path = os.path.abspath(avatar_path)
        self.log = log
        self.lock = threading.Lock()
        self.proc = None
        self.fed = 0  # stream frames fed to the current worker
        self.last_start = 0.0
        self.owner = LipSyncOwner(log)  # which session's audio feeds the stream
        self._start()

    def _start(self):
        self.last_start = time.monotonic()
        self.proc = subprocess.Popen(self.command(), stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.size, _ = protocol.read_ready(self.proc.stdout)  # waits for TensorRT to load (~5 s)
        self.fed = 0  # a new worker's stream starts at frame 0
        steps = os.environ.get("DITTO_STEPS", "20")
        self.log(f"ditto worker ready (pid {self.proc.pid}), renders {self.size}px, backend=trt, DITTO_STEPS={steps}")

    def command(self):
        return [ENV_SH, "python", WORKER, self.avatar_path]

    def step(self, pcm, idxs, delay):
        """Feed pcm (16 kHz float32) and render the stream frames `delay` frames behind it on avatar
        frames idxs: [(M_c2o, rgb) | None]. A dead worker is restarted (its frames are None
        meanwhile: the caller plays the clip)."""
        with self.lock:
            first = self.fed - delay
            self.fed += len(pcm) // SAMPLES_PER_FRAME
            try:
                if self.proc.poll() is not None:
                    raise EOFError(f"exited with code {self.proc.returncode}")
                protocol.write_step(self.proc.stdin, pcm, first, idxs)
                return protocol.read_reply(self.proc.stdout, self.size)
            except (EOFError, BrokenPipeError, ValueError) as e:
                self.log(f"ditto worker failed ({e}); restarting")
                self._restart()
                return [None] * len(idxs)

    def _restart(self):
        self._kill()
        if time.monotonic() - self.last_start < RESTART_WAIT:
            return  # crashed right after starting: try again on a later step
        try:
            self._start()
        except Exception as e:  # noqa: BLE001 - keep the stream on the clips, retry later
            self.log(f"ditto worker restart failed: {e}")
            self._kill()

    def _kill(self):
        if self.proc is not None and self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait()

    def close(self):
        if self.proc is not None and self.proc.poll() is None:
            self.proc.stdin.close()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
