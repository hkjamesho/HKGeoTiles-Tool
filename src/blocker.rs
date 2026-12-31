//! Temporarily blocks addresses that keep probing for secret or admin files.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Failed probes after which an address is blocked.
const LIMIT: u32 = 10;
/// How long probes are counted, and how long a block lasts.
const WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_TRACKED: usize = 8192;

/// A proxy address is shared by many visitors, so it must never be blocked itself.
const CLOUDFLARE: &[&str] = &[
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "108.162.192.0/18",
    "131.0.72.0/22",
    "141.101.64.0/18",
    "162.158.0.0/15",
    "172.64.0.0/13",
    "173.245.48.0/20",
    "188.114.96.0/20",
    "190.93.240.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "2400:cb00::/32",
    "2405:8100::/32",
    "2405:b500::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

struct Record {
    probes: u32,
    since: Instant,
}

#[derive(Default)]
pub struct Blocker(Mutex<HashMap<IpAddr, Record>>);

impl Blocker {
    fn blocked(&self, ip: IpAddr, now: Instant) -> bool {
        self.0
            .lock()
            .get(&ip)
            .is_some_and(|r| r.probes >= LIMIT && now.duration_since(r.since) < WINDOW)
    }

    fn record(&self, ip: IpAddr, now: Instant) {
        let mut records = self.0.lock();
        if records.len() >= MAX_TRACKED && !records.contains_key(&ip) {
            records.retain(|_, r| now.duration_since(r.since) < WINDOW);
            if records.len() >= MAX_TRACKED {
                records.retain(|_, r| r.probes >= LIMIT);
            }
            if records.len() >= MAX_TRACKED {
                return;
            }
        }
        let record = records.entry(ip).or_insert(Record {
            probes: 0,
            since: now,
        });
        if now.duration_since(record.since) >= WINDOW {
            *record = Record {
                probes: 0,
                since: now,
            };
        }
        record.probes += 1;
        if record.probes == LIMIT {
            // The block runs a full window from the probe that triggered it.
            record.since = now;
            eprintln!("blocked {ip} for 24h after {LIMIT} probes");
        }
    }
}

fn is_probe(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.ends_with(".php")
        || path.split('/').any(|part| {
            [".env", ".git", ".aws", "wp-"]
                .iter()
                .any(|prefix| part.starts_with(prefix))
                || matches!(part, "phpmyadmin" | "cgi-bin" | "actuator" | "boaform")
        })
}

fn in_range(ip: IpAddr, range: &str) -> bool {
    let Some((base, bits)) = range.split_once('/') else {
        return false;
    };
    let (Ok(base), Ok(bits)) = (base.parse::<IpAddr>(), bits.parse::<u32>()) else {
        return false;
    };
    match (ip, base) {
        (IpAddr::V4(ip), IpAddr::V4(base)) => (u32::from(ip) ^ u32::from(base)) >> (32 - bits) == 0,
        (IpAddr::V6(ip), IpAddr::V6(base)) => {
            (u128::from(ip) ^ u128::from(base)) >> (128 - bits) == 0
        }
        _ => false,
    }
}

/// The visitor's address as reported by Railway's edge (`x-real-ip`), or by
/// Cloudflare when the request came through it. `None` is never blocked.
pub(crate) fn client_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let parse = |name: &str| -> Option<IpAddr> { headers.get(name)?.to_str().ok()?.parse().ok() };
    let peer = parse("x-real-ip")?;
    if CLOUDFLARE.iter().any(|range| in_range(peer, range)) {
        parse("cf-connecting-ip")
    } else {
        Some(peer)
    }
}

pub async fn layer(State(blocker): State<Arc<Blocker>>, req: Request, next: Next) -> Response {
    let Some(ip) = client_ip(req.headers()) else {
        return next.run(req).await;
    };
    if blocker.blocked(ip, Instant::now()) {
        return (StatusCode::FORBIDDEN, "blocked").into_response();
    }
    let probe = is_probe(req.uri().path());
    let response = next.run(req).await;
    // Only failures count, so a real file or tile never adds to the total.
    if probe && response.status().is_client_error() {
        blocker.record(ip, Instant::now());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| (k.parse().unwrap(), HeaderValue::from_static(v)))
            .collect()
    }

    #[test]
    fn blocks_on_the_tenth_probe_then_expires() {
        let blocker = Blocker::default();
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let start = Instant::now();
        for _ in 0..LIMIT - 1 {
            blocker.record(ip, start);
        }
        assert!(!blocker.blocked(ip, start));
        blocker.record(ip, start);
        assert!(blocker.blocked(ip, start));
        assert!(!blocker.blocked(ip, start + WINDOW));
    }

    #[test]
    fn only_probe_paths_match() {
        for path in ["/.env", "/api/v1/.env.bak", "/.git/config", "/wp-login.php"] {
            assert!(is_probe(path), "{path}");
        }
        for path in [
            "/",
            "/ui/vendor/maplibre-gl.js",
            "/tiles/abc/1/2/3",
            "/wmts",
        ] {
            assert!(!is_probe(path), "{path}");
        }
    }

    #[test]
    fn a_cloudflare_address_is_never_the_client() {
        let via = headers(&[
            ("x-real-ip", "172.70.83.71"),
            ("cf-connecting-ip", "203.0.113.7"),
        ]);
        assert_eq!(client_ip(&via), "203.0.113.7".parse().ok());
        assert_eq!(client_ip(&headers(&[("x-real-ip", "104.22.1.1")])), None);
        let direct = headers(&[
            ("x-real-ip", "198.51.100.1"),
            ("cf-connecting-ip", "203.0.113.7"),
        ]);
        assert_eq!(client_ip(&direct), "198.51.100.1".parse().ok());
    }
}
