//! Local web UI + JSON API (axum). Binds to loopback; POSTs require the per-launch token.

use crate::geo::{self, Crs, Footprint};
use crate::geotiff::GeoTiff;
use crate::jobs::Jobs;
use crate::mbtiles::Reader;
use crate::sources::{self, Config};
use crate::{crop, quality};
use anyhow::{Context, Result, anyhow, bail};
use axum::body::Body;
use axum::extract::{Path as AxPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(RustEmbed)]
#[folder = "ui/"]
struct Ui;

pub struct App {
    jobs: Jobs,
    token: String,
    lan: bool,
    port: u16,
    tiles: Mutex<HashMap<String, Arc<Reader>>>,
    admin_hash: Option<[u8; 32]>,
    sessions: Mutex<HashMap<String, Instant>>,
}

type St = State<Arc<App>>;

pub struct ApiError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("{:#}", self.0)})),
        )
            .into_response()
    }
}

type ApiResult<T = Json<Value>> = std::result::Result<T, ApiError>;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow!("{e}"))?
}

/// Reject DNS-rebinding (foreign Host) and cross-site POSTs without the launch token.
async fn guard(State(app): St, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let name = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    if !app.lan && !matches!(name, "127.0.0.1" | "localhost" | "[::1]") {
        return (StatusCode::FORBIDDEN, "host not allowed").into_response();
    }
    let auth_public = matches!(path, "/api/auth/login" | "/api/auth/session");
    let admin_path = path.starts_with("/api/") || path.starts_with("/quality/");
    if admin_path && !auth_public && !has_session(&app, req.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "admin login required"})),
        )
            .into_response();
    }
    if req.method() == Method::POST
        && path != "/api/auth/login"
        && req
            .headers()
            .get("x-app-token")
            .and_then(|v| v.to_str().ok())
            != Some(app.token.as_str())
    {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "token"}))).into_response();
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    res
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/tool", get(tool))
        .route("/ui/{*path}", get(static_file))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/state", get(state))
        .route("/api/catalogs", post(catalogs))
        .route("/api/index", post(index_geojson))
        .route("/api/preview", post(preview))
        .route("/api/run", post(run))
        .route("/api/stop", post(stop))
        .route("/api/job", get(job))
        .route("/api/outputs", post(outputs))
        .route("/api/outputs/open", post(open_output))
        .route("/api/outputs/{id}/download", get(download_output))
        .route("/api/local/scan", post(local_scan))
        .route("/api/fs/list", post(fs_list))
        .route("/api/open", post(open_path))
        .route("/api/crop/preview", post(crop_preview))
        .route("/api/crop/suggest", post(crop_suggest))
        .route("/quality/{job}/{file}", get(quality_file))
        .route("/tiles/{id}/tilejson.json", get(tilejson))
        .route("/tiles/{id}/{z}/{x}/{y}", get(tile))
        .route("/wmts", get(wmts))
        .route("/geoserver/gwc/service/wmts", get(wmts))
        .route("/wfs", get(wfs))
        .route("/geoserver/ows", get(ows))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

fn embedded(path: &str) -> Response {
    match Ui::get(path) {
        Some(f) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            (
                [
                    (header::CONTENT_TYPE, mime.as_ref().to_string()),
                    (header::CACHE_CONTROL, "no-cache".into()),
                ],
                f.data.into_owned(),
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn index() -> Response {
    let mut r = embedded("home.html");
    r.headers_mut().insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'self'; img-src 'self' data: blob: https:; connect-src 'self' https:; worker-src blob:; style-src 'self' 'unsafe-inline'; script-src 'self'"),
    );
    r
}

async fn health() -> &'static str {
    "ok"
}

async fn tool() -> Response {
    let mut r = embedded("index.html");
    r.headers_mut().insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'self'; img-src 'self' data: blob: https:; connect-src 'self' https:; worker-src blob:; style-src 'self' 'unsafe-inline'; script-src 'self'"),
    );
    r
}

async fn static_file(AxPath(path): AxPath<String>) -> Response {
    embedded(&path)
}

async fn state(State(app): St) -> Json<Value> {
    Json(json!({
        "app": "HKGeotiles Tool", "version": env!("CARGO_PKG_VERSION"),
        "public": app.lan, "defaults": Config::default(), "attribution": crate::ATTRIBUTION, "os": std::env::consts::OS,
        "historical": sources::historical_catalog().unwrap_or_default(),
    }))
}

fn has_session(app: &App, headers: &HeaderMap) -> bool {
    let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(session) = cookie.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        (key == "hkgeotiles_session").then_some(value)
    }) else {
        return false;
    };
    let now = Instant::now();
    let mut sessions = app.sessions.lock();
    sessions.retain(|_, expires| *expires > now);
    sessions.contains_key(session)
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

