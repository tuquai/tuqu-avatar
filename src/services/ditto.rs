use std::io::{Read, Write};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub const MAGIC_READY: &[u8; 4] = b"DTRY";
pub const MAGIC_STEP: &[u8; 4] = b"DTST";
pub const MAGIC_REPLY: &[u8; 4] = b"DTRE";

#[derive(Debug, Clone)]
pub struct DittoFrame {
    pub m_c2o: [f32; 6],
    pub rgb: Vec<u8>,
}

pub struct DittoWorkerClient {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    pub frame_size: usize,
    /// where each avatar frame has its face (M_c2o), from the worker's ready message
    pub places: Arc<[[f32; 6]]>,
}

impl DittoWorkerClient {
    pub async fn spawn(repo: &Path, avatar: &Path) -> Result<Self, String> {
        let mut child = Command::new(repo.join("tools/ditto_env.sh"))
            .arg("python").arg(repo.join("LiveTalking/avatars/ditto/worker.py")).arg(avatar)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped()).stdout(Stdio::piped())
            .kill_on_drop(true).spawn().map_err(|e| format!("failed to spawn ditto worker: {e}"))?;
        let stdin = child.stdin.take().ok_or("ditto worker stdin unavailable")?;
        let mut stdout = child.stdout.take().ok_or("ditto worker stdout unavailable")?;
        let mut ready = vec![0; 12];
        tokio::time::timeout(Duration::from_secs(12), stdout.read_exact(&mut ready))
            .await.map_err(|_| "ditto worker startup timed out")?.map_err(|e| e.to_string())?;
        if &ready[..4] != MAGIC_READY {
            return Err(format!(
                "ditto protocol: expected DTRY, got {:?}",
                &ready[..4]
            ));
        }
        let frames = i32::from_le_bytes(ready[8..12].try_into().unwrap());
        if !(0..=MAX_FRAMES).contains(&frames) {
            return Err(format!("invalid ditto avatar frame count: {frames}"));
        }
        ready.resize(12 + frames as usize * 24, 0);
        tokio::time::timeout(Duration::from_secs(5), stdout.read_exact(&mut ready[12..]))
            .await.map_err(|_| "ditto worker ready message timed out")?.map_err(|e| e.to_string())?;
        let (frame_size, places) = read_ready(&mut ready.as_slice())?;
        if frame_size > 1024 {
            return Err(format!("invalid ditto frame size: {frame_size}"));
        }
        Ok(Self {
            child,
            stdin,
            stdout,
            frame_size,
            places: places.into(),
        })
    }

    pub async fn step(
        &mut self, pcm: &[f32], first: i32, indices: &[i32],
    ) -> Result<Vec<Option<DittoFrame>>, String> {
        let mut request = Vec::new();
        write_step(&mut request, pcm, first, indices)?;
        let step = async {
            self.stdin.write_all(&request).await.map_err(|e| e.to_string())?;
            let mut header = [0; 8];
            self.stdout.read_exact(&mut header).await.map_err(|e| e.to_string())?;
            if &header[..4] != MAGIC_REPLY || i32::from_le_bytes(header[4..].try_into().unwrap()) != indices.len() as i32 {
                return Err("ditto worker returned an invalid reply header".into());
            }
            let mut reply = header.to_vec();
            for _ in indices {
                let flag = self.stdout.read_u8().await.map_err(|e| e.to_string())?;
                reply.push(flag);
                if flag != 0 {
                    let start = reply.len();
                    reply.resize(start + 24 + self.frame_size * self.frame_size * 3, 0);
                    self.stdout.read_exact(&mut reply[start..]).await.map_err(|e| e.to_string())?;
                }
            }
            read_reply(&mut reply.as_slice(), self.frame_size)
        };
        tokio::time::timeout(Duration::from_millis(2500), step).await
            .map_err(|_| "ditto worker step timed out".into()).and_then(|r| r)
    }
}

