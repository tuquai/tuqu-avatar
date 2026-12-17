use indexmap::IndexMap;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_FRAME: usize = 200 * 1024;
pub const MIN_INTERVAL: f64 = 0.5;
pub const MAX_CLIENTS: usize = 32;
pub const MAX_ID: usize = 64;

#[derive(Debug, Clone)]
pub struct ClientFrame {
    pub frames: u64,
    pub max_bytes: usize,
    pub first_at: f64,
    pub last_at: f64,
    pub last_bytes: usize,
    pub jpeg: Vec<u8>,
    pub on: bool,
    pub stopped_at: Option<f64>,
    pub sessionid: String,
    pub host: String,
}

pub struct FrameStore {
    clients: Mutex<IndexMap<String, ClientFrame>>,
}

impl FrameStore {
    pub fn new() -> Self {
        Self {
            clients: Mutex::new(IndexMap::new()),
        }
    }

    pub fn now() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }

    pub fn too_soon(&self, client: &str, now: f64) -> bool {
        let guard = self.clients.lock().unwrap();
        guard
            .get(client)
            .map(|c| c.on && (now - c.last_at) < MIN_INTERVAL)
            .unwrap_or(false)
    }

    pub fn add(
        &self,
        client: &str,
        sessionid: &str,
        jpeg: Vec<u8>,
        now: f64,
        host: &str,
    ) -> u64 {
        let mut guard = self.clients.lock().unwrap();
        let prev = guard.shift_remove(client);
        let len = jpeg.len();
        let entry = match prev {
            Some(mut c) => {
                c.frames += 1;
                c.max_bytes = c.max_bytes.max(len);
                c.last_at = now;
                c.last_bytes = len;
                c.jpeg = jpeg;
                c.on = true;
                if !sessionid.is_empty() {
                    c.sessionid = sessionid.to_string();
                }
                if !host.is_empty() {
                    c.host = host.to_string();
                }
                c
            }
            None => ClientFrame {
                frames: 1,
                max_bytes: len,
                first_at: now,
                last_at: now,
                last_bytes: len,
                jpeg,
                on: true,
                stopped_at: None,
                sessionid: sessionid.to_string(),
                host: host.to_string(),
            },
        };
        let frames = entry.frames;
        guard.insert(client.to_string(), entry);
        while guard.len() > MAX_CLIENTS {
            guard.shift_remove_index(0);
        }
        frames
    }

    pub fn stop(&self, client: &str, now: f64) -> Option<u64> {
        let mut guard = self.clients.lock().unwrap();
        let c = guard.get_mut(client)?;
        c.on = false;
        c.stopped_at = Some(now);
        Some(c.frames)
    }

    pub fn latest(&self, client: &str) -> Option<Vec<u8>> {
        let guard = self.clients.lock().unwrap();
        guard.get(client).map(|c| c.jpeg.clone())
    }

    pub fn stats(&self) -> Vec<Value> {
        let guard = self.clients.lock().unwrap();
        guard
            .iter()
            .map(|(k, c)| {
                let mut obj = json!({
                    "client": k,
                    "frames": c.frames,
                    "max_bytes": c.max_bytes,
                    "first_at": c.first_at,
                    "last_at": c.last_at,
                    "last_bytes": c.last_bytes,
                    "on": c.on,
                    "sessionid": c.sessionid,
                    "host": c.host,
                });
                if let Some(st) = c.stopped_at {
                    obj["stopped_at"] = json!(st);
                }
                obj
            })
            .collect()
    }
}

impl Default for FrameStore {
    fn default() -> Self {
        Self::new()
    }
}
