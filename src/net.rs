//! HTTPS downloads: LandsD TLS intermediate supplement, adaptive per-host pacing,
//! verified on-disk cache, safe ZIP extraction and download reports.
use crate::jobs::Ctx;
use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const HKPOST_PEM: &[u8] = include_bytes!("../assets/hkpost_ssl_ca_3-17.pem");
const HKPOST_SHA256: &str = "cb730c3a5fe958b8bdc5b363892c9f530b33f98a43ce3c2578fce096b4ae233c";
const SUPPLEMENT_HOST: &str = "open.hkmapservice.gov.hk";
pub const USER_AGENT: &str = concat!(
    "HKGeotilesTool/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/hkjamesho/HKGeoTiles-Tool)"
);

/// Wraps the WebPKI verifier and, only for the LandsD download host, appends the bundled
/// HK Post intermediate that the server omits from its chain. It is never a trust anchor.
#[derive(Debug)]
struct SupplementVerifier {
    inner: Arc<rustls::client::WebPkiServerVerifier>,
    intermediate: CertificateDer<'static>,
}

impl ServerCertVerifier for SupplementVerifier {
    fn verify_server_cert(
        &self,
        ee: &CertificateDer<'_>,
        inter: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let ServerName::DnsName(d) = name {
            if d.as_ref().eq_ignore_ascii_case(SUPPLEMENT_HOST) {
                let mut all: Vec<CertificateDer<'_>> = inter.to_vec();
                all.push(self.intermediate.clone());
                return self.inner.verify_server_cert(ee, &all, name, ocsp, now);
            }
        }
        self.inner.verify_server_cert(ee, inter, name, ocsp, now)
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(m, c, d)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(m, c, d)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

pub fn client() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| build_client().expect("HTTP client"))
}

fn build_client() -> Result<reqwest::blocking::Client> {
    #[allow(deprecated)] // ring without post-quantum KEMs avoids the aws-lc/cmake build dependency.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()?;
    let intermediate = CertificateDer::from_pem_slice(HKPOST_PEM)
        .map_err(|e| anyhow!("bundled intermediate: {e:?}"))?;
    if hex::encode(Sha256::digest(intermediate.as_ref())) != HKPOST_SHA256 {
        bail!("bundled HK Post intermediate fingerprint mismatch");
    }
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SupplementVerifier {
            inner,
            intermediate,
        }))
        .with_no_client_auth();
    Ok(reqwest::blocking::Client::builder()
        .use_preconfigured_tls(cfg)
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(20))
        .timeout(None)
        .build()?)
}

pub fn get_json(url: &str, params: &[(&str, String)]) -> Result<Value> {
    let r = client()
        .get(url)
        .query(params)
        .timeout(Duration::from_secs(120))
        .send()?
        .error_for_status()?;
    let v: Value = r.json()?;
    if let Some(e) = v.get("error") {
        bail!("ArcGIS error: {e}");
    }
    Ok(v)
}

// ----- adaptive pacing -------------------------------------------------------------------

struct GuardState {
    interval: f64,
    next: Instant,
    refusals: u32,
    open: Option<String>,
}

/// Shared pacing + refusal safety valve per host (does not bypass access controls).
pub struct Guard {
    st: Mutex<GuardState>,
}