impl Drop for DittoWorkerClient {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// More avatar frames than any pack has: a ready message claiming more is corrupt.
const MAX_FRAMES: i32 = 1_000_000;

/// The worker's ready message: its crop size, and where each avatar frame has its face (M_c2o).
pub fn read_ready<R: Read>(r: &mut R) -> Result<(usize, Vec<[f32; 6]>), String> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)
        .map_err(|e| format!("ditto ready magic error: {e}"))?;
    if &magic != MAGIC_READY {
        return Err(format!("ditto protocol: expected DTRY, got {magic:?}"));
    }
    let mut sz = [0u8; 4];
    r.read_exact(&mut sz)
        .map_err(|e| format!("ditto ready size error: {e}"))?;
    let size = i32::from_le_bytes(sz);
    if size <= 0 {
        return Err(format!("invalid ditto frame size: {size}"));
    }
    let mut n = [0u8; 4];
    r.read_exact(&mut n)
        .map_err(|e| format!("ditto ready frame count error: {e}"))?;
    let n = i32::from_le_bytes(n);
    if !(0..=MAX_FRAMES).contains(&n) {
        return Err(format!("invalid ditto avatar frame count: {n}"));
    }
    let mut raw = vec![0u8; n as usize * 24];
    r.read_exact(&mut raw)
        .map_err(|e| format!("ditto ready places error: {e}"))?;
    let places = raw
        .chunks_exact(24)
        .map(|m| {
            std::array::from_fn(|i| f32::from_le_bytes(m[i * 4..i * 4 + 4].try_into().unwrap()))
        })
        .collect();
    Ok((size as usize, places))
}

pub fn write_ready<W: Write>(w: &mut W, size: i32, places: &[[f32; 6]]) -> Result<(), String> {
    w.write_all(MAGIC_READY).map_err(|e| e.to_string())?;
    w.write_all(&size.to_le_bytes()).map_err(|e| e.to_string())?;
    w.write_all(&(places.len() as i32).to_le_bytes()).map_err(|e| e.to_string())?;
    for v in places.iter().flatten() {
        w.write_all(&v.to_le_bytes()).map_err(|e| e.to_string())?;
    }
    w.flush().map_err(|e| e.to_string())
}

pub fn write_step<W: Write>(
    w: &mut W,
    pcm: &[f32],
    first: i32,
    idxs: &[i32],
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(16 + pcm.len() * 4 + idxs.len() * 4);
    buf.extend_from_slice(MAGIC_STEP);
    buf.extend_from_slice(&(pcm.len() as i32).to_le_bytes());
    buf.extend_from_slice(&first.to_le_bytes());
    buf.extend_from_slice(&(idxs.len() as i32).to_le_bytes());
    for &s in pcm {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    for &idx in idxs {
        buf.extend_from_slice(&idx.to_le_bytes());
    }
    w.write_all(&buf).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())
}

pub fn read_reply<R: Read>(r: &mut R, size: usize) -> Result<Vec<Option<DittoFrame>>, String> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)
        .map_err(|e| format!("ditto reply magic error: {e}"))?;
    if &magic != MAGIC_REPLY {
        return Err(format!("ditto protocol: expected DTRE, got {magic:?}"));
    }
    let mut n_buf = [0u8; 4];
    r.read_exact(&mut n_buf)
        .map_err(|e| format!("ditto reply count error: {e}"))?;
    let n = i32::from_le_bytes(n_buf).max(0) as usize;
    let rgb_len = size * size * 3;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let mut ok = [0u8; 1];
        r.read_exact(&mut ok)
            .map_err(|e| format!("ditto reply ok error: {e}"))?;
        if ok[0] == 0 {
            out.push(None);
            continue;
        }
        let mut m_bytes = [0u8; 24];
        r.read_exact(&mut m_bytes)
            .map_err(|e| format!("ditto reply matrix error: {e}"))?;
        let mut m_c2o = [0f32; 6];
        for i in 0..6 {
            m_c2o[i] = f32::from_le_bytes([
                m_bytes[4 * i],
                m_bytes[4 * i + 1],
                m_bytes[4 * i + 2],
                m_bytes[4 * i + 3],
            ]);
        }
        let mut rgb = vec![0u8; rgb_len];
        r.read_exact(&mut rgb)
            .map_err(|e| format!("ditto reply rgb error: {e}"))?;
        out.push(Some(DittoFrame { m_c2o, rgb }));
    }
    Ok(out)
}

/// Crossfade two equal-sized BGR24 frames (alpha in 0.0..=1.0).
pub fn crossfade_bgr(a: &[u8], b: &[u8], alpha: f32) -> Vec<u8> {
    let alpha = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - alpha;
    let len = a.len().min(b.len());
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let v = (a[i] as f32 * inv + b[i] as f32 * alpha).round();
        out.push(v.clamp(0.0, 255.0) as u8);
    }
    out
}

