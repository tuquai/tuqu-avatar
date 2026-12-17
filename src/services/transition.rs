//! In-between frames for a motion clip cut before its end: the avatar returns to the neutral pose
//! through them instead of jumping (Python avatars/rife_transition.py, used by ClipScheduler).
//!
//! `rife` asks a Python worker (`workers/rife_worker.py`, RIFE 4.9 on the GPU: about 80 ms for 7
//! frames at 768x1024) and falls back to a crossfade when the worker is missing or fails;
//! `crossfade` blends the two frames; anything else (Python's `return`) has no in-between frames.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

/// Frames between asking for an action and its cut: time for the in-between frames to be made
/// (Python ClipScheduler's lead of 12).
pub const LEAD: usize = 12;

const READY: &[u8; 4] = b"RFRY";
const REQUEST: &[u8; 4] = b"RFRQ";
const REPLY: &[u8; 4] = b"RFRE";
const STARTUP: Duration = Duration::from_secs(60); // torch and the weights load, then a warm-up run
const STEP: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Crossfade,
    Rife,
}

impl Mode {
    pub fn parse(name: &str) -> Self {
        match name.trim() {
            "rife" => Self::Rife,
            "crossfade" => Self::Crossfade,
            _ => Self::Off,
        }
    }
}

/// How to start the RIFE worker.
/// The Python for the RIFE worker, which needs torch and cv2: `LT_PYTHON`, else the `.venv` of `repo`
/// (the code root, see `Paths::code_root`), else Ditto's venv (`DITTO_HOME`, default `<repo>/.ditto`,
/// made by tools/setup_ditto.sh with both packages, so a fresh install needs no second venv), else
/// `python3`. A system python3 usually lacks cv2, and transitions then fall back to crossfades.
pub fn worker_python(repo: &Path, lt_python: Option<PathBuf>, ditto_home: Option<PathBuf>) -> PathBuf {
    if let Some(python) = lt_python {
        return python;
    }
    let ditto_home = ditto_home.unwrap_or_else(|| repo.join(".ditto"));
    [repo.join(".venv/bin/python"), ditto_home.join(".venv/bin/python")]
        .into_iter()
        .find(|python| python.is_file())
        .unwrap_or_else(|| PathBuf::from("python3"))
}

#[derive(Debug, Clone)]
pub struct WorkerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl WorkerCommand {
    /// This repo's worker on its `LiveTalking` code, run by the interpreter [`worker_python`] picks.
    pub fn rife(repo: &Path) -> Self {
        let program = worker_python(
            repo,
            std::env::var_os("LT_PYTHON").filter(|v| !v.is_empty()).map(PathBuf::from),
            std::env::var_os("DITTO_HOME").filter(|v| !v.is_empty()).map(PathBuf::from),
        );
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("workers/rife_worker.py");
        let livetalking = repo.join("LiveTalking");
        Self { program, args: vec![script.display().to_string(), livetalking.display().to_string()] }
    }
}

pub struct Transitions {
    mode: Mode,
    steps: usize,
    command: Option<WorkerCommand>,
    worker: Mutex<Option<Worker>>,
    /// the worker could not start: crossfades from then on, without trying again each time
    broken: AtomicBool,
}

impl Transitions {
    pub fn new(mode: Mode, steps: usize, command: Option<WorkerCommand>) -> Arc<Self> {
        Arc::new(Self { mode, steps, command, worker: Mutex::new(None), broken: AtomicBool::new(false) })
    }

    pub fn off() -> Arc<Self> {
        Self::new(Mode::Off, 0, None)
    }

    /// The same cuts with crossfades in place of RIFE, which leaves the GPU to lip-sync (settings
    /// 画质 below high).
    pub fn without_rife(&self) -> Arc<Self> {
        let mode = if self.mode == Mode::Rife {
            Mode::Crossfade
        } else {
            self.mode
        };
        Self::new(mode, self.steps, None)
    }

    /// In-between frames of a cut; 0 when there are none.
    pub fn steps(&self) -> usize {
        if self.mode == Mode::Off { 0 } else { self.steps }
    }

    /// Starts the RIFE worker now rather than on the first cut, which it would miss.
    pub fn warm(self: &Arc<Self>) {
        if self.mode != Mode::Rife || self.broken.load(Ordering::Acquire) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let mut worker = this.worker.lock().await;
            this.ensure(&mut worker).await;
        });
    }

    /// `n` frames strictly between `a` and `b` (BGR, `size` = width x height).
    pub async fn interpolate(&self, a: &[u8], b: &[u8], size: (u32, u32), n: usize) -> Vec<Arc<[u8]>> {
        if self.mode == Mode::Rife && !self.broken.load(Ordering::Acquire) {
            let mut worker = self.worker.lock().await;
            if let Some(active) = self.ensure(&mut worker).await {
                match active.interpolate(a, b, size, n).await {
                    Ok(frames) => return frames.into_iter().map(Arc::from).collect(),
                    Err(err) => {
                        tracing::warn!("RIFE transition failed, crossfading instead: {err}");
                        *worker = None; // started again for the next cut
                    }
                }
            }
        }
        crossfade(a, b, n).into_iter().map(Arc::from).collect()
    }

    async fn ensure<'a>(&self, worker: &'a mut Option<Worker>) -> Option<&'a mut Worker> {
        if worker.is_none() {
            let command = self.command.as_ref()?;
            match Worker::spawn(command).await {
                Ok(started) => *worker = Some(started),
                Err(err) => {
                    tracing::warn!("RIFE worker unavailable, transitions crossfade: {err}");
                    self.broken.store(true, Ordering::Release);
                    return None;
                }
            }
        }
        worker.as_mut()
    }
}