impl Guard {
    fn new() -> Self {
        Guard {
            st: Mutex::new(GuardState {
                interval: 1.0,
                next: Instant::now(),
                refusals: 0,
                open: None,
            }),
        }
    }
    fn before(&self, ctx: &Ctx) -> Result<()> {
        loop {
            ctx.check()?;
            let wait = {
                let mut s = self.st.lock();
                if let Some(r) = &s.open {
                    bail!(Deferred(r.clone()));
                }
                let now = Instant::now();
                if s.next <= now {
                    s.next = now + Duration::from_secs_f64(s.interval);
                    return Ok(());
                }
                s.next - now
            };
            std::thread::sleep(wait.min(Duration::from_millis(250)));
        }
    }
    fn slow(&self, retry_after: Option<f64>) -> bool {
        let mut s = self.st.lock();
        s.interval = (s.interval * 2.0).clamp(1.0, 30.0);
        if retry_after.is_some_and(|d| d > 120.0) {
            s.open = Some("伺服器要求等待超過 120 秒".into());
            return true;
        }
        let d = s.interval.max(retry_after.unwrap_or(0.0));
        s.next = s.next.max(Instant::now() + Duration::from_secs_f64(d));
        false
    }
    fn refused(&self) -> bool {
        let mut s = self.st.lock();
        s.refusals += 1;
        if s.refusals >= 3 && s.open.is_none() {
            s.open = Some("伺服器收到三次 HTTP 403 且期間沒有成功下載".into());
            return true;
        }
        false
    }
    fn succeeded(&self) {
        let mut s = self.st.lock();
        if s.open.is_none() {
            s.refusals = 0;
            s.interval = (s.interval / 2.0).max(1.0);
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}；本次未發送此下載請求，請稍後查閱報告再重試")]
pub struct Deferred(String);

#[derive(Default)]
pub struct Guards {
    hosts: Mutex<HashMap<String, Arc<Guard>>>,
}

impl Guards {
    pub fn for_url(&self, url: &str) -> Result<Arc<Guard>> {
        let u = url::Url::parse(url)?;
        if u.scheme() != "https" || u.host_str().is_none() {
            bail!("官方下載必須是有效的 HTTPS 網址");
        }
        let key = format!(
            "{}:{}",
            u.host_str().unwrap().to_lowercase(),
            u.port_or_known_default().unwrap_or(443)
        );
        Ok(self
            .hosts
            .lock()
            .entry(key)
            .or_insert_with(|| Arc::new(Guard::new()))
            .clone())
    }
}

fn retry_after(h: &reqwest::header::HeaderMap) -> Option<f64> {
    let v = h
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .to_string();
    if let Ok(n) = v.parse::<f64>() {
        return Some(n);
    }
    let t = chrono::DateTime::parse_from_rfc2822(&v).ok()?;
    Some((t.timestamp() - chrono::Utc::now().timestamp()).max(0) as f64)
}

fn is_tiff(b: &[u8]) -> bool {
    b.len() >= 4 && matches!(&b[..4], b"II*\0" | b"MM\0*" | b"II+\0" | b"MM\0+")
}
fn is_zip(b: &[u8]) -> bool {
    b.starts_with(b"PK\x03\x04") || b.starts_with(b"PK\x05\x06") || b.starts_with(b"PK\x07\x08")
}

/// Download `url` to `tmp` (3 attempts, adaptive pacing, HTML error-page detection).
pub fn fetch_file(url: &str, tmp: &Path, label: &str, ctx: &Ctx, guard: &Guard) -> Result<()> {
    fetch_file_with_client(client(), url, tmp, label, ctx, guard)
}

pub fn fetch_file_with_client(
    http: &reqwest::blocking::Client,
    url: &str,
    tmp: &Path,
    label: &str,
    ctx: &Ctx,
    guard: &Guard,
) -> Result<()> {
    fetch_file_inner(http, url, tmp, label, ctx, guard, false)
}

/// Authorized CEDD batches are always ZIP, never bare TIFF or HTML responses.
pub fn fetch_zip_with_client(
    http: &reqwest::blocking::Client,
    url: &str,
    tmp: &Path,
    label: &str,
    ctx: &Ctx,
    guard: &Guard,
) -> Result<()> {
    fetch_file_inner(http, url, tmp, label, ctx, guard, true)
}

fn fetch_file_inner(
    http: &reqwest::blocking::Client,
    url: &str,
    tmp: &Path,
    label: &str,
    ctx: &Ctx,
    guard: &Guard,
    zip_only: bool,
) -> Result<()> {
    let mut last: Option<anyhow::Error> = None;
    for attempt in 1..=3u32 {
        ctx.check()?;
        if let Err(e) = guard.before(ctx) {
            return Err(last.unwrap_or(e));
        }
        let res: Result<()> = (|| {
            let mut r = http
                .get(url)
                .send()
                .map_err(|e| anyhow!(Transient(format!("{e}"))))?;
            let status = r.status();
            if !status.is_success() {
                let ra = retry_after(r.headers());
                return Err(anyhow!(HttpStatus(status.as_u16(), ra)));
            }
            let total = r.content_length();
            let mut f = std::fs::File::create(tmp)?;
            let mut buf = vec![0u8; 1 << 20];
            let (mut count, mut tick) = (0u64, Instant::now());
            loop {
                ctx.check()?;
                let n = r
                    .read(&mut buf)
                    .map_err(|e| anyhow!(Transient(format!("{e}"))))?;
                if n == 0 {
                    break;
                }
                f.write_all(&buf[..n])?;
                count += n as u64;
                if tick.elapsed() >= Duration::from_secs(5) {
                    ctx.log(&format!(
                        "下載中 {label}：{count} bytes{}",
                        total.map(|t| format!(" / {t}")).unwrap_or_default()
                    ));
                    tick = Instant::now();
                }
            }
            f.sync_all()?;
            if total.is_some_and(|t| t != count) {
                return Err(anyhow!(Transient("下載大小不完整".into())));
            }
            let mut head = vec![0u8; 16384];
            let n = std::fs::File::open(tmp)?.read(&mut head)?;
            let head = &head[..n];
            if zip_only && !is_zip(head) {
                bail!("{label}：CEDD 回傳內容不是 ZIP，可能授權已過期或批次無效");
            }
            if !is_tiff(head) && !is_zip(head) {
                let text = String::from_utf8_lossy(head)
                    .trim_start_matches('\u{feff}')
                    .trim_start()
                    .to_lowercase();
                if text.starts_with("<!doctype html") || text.starts_with("<html") {
                    if text.contains("maintenance") || text.contains("維護") {
                        bail!(
                            "{label}：下載伺服器回傳維護頁面（HTTP {status}），不是地圖檔案；請待服務恢復後重試"
                        );
                    }
                    bail!("{label}：下載伺服器回傳 HTML 頁面（HTTP {status}），不是 ZIP 或 TIFF");
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                guard.succeeded();
                return Ok(());
            }
            Err(e) => {
                let _ = std::fs::remove_file(tmp);
                if e.is::<crate::jobs::Stopped>() {
                    return Err(e);
                }
                let (status, ra) = match e.downcast_ref::<HttpStatus>() {
                    Some(HttpStatus(s, ra)) => (Some(*s), *ra),
                    None if e.is::<Transient>() => (None, None),
                    None => return Err(e),
                };
                let ra = if matches!(status, Some(429 | 503)) {
                    ra
                } else {
                    None
                };
                if guard.slow(ra) {
                    ctx.log("伺服器要求長時間等待；本次暫停新的下載請求，不會提早重試。");
                    return Err(e);
                }
                if status == Some(403) {
                    let opened = guard.refused();
                    ctx.log(&format!("伺服器拒絕 {label}（HTTP 403）"));
                    if opened || attempt >= 2 {
                        return Err(e);
                    }
                    last = Some(e);
                    continue;
                }
                if attempt == 3 {
                    return Err(e);
                }
                let delay = (2f64.powi(attempt as i32)).min(8.0).max(ra.unwrap_or(0.0));
                ctx.log(&format!(
                    "下載失敗（{attempt}/3：{e}），{delay} 秒後重試：{label}"
                ));
                let until = Instant::now() + Duration::from_secs_f64(delay);
                while Instant::now() < until {
                    ctx.check()?;
                    std::thread::sleep(Duration::from_millis(200));
                }
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("download failed")))
}

#[derive(Debug, thiserror::Error)]
#[error("HTTP {0}")]
struct HttpStatus(u16, Option<f64>);
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Transient(String);

/// Extract TIFF + georeferencing sidecars from a ZIP (or copy a bare TIFF) into `dest`.
pub fn extract(raw: &Path, dest: &Path) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dest)?;
    let mut head = [0u8; 4];
    std::fs::File::open(raw)?.read_exact(&mut head).ok();
    if is_zip(&head) {
        let mut z = zip::ZipArchive::new(std::fs::File::open(raw)?)?;
        let (mut names, mut size) = (std::collections::HashSet::new(), 0u64);
        for i in 0..z.len() {
            let mut f = z.by_index(i)?;
            if f.is_dir() {
                continue;
            }
            let name = f
                .name()
                .replace('\\', "/")
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_string();
            let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
            if name.is_empty()
                || name.starts_with('.')
                || !["tif", "tiff", "tfw", "wld", "prj", "xml"].contains(&ext.as_str())
            {
                continue;
            }
            if !names.insert(name.clone()) {
                bail!("壓縮檔內檔名重複：{name}");
            }
            size += f.size();
            if size > 10 * 1024 * 1024 * 1024 {
                bail!("單幅解壓超過 10GB 安全上限");
            }
            let mut out = std::fs::File::create(dest.join(&name))?;
            std::io::copy(&mut f, &mut out)?;
        }
    } else if is_tiff(&head) {
        std::fs::copy(raw, dest.join("image.tif"))?;
    } else {
        bail!("下載內容不是 ZIP 或 TIFF，可能是錯誤頁");
    }
    let mut tifs: Vec<PathBuf> = std::fs::read_dir(dest)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("tiff"))
        })
        .collect();
    tifs.sort();
    if tifs.is_empty() {
        bail!("下載沒有 TIFF");
    }
    Ok(tifs)
}