fn password_matches(app: &App, password: &str) -> bool {
    let Some(expected) = app.admin_hash else {
        return false;
    };
    let actual: [u8; 32] = Sha256::digest(password.as_bytes()).into();
    actual
        .iter()
        .zip(expected.iter())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

async fn auth_session(State(app): St, headers: HeaderMap) -> Json<Value> {
    let authenticated = has_session(&app, &headers);
    Json(json!({"authenticated": authenticated, "token": authenticated.then_some(&app.token)}))
}

async fn auth_login(
    State(app): St,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> ApiResult<Response> {
    if !password_matches(&app, &body.password) {
        return Err(anyhow!("invalid admin password").into());
    }
    let session = new_token();
    app.sessions.lock().insert(
        session.clone(),
        Instant::now() + Duration::from_secs(12 * 60 * 60),
    );
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"));
    let cookie = format!(
        "hkgeotiles_session={session}; HttpOnly; SameSite=Strict; Path=/; Max-Age=43200{}",
        if secure { "; Secure" } else { "" }
    );
    let mut response = Json(json!({"ok": true, "token": app.token})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|e| anyhow!(e))?,
    );
    Ok(response)
}

async fn auth_logout(State(app): St, headers: HeaderMap) -> Response {
    if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        if let Some(session) = cookie.split(';').find_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            (key == "hkgeotiles_session").then_some(value)
        }) {
            app.sessions.lock().remove(session);
        }
    }
    let mut response = Json(json!({"ok": true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "hkgeotiles_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
        ),
    );
    response
}

#[derive(Deserialize)]
struct WithConfig {
    #[serde(default)]
    config: Config,
}

async fn catalogs(Json(b): Json<WithConfig>) -> ApiResult {
    Ok(Json(
        blocking(move || sources::catalogs_summary(&b.config.work_dir())).await?,
    ))
}

async fn index_geojson(Json(b): Json<WithConfig>) -> ApiResult {
    Ok(Json(
        blocking(move || sources::index_geojson(&b.config)).await?,
    ))
}

async fn preview(Json(b): Json<WithConfig>) -> ApiResult {
    Ok(Json(blocking(move || sources::preview(&b.config)).await?))
}

async fn run(State(app): St, Json(b): Json<Value>) -> ApiResult {
    let action = b["action"].as_str().unwrap_or("run").to_string();
    let c: Config = serde_json::from_value(b["config"].clone())?;
    match action.as_str() {
        "run" => {
            c.validate()?;
            app.jobs.start("run", move |ctx| sources::run(&c, ctx))?
        }
        "pack" => app
            .jobs
            .start("pack", move |ctx| sources::pack_existing(&c, ctx))?,
        "quality" => app
            .jobs
            .start("quality", move |ctx| quality::run(&c, ctx))?,
        "refresh" => app
            .jobs
            .start("refresh", move |ctx| sources::refresh_index(&c, ctx))?,
        "crop" => {
            let src = b["source"].as_str().unwrap_or_default().to_string();
            let fp = b["fingerprint"].as_str().unwrap_or_default().to_string();
            let urban = b["urban_id"].as_str().unwrap_or_default().to_string();
            let hk80 = c.hk80;
            let bx: Vec<u32> = serde_json::from_value(b["box"].clone())
                .map_err(|_| anyhow!("裁切範圍須為四個整數像素：左、上、右、下。"))?;
            app.jobs.start("crop", move |ctx| {
                crop::run(&src, &bx, &fp, &urban, hk80, &c.work_dir(), ctx)
            })?
        }
        _ => return Err(anyhow!("unknown action").into()),
    }
    Ok(Json(json!({"ok": true})))
}

async fn stop(State(app): St) -> Json<Value> {
    Json(json!({"stopping": app.jobs.stop()}))
}

async fn job(State(app): St) -> Json<Value> {
    Json(serde_json::to_value(app.jobs.status()).unwrap_or_default())
}

fn tile_id(p: &Path) -> String {
    hex::encode(&Sha256::digest(p.display().to_string().as_bytes())[..8])
}

fn find_files(dir: &Path, exts: &[&str], depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 8 || out.len() > crate::sources::MAX_LOCAL_TIFFS {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if p.is_dir() {
            find_files(&p, exts, depth + 1, out);
        } else if exts.iter().any(|x| name.to_lowercase().ends_with(x)) {
            out.push(p);
        }
    }
}