/// `n` frames strictly between `a` and `b`, blended linearly (Python crossfade_frames: t = i/(n+1)).
pub fn crossfade(a: &[u8], b: &[u8], n: usize) -> Vec<Vec<u8>> {
    (1..=n)
        .map(|i| {
            let t = i as f32 / (n + 1) as f32;
            a.iter()
                .zip(b)
                .map(|(&x, &y)| (x as f32 * (1.0 - t) + y as f32 * t + 0.5).clamp(0.0, 255.0) as u8)
                .collect()
        })
        .collect()
}

struct Worker {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Worker {
    async fn spawn(command: &WorkerCommand) -> Result<Self, String> {
        let mut child = Command::new(&command.program)
            .args(&command.args)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", command.program.display()))?;
        let stdin = child.stdin.take().ok_or("worker stdin unavailable")?;
        let mut stdout = child.stdout.take().ok_or("worker stdout unavailable")?;
        let mut magic = [0u8; 4];
        tokio::time::timeout(STARTUP, stdout.read_exact(&mut magic))
            .await
            .map_err(|_| "the worker did not get ready in time".to_string())?
            .map_err(|e| format!("the worker stopped while starting: {e}"))?;
        if &magic != READY {
            return Err("the worker answered something else than ready".into());
        }
        Ok(Self { _child: child, stdin, stdout })
    }

    async fn interpolate(&mut self, a: &[u8], b: &[u8], (w, h): (u32, u32), n: usize) -> Result<Vec<Vec<u8>>, String> {
        let size = w as usize * h as usize * 3;
        if a.len() != size || b.len() != size {
            return Err(format!("frames of {} and {} bytes for {w}x{h}", a.len(), b.len()));
        }
        let mut request = Vec::with_capacity(16 + 2 * size);
        request.extend_from_slice(REQUEST);
        for v in [w, h, n as u32] {
            request.extend_from_slice(&v.to_le_bytes());
        }
        request.extend_from_slice(a);
        request.extend_from_slice(b);
        let exchange = async {
            self.stdin.write_all(&request).await.map_err(|e| e.to_string())?;
            self.stdin.flush().await.map_err(|e| e.to_string())?;
            let mut head = [0u8; 8];
            self.stdout.read_exact(&mut head).await.map_err(|e| e.to_string())?;
            if &head[..4] != REPLY || u32::from_le_bytes(head[4..].try_into().unwrap()) as usize != n {
                return Err("the worker sent a reply of another shape".to_string());
            }
            let mut frames = Vec::with_capacity(n);
            for _ in 0..n {
                let mut frame = vec![0u8; size];
                self.stdout.read_exact(&mut frame).await.map_err(|e| e.to_string())?;
                frames.push(frame);
            }
            Ok(frames)
        };
        tokio::time::timeout(STEP, exchange).await.map_err(|_| "the worker took too long".to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn python_in(venv: &Path) -> PathBuf {
        let bin = venv.join(".venv/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("python"), "").unwrap();
        bin.join("python")
    }

    #[test]
    fn worker_python_prefers_the_override_then_repo_venv_then_ditto_venv() {
        let repo = tempfile::tempdir().unwrap();
        let ditto = tempfile::tempdir().unwrap();
        // nothing installed: the system interpreter
        assert_eq!(worker_python(repo.path(), None, None), PathBuf::from("python3"));
        // a fresh install has only Ditto's venv (it has torch and cv2): use it
        let ditto_python = python_in(ditto.path());
        assert_eq!(worker_python(repo.path(), None, Some(ditto.path().into())), ditto_python);
        // Ditto in its default place, <repo>/.ditto
        let default_ditto = python_in(&repo.path().join(".ditto"));
        assert_eq!(worker_python(repo.path(), None, None), default_ditto);
        // a repo venv wins over Ditto's
        let repo_python = python_in(repo.path());
        assert_eq!(worker_python(repo.path(), None, Some(ditto.path().into())), repo_python);
        // LT_PYTHON wins over everything
        let explicit = PathBuf::from("/opt/custom/python");
        assert_eq!(worker_python(repo.path(), Some(explicit.clone()), None), explicit);
    }

    #[tokio::test]
    async fn without_rife_cuts_crossfade_and_the_worker_is_never_started() {
        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let command = WorkerCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), format!("touch '{}'", started.display())],
        };
        let transitions = Transitions::new(Mode::Rife, 3, Some(command)).without_rife();
        let frames = transitions.interpolate(&[0; 3], &[200; 3], (1, 1), 3).await;
        let values: Vec<u8> = frames.iter().map(|f| f[0]).collect();
        assert_eq!(values, [50, 100, 150]);
        assert!(!started.exists(), "the RIFE worker was started");
    }
}