/// Extract a CEDD combined archive into the same per-sheet staging layout used
/// by individual downloads. Unknown sheets and missing selected sheets are fatal.
pub fn extract_lidar_batch(
    raw: &Path,
    selected: &[Item],
    state: &Path,
) -> Result<HashMap<String, Vec<PathBuf>>> {
    let wanted: HashMap<&str, &Item> = selected.iter().map(|i| (i.sheet.as_str(), i)).collect();
    let mut z = zip::ZipArchive::new(std::fs::File::open(raw)?)?;
    let mut names = std::collections::HashSet::new();
    let mut total = 0u64;
    for i in 0..z.len() {
        let mut input = z.by_index(i)?;
        if input.is_dir() {
            continue;
        }
        let path = input.name().replace('\\', "/");
        let name = path.rsplit('/').next().unwrap_or("").to_string();
        let stem = name
            .rsplit_once('.')
            .map(|x| x.0)
            .unwrap_or("")
            .to_uppercase();
        let Some(item) = wanted.get(stem.as_str()) else {
            continue;
        };
        let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
        if name.is_empty()
            || name.starts_with('.')
            || !["tif", "tiff", "tfw", "wld", "prj", "xml"].contains(&ext.as_str())
        {
            continue;
        }
        let key = format!("{}:{name}", item.sheet);
        if !names.insert(key) {
            bail!("CEDD 合併 ZIP 內圖幅檔名重複：{name}");
        }
        total = total.saturating_add(input.size());
        if total > 30 * 1024 * 1024 * 1024 {
            bail!("CEDD 合併 ZIP 解壓超過 30GB 安全上限");
        }
        let dest = state.join(&item.sheet).join("extract.partial");
        std::fs::create_dir_all(&dest)?;
        let mut out = std::fs::File::create(dest.join(&name))?;
        std::io::copy(&mut input, &mut out)?;
    }
    let mut out = HashMap::new();
    for item in selected {
        let stage = state.join(&item.sheet).join("extract.partial");
        let mut tifs: Vec<PathBuf> = std::fs::read_dir(&stage)
            .with_context(|| format!("CEDD 合併 ZIP 缺少已選圖幅：{}", item.sheet))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|e| {
                    e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("tiff")
                })
            })
            .collect();
        tifs.sort();
        if tifs.is_empty() {
            bail!("CEDD 合併 ZIP 內 {} 沒有 GeoTIFF", item.sheet);
        }
        out.insert(item.sheet.clone(), tifs);
    }
    Ok(out)
}