/// Register an MBTiles file with the preview tile server and describe it.
fn register(app: &App, p: &Path) -> Result<Value> {
    let id = tile_id(p);
    // Reopen on every output scan. SQLite handles remain attached to the old
    // inode after atomic MBTiles replacement, so a path-only cache serves stale
    // tiles after repacking.
    let r = Arc::new(Reader::open(p)?);
    {
        let mut t = app.tiles.lock();
        t.insert(id.clone(), r.clone());
    }
    let m = std::fs::metadata(p)?;
    let modified = m.modified().ok();
    let revision = modified
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("{}-{}", d.as_secs(), d.subsec_nanos()))
        .unwrap_or_else(|| "unknown".into());
    let wmts_format = match r.format().to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    };
    Ok(json!({
        "id": id, "path": p.display().to_string(), "name": p.file_name().unwrap().to_string_lossy(),
        "size": m.len(), "modified": modified.map(|t| chrono::DateTime::<chrono::Local>::from(t).to_rfc3339()),
        "metadata": r.metadata, "tiles": format!("/tiles/{id}/{{z}}/{{x}}/{{y}}?v={}-{}", m.len(), revision),
        "download": format!("/api/outputs/{id}/download"),
        "wmts": format!("/geoserver/gwc/service/wmts?SERVICE=WMTS&REQUEST=GetTile&VERSION=1.0.0&LAYER={id}&STYLE=default&TILEMATRIXSET=GoogleMapsCompatible&TILEMATRIX={{TileMatrix}}&TILEROW={{TileRow}}&TILECOL={{TileCol}}&FORMAT={wmts_format}"),
        "wfs": "/geoserver/ows?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&typeNames=hkgeotiles:tile_layers&outputFormat=application/json",
    }))
}

async fn download_output(State(app): St, AxPath(id): AxPath<String>) -> ApiResult<Response> {
    let reader = reader(&app, &id).ok_or_else(|| anyhow!("unknown output"))?;
    let path = reader.path().to_path_buf();
    let file = tokio::fs::File::open(&path).await?;
    let size = file.metadata().await?.len();
    let stream = tokio_util::io::ReaderStream::new(tokio::io::BufReader::new(file));
    let filename = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("download.mbtiles")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.sqlite3"),
            ),
            (
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&size.to_string())?,
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))?,
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

async fn outputs(State(app): St, Json(b): Json<WithConfig>) -> ApiResult {
    let work = b.config.work_dir();
    let result = blocking(move || {
        if !work.exists() {
            return Ok(json!({
                "outputs": [], "scanned": 0, "errors": [], "exists": false,
                "folder": work.display().to_string()
            }));
        }
        if !work.is_dir() {
            bail!("工作資料夾不是資料夾：{}", work.display());
        }
        let mut files = vec![];
        find_files(&work, &[".mbtiles"], 0, &mut files);
        files.sort_by_key(|p| {
            std::cmp::Reverse(std::fs::metadata(p).and_then(|m| m.modified()).ok())
        });
        let scanned = files.len();
        let mut outputs = vec![];
        let mut errors = vec![];
        for p in files.iter().take(300) {
            match register(&app, p) {
                Ok(output) => outputs.push(output),
                Err(e) => {
                    errors.push(json!({"path": p.display().to_string(), "error": format!("{e:#}")}))
                }
            }
        }
        Ok(json!({
            "outputs": outputs, "scanned": scanned, "errors": errors, "exists": true,
            "folder": work.display().to_string(), "limited": scanned > 300
        }))
    })
    .await?;
    Ok(Json(result))
}

fn describe_tif(p: &Path, hk80: bool) -> Value {
    match GeoTiff::open(p, hk80) {
        Ok(t) => {
            let ring = match t.crs {
                Crs::Hk80 => t
                    .hk80_bounds()
                    .ok()
                    .and_then(|b| Footprint::rect(b).to_lonlat_ring().ok()),
                _ => {
                    let b = t.bounds();
                    [
                        [b[0], b[1]],
                        [b[2], b[1]],
                        [b[2], b[3]],
                        [b[0], b[3]],
                        [b[0], b[1]],
                    ]
                    .iter()
                    .map(|c| geo::to_lonlat(t.crs, c[0], c[1]).map(|(x, y)| [x, y]))
                    .collect::<Result<Vec<_>>>()
                    .ok()
                }
            };
            json!({"path": p.display().to_string(), "name": p.file_name().unwrap().to_string_lossy(), "width": t.width, "height": t.height, "crs": format!("EPSG:{}", t.crs.epsg()), "pixel": t.pixel_size(), "ring": ring, "urban": t.metadata.get("HKGEOTILES_URBANTOWN_ID")})
        }
        Err(e) => {
            json!({"path": p.display().to_string(), "name": p.file_name().unwrap().to_string_lossy(), "error": format!("{e:#}")})
        }
    }
}

