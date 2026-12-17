//! Checks for requests that must come from this machine or the LAN. The router allows any CORS
//! origin, so routes that act on the operator's behalf check the headers themselves.
use axum::http::{HeaderMap, header};

fn host(headers: &HeaderMap) -> &str {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Addressed as localhost or a loopback/private IPv4 address, and not relayed by a proxy or tunnel.
pub(super) fn local_direct(headers: &HeaderMap) -> bool {
    let local = host(headers)
        .parse::<axum::http::uri::Authority>()
        .is_ok_and(|a| {
            a.host() == "localhost"
                || a.host()
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_private() || ip.is_loopback())
        });
    local
        && !["cf-connecting-ip", "x-forwarded-for", "forwarded"]
            .iter()
            .any(|k| headers.contains_key(*k))
}

fn same_host(url: &str, host: &str) -> bool {
    [format!("http://{host}"), format!("https://{host}")]
        .iter()
        .any(|o| url == o || url.starts_with(&format!("{o}/")))
}

/// Linked from a page of this server (the Referer is one of its pages).
pub(super) fn from_own_page(headers: &HeaderMap) -> bool {
    headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|r| same_host(r, host(headers)))
}

/// Not sent by a page of another site: programs send no Origin, browsers send this server's.
pub(super) fn not_cross_site(headers: &HeaderMap) -> bool {
    match headers.get(header::ORIGIN) {
        None => true,
        Some(origin) => origin.to_str().is_ok_and(|o| same_host(o, host(headers))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        map
    }

    #[test]
    fn local_hosts_pass_and_public_or_proxied_ones_do_not() {
        for host in [
            "127.0.0.1:18230",
            "localhost:18230",
            "192.168.1.21:18230",
            "10.0.0.2",
        ] {
            assert!(local_direct(&headers(&[("host", host)])), "{host}");
        }
        for host in ["avatar.example.com", "8.8.8.8:18230", ""] {
            assert!(!local_direct(&headers(&[("host", host)])), "{host}");
        }
        let proxied = headers(&[("host", "127.0.0.1:18230"), ("x-forwarded-for", "1.2.3.4")]);
        assert!(!local_direct(&proxied));
    }

    #[test]
    fn origin_and_referer_must_name_this_server() {
        let host = ("host", "127.0.0.1:18230");
        assert!(not_cross_site(&headers(&[host])));
        assert!(not_cross_site(&headers(&[
            host,
            ("origin", "http://127.0.0.1:18230")
        ])));
        assert!(!not_cross_site(&headers(&[
            host,
            ("origin", "https://evil.example")
        ])));
        assert!(!not_cross_site(&headers(&[
            host,
            ("origin", "http://127.0.0.1:18230.evil.example")
        ])));
        assert!(!not_cross_site(&headers(&[host, ("origin", "null")])));
        assert!(from_own_page(&headers(&[
            host,
            ("referer", "http://127.0.0.1:18230/console.html")
        ])));
        assert!(!from_own_page(&headers(&[
            host,
            ("referer", "http://127.0.0.1:18230.evil.example/")
        ])));
        assert!(!from_own_page(&headers(&[host])));
    }
}