pub fn sha256_file(p: &Path, ctx: &Ctx) -> Result<String> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        ctx.check()?;
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

#[derive(Serialize, Deserialize)]
struct Marker {
    url: String,
    raw_name: String,
    raw_size: u64,
    tiffs: Vec<String>,
    sizes: HashMap<String, u64>,
    sha256: Value,
}

fn cache_hashes(raw: &Path, dest: &Path, ctx: &Ctx) -> Result<Value> {
    let mut files = serde_json::Map::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dest)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    entries.sort();
    for p in entries {
        files.insert(
            p.file_name().unwrap().to_string_lossy().into(),
            sha256_file(&p, ctx)?.into(),
        );
    }
    Ok(json!({"raw": sha256_file(raw, ctx)?, "files": files}))
}

pub fn safe_sheet(s: &str) -> Result<()> {
    if s.is_empty()
        || s.len() > 120
        || s.contains("..")
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.,".contains(c))
    {
        bail!("不安全的圖幅名稱：{s}");
    }
    Ok(())
}

/// Return a verified cached sheet without downloading it. No new lock is needed:
/// all LiDAR work is one background job and completed markers are immutable.
pub fn cached_lidar_sheet(
    sheet: &str,
    url: &str,
    base: &Path,
    ctx: &Ctx,
) -> Result<Option<Vec<PathBuf>>> {
    safe_sheet(sheet)?;
    let state = base.join(".state").join(sheet);
    let marker = state.join("complete.json");
    let dest = base.join("geotiff").join(sheet);
    let originals = base.join("originals");
    let Ok(m) = std::fs::read(&marker)
        .map_err(anyhow::Error::from)
        .and_then(|b| Ok(serde_json::from_slice::<Marker>(&b)?))
    else {
        return Ok(None);
    };
    let raw = originals.join(&m.raw_name);
    let paths: Vec<PathBuf> = m.tiffs.iter().map(|n| dest.join(n)).collect();
    let sizes_ok = paths.iter().all(|p| {
        std::fs::metadata(p).ok().map(|x| x.len())
            == m.sizes
                .get(&p.file_name().unwrap().to_string_lossy().to_string())
                .copied()
    });
    if m.url != url
        || std::fs::metadata(&raw).map(|x| x.len()).ok() != Some(m.raw_size)
        || !sizes_ok
    {
        return Ok(None);
    }
    ctx.log(&format!("校驗快取 SHA-256：{sheet}"));
    if m.sha256 != cache_hashes(&raw, &dest, ctx)? {
        bail!("本機快取 SHA-256 不符：{sheet}；保留檔案並停止，請核對或另用新工作資料夾");
    }
    ctx.log(&format!("使用已驗證本機快取：{sheet}（不重新下載）"));
    Ok(Some(paths))
}