async fn open_output(State(app): St, Json(b): Json<PathBody>) -> ApiResult {
    let path = sources::expand(&b.path);
    let result = blocking(move || {
        if path.as_os_str().is_empty() {
            bail!("請選擇 MBTiles 檔案");
        }
        let p = path
            .canonicalize()
            .with_context(|| format!("找不到檔案：{}", path.display()))?;
        let is_mbtiles = p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mbtiles"));
        if !p.is_file() || !is_mbtiles {
            bail!("請選擇 .mbtiles 檔案：{}", p.display());
        }
        register(&app, &p)
    })
    .await?;
    Ok(Json(result))
}

async fn local_scan(Json(b): Json<WithConfig>) -> ApiResult {
    let c = b.config;
    let files = blocking(move || {
        let paths = sources::local_paths(&c.local_paths)?;
        Ok(paths
            .iter()
            .map(|p| describe_tif(p, c.hk80))
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(json!({"files": files})))
}

#[derive(Deserialize)]
struct PathBody {
    #[serde(default)]
    path: String,
    #[serde(default)]
    fingerprint: String,
    #[serde(default = "default_hk80")]
    hk80: bool,
}

fn default_hk80() -> bool {
    true
}

/// Minimal server-side file browser (the browser cannot reveal absolute local paths).
async fn fs_list(Json(b): Json<PathBody>) -> ApiResult {
    let dir = if b.path.trim().is_empty() {
        sources::expand("~")
    } else {
        sources::expand(&b.path)
    };
    let dir = dir
        .canonicalize()
        .map_err(|_| anyhow!("找不到資料夾：{}", dir.display()))?;
    if !dir.is_dir() {
        return Err(anyhow!("不是資料夾：{}", dir.display()).into());
    }
    let mut entries = vec![];
    for e in std::fs::read_dir(&dir)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let is_dir = e.path().is_dir();
        let lower = name.to_lowercase();
        if is_dir
            || [".tif", ".tiff", ".geojson", ".json", ".mbtiles"]
                .iter()
                .any(|x| lower.ends_with(x))
        {
            entries.push(json!({"name": name, "dir": is_dir, "path": e.path().display().to_string(), "size": e.metadata().ok().map(|m| m.len())}));
        }
    }
    entries.sort_by(|a, b| {
        (
            !a["dir"].as_bool().unwrap_or(false),
            a["name"].as_str().unwrap_or("").to_lowercase(),
        )
            .cmp(&(
                !b["dir"].as_bool().unwrap_or(false),
                b["name"].as_str().unwrap_or("").to_lowercase(),
            ))
    });
    Ok(Json(
        json!({"path": dir.display().to_string(), "parent": dir.parent().map(|p| p.display().to_string()), "entries": entries}),
    ))
}

async fn open_path(Json(b): Json<PathBody>) -> ApiResult {
    let p = sources::expand(&b.path);
    let target = if p.exists() && p.is_file() {
        p.parent().unwrap_or(&p).to_path_buf()
    } else {
        p
    };
    std::fs::create_dir_all(&target)
        .with_context(|| format!("無法建立資料夾：{}", target.display()))?;
    let canonical = target.canonicalize().unwrap_or(target);
    open::that_detached(&canonical)
        .with_context(|| format!("無法開啟資料夾：{}", canonical.display()))?;
    Ok(Json(
        json!({"ok": true, "path": canonical.display().to_string()}),
    ))
}

async fn crop_preview(Json(b): Json<PathBody>) -> ApiResult {
    Ok(Json(
        blocking(move || crop::preview(&b.path, b.hk80)).await?,
    ))
}

async fn crop_suggest(Json(b): Json<PathBody>) -> ApiResult {
    Ok(Json(
        blocking(move || crop::suggest(&b.path, &b.fingerprint, b.hk80)).await?,
    ))
}

#[derive(Deserialize)]
struct WorkQuery {
    work: Option<String>,
}

async fn quality_file(
    AxPath((job, file)): AxPath<(String, String)>,
    Query(q): Query<WorkQuery>,
) -> ApiResult<Response> {
    let c = Config {
        work: q.work.unwrap_or_else(|| Config::default().work),
        ..Default::default()
    };
    let dir = quality::report_dir(&c, &job).ok_or_else(|| anyhow!("report not found"))?;
    let ok = file.len() < 64
        && file
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && !file.starts_with('.');
    if !ok {
        return Err(anyhow!("bad file").into());
    }
    let data = std::fs::read(dir.join(&file))?;
    let mime = mime_guess::from_path(&file).first_or_octet_stream();
    Ok(([(header::CONTENT_TYPE, mime.as_ref().to_string())], data).into_response())
}

fn reader(app: &App, id: &str) -> Option<Arc<Reader>> {
    app.tiles.lock().get(id).cloned()
}

async fn tilejson(State(app): St, AxPath(id): AxPath<String>, headers: HeaderMap) -> ApiResult {
    let r = reader(&app, &id).ok_or_else(|| anyhow!("unknown tileset"))?;
    let m = &r.metadata;
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| format!("127.0.0.1:{}", app.port));
    let bounds: Vec<f64> = m
        .get("bounds")
        .map(|b| b.split(',').filter_map(|v| v.trim().parse().ok()).collect())
        .unwrap_or_default();
    Ok(Json(json!({
        "tilejson": "3.0.0", "name": m.get("name"), "attribution": m.get("attribution"),
        "tiles": [format!("http://{host}/tiles/{id}/{{z}}/{{x}}/{{y}}")],
        "minzoom": m.get("minzoom").and_then(|v| v.parse::<u8>().ok()).unwrap_or(0),
        "maxzoom": m.get("maxzoom").and_then(|v| v.parse::<u8>().ok()).unwrap_or(22),
        "bounds": if bounds.len() == 4 { json!(bounds) } else { Value::Null },
        "format": r.format(),
        "encoding": m.get("encoding"),
    })))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn query_value<'a>(query: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn wmts_capabilities(app: &App, base: &str) -> String {
    let layers = app
        .tiles
        .lock()
        .iter()
        .map(|(id, reader)| {
            let name = reader
                .metadata
                .get("name")
                .map(String::as_str)
                .unwrap_or(id);
            let format = match reader.format().to_ascii_lowercase().as_str() {
                "jpeg" | "jpg" => "image/jpeg",
                "webp" => "image/webp",
                _ => "image/png",
            };
            format!(
                "<Layer><ows:Title>{}</ows:Title><ows:Identifier>{}</ows:Identifier><Style isDefault=\"true\"><ows:Identifier>default</ows:Identifier></Style><Format>{format}</Format><TileMatrixSetLink><TileMatrixSet>GoogleMapsCompatible</TileMatrixSet></TileMatrixSetLink><ResourceURL format=\"{format}\" resourceType=\"tile\" template=\"{base}?SERVICE=WMTS&amp;REQUEST=GetTile&amp;VERSION=1.0.0&amp;LAYER={id}&amp;STYLE=default&amp;TILEMATRIXSET=GoogleMapsCompatible&amp;TILEMATRIX={{TileMatrix}}&amp;TILEROW={{TileRow}}&amp;TILECOL={{TileCol}}&amp;FORMAT={format}\"/></Layer>",
                xml_escape(name),
                xml_escape(id)
            )
        })
        .collect::<String>();
    let matrices = (0..=22)
        .map(|z| {
            let width = 1u32 << z;
            let scale = 559_082_264.028_717_8 / f64::from(width);
            format!(
                "<TileMatrix><ows:Identifier>{z}</ows:Identifier><ScaleDenominator>{scale:.12}</ScaleDenominator><TopLeftCorner>-20037508.342789244 20037508.342789244</TopLeftCorner><TileWidth>256</TileWidth><TileHeight>256</TileHeight><MatrixWidth>{width}</MatrixWidth><MatrixHeight>{width}</MatrixHeight></TileMatrix>"
            )
        })
        .collect::<String>();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Capabilities xmlns=\"http://www.opengis.net/wmts/1.0\" xmlns:ows=\"http://www.opengis.net/ows/1.1\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" version=\"1.0.0\"><ows:ServiceIdentification><ows:Title>HKGeotiles WMTS</ows:Title><ows:ServiceType>OGC WMTS</ows:ServiceType><ows:ServiceTypeVersion>1.0.0</ows:ServiceTypeVersion></ows:ServiceIdentification><ows:OperationsMetadata><ows:Operation name=\"GetCapabilities\"><ows:DCP><ows:HTTP><ows:Get xlink:href=\"{base}\"/></ows:HTTP></ows:DCP></ows:Operation><ows:Operation name=\"GetTile\"><ows:DCP><ows:HTTP><ows:Get xlink:href=\"{base}\"/></ows:HTTP></ows:DCP></ows:Operation></ows:OperationsMetadata><Contents>{layers}<TileMatrixSet><ows:Title>Google Maps Compatible</ows:Title><ows:Identifier>GoogleMapsCompatible</ows:Identifier><ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>{matrices}</TileMatrixSet></Contents></Capabilities>"
    )
}

