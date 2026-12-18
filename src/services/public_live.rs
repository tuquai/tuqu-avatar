//! 自助公网直播: puts the rehearsal room's public entrance (services/rehearsal/public.mjs,
//! 127.0.0.1:18256) on a name under one of the owner's Cloudflare domains, through a
//! remotely-managed Cloudflare Tunnel run by cloudflared.
//!
//! It never outlives this service: nothing is resumed at startup (a cloudflared left over from a
//! crash is stopped), and it closes itself once OBS has stopped pushing for a while.

use crate::services::cloudflare::{
    CfError, Cloudflare, PERM_DNS_EDIT, PERM_TUNNEL_EDIT, PERM_ZONE_READ,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

/// Where the tunnel sends viewers: the room's loopback-only public entrance.
pub const PUBLIC_ENTRANCE: &str = "http://127.0.0.1:18256";
/// How long start waits for cloudflared's first connection before answering "connecting".
const CONNECT_WAIT: Duration = Duration::from_secs(20);
const LOG_LINES: usize = 40;

/// What is kept in data/tunnel.json (0600: it holds the tunnel's token), so the next start
/// reuses the tunnel and cleans up the old name's record.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    account: String,
    #[serde(default)]
    tunnel_id: String,
    #[serde(default)]
    tunnel_token: String,
    #[serde(default)]
    zone_id: String,
    #[serde(default)]
    record_id: String,
    #[serde(default)]
    hostname: String,
    /// cloudflared while it runs; one left from a crash is stopped at the next startup.
    #[serde(default)]
    pid: Option<u32>,
}

struct Running {
    child: Child,
    hostname: String,
    url: String,
    connected: Arc<AtomicBool>,
}

#[derive(Default)]
struct Inner {
    run: Option<Running>,
    generation: u64,
    last_error: Option<String>,
}

pub struct PublicLive {
    file: PathBuf,
    inner: Mutex<Inner>,
    log: Arc<StdMutex<VecDeque<String>>>,
}

/// One start: what it needs from settings, config and the rehearsal room.
pub struct Launch<'a> {
    pub http: &'a reqwest::Client,
    pub api: &'a str,
    pub token: &'a str,
    pub cloudflared: &'a str,
    pub zone_id: &'a str,
    pub sub: &'a str,
    /// the room's id: viewers open /r/<room>/
    pub room: &'a str,
    /// the room's /health, polled to close after OBS stops
    pub health: String,
    pub idle: Duration,
}

/// A name the owner may type in front of their domain: one DNS label.
pub fn valid_sub(sub: &str) -> bool {
    let b = sub.as_bytes();
    (1..=63).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// Whether the cloudflared program can be found (a path, or a name on PATH).
pub fn cloudflared_installed(bin: &str) -> bool {
    if bin.contains('/') {
        return std::path::Path::new(bin).is_file();
    }
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|dir| dir.join(bin).is_file()))
        .unwrap_or(false)
}

fn denied(perm: &str) -> impl Fn(CfError) -> String + '_ {
    move |e| match e {
        CfError::Denied(m) => {
            format!("Cloudflare 拒绝了：token 缺少 {perm} 权限（{m}）。请按说明文档检查 token")
        }
        other => other.message().to_string(),
    }
}

fn human(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{} 分钟", s / 60)
    } else {
        format!("{s} 秒")
    }
}