/// Cached download: `{base}/.state/{sheet}/complete.json`, `originals/`, `geotiff/{sheet}/`.
pub fn download(
    sheet: &str,
    url: &str,
    base: &Path,
    ctx: &Ctx,
    guards: &Guards,
) -> Result<Vec<PathBuf>> {
    safe_sheet(sheet)?;
    if let Some(paths) = cached_lidar_sheet(sheet, url, base, ctx)? {
        return Ok(paths);
    }
    let state = base.join(".state").join(sheet);
    std::fs::create_dir_all(&state)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join(".download.lock"))?;
    fs4::fs_std::FileExt::try_lock_exclusive(&lock)
        .map_err(|_| anyhow!("此圖幅正在由另一個工作下載：{sheet}"))?;
    let marker = state.join("complete.json");
    let dest = base.join("geotiff").join(sheet);
    let originals = base.join("originals");
    std::fs::create_dir_all(&originals)?;
    let tmp = state.join("download.partial");
    ctx.log(&format!("下載 {sheet}"));
    let guard = guards.for_url(url)?;
    fetch_file(url, &tmp, sheet, ctx, &guard)?;
    let mut head = [0u8; 4];
    std::fs::File::open(&tmp)?.read_exact(&mut head).ok();
    let raw_name = format!("{sheet}.{}", if is_zip(&head) { "zip" } else { "tif" });
    let stage = state.join("extract.partial");
    let _ = std::fs::remove_dir_all(&stage);
    let paths = extract(&tmp, &stage).with_context(|| sheet.to_string())?;
    for p in &paths {
        let g = crate::geotiff::GeoTiff::open(p, true);
        match g {
            Ok(g) => ctx.log(&format!(
                "已讀取 TIFF：{}，{}×{}",
                p.file_name().unwrap().to_string_lossy(),
                g.width,
                g.height
            )),
            Err(e) => ctx.log(&format!("注意：{e:#}")),
        }
    }
    let sizes: HashMap<String, u64> = paths
        .iter()
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into(),
                std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            )
        })
        .collect();
    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(dest.parent().unwrap())?;
    std::fs::rename(&stage, &dest)?;
    let raw = originals.join(&raw_name);
    std::fs::rename(&tmp, &raw)?;
    let m = Marker {
        url: url.into(),
        raw_name,
        raw_size: std::fs::metadata(&raw)?.len(),
        tiffs: paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into())
            .collect(),
        sizes,
        sha256: cache_hashes(&raw, &dest, ctx)?,
    };
    std::fs::write(&marker, serde_json::to_vec_pretty(&m)?)?;
    Ok(m.tiffs.iter().map(|n| dest.join(n)).collect())
}