async fn wmts(
    State(app): St,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|v| matches!(*v, "http" | "https"))
        .unwrap_or("http");
    let base = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|host| format!("{scheme}://{host}/geoserver/gwc/service/wmts"))
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/wmts", app.port));
    let request = query_value(&query, "REQUEST").unwrap_or("GetCapabilities");
    if request.eq_ignore_ascii_case("GetCapabilities") {
        return (
            [
                (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            ],
            wmts_capabilities(&app, &xml_escape(&base)),
        )
            .into_response();
    }
    if !request.eq_ignore_ascii_case("GetTile")
        || query_value(&query, "SERVICE").is_some_and(|s| !s.eq_ignore_ascii_case("WMTS"))
        || query_value(&query, "TILEMATRIXSET")
            .is_some_and(|s| !s.eq_ignore_ascii_case("GoogleMapsCompatible"))
    {
        return (StatusCode::BAD_REQUEST, "unsupported WMTS request").into_response();
    }
    let Some(id) = query_value(&query, "LAYER") else {
        return (StatusCode::BAD_REQUEST, "missing LAYER").into_response();
    };
    let parsed = (
        query_value(&query, "TILEMATRIX").and_then(|v| v.parse::<u8>().ok()),
        query_value(&query, "TILECOL").and_then(|v| v.parse::<u32>().ok()),
        query_value(&query, "TILEROW").and_then(|v| v.parse::<u32>().ok()),
    );
    let (Some(z), Some(x), Some(y)) = parsed else {
        return (StatusCode::BAD_REQUEST, "invalid tile matrix coordinates").into_response();
    };
    tile(State(app), AxPath((id.to_string(), z, x, y.to_string()))).await
}

