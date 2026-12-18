//! Cloudflare API calls for 自助公网直播: check the settings page's API token and list the
//! domains (zones) it can use. Endpoints and permission names follow the Cloudflare docs
//! "Create a tunnel (API)" and the zones / token-verify API reference.

use reqwest::{Client, Method};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

pub const API_BASE: &str = "https://api.cloudflare.com/client/v4";
pub const PERM_ZONE_READ: &str = "Zone → Zone → Read";
pub const PERM_DNS_EDIT: &str = "Zone → DNS → Edit";
pub const PERM_TUNNEL_EDIT: &str = "Account → Cloudflare Tunnel → Edit";
/// Pages of zones read at most (50 a page): enough for any one person's domains.
const MAX_ZONE_PAGES: u64 = 20;

#[derive(Debug)]
pub enum CfError {
    /// 401/403: the token is not valid, or lacks a permission for this call.
    Denied(String),
    NotFound(String),
    Other(String),
}

impl CfError {
    pub fn message(&self) -> &str {
        match self {
            CfError::Denied(m) | CfError::NotFound(m) | CfError::Other(m) => m,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Zone {
    pub id: String,
    pub name: String,
    pub account_id: String,
}

pub struct Cloudflare<'a> {
    http: &'a Client,
    base: &'a str,
    token: &'a str,
}

impl<'a> Cloudflare<'a> {
    pub fn new(http: &'a Client, base: &'a str, token: &'a str) -> Self {
        Self {
            http,
            base: base.trim_end_matches('/'),
            token,
        }
    }

    /// The whole response body of a successful call.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CfError> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(self.token)
            .timeout(Duration::from_secs(20));
        if let Some(body) = body {
            req = req.json(body);
        }
        let res = req
            .send()
            .await
            .map_err(|e| CfError::Other(format!("连不上 Cloudflare：{}", e.without_url())))?;
        let status = res.status();
        let body: Value = res.json().await.unwrap_or_else(|_| json!({}));
        if status.is_success() && body["success"] != false {
            return Ok(body);
        }
        let detail = body["errors"]
            .as_array()
            .and_then(|errors| errors.first())
            .map(|e| format!("{}（{}）", e["message"].as_str().unwrap_or(""), e["code"]))
            .unwrap_or_else(|| status.to_string());
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            Err(CfError::Denied(detail))
        } else if status == reqwest::StatusCode::NOT_FOUND {
            Err(CfError::NotFound(detail))
        } else {
            Err(CfError::Other(format!(
                "Cloudflare 返回 {status}：{detail}"
            )))
        }
    }

    pub async fn verify(&self) -> Result<(), CfError> {
        let body = self.call(Method::GET, "/user/tokens/verify", None).await?;
        match body["result"]["status"].as_str() {
            Some("active") => Ok(()),
            other => Err(CfError::Denied(format!(
                "token 状态是 {}",
                other.unwrap_or("未知")
            ))),
        }
    }

    /// The active zones the token can read, in Cloudflare's order.
    pub async fn zones(&self) -> Result<Vec<Zone>, CfError> {
        let mut zones = Vec::new();
        let mut page = 1;
        loop {
            let body = self
                .call(
                    Method::GET,
                    &format!("/zones?status=active&per_page=50&page={page}"),
                    None,
                )
                .await?;
            for z in body["result"].as_array().into_iter().flatten() {
                zones.push(Zone {
                    id: z["id"].as_str().unwrap_or_default().to_string(),
                    name: z["name"].as_str().unwrap_or_default().to_string(),
                    account_id: z["account"]["id"].as_str().unwrap_or_default().to_string(),
                });
            }
            let total = body["result_info"]["total_pages"].as_u64().unwrap_or(1);
            if page >= total || page >= MAX_ZONE_PAGES {
                return Ok(zones);
            }
            page += 1;
        }
    }

    pub async fn tunnels(&self, account: &str) -> Result<Vec<Value>, CfError> {
        let body = self
            .call(
                Method::GET,
                &format!("/accounts/{account}/cfd_tunnel?is_deleted=false"),
                None,
            )
            .await?;
        Ok(body["result"].as_array().cloned().unwrap_or_default())
    }