/// Cache an already extracted sheet from a combined CEDD archive. Its original
/// individual CSDI URL remains the cache key, so later runs can validate it.
pub fn import_lidar_sheet(
    sheet: &str,
    url: &str,
    base: &Path,
    stage: &Path,
    tiffs: &[PathBuf],
    batch: &Path,
    ctx: &Ctx,
) -> Result<Vec<PathBuf>> {
    safe_sheet(sheet)?;
    let state = base.join(".state").join(sheet);
    std::fs::create_dir_all(&state)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join(".download.lock"))?;
    fs4::fs_std::FileExt::try_lock_exclusive(&lock)
        .map_err(|_| anyhow!("此圖幅正在由另一個工作下載：{sheet}"))?;
    let dest = base.join("geotiff").join(sheet);
    let originals = base.join("originals");
    let marker = state.join("complete.json");
    if let Ok(m) = std::fs::read(&marker)
        .map_err(anyhow::Error::from)
        .and_then(|b| Ok(serde_json::from_slice::<Marker>(&b)?))
    {
        let raw = originals.join(&m.raw_name);
        if m.url == url && std::fs::metadata(&raw).map(|x| x.len()).ok() == Some(m.raw_size) {
            let paths: Vec<PathBuf> = m.tiffs.iter().map(|n| dest.join(n)).collect();
            if paths.iter().all(|p| {
                std::fs::metadata(p).ok().map(|x| x.len())
                    == m.sizes
                        .get(&p.file_name().unwrap().to_string_lossy().to_string())
                        .copied()
            }) {
                if m.sha256 == cache_hashes(&raw, &dest, ctx)? {
                    ctx.log(&format!("使用已驗證本機快取：{sheet}（不重新下載）"));
                    return Ok(paths);
                }
                bail!("本機快取 SHA-256 不符：{sheet}；保留檔案並停止，請核對或另用新工作資料夾");
            }
        }
    }
    for p in tiffs {
        let g = crate::geotiff::GeoTiff::open(p, true)?;
        if !g.is_elevation() {
            bail!("{sheet} 不是 Float32 高程 GeoTIFF");
        }
        ctx.log(&format!(
            "已讀取 TIFF：{}，{}×{}",
            p.file_name().unwrap().to_string_lossy(),
            g.width,
            g.height
        ));
    }
    let sizes: HashMap<String, u64> = tiffs
        .iter()
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into(),
                std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            )
        })
        .collect();
    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(dest.parent().unwrap())?;
    std::fs::rename(stage, &dest)?;
    std::fs::create_dir_all(&originals)?;
    // A small pointer avoids keeping an additional 5–8 GB archive copy per sheet.
    let raw_name = format!("{sheet}.zip-source.json");
    let raw = originals.join(&raw_name);
    let source =
        serde_json::to_vec_pretty(&json!({"batch": batch.display().to_string(), "sheet": sheet}))?;
    std::fs::write(&raw, &source)?;
    let m = Marker {
        url: url.into(),
        raw_name,
        raw_size: source.len() as u64,
        tiffs: tiffs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into())
            .collect(),
        sizes,
        sha256: cache_hashes(&raw, &dest, ctx)?,
    };
    std::fs::write(&marker, serde_json::to_vec_pretty(&m)?)?;
    Ok(m.tiffs.iter().map(|n| dest.join(n)).collect())
}

