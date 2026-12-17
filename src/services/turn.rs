//! ICE servers for viewers outside the LAN.
//!
//! A Cloudflare tunnel carries the pages, the API and the `/offer` signalling, but not WebRTC media:
//! a viewer behind another NAT gets picture and sound only through a TURN relay. The relay is
//! Cloudflare Realtime TURN (short-lived credentials from its API, `TURN_KEY_ID` +
//! `TURN_KEY_API_TOKEN`) or a fixed TURN server (`TURN_URLS`, `TURN_USERNAME`, `TURN_CREDENTIAL`).
//! The browser gets them from `/api/live/ice`; the server's own peer connection uses them too, so
//! either side can relay. Without TURN only the STUN server is offered and LAN viewers still work.

use serde::Serialize;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const CLOUDFLARE_API: &str = "https://rtc.live.cloudflare.com";
/// Cloudflare's longest credential life is 48 h; a day is plenty for one viewing.
const CLOUDFLARE_TTL: u64 = 86_400;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl IceServer {
    fn stun(url: &str) -> Option<Self> {
        let url = url.trim();
        (!url.is_empty()).then(|| Self { urls: vec![url.to_owned()], username: None, credential: None })
    }

    /// The same server with only the URLs `keep` accepts; None when none are left.
    fn only(&self, keep: impl Fn(&str) -> bool) -> Option<Self> {
        let urls: Vec<String> = self.urls.iter().filter(|u| keep(u)).cloned().collect();
        (!urls.is_empty()).then(|| Self { urls, ..self.clone() })
    }
}

#[derive(Debug, Clone)]
pub enum IceSource {
    None,
    Cloudflare { api: String, key_id: String, token: String, ttl_secs: u64 },
    Fixed(IceServer),
}

impl IceSource {
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Self {
        let get = |name: &str| var(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        if let (Some(key_id), Some(token)) = (get("TURN_KEY_ID"), get("TURN_KEY_API_TOKEN")) {
            return Self::Cloudflare {
                api: get("TURN_API_URL").unwrap_or_else(|| CLOUDFLARE_API.into()),
                key_id,
                token,
                ttl_secs: CLOUDFLARE_TTL,
            };
        }
        if let Some(urls) = get("TURN_URLS") {
            return Self::Fixed(IceServer {
                urls: urls.split(',').map(str::trim).filter(|u| !u.is_empty()).map(str::to_owned).collect(),
                username: get("TURN_USERNAME"),
                credential: get("TURN_CREDENTIAL"),
            });
        }
        Self::None
    }
}

pub struct IceConfig {
    source: IceSource,
    stun: Option<IceServer>,
    issued: Mutex<Option<(Vec<IceServer>, Instant)>>, // Cloudflare's servers and when to renew them
}

impl IceConfig {
    pub fn new(source: IceSource, stun: String) -> Self {
        Self { source, stun: IceServer::stun(&stun), issued: Mutex::new(None) }
    }

    /// What the viewer's browser is given: every relay it can try, TCP/TLS 443 included for networks
    /// that block UDP. Cloudflare's port 53 endpoints are left out: browsers refuse that port and the
    /// candidate only costs ICE time.
    pub async fn browser(&self) -> Vec<IceServer> {
        self.servers().await.iter().filter_map(|s| s.only(|u| !port_53(u))).collect()
    }

    /// What the server's own peer connection uses: STUN and TURN over UDP (webrtc-rs relays over UDP).
    pub async fn server(&self) -> Vec<IceServer> {
        self.servers()
            .await
            .iter()
            .filter_map(|s| s.only(|u| !port_53(u) && !u.starts_with("turns:") && !u.contains("transport=tcp")))
            .collect()
    }

    async fn servers(&self) -> Vec<IceServer> {
        let relays = match &self.source {
            IceSource::None => Vec::new(),
            IceSource::Fixed(server) => vec![server.clone()],
            IceSource::Cloudflare { api, key_id, token, ttl_secs } => {
                let mut issued = self.issued.lock().await;
                match issued.as_ref() {
                    Some((servers, renew)) if Instant::now() < *renew => servers.clone(),
                    _ => match cloudflare_credentials(api, key_id, token, *ttl_secs).await {
                        Ok(servers) => {
                            // renewed at half their life, so a viewer never gets nearly spent ones
                            let renew = Instant::now() + Duration::from_secs(ttl_secs / 2);
                            *issued = Some((servers.clone(), renew));
                            servers
                        }
                        Err(err) => {
                            tracing::warn!("Cloudflare TURN credentials unavailable, offering STUN only: {err}");
                            Vec::new()
                        }
                    },
                }
            }
        };
        if relays.is_empty() {
            return self.stun.iter().cloned().collect();
        }
        // Cloudflare's own list starts with its STUN server; a fixed TURN server goes after ours
        let has_stun = relays.iter().any(|s| s.urls.iter().any(|u| u.starts_with("stun:")));
        let mut servers: Vec<IceServer> = if has_stun { Vec::new() } else { self.stun.iter().cloned().collect() };
        servers.extend(relays);
        servers
    }
}

fn port_53(url: &str) -> bool {
    url.split('?').next().is_some_and(|u| u.ends_with(":53"))
}

async fn cloudflare_credentials(api: &str, key_id: &str, token: &str, ttl: u64) -> Result<Vec<IceServer>, String> {
    let url = format!("{}/v1/turn/keys/{key_id}/credentials/generate-ice-servers", api.trim_end_matches('/'));
    let resp = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .header(reqwest::header::USER_AGENT, "tuqu-avatar")
        .json(&serde_json::json!({ "ttl": ttl }))
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.map_err(|e| e.without_url().to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status.as_u16(), body.to_string().chars().take(200).collect::<String>()));
    }
    let list = match &body["iceServers"] {
        serde_json::Value::Array(list) => list.clone(),
        one @ serde_json::Value::Object(_) => vec![one.clone()],
        _ => return Err(format!("no iceServers in the reply: {body}")),
    };
    Ok(list
        .iter()
        .filter_map(|s| {
            let urls: Vec<String> = match &s["urls"] {
                serde_json::Value::String(u) => vec![u.clone()],
                serde_json::Value::Array(us) => us.iter().filter_map(|u| u.as_str().map(str::to_owned)).collect(),
                _ => return None,
            };
            Some(IceServer {
                urls,
                username: s["username"].as_str().map(str::to_owned),
                credential: s["credential"].as_str().map(str::to_owned),
            })
        })
        .collect())
}