impl PublicLive {
    /// Stops a cloudflared left running by a previous run of this service.
    pub fn new(file: PathBuf) -> Self {
        let live = Self {
            file,
            inner: Mutex::default(),
            log: Arc::default(),
        };
        let mut saved = live.load();
        if let Some(pid) = saved.pid.take() {
            let ours = std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|c| String::from_utf8_lossy(&c).contains("cloudflared"));
            if ours {
                tracing::info!(
                    "stopping the cloudflared (pid {pid}) left by the last run: 公网直播 is not resumed"
                );
                let _ = std::process::Command::new("kill")
                    .arg(pid.to_string())
                    .status();
            }
            let _ = live.save(&saved);
        }
        live
    }

    fn load(&self) -> Saved {
        std::fs::read_to_string(&self.file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, saved: &Saved) -> Result<(), String> {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("保存隧道信息失败：{e}"))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.file)
            .map_err(|e| format!("保存隧道信息失败：{e}"))?;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        f.write_all(
            serde_json::to_string_pretty(saved)
                .unwrap_or_default()
                .as_bytes(),
        )
        .map_err(|e| format!("保存隧道信息失败：{e}"))
    }

    fn log_tail(&self, n: usize) -> Vec<String> {
        let log = self.log.lock().unwrap();
        log.iter()
            .skip(log.len().saturating_sub(n))
            .cloned()
            .collect()
    }

    pub async fn status(&self) -> Value {
        let inner = self.inner.lock().await;
        let run = inner.run.as_ref();
        json!({
            "running": run.is_some(),
            "connected": run.is_some_and(|r| r.connected.load(Ordering::Relaxed)),
            "hostname": run.map(|r| r.hostname.clone()),
            "url": run.map(|r| r.url.clone()),
            "last_error": inner.last_error,
            "log": self.log_tail(5),
        })
    }

    pub async fn stop(&self) -> Value {
        {
            let mut inner = self.inner.lock().await;
            self.stop_locked(&mut inner, None).await;
        }
        self.status().await
    }

    async fn stop_locked(&self, inner: &mut Inner, reason: Option<String>) {
        inner.generation += 1;
        inner.last_error = reason;
        if let Some(mut run) = inner.run.take() {
            let _ = run.child.kill().await;
            let mut saved = self.load();
            saved.pid = None;
            let _ = self.save(&saved);
        }
    }

    pub async fn start(self: &Arc<Self>, l: Launch<'_>) -> Result<Value, String> {
        let mut inner = self.inner.lock().await;
        self.stop_locked(&mut inner, None).await;
        let cf = Cloudflare::new(l.http, l.api, l.token);

        let zones = cf.zones().await.map_err(denied(PERM_ZONE_READ))?;
        let zone = zones
            .into_iter()
            .find(|z| z.id == l.zone_id)
            .ok_or("这个 token 用不了所选的域名：在设置页点「检查 token」看看它能用哪些")?;
        let hostname = format!("{}.{}", l.sub, zone.name);
        let mut saved = self.load();

        // the tunnel: the one made last time if it is still there, else a new one
        let reuse = saved.account == zone.account_id
            && !saved.tunnel_id.is_empty()
            && !saved.tunnel_token.is_empty()
            && cf
                .tunnel_exists(&zone.account_id, &saved.tunnel_id)
                .await
                .map_err(denied(PERM_TUNNEL_EDIT))?;
        if !reuse {
            let name = format!(
                "tuqu-avatar-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            );
            let (id, token) = cf
                .create_tunnel(&zone.account_id, &name)
                .await
                .map_err(denied(PERM_TUNNEL_EDIT))?;
            saved = Saved {
                account: zone.account_id.clone(),
                tunnel_id: id,
                tunnel_token: token,
                ..saved
            };
            self.save(&saved)?;
        }
        cf.route_tunnel(&saved.account, &saved.tunnel_id, &hostname, PUBLIC_ENTRANCE)
            .await
            .map_err(denied(PERM_TUNNEL_EDIT))?;

        // the name: ours, free, or someone else's (never overwritten)
        let target = format!("{}.cfargotunnel.com", saved.tunnel_id);
        let records = cf
            .dns_records(&zone.id, &hostname)
            .await
            .map_err(denied(PERM_DNS_EDIT))?;
        let mine = |r: &Value| !saved.record_id.is_empty() && r["id"] == saved.record_id.as_str();
        if let Some(other) = records
            .iter()
            .find(|r| !mine(r) && r["content"] != target.as_str())
        {
            return Err(format!(
                "{hostname} 已经有一条 DNS 记录（{} → {}），可能是你在用的网站。为了不覆盖它，请换一个二级域名",
                other["type"].as_str().unwrap_or("?"),
                other["content"].as_str().unwrap_or("?"),
            ));
        }
        let mut record = records
            .iter()
            .find(|r| r["type"] == "CNAME" && r["content"] == target.as_str());
        for stale in records
            .iter()
            .filter(|r| mine(r) && r["content"] != target.as_str())
        {
            cf.delete_dns(&zone.id, stale["id"].as_str().unwrap_or_default())
                .await
                .map_err(denied(PERM_DNS_EDIT))?;
        }
        if saved.hostname != hostname && !saved.record_id.is_empty() && !saved.zone_id.is_empty() {
            // the last name now points nowhere: take it away
            match cf.delete_dns(&saved.zone_id, &saved.record_id).await {
                Ok(()) | Err(CfError::NotFound(_)) => {}
                Err(e) => tracing::warn!(
                    "removing {}'s old record failed: {}",
                    saved.hostname,
                    e.message()
                ),
            }
        }
        let record_id = match record.take() {
            Some(r) => r["id"].as_str().unwrap_or_default().to_string(),
            None => cf
                .create_cname(&zone.id, &hostname, &target)
                .await
                .map_err(denied(PERM_DNS_EDIT))?,
        };
        saved.zone_id = zone.id.clone();
        saved.record_id = record_id;
        saved.hostname = hostname.clone();
        self.save(&saved)?;

        // cloudflared: the token goes in its environment, not on a command line anyone can read
        self.log.lock().unwrap().clear();
        let mut child = Command::new(l.cloudflared)
            .args(["tunnel", "--no-autoupdate", "run"])
            .env("TUNNEL_TOKEN", &saved.tunnel_token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => format!(
                    "没有找到 cloudflared（{}）：按说明文档安装 cloudflared 后再试",
                    l.cloudflared
                ),
                _ => format!("启动 cloudflared 失败：{e}"),
            })?;
        let connected = Arc::new(AtomicBool::new(false));
        if let Some(stderr) = child.stderr.take() {
            let (log, connected) = (self.log.clone(), connected.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.contains("Registered tunnel connection") {
                        connected.store(true, Ordering::Relaxed);
                    }
                    let mut log = log.lock().unwrap();
                    log.push_back(line);
                    if log.len() > LOG_LINES {
                        log.pop_front();
                    }
                }
            });
        }
        let began = Instant::now();
        while !connected.load(Ordering::Relaxed) && began.elapsed() < CONNECT_WAIT {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "cloudflared 启动后退出了（{status}）：{}",
                    self.log_tail(3).join(" / ")
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        saved.pid = child.id();
        self.save(&saved)?;

        let url = format!("https://{hostname}/r/{}/", l.room);
        inner.run = Some(Running {
            child,
            hostname,
            url,
            connected,
        });
        let generation = inner.generation;
        drop(inner);
        tokio::spawn(
            self.clone()
                .watch(generation, l.http.clone(), l.health, l.idle),
        );
        Ok(self.status().await)
    }

    /// Closes 公网直播 when cloudflared exits or OBS has not pushed for `idle`.
    async fn watch(
        self: Arc<Self>,
        generation: u64,
        http: reqwest::Client,
        health: String,
        idle: Duration,
    ) {
        let every = (idle / 4).clamp(Duration::from_millis(200), Duration::from_secs(15));
        let mut last_live = Instant::now();
        loop {
            tokio::time::sleep(every).await;
            {
                let mut inner = self.inner.lock().await;
                if inner.generation != generation {
                    return;
                }
                let exited = match inner.run.as_mut() {
                    Some(run) => run.child.try_wait().ok().flatten(),
                    None => return,
                };
                if let Some(status) = exited {
                    let why = format!(
                        "cloudflared 退出了（{status}），公网直播已关闭：{}",
                        self.log_tail(3).join(" / ")
                    );
                    self.stop_locked(&mut inner, Some(why)).await;
                    return;
                }
            }
            let live = match http
                .get(&health)
                .timeout(Duration::from_secs(3))
                .send()
                .await
            {
                Ok(r) => r
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v["live"].as_bool())
                    .unwrap_or(false),
                Err(_) => false,
            };
            if live {
                last_live = Instant::now();
            } else if last_live.elapsed() >= idle {
                let mut inner = self.inner.lock().await;
                if inner.generation == generation {
                    let why = format!("OBS 断流超过 {}，公网直播已自动关闭", human(idle));
                    self.stop_locked(&mut inner, Some(why)).await;
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subdomain_is_one_plain_label() {
        assert!(valid_sub("live"));
        assert!(valid_sub("my-show2"));
        for bad in ["", "a.b", "-a", "a-", "Live", "直播", &"x".repeat(64)] {
            assert!(!valid_sub(bad), "{bad:?}");
        }
    }
}