/// Something to download.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub sheet: String,
    pub url: String,
    /// Cache sub-folder relative to the group cache base (e.g. Revisions/{oid}).
    #[serde(default)]
    pub cache: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skipped {
    pub id: String,
    pub sheet: String,
    pub reason: String,
}

/// Bounded-parallel downloads. Per-item network failures are reported as skipped.
pub fn download_many(
    items: &[Item],
    base: &Path,
    workers: usize,
    ctx: &Ctx,
) -> Result<(Vec<(Item, Vec<PathBuf>)>, Vec<Skipped>)> {
    let guards = Guards::default();
    let queue = Mutex::new(
        items
            .iter()
            .cloned()
            .enumerate()
            .collect::<std::collections::VecDeque<_>>(),
    );
    let ok = Mutex::new(Vec::new());
    let skipped = Mutex::new(Vec::new());
    let fatal: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers.clamp(1, 4) {
            s.spawn(|| {
                loop {
                    if ctx.stopped() || fatal.lock().is_some() {
                        return;
                    }
                    let Some((i, it)) = queue.lock().pop_front() else {
                        return;
                    };
                    let b = it
                        .cache
                        .as_ref()
                        .map(|c| base.join(c))
                        .unwrap_or_else(|| base.to_path_buf());
                    match download(&it.sheet, &it.url, &b, ctx, &guards) {
                        Ok(p) => {
                            let mut g = ok.lock();
                            g.push((i, it, p));
                            ctx.log(&format!("下載完成 {}/{}", g.len(), items.len()));
                            ctx.progress(g.len() as u64, items.len() as u64);
                        }
                        Err(e) if e.is::<crate::jobs::Stopped>() => return,
                        Err(e) if e.to_string().contains("SHA-256 不符") => {
                            *fatal.lock() = Some(e);
                            return;
                        }
                        Err(e) => {
                            ctx.log(&format!("略過 {}；不會為此檔案轉磚：{e:#}", it.sheet));
                            skipped.lock().push(Skipped {
                                id: it.id.clone(),
                                sheet: it.sheet.clone(),
                                reason: format!("{e:#}"),
                            });
                        }
                    }
                }
            });
        }
    });
    ctx.check()?;
    if let Some(e) = fatal.into_inner() {
        return Err(e);
    }
    let mut ok = ok.into_inner();
    ok.sort_by_key(|x| x.0);
    Ok((
        ok.into_iter().map(|(_, a, b)| (a, b)).collect(),
        skipped.into_inner(),
    ))
}