fn wfs_capabilities(base: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><wfs:WFS_Capabilities xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:ows="http://www.opengis.net/ows/1.1" xmlns:fes="http://www.opengis.net/fes/2.0" xmlns:xlink="http://www.w3.org/1999/xlink" version="2.0.0"><ows:ServiceIdentification><ows:Title>HKGeotiles WFS</ows:Title><ows:ServiceType>WFS</ows:ServiceType><ows:ServiceTypeVersion>2.0.0</ows:ServiceTypeVersion></ows:ServiceIdentification><ows:OperationsMetadata><ows:Operation name="GetCapabilities"><ows:DCP><ows:HTTP><ows:Get xlink:href="{base}"/></ows:HTTP></ows:DCP></ows:Operation><ows:Operation name="DescribeFeatureType"><ows:DCP><ows:HTTP><ows:Get xlink:href="{base}"/></ows:HTTP></ows:DCP></ows:Operation><ows:Operation name="GetFeature"><ows:DCP><ows:HTTP><ows:Get xlink:href="{base}"/></ows:HTTP></ows:DCP><ows:Parameter name="outputFormat"><ows:AllowedValues><ows:Value>application/json</ows:Value><ows:Value>application/geo+json</ows:Value></ows:AllowedValues></ows:Parameter></ows:Operation></ows:OperationsMetadata><wfs:FeatureTypeList><wfs:FeatureType><wfs:Name>hkgeotiles:tile_layers</wfs:Name><wfs:Title>Published tile layer footprints</wfs:Title><wfs:DefaultCRS>urn:ogc:def:crs:OGC:1.3:CRS84</wfs:DefaultCRS></wfs:FeatureType></wfs:FeatureTypeList></wfs:WFS_Capabilities>"#
    )
}