    /// Whether this tunnel still exists (not deleted) in the account.
    pub async fn tunnel_exists(&self, account: &str, id: &str) -> Result<bool, CfError> {
        match self
            .call(
                Method::GET,
                &format!("/accounts/{account}/cfd_tunnel/{id}"),
                None,
            )
            .await
        {
            Ok(body) => Ok(body["result"]["deleted_at"].is_null()),
            Err(CfError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// A remotely-managed tunnel: (id, the token cloudflared runs with).
    pub async fn create_tunnel(
        &self,
        account: &str,
        name: &str,
    ) -> Result<(String, String), CfError> {
        let body = self
            .call(
                Method::POST,
                &format!("/accounts/{account}/cfd_tunnel"),
                Some(&json!({ "name": name, "config_src": "cloudflare" })),
            )
            .await?;
        let id = body["result"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let token = body["result"]["token"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if id.is_empty() || token.is_empty() {
            return Err(CfError::Other(
                "Cloudflare 建了隧道，但没有返回隧道 id 或 token".into(),
            ));
        }
        Ok((id, token))
    }

    /// Routes `hostname` to `service` and everything else to a 404.
    pub async fn route_tunnel(
        &self,
        account: &str,
        id: &str,
        hostname: &str,
        service: &str,
    ) -> Result<(), CfError> {
        let config = json!({ "config": { "ingress": [
            { "hostname": hostname, "service": service },
            { "service": "http_status:404" }
        ] } });
        self.call(
            Method::PUT,
            &format!("/accounts/{account}/cfd_tunnel/{id}/configurations"),
            Some(&config),
        )
        .await
        .map(|_| ())
    }

    /// The zone's records with exactly this name (Cloudflare compares names without case).
    pub async fn dns_records(&self, zone: &str, name: &str) -> Result<Vec<Value>, CfError> {
        let body = self
            .call(
                Method::GET,
                &format!("/zones/{zone}/dns_records?name.exact={name}"),
                None,
            )
            .await?;
        Ok(body["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| {
                r["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .cloned()
            .collect())
    }

    pub async fn create_cname(
        &self,
        zone: &str,
        name: &str,
        target: &str,
    ) -> Result<String, CfError> {
        let body = self
            .call(
                Method::POST,
                &format!("/zones/{zone}/dns_records"),
                Some(&json!({ "type": "CNAME", "proxied": true, "name": name, "content": target })),
            )
            .await?;
        Ok(body["result"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    pub async fn delete_dns(&self, zone: &str, id: &str) -> Result<(), CfError> {
        self.call(
            Method::DELETE,
            &format!("/zones/{zone}/dns_records/{id}"),
            None,
        )
        .await
        .map(|_| ())
    }
}

/// What the settings page shows for the token: whether it works, the domains it can use, and
/// what is wrong otherwise. DNS → Edit cannot be checked without writing a record: it shows
/// when 公网直播 starts.
pub async fn check(http: &Client, base: &str, token: &str) -> Value {
    let report = |zones: &[Zone], problems: Vec<String>| {
        json!({
            "ok": problems.is_empty(),
            "zones": zones.iter().map(|z| json!({ "id": z.id, "name": z.name })).collect::<Vec<_>>(),
            "problems": problems,
        })
    };
    if token.trim().is_empty() {
        return report(&[], vec!["还没有填 Cloudflare API token".into()]);
    }
    let cf = Cloudflare::new(http, base, token);
    match cf.verify().await {
        Ok(()) => {}
        Err(CfError::Denied(m)) => {
            return report(
                &[],
                vec![format!(
                    "这个 token 无效、已停用或已过期：{m}。请按说明文档重新创建"
                )],
            );
        }
        Err(e) => return report(&[], vec![e.message().to_string()]),
    }
    let zones = match cf.zones().await {
        Ok(zones) => zones,
        Err(CfError::Denied(_)) => {
            return report(
                &[],
                vec![format!("token 缺少 {PERM_ZONE_READ} 权限，列不出你的域名")],
            );
        }
        Err(e) => return report(&[], vec![e.message().to_string()]),
    };
    if zones.is_empty() {
        return report(
            &zones,
            vec![
                "这个 token 没有可用的域名：创建 token 时在「Zone Resources」里选上你的域名".into(),
            ],
        );
    }
    let mut problems = Vec::new();
    let accounts: BTreeSet<&str> = zones.iter().map(|z| z.account_id.as_str()).collect();
    for account in accounts {
        match cf.tunnels(account).await {
            Ok(_) => {}
            Err(CfError::Denied(_)) => {
                problems.push(format!("token 缺少 {PERM_TUNNEL_EDIT} 权限，建不了隧道"));
                break;
            }
            Err(e) => {
                problems.push(e.message().to_string());
                break;
            }
        }
    }
    report(&zones, problems)
}