/// Write download-report-v30.json; returns the output base (partial coverage is isolated).
pub fn save_report(
    folder: &Path,
    group: &str,
    selected: &[Item],
    available: &[Item],
    skipped: &[Skipped],
    out_base: &Path,
    ctx: &Ctx,
) -> Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let avail: Vec<&str> = available.iter().map(|i| i.id.as_str()).collect();
    let coverage = if skipped.is_empty() {
        "complete"
    } else {
        "partial"
    };
    let rep = json!({
        "version": 30, "group": group,
        "selectedIds": selected.iter().map(|i| &i.id).collect::<Vec<_>>(),
        "availableIds": avail, "skipped": skipped, "coverage": coverage,
    });
    std::fs::write(
        folder.join("download-report-v30.json"),
        serde_json::to_vec_pretty(&rep)?,
    )?;
    if skipped.is_empty() {
        return Ok(out_base.to_path_buf());
    }
    ctx.log(&format!(
        "警告：{group} 不完整覆蓋，略過 {} 幅；輸出另置於 Partial-* 資料夾。",
        skipped.len()
    ));
    let h = hex::encode(Sha256::digest(serde_json::to_vec(&avail)?));
    Ok(out_base.join(format!("Partial-{}", &h[..16])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_intermediate_and_client_build() {
        build_client().unwrap();
    }

    #[test]
    fn extract_rejects_html_and_filters_zip() {
        let dir = tempfile::tempdir().unwrap();
        let html = dir.path().join("x.bin");
        std::fs::write(&html, b"<html>maintenance</html>").unwrap();
        assert!(extract(&html, &dir.path().join("o1")).is_err());
        let zp = dir.path().join("a.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&zp).unwrap());
            let o: zip::write::SimpleFileOptions = Default::default();
            z.start_file("dir/A.tif", o).unwrap();
            z.write_all(b"II*\0").unwrap();
            z.start_file("readme.exe", o).unwrap();
            z.write_all(b"x").unwrap();
            z.finish().unwrap();
        }
        let t = extract(&zp, &dir.path().join("o2")).unwrap();
        assert_eq!(t.len(), 1);
        assert!(!dir.path().join("o2/readme.exe").exists());
    }

    #[test]
    fn combined_lidar_zip_extracts_selected_sheets_and_requires_all() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("batch.zip");
        {
            let mut z = zip::ZipWriter::new(std::fs::File::create(&raw).unwrap());
            let o: zip::write::SimpleFileOptions = Default::default();
            z.start_file("nested/10-NE-11A.tif", o).unwrap();
            z.write_all(b"II*\0").unwrap();
            z.start_file("10-NE-11A.tfw", o).unwrap();
            z.write_all(b"1\n0\n0\n-1\n0\n0\n").unwrap();
            z.start_file("unrelated.tif", o).unwrap();
            z.write_all(b"not selected").unwrap();
            z.finish().unwrap();
        }
        let item = Item {
            id: "a".into(),
            sheet: "10-NE-11A".into(),
            url: "https://bulkdata.csdi.gov.hk/cedd/lidar/2020dtm/a.zip".into(),
            cache: None,
        };
        let got = extract_lidar_batch(&raw, std::slice::from_ref(&item), dir.path()).unwrap();
        assert_eq!(got["10-NE-11A"].len(), 1);
        assert!(!dir.path().join("unrelated").exists());
        let missing = Item {
            sheet: "10-NE-11B".into(),
            ..item
        };
        assert!(extract_lidar_batch(&raw, &[missing], dir.path()).is_err());
    }
}