async fn wfs(
    State(app): St,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|v| matches!(*v, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let base = format!("{scheme}://{host}/wfs");
    let request = query_value(&query, "REQUEST").unwrap_or("GetCapabilities");
    if request.eq_ignore_ascii_case("GetCapabilities") {
        return (
            [
                (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            ],
            wfs_capabilities(&xml_escape(&base)),
        )
            .into_response();
    }
    if request.eq_ignore_ascii_case("DescribeFeatureType") {
        let schema = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><xsd:schema xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" xmlns:gml=\"http://www.opengis.net/gml/3.2\" xmlns:hkgeotiles=\"https://hkgeotiles.local/feature\" targetNamespace=\"https://hkgeotiles.local/feature\" elementFormDefault=\"qualified\"><xsd:import namespace=\"http://www.opengis.net/gml/3.2\" schemaLocation=\"http://schemas.opengis.net/gml/3.2.1/gml.xsd\"/><xsd:element name=\"tile_layers\" type=\"hkgeotiles:tile_layersType\" substitutionGroup=\"gml:AbstractFeature\"/><xsd:complexType name=\"tile_layersType\"><xsd:complexContent><xsd:extension base=\"gml:AbstractFeatureType\"><xsd:sequence><xsd:element name=\"name\" type=\"xsd:string\"/><xsd:element name=\"format\" type=\"xsd:string\"/><xsd:element name=\"minzoom\" type=\"xsd:integer\"/><xsd:element name=\"maxzoom\" type=\"xsd:integer\"/><xsd:element name=\"tile_url\" type=\"xsd:string\"/><xsd:element name=\"geometry\" type=\"gml:PolygonPropertyType\"/></xsd:sequence></xsd:extension></xsd:complexContent></xsd:complexType></xsd:schema>";
        return (
            [
                (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            ],
            schema,
        )
            .into_response();
    }
    if !request.eq_ignore_ascii_case("GetFeature") {
        return (StatusCode::BAD_REQUEST, "unsupported WFS request").into_response();
    }
    let type_name = query_value(&query, "TYPENAMES")
        .or_else(|| query_value(&query, "TYPENAME"))
        .unwrap_or("hkgeotiles:tile_layers");
    if !type_name.eq_ignore_ascii_case("hkgeotiles:tile_layers")
        && !type_name.eq_ignore_ascii_case("tile_layers")
    {
        return (StatusCode::BAD_REQUEST, "unknown feature type").into_response();
    }
    if query_value(&query, "OUTPUTFORMAT").is_some_and(|format| {
        !format.eq_ignore_ascii_case("application/json")
            && !format.eq_ignore_ascii_case("application/geo+json")
    }) {
        return (
            StatusCode::BAD_REQUEST,
            "supported output formats: application/json, application/geo+json",
        )
            .into_response();
    }
    let limit = query_value(&query, "COUNT")
        .or_else(|| query_value(&query, "MAXFEATURES"))
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1000)
        .min(1000);
    let features = app
        .tiles
        .lock()
        .iter()
        .filter_map(|(id, reader)| {
            let bounds: Vec<f64> = reader
                .metadata
                .get("bounds")?
                .split(',')
                .filter_map(|v| v.parse().ok())
                .collect();
            if bounds.len() != 4 {
                return None;
            }
            let ring = vec![
                json!([bounds[0], bounds[1]]),
                json!([bounds[2], bounds[1]]),
                json!([bounds[2], bounds[3]]),
                json!([bounds[0], bounds[3]]),
                json!([bounds[0], bounds[1]]),
            ];
            Some(json!({
                "type": "Feature",
                "id": id,
                "properties": {
                    "id": id,
                    "name": reader.metadata.get("name"),
                    "format": reader.format(),
                    "minzoom": reader.metadata.get("minzoom"),
                    "maxzoom": reader.metadata.get("maxzoom"),
                    "tile_url": format!("/tiles/{id}/{{z}}/{{x}}/{{y}}")
                },
                "geometry": {"type": "Polygon", "coordinates": [ring]}
            }))
        })
        .take(limit)
        .collect::<Vec<_>>();
    (
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        Json(json!({"type": "FeatureCollection", "features": features})),
    )
        .into_response()
}

async fn ows(
    State(app): St,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    match query_value(&query, "SERVICE").unwrap_or("WFS") {
        service if service.eq_ignore_ascii_case("WMTS") => {
            wmts(State(app), Query(query), headers).await
        }
        service if service.eq_ignore_ascii_case("WFS") => {
            wfs(State(app), Query(query), headers).await
        }
        _ => (StatusCode::BAD_REQUEST, "unsupported OGC service").into_response(),
    }
}

async fn tile(
    State(app): St,
    AxPath((id, z, x, y)): AxPath<(String, u8, u32, String)>,
) -> Response {
    let Some(r) = reader(&app, &id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let y: u32 = match y.split('.').next().and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => return StatusCode::BAD_REQUEST.into_response(),
    };
    if z > 30 || x >= (1u32 << z) || y >= (1u32 << z) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let fmt = r.format().to_ascii_lowercase();
    match tokio::task::spawn_blocking(move || r.tile(z, x, y)).await {
        Ok(Ok(Some(data))) => {
            let mime = match fmt.as_str() {
                "webp" => "image/webp",
                "jpeg" | "jpg" => "image/jpeg",
                _ => "image/png",
            };
            (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, "max-age=60"),
                    (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                ],
                Body::from(data),
            )
                .into_response()
        }
        Ok(Ok(None)) => (
            StatusCode::NO_CONTENT,
            [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
        )
            .into_response(),
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn new_token() -> String {
    hex::encode(uuid::Uuid::new_v4().as_bytes())
}

async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}

pub fn serve(host: &str, port: u16, browser: bool, public: bool) -> Result<()> {
    let (admin_password, generated_password) = match std::env::var("HKGEOTILES_ADMIN_PASSWORD") {
        Ok(password) if !password.is_empty() => (password, false),
        _ if public => bail!("HKGEOTILES_ADMIN_PASSWORD must be set for public deployments"),
        _ => (new_token(), true),
    };
    let admin_hash: [u8; 32] = Sha256::digest(admin_password.as_bytes()).into();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let addr: SocketAddr = format!("{host}:{port}").parse()?;
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| anyhow!("無法使用 {addr}：{e}（可改用 --port）"))?;
        let port = listener.local_addr()?.port();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: public,
            port,
            tiles: Mutex::default(),
            admin_hash: Some(admin_hash),
            sessions: Mutex::default(),
        });
        let url = format!("http://127.0.0.1:{port}/");
        eprintln!(
            "HKGeotiles Tool {} — {url}  (Ctrl+C to quit)",
            env!("CARGO_PKG_VERSION")
        );
        if generated_password {
            eprintln!("Admin password (this run only): {admin_password}");
        }
        if browser {
            let _ = open::that_detached(&url);
        }
        axum::serve(listener, router(app))
            .with_graceful_shutdown(shutdown())
            .await?;
        Ok(())
    })
}

