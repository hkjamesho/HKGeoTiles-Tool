//! Temporarily blocks addresses that keep probing for secret or admin files.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Failed probes before an address is blocked.
const LIMIT: u32 = 3;
/// Failed probes must occur within this period to count toward the limit.
const PROBE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// How long an address remains blocked after reaching the limit.
const BLOCK_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_TRACKED: usize = 8192;
const MAX_EVENTS: usize = 100;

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
    first_probe: Instant,
    blocked_until: Option<Instant>,
}

#[derive(Default)]
pub struct Blocker {
    records: Mutex<HashMap<IpAddr, Record>>,
    events: Mutex<VecDeque<ProbeEvent>>,
}

#[derive(Clone, Serialize)]
pub struct ProbeEvent {
    pub ip: String,
    pub path: String,
    pub status: u16,
    pub timestamp: i64,
    pub blocked: bool,
}

impl Blocker {
    fn blocked(&self, ip: IpAddr, now: Instant) -> bool {
        self.records
            .lock()
            .get(&ip)
            .and_then(|record| record.blocked_until)
            .is_some_and(|until| until > now)
    }

    pub(crate) fn record(&self, ip: IpAddr, path: &str, status: u16, now: Instant) {
        let blocked = {
            let mut records = self.records.lock();
            records.retain(|_, record| {
                record.blocked_until.is_some_and(|until| until > now)
                    || record.blocked_until.is_none()
                        && now.duration_since(record.first_probe) < PROBE_WINDOW
            });
            if records.len() >= MAX_TRACKED && !records.contains_key(&ip) {
                let oldest = records
                    .iter()
                    .filter(|(_, record)| record.blocked_until.is_none())
                    .min_by_key(|(_, record)| record.first_probe)
                    .map(|(ip, _)| *ip);
                let Some(oldest) = oldest else {
                    return;
                };
                records.remove(&oldest);
            }
            record_probe(&mut records, ip, now)
        };
        let event = ProbeEvent {
            ip: ip.to_string(),
            path: path.chars().take(200).collect(),
            status,
            timestamp: chrono::Utc::now().timestamp(),
            blocked,
        };
        if blocked {
            // The block runs a full window from the probe that triggered it.
            eprintln!(
                "blocked {ip} for 24h after failed scanner probe {:?} (HTTP {status})",
                event.path
            );
        }
        let mut events = self.events.lock();
        if events.len() == MAX_EVENTS {
            events.pop_front();
        }
        events.push_back(event);
    }

    pub fn recent_events(&self) -> Vec<ProbeEvent> {
        self.events.lock().iter().rev().cloned().collect()
    }
}

fn record_probe(records: &mut HashMap<IpAddr, Record>, ip: IpAddr, now: Instant) -> bool {
    let record = records.entry(ip).or_insert(Record {
        probes: 0,
        first_probe: now,
        blocked_until: None,
    });
    if record.blocked_until.is_some_and(|until| until > now) {
        return false;
    }
    if record.blocked_until.is_some() || now.duration_since(record.first_probe) >= PROBE_WINDOW {
        *record = Record {
            probes: 0,
            first_probe: now,
            blocked_until: None,
        };
    }
    record.probes = record.probes.saturating_add(1);
    if record.probes >= LIMIT {
        record.blocked_until = Some(now + BLOCK_WINDOW);
        true
    } else {
        false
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

pub async fn layer(State(blocker): State<Arc<Blocker>>, mut req: Request, next: Next) -> Response {
    req.extensions_mut().insert(blocker.clone());
    let Some(ip) = client_ip(req.headers()) else {
        return next.run(req).await;
    };
    if blocker.blocked(ip, Instant::now()) {
        return (StatusCode::FORBIDDEN, "blocked").into_response();
    }
    let path = req.uri().path().to_string();
    let probe = is_probe(&path);
    let response = next.run(req).await;
    // Only failures count, so a real file or tile never adds to the total.
    if probe && response.status().is_client_error() {
        blocker.record(ip, &path, response.status().as_u16(), Instant::now());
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
    fn blocks_after_repeated_probes_then_expires() {
        let blocker = Blocker::default();
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let start = Instant::now();
        blocker.record(ip, "/.env", 404, start);
        blocker.record(ip, "/.git/config", 404, start + Duration::from_secs(1));
        assert!(!blocker.blocked(ip, start + Duration::from_secs(2)));
        blocker.record(ip, "/wp-login.php", 404, start + Duration::from_secs(2));
        assert!(blocker.blocked(ip, start + Duration::from_secs(3)));
        assert!(!blocker.blocked(ip, start + Duration::from_secs(3) + BLOCK_WINDOW));
        let events = blocker.recent_events();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].ip, ip.to_string());
        assert_eq!(events[0].path, "/wp-login.php");
        assert_eq!(events[0].status, 404);
        assert!(events[0].blocked);
    }

    #[test]
    fn spaced_probes_do_not_reach_the_limit() {
        let blocker = Blocker::default();
        let ip: IpAddr = "203.0.113.8".parse().unwrap();
        let start = Instant::now();
        blocker.record(ip, "/.env", 404, start);
        blocker.record(ip, "/.git/config", 404, start + PROBE_WINDOW);
        blocker.record(
            ip,
            "/wp-login.php",
            404,
            start + PROBE_WINDOW + Duration::from_secs(1),
        );
        assert!(!blocker.blocked(ip, start + PROBE_WINDOW + Duration::from_secs(2)));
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