/// Serve one MBTiles file as XYZ (optionally to the LAN for QGIS / mobile apps on the same network).
pub fn serve_mbtiles(file: &Path, port: u16, lan: bool) -> Result<()> {
    let p = file.canonicalize()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let host = if lan { "0.0.0.0" } else { "127.0.0.1" };
        let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;
        let app = Arc::new(App { jobs: Jobs::default(), token: new_token(), lan, port, tiles: Mutex::default(), admin_hash: None, sessions: Mutex::default() });
        let info = register(&app, &p)?;
        eprintln!("Serving {} ({} tiles)", p.display(), app.tiles.lock().values().next().map(|r| r.count().unwrap_or(0)).unwrap_or(0));
        eprintln!("XYZ:      http://{host}:{port}/tiles/{}/{{z}}/{{x}}/{{y}}", info["id"].as_str().unwrap());
        eprintln!("TileJSON: http://{host}:{port}/tiles/{}/tilejson.json", info["id"].as_str().unwrap());
        if lan {
            eprintln!("LAN mode: replace {host} with this computer's IP address. Read-only tile routes only.");
        }
        let r = Router::new()
            .route("/tiles/{id}/tilejson.json", get(tilejson))
            .route("/tiles/{id}/{z}/{x}/{y}", get(tile))
            .layer(middleware::from_fn_with_state(app.clone(), guard))
            .with_state(app);
        axum::serve(listener, r).with_graceful_shutdown(shutdown()).await?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(path: &Path) -> (Arc<App>, String) {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             INSERT INTO metadata VALUES ('name', 'Test layer');
             INSERT INTO metadata VALUES ('format', 'png');
             INSERT INTO metadata VALUES ('minzoom', '0');
             INSERT INTO metadata VALUES ('maxzoom', '0');
             INSERT INTO metadata VALUES ('bounds', '113,22,115,24');
             INSERT INTO tiles VALUES (0, 0, 0, X'74696c652d64617461');",
        )
        .unwrap();
        drop(db);
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            admin_hash: None,
            sessions: Mutex::default(),
        });
        let output = register(&app, path).unwrap();
        (app, output["id"].as_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn wmts_tiles_and_wfs_features_use_registered_mbtiles() {
        let temp = tempfile::tempdir().unwrap();
        let (app, id) = test_app(&temp.path().join("test.mbtiles"));

        let capabilities = wmts(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetCapabilities".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        let capabilities = axum::body::to_bytes(capabilities.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&capabilities).contains(&id));

        let tile = wmts(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetTile".into()),
                ("LAYER".into(), id),
                ("TILEMATRIXSET".into(), "GoogleMapsCompatible".into()),
                ("TILEMATRIX".into(), "0".into()),
                ("TILEROW".into(), "0".into()),
                ("TILECOL".into(), "0".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(tile.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(tile.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            b"tile-data"
        );

        let features = wfs(
            State(app),
            Query(HashMap::from([
                ("SERVICE".into(), "WFS".into()),
                ("REQUEST".into(), "GetFeature".into()),
                ("typeNames".into(), "hkgeotiles:tile_layers".into()),
                ("outputFormat".into(), "application/json".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        let features = axum::body::to_bytes(features.into_body(), usize::MAX)
            .await
            .unwrap();
        let collection: Value = serde_json::from_slice(&features).unwrap();
        assert_eq!(collection["features"].as_array().unwrap().len(), 1);
        assert_eq!(
            collection["features"][0]["properties"]["name"],
            "Test layer"
        );
    }

    #[test]
    fn xml_values_are_escaped() {
        assert_eq!(xml_escape("a&<b>\"'"), "a&amp;&lt;b&gt;&quot;&apos;");
    }
}
