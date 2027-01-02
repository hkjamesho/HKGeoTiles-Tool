//! Local web UI + JSON API (axum). Binds to loopback; POSTs require the per-launch token.

use crate::geo::{self, Crs, Footprint};
use crate::geotiff::GeoTiff;
use crate::jobs::Jobs;
use crate::mbtiles::Reader;
use crate::sources::{self, Config};
use crate::{blocker, crop, quality};
use anyhow::{Context, Result, anyhow, bail};
use async_compression::tokio::bufread::GzipEncoder;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Extension, Path as AxPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use image::{DynamicImage, ImageFormat, RgbaImage, imageops};
use parking_lot::Mutex;
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

#[derive(RustEmbed)]
#[folder = "ui/"]
struct Ui;

type TileCacheKey = (String, u8, u32, u32, u8);

#[derive(Default)]
struct TileCache {
    entries: HashMap<TileCacheKey, Arc<Vec<u8>>>,
    recent: VecDeque<TileCacheKey>,
}

impl TileCache {
    const CAPACITY: usize = 4_096;

    fn get(&mut self, key: &TileCacheKey) -> Option<Arc<Vec<u8>>> {
        let value = self.entries.get(key).cloned()?;
        if let Some(position) = self.recent.iter().position(|item| item == key) {
            let key = self.recent.remove(position).unwrap();
            self.recent.push_back(key);
        }
        Some(value)
    }

    fn invalidate(&mut self, id: &str) {
        self.entries.retain(|key, _| key.0 != id);
        self.recent.retain(|key| key.0 != id);
    }

    fn insert(&mut self, key: TileCacheKey, value: Arc<Vec<u8>>) {
        if self.entries.contains_key(&key) {
            self.entries.insert(key.clone(), value);
            return;
        }
        while self.entries.len() >= Self::CAPACITY {
            if let Some(oldest) = self.recent.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.entries.insert(key.clone(), value);
        self.recent.push_back(key);
    }
}

pub struct App {
    jobs: Jobs,
    token: String,
    lan: bool,
    port: u16,
    tiles: Mutex<HashMap<String, Arc<Reader>>>,
    tile_cache: Mutex<TileCache>,
    admin_hash: Option<[u8; 32]>,
    admin_fold_hash: Option<[u8; 32]>,
    sessions: Mutex<HashMap<String, Instant>>,
    ip_blocks: Mutex<HashMap<String, IpBlock>>,
    work_dir: PathBuf,
}

type St = State<Arc<App>>;

#[derive(Debug)]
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
    if let Some(ip) = client_ip(req.headers()) {
        if let Some(block) = active_ip_block(&app, &ip) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "access blocked", "reason": block.reason})),
            )
                .into_response();
        }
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
        && !has_session(&app, req.headers())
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

async fn public_service_cors(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let public_service = matches!(
        path,
        "/health"
            | "/public/services"
            | "/wmts"
            | "/geoserver/gwc/service/wmts"
            | "/wms"
            | "/geoserver/wms"
            | "/wfs"
            | "/geoserver/ows"
    ) || path.starts_with("/tiles/")
        || path.starts_with("/xyz/");
    let method = req.method().clone();
    let mut response = next.run(req).await;
    if public_service && matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
        if method == Method::OPTIONS && response.status() == StatusCode::METHOD_NOT_ALLOWED {
            *response.status_mut() = StatusCode::NO_CONTENT;
        }
        let headers = response.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, HEAD, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("*"),
        );
    }
    response
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/public/services", get(public_services))
        .route("/tool", get(tool))
        .route("/ui/{*path}", get(static_file))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/security", get(security_status))
        .route("/api/security/blocks", post(manage_ip_block))
        .route("/api/security/scanner-blocks", post(manage_scanner_block))
        .route("/api/state", get(state))
        .route("/api/settings", post(save_settings))
        .route("/api/catalogs", post(catalogs))
        .route("/api/index", post(index_geojson))
        .route("/api/preview", post(preview))
        .route("/api/run", post(run))
        .route("/api/stop", post(stop))
        .route("/api/job", get(job))
        .route("/api/server/status", get(server_status))
        .route("/api/outputs", post(outputs))
        .route("/api/outputs/open", post(open_output))
        .route("/api/outputs/{id}/download", get(download_output))
        .route("/api/outputs/{id}/download-gzip", get(download_output_gzip))
        .route("/api/local/scan", post(local_scan))
        .route("/api/fs/list", post(fs_list))
        .route("/api/manage/list", post(manage_list))
        .route("/api/manage/rename", post(manage_rename))
        .route("/api/manage/delete", post(manage_delete))
        .route("/api/manage/delete-batch", post(manage_delete_batch))
        .route("/api/manage/restore", post(manage_restore))
        .route("/api/manage/purge", post(manage_purge))
        .route("/api/manage/empty-trash", post(manage_empty_trash))
        .route("/api/upload/mbtiles", post(upload_mbtiles))
        .route("/api/upload/progress/{id}", get(upload_progress))
        .route("/api/upload/retry/{id}", post(retry_archive))
        .route("/api/upload/geojson", post(upload_geojson))
        .route("/api/upload/gzip", post(upload_archive))
        .route("/api/upload/zip", post(upload_archive))
        .route("/api/wfs/collections", get(wfs_collections))
        .route("/api/wfs/collections/rename", post(rename_wfs_collection))
        .route(
            "/api/wfs/collections/{id}/download",
            get(download_wfs_collection),
        )
        .route("/api/open", post(open_path))
        .route("/api/crop/preview", post(crop_preview))
        .route("/api/crop/suggest", post(crop_suggest))
        .route("/quality/{job}/{file}", get(quality_file))
        .route("/tiles/{id}/tilejson.json", get(tilejson))
        .route("/tiles/{id}/{z}/{x}/{y}", get(tile))
        .route("/xyz/{id}/{z}/{x}/{y}", get(tile))
        .route("/wmts", get(wmts))
        .route("/geoserver/gwc/service/wmts", get(wmts))
        .route("/wms", get(wms))
        .route("/geoserver/wms", get(wms))
        .route("/wfs", get(wfs))
        .route("/geoserver/ows", get(ows))
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .layer(middleware::from_fn_with_state(
            Arc::new(blocker::Blocker::new(Some(&app.work_dir))),
            blocker::layer,
        ))
        .layer(middleware::from_fn(public_service_cors))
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

async fn public_services(State(app): St, headers: HeaderMap) -> Json<Value> {
    refresh_services(&app).await;
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|v| matches!(*v, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let base = format!("{scheme}://{host}");
    let wfs_layers = geojson_collection_files(&app.work_dir)
        .iter()
        .filter_map(|path| {
            let metadata = geojson_collection_path(&app.work_dir, path).ok()?;
            let id = metadata["id"].as_str()?.to_string();
            Some(json!({
                "id": id,
                "name": metadata["name"].clone(),
                "filename": metadata["filename"].clone(),
                "features": metadata["features"].clone(),
                "size": metadata["size"].clone(),
                "wfs": format!("{base}/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=hkgeotiles:collection_{id}&OUTPUTFORMAT=application/geo%2Bjson"),
                "crs": "OGC:CRS84",
                "projection": "WGS 84"
            }))
        })
        .collect::<Vec<_>>();
    let wfs_count = wfs_layers.len();
    let tiles = app.tiles.lock();
    let mbtiles_count = tiles.len();
    let total_tiles = tiles
        .values()
        .filter_map(|reader| reader.count().ok())
        .sum::<u64>();
    let layers = tiles
        .iter()
        .map(|(id, reader)| {
            let wms = supports_wms(reader.format()).then(|| {
                format!(
                    "{base}/geoserver/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap&LAYERS={id}&CRS=EPSG:3857&BBOX=-20037508,-20037508,20037508,20037508&WIDTH=512&HEIGHT=512&FORMAT={}",
                    tile_mime(reader.format())
                )
            });
            json!({
                "id": id,
                "name": reader.metadata.get("name").map(String::as_str).unwrap_or(id),
                "xyz": xyz_template(&base, id, reader.format()),
                "wmts": format!("{base}/geoserver/gwc/service/wmts?SERVICE=WMTS&REQUEST=GetTile&VERSION=1.0.0&LAYER={id}&STYLE=default&TILEMATRIXSET=EPSG:3857&TILEMATRIX={{TileMatrix}}&TILEROW={{TileRow}}&TILECOL={{TileCol}}&FORMAT=image/png"),
                "wms": wms,
                "crs": "EPSG:3857",
                "projection": "Web Mercator"
            })
        })
        .collect::<Vec<_>>();
    let suggestion = if mbtiles_count == 0 && wfs_count == 0 {
        "Add an MBTiles file or upload GeoJSON to publish map services."
    } else if mbtiles_count > 0 && total_tiles == 0 {
        "Registered MBTiles are empty. Rebuild or verify the tile database."
    } else {
        "Publish verified MBTiles or upload GeoJSON; refresh status after changes."
    };
    Json(json!({
        "status": "online",
        "version": env!("CARGO_PKG_VERSION"),
        "registered_layers": mbtiles_count + wfs_count,
        "mbtiles": mbtiles_count,
        "wfs_collections": wfs_count,
        "wfs": true,
        "total_tiles": total_tiles,
        "suggestion": suggestion,
        "endpoints": {
            "xyz": format!("{base}/xyz/{{layer_id}}/{{z}}/{{x}}/{{y}}.{{png|jpg|webp}}"),
            "wmts": format!("{base}/geoserver/gwc/service/wmts?SERVICE=WMTS&REQUEST=GetCapabilities"),
            "wms": format!("{base}/geoserver/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetCapabilities"),
            "wfs": format!("{base}/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetCapabilities"),
            "wfs_features": format!("{base}/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=hkgeotiles:uploaded_features&OUTPUTFORMAT=application/geo%2Bjson")
        },
        "layers": layers,
        "wfs_layers": wfs_layers
    }))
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

fn local_source_upload_root(app: &App) -> PathBuf {
    if app.lan && app.work_dir.starts_with("/private") {
        PathBuf::from("/private/local")
    } else if let Some(parent) = app.work_dir.parent() {
        parent.join("local")
    } else {
        std::env::temp_dir().join("local")
    }
}

async fn state(State(app): St) -> Json<Value> {
    let (settings, ui) = load_persisted_settings().unwrap_or((None, json!({})));
    let upload_root = local_source_upload_root(&app);
    Json(json!({
        "app": "HKGeotiles Tool", "version": env!("CARGO_PKG_VERSION"),
        "public": app.lan,
        "mode": if app.lan { "server" } else { "standalone" },
        "auth_required": !standalone_auto_auth(app.lan),
        "upload_root": upload_root,
        "defaults": Config::default(), "settings": settings, "ui": ui,
        "attribution": crate::ATTRIBUTION, "os": std::env::consts::OS,
        "historical": sources::historical_catalog().unwrap_or_default(),
    }))
}

fn load_persisted_settings_from(path: &Path) -> Result<(Option<Config>, Value)> {
    let conn = rusqlite::Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (key TEXT PRIMARY KEY, data TEXT NOT NULL, updated_at INTEGER NOT NULL);",
    )?;
    let config = conn
        .query_row(
            "SELECT data FROM app_settings WHERE key='config'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|data| serde_json::from_str(&data).ok());
    let ui = conn
        .query_row("SELECT data FROM app_settings WHERE key='ui'", [], |row| {
            row.get::<_, String>(0)
        })
        .ok()
        .and_then(|data| serde_json::from_str(&data).ok())
        .unwrap_or_else(|| json!({}));
    Ok((config, ui))
}

fn load_persisted_settings() -> Result<(Option<Config>, Value)> {
    load_persisted_settings_from(&auth_session_path())
}

fn persist_settings_to(path: &Path, config: &Config, ui: &Value) -> Result<i64> {
    let conn = rusqlite::Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (key TEXT PRIMARY KEY, data TEXT NOT NULL, updated_at INTEGER NOT NULL);",
    )?;
    let now = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT INTO app_settings(key,data,updated_at) VALUES('config',?1,?2) ON CONFLICT(key) DO UPDATE SET data=excluded.data, updated_at=excluded.updated_at",
        rusqlite::params![serde_json::to_string(config)?, now],
    )?;
    conn.execute(
        "INSERT INTO app_settings(key,data,updated_at) VALUES('ui',?1,?2) ON CONFLICT(key) DO UPDATE SET data=excluded.data, updated_at=excluded.updated_at",
        rusqlite::params![serde_json::to_string(ui)?, now],
    )?;
    Ok(now)
}

#[derive(Deserialize)]
struct SaveSettings {
    config: Config,
    #[serde(default)]
    ui: Value,
}

async fn save_settings(Json(body): Json<SaveSettings>) -> ApiResult {
    body.config.validate()?;
    blocking(move || {
        let now = persist_settings_to(&auth_session_path(), &body.config, &body.ui)?;
        Ok(json!({"ok": true, "saved_at": now}))
    })
    .await
    .map(Json)
    .map_err(Into::into)
}

fn auth_session_path() -> PathBuf {
    if let Ok(path) = std::env::var("RAILWAY_VOLUME_MOUNT_PATH") {
        let dir = PathBuf::from(path);
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir.join("hkgeotiles-auth.db");
        }
    }
    if Path::new("/private").is_dir() {
        return PathBuf::from("/private/hkgeotiles-auth.db");
    }
    std::env::temp_dir().join("hkgeotiles-auth.db")
}

fn persistent_session_store(session: &str, expires_at: u64) -> Result<()> {
    let conn = rusqlite::Connection::open(auth_session_path())?;
    conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS sessions (token TEXT PRIMARY KEY, expires_at INTEGER NOT NULL);")?;
    conn.execute(
        "INSERT OR REPLACE INTO sessions (token, expires_at) VALUES (?1, ?2)",
        rusqlite::params![session, expires_at as i64],
    )?;
    conn.execute(
        "DELETE FROM sessions WHERE expires_at <= ?1",
        rusqlite::params![chrono::Utc::now().timestamp()],
    )?;
    Ok(())
}

fn persistent_session_valid(session: &str) -> bool {
    let Ok(conn) = rusqlite::Connection::open(auth_session_path()) else {
        return false;
    };
    let _ = conn.execute_batch("CREATE TABLE IF NOT EXISTS sessions (token TEXT PRIMARY KEY, expires_at INTEGER NOT NULL);");
    conn.query_row(
        "SELECT 1 FROM sessions WHERE token=?1 AND expires_at>?2",
        rusqlite::params![session, chrono::Utc::now().timestamp()],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

fn persistent_session_delete(session: &str) -> Result<()> {
    let conn = rusqlite::Connection::open(auth_session_path())?;
    conn.execute(
        "DELETE FROM sessions WHERE token=?1",
        rusqlite::params![session],
    )?;
    Ok(())
}

fn cookie_session(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|cookie| {
            cookie.split(';').find_map(|part| {
                let (key, value) = part.trim().split_once('=')?;
                (key == "hkgeotiles_session").then(|| value.to_string())
            })
        })
}

fn presented_credentials(headers: &HeaderMap) -> Vec<String> {
    let mut tokens = Vec::new();
    if let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        tokens.push(token.to_string());
    }
    if let Some(token) = headers
        .get("x-app-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        tokens.push(token.to_string());
    }
    if let Some(token) = cookie_session(headers) {
        tokens.push(token);
    }
    tokens
}

fn session_key(app: &App) -> Option<[u8; 32]> {
    let hash = app.admin_hash?;
    let mut hasher = Sha256::new();
    hasher.update(b"hkgeotiles-session-v1");
    hasher.update(hash);
    Some(hasher.finalize().into())
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        key_block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_key = [0x36u8; 64];
    let mut outer_key = [0x5cu8; 64];
    for (i, byte) in key_block.iter().enumerate() {
        inner_key[i] ^= byte;
        outer_key[i] ^= byte;
    }
    let mut inner = Sha256::new();
    inner.update(inner_key);
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_key);
    outer.update(inner);
    outer.finalize().into()
}

fn issue_session(app: &App) -> String {
    let expires_at = chrono::Utc::now().timestamp() as u64 + 12 * 60 * 60;
    let payload = format!("{expires_at}.{}", new_token());
    let mac = session_key(app)
        .map(|key| hex::encode(hmac_sha256(&key, payload.as_bytes())))
        .unwrap_or_default();
    format!("{payload}.{mac}")
}

fn session_revoked(session: &str) -> bool {
    let Ok(conn) = rusqlite::Connection::open(auth_session_path()) else {
        return false;
    };
    let _ = conn.execute_batch("CREATE TABLE IF NOT EXISTS revoked_sessions (token TEXT PRIMARY KEY, expires_at INTEGER NOT NULL);");
    conn.query_row(
        "SELECT 1 FROM revoked_sessions WHERE token=?1 AND expires_at>?2",
        rusqlite::params![session, chrono::Utc::now().timestamp()],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

fn revoke_session(session: &str) -> Result<()> {
    let conn = rusqlite::Connection::open(auth_session_path())?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS revoked_sessions (token TEXT PRIMARY KEY, expires_at INTEGER NOT NULL);")?;
    let expires_at = chrono::Utc::now().timestamp() + 12 * 60 * 60;
    conn.execute(
        "INSERT OR REPLACE INTO revoked_sessions (token, expires_at) VALUES (?1, ?2)",
        rusqlite::params![session, expires_at],
    )?;
    Ok(())
}

fn signed_session_valid(app: &App, session: &str) -> bool {
    let Some(key) = session_key(app) else {
        return false;
    };
    let Some((payload, mac_hex)) = session.rsplit_once('.') else {
        return false;
    };
    let Some((expires_at, _)) = payload.split_once('.') else {
        return false;
    };
    let Ok(expires_at) = expires_at.parse::<u64>() else {
        return false;
    };
    if expires_at <= chrono::Utc::now().timestamp() as u64 || session_revoked(session) {
        return false;
    }
    let Ok(mac) = hex::decode(mac_hex) else {
        return false;
    };
    if mac.len() != 32 {
        return false;
    }
    let expected = hmac_sha256(&key, payload.as_bytes());
    expected
        .iter()
        .zip(mac.iter())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

fn stored_session_valid(app: &App, session: &str) -> bool {
    let now = Instant::now();
    let mut sessions = app.sessions.lock();
    sessions.retain(|_, expires| *expires > now);
    sessions.contains_key(session) || persistent_session_valid(session)
}

fn credential_accepted(app: &App, token: &str) -> bool {
    token == app.token || signed_session_valid(app, token) || stored_session_valid(app, token)
}

fn has_session(app: &App, headers: &HeaderMap) -> bool {
    presented_credentials(headers)
        .iter()
        .any(|token| credential_accepted(app, token))
}

fn durable_token(app: &App, headers: &HeaderMap) -> Option<String> {
    presented_credentials(headers).into_iter().find(|token| {
        signed_session_valid(app, token) || stored_session_valid(app, token) || token == &app.token
    })
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

#[derive(Default)]
struct LoginFailures {
    count: u8,
    blocked_until: Option<Instant>,
    last_failed_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct IpBlock {
    ip: String,
    created_at: i64,
    expires_at: Option<i64>,
    reason: String,
}

#[derive(Deserialize)]
struct IpBlockRequest {
    action: Option<String>,
    ip: String,
    duration_seconds: Option<u64>,
    reason: Option<String>,
}

fn login_failures() -> &'static Mutex<HashMap<String, LoginFailures>> {
    static FAILURES: OnceLock<Mutex<HashMap<String, LoginFailures>>> = OnceLock::new();
    FAILURES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn client_ip(headers: &HeaderMap) -> Option<String> {
    blocker::client_ip(headers).map(|ip| ip.to_string())
}

fn login_client(headers: &HeaderMap) -> String {
    client_ip(headers).unwrap_or_else(|| "local".to_string())
}

fn active_ip_block(app: &App, ip: &str) -> Option<IpBlock> {
    let client: IpAddr = ip.parse().ok()?;
    let now = chrono::Utc::now().timestamp();
    app.ip_blocks
        .lock()
        .values()
        .find(|block| {
            (block.ip.parse::<IpAddr>().ok() == Some(client)
                || blocker::in_range(client, &block.ip))
                && block.expires_at.is_none_or(|expires_at| expires_at > now)
        })
        .cloned()
}

fn login_blocked(client: &str) -> Option<u64> {
    let now = Instant::now();
    let mut failures = login_failures().lock();
    let entry = failures.entry(client.to_string()).or_default();
    if let Some(until) = entry.blocked_until {
        if until > now {
            return Some((until - now).as_secs().max(1));
        }
        *entry = LoginFailures::default();
    }
    None
}

const LOGIN_FAILURE_WINDOW_SECONDS: i64 = 15 * 60;
const LOGIN_BLOCK_SECONDS: u64 = 15 * 60;

fn record_login_failure(client: &str) {
    let mut failures = login_failures().lock();
    let now = chrono::Utc::now().timestamp();
    failures.retain(|_, entry| {
        entry
            .blocked_until
            .is_some_and(|until| until > Instant::now())
            || now.saturating_sub(entry.last_failed_at) < LOGIN_FAILURE_WINDOW_SECONDS
    });
    let entry = failures.entry(client.to_string()).or_default();
    if now.saturating_sub(entry.last_failed_at) >= LOGIN_FAILURE_WINDOW_SECONDS {
        *entry = LoginFailures::default();
    }
    entry.count = entry.count.saturating_add(1);
    entry.last_failed_at = now;
    if entry.count >= 5 {
        entry.blocked_until = Some(Instant::now() + Duration::from_secs(LOGIN_BLOCK_SECONDS));
    }
    if failures.len() > 4096 {
        let remove = failures
            .iter()
            .filter(|(ip, _)| ip.as_str() != client)
            .min_by_key(|(_, entry)| entry.last_failed_at)
            .map(|(ip, _)| ip.clone());
        if let Some(remove) = remove {
            failures.remove(&remove);
        }
    }
}

fn ip_blocks_path(work_dir: &Path) -> PathBuf {
    work_dir.join(".hkgeotiles-ip-blocks.json")
}

fn load_ip_blocks(work_dir: &Path) -> HashMap<String, IpBlock> {
    let Ok(data) = std::fs::read(ip_blocks_path(work_dir)) else {
        return HashMap::new();
    };
    serde_json::from_slice::<Vec<IpBlock>>(&data)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|block| {
            if !blocker::ip_selector_valid(&block.ip) {
                return None;
            }
            Some((block.ip.clone(), block))
        })
        .collect()
}

fn save_ip_blocks(work_dir: &Path, blocks: &HashMap<String, IpBlock>) -> Result<()> {
    std::fs::create_dir_all(work_dir)?;
    let path = ip_blocks_path(work_dir);
    let temp_path = path.with_extension("json.tmp");
    let mut values: Vec<_> = blocks.values().cloned().collect();
    values.sort_by(|left, right| left.ip.cmp(&right.ip));
    std::fs::write(&temp_path, serde_json::to_vec_pretty(&values)?)?;
    std::fs::rename(temp_path, path)?;
    Ok(())
}

async fn security_status(
    State(app): St,
    Extension(scanner): Extension<Arc<blocker::Blocker>>,
    headers: HeaderMap,
) -> Json<Value> {
    let now = chrono::Utc::now().timestamp();
    let mut attempts: Vec<Value> = login_failures()
        .lock()
        .iter()
        .filter(|(_, entry)| entry.count > 0)
        .map(|(ip, entry)| {
            json!({
                "ip": ip,
                "failures": entry.count,
                "last_failed_at": entry.last_failed_at,
                "blocked_seconds": entry.blocked_until
                    .map(|until| until.saturating_duration_since(Instant::now()).as_secs())
                    .filter(|seconds| *seconds > 0)
                    .unwrap_or(0),
            })
        })
        .collect();
    attempts.sort_by(|left, right| {
        right["last_failed_at"]
            .as_i64()
            .cmp(&left["last_failed_at"].as_i64())
    });
    attempts.truncate(100);
    let mut blocks: Vec<IpBlock> = app
        .ip_blocks
        .lock()
        .values()
        .filter(|block| block.expires_at.is_none_or(|expires_at| expires_at > now))
        .cloned()
        .collect();
    blocks.sort_by(|left, right| left.ip.cmp(&right.ip));
    Json(json!({
        "client_ip": client_ip(&headers),
        "attempts": attempts,
        "blocks": blocks,
        "scanner_blocks": scanner.current_blocks(),
        "scanner_events": scanner.recent_events(),
    }))
}

#[derive(Deserialize)]
struct RemoveScannerBlock {
    ip: String,
}

async fn manage_scanner_block(
    Extension(scanner): Extension<Arc<blocker::Blocker>>,
    Json(body): Json<RemoveScannerBlock>,
) -> ApiResult {
    let ip = body
        .ip
        .parse::<IpAddr>()
        .map_err(|_| anyhow!("Enter a valid scanner-block IP address."))?;
    Ok(Json(json!({"ok": true, "removed": scanner.remove(ip)})))
}

async fn manage_ip_block(State(app): St, Json(body): Json<IpBlockRequest>) -> ApiResult {
    let ip = body.ip.trim().to_string();
    if !blocker::ip_selector_valid(&ip) {
        return Err(anyhow!("Enter a valid IP address or CIDR range.").into());
    }
    let mut blocks = app.ip_blocks.lock();
    match body.action.as_deref().unwrap_or("add") {
        "remove" => {
            let removed = blocks.remove(&ip);
            if let Err(error) = save_ip_blocks(&app.work_dir, &blocks) {
                if let Some(block) = removed {
                    blocks.insert(ip, block);
                }
                return Err(error.into());
            }
            Ok(Json(json!({"ok": true, "removed": removed.is_some()})))
        }
        "add" => {
            let duration = body.duration_seconds.unwrap_or(86_400);
            if duration > 365 * 24 * 60 * 60 {
                return Err(anyhow!("Block duration cannot exceed 365 days.").into());
            }
            let now = chrono::Utc::now().timestamp();
            let block = IpBlock {
                ip: ip.clone(),
                created_at: now,
                expires_at: (duration > 0).then_some(now + duration as i64),
                reason: body
                    .reason
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .take(200)
                    .collect(),
            };
            let previous = blocks.insert(ip.clone(), block.clone());
            if let Err(error) = save_ip_blocks(&app.work_dir, &blocks) {
                if let Some(previous) = previous {
                    blocks.insert(ip, previous);
                } else {
                    blocks.remove(&ip);
                }
                return Err(error.into());
            }
            Ok(Json(json!({"ok": true, "block": block})))
        }
        _ => Err(anyhow!("Action must be add or remove.").into()),
    }
}

fn normalize_password(password: &str) -> String {
    let mut normalized = String::with_capacity(password.len());
    for c in password.trim().chars() {
        if matches!(
            c,
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{00a0}'
        ) {
            continue;
        }
        if ('\u{ff01}'..='\u{ff5e}').contains(&c) {
            if let Some(ascii) = char::from_u32(c as u32 - 0xfee0) {
                normalized.push(ascii);
                continue;
            }
        }
        normalized.push(c);
    }
    normalized.trim().to_string()
}

fn password_digest(password: &str) -> [u8; 32] {
    Sha256::digest(normalize_password(password).as_bytes()).into()
}

fn password_fold_digest(password: &str) -> [u8; 32] {
    Sha256::digest(normalize_password(password).to_ascii_lowercase().as_bytes()).into()
}

fn password_matches(app: &App, password: &str) -> bool {
    let actual = password_digest(password);
    let folded = password_fold_digest(password);
    app.admin_hash.is_some_and(|expected| {
        actual
            .iter()
            .zip(expected.iter())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
    }) || app.admin_fold_hash.is_some_and(|expected| {
        folded
            .iter()
            .zip(expected.iter())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
    })
}

fn configured_admin_password() -> Option<String> {
    std::env::var("HKGEOTILES_ADMIN_PASSWORD")
        .ok()
        .filter(|password| !password.is_empty())
}

fn standalone_auto_auth_for(public: bool, password_configured: bool) -> bool {
    !public && !password_configured
}

fn standalone_auto_auth(public: bool) -> bool {
    standalone_auto_auth_for(public, configured_admin_password().is_some())
}

async fn auth_session(State(app): St, headers: HeaderMap) -> Response {
    let token = durable_token(&app, &headers)
        .or_else(|| standalone_auto_auth(app.lan).then(|| app.token.clone()));
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "authenticated": token.is_some(),
            "token": token,
            "mode": if app.lan { "server" } else { "standalone" },
            "auth_required": !standalone_auto_auth(app.lan)
        })),
    )
        .into_response()
}

async fn auth_login(State(app): St, headers: HeaderMap, Json(body): Json<LoginBody>) -> Response {
    let client = login_client(&headers);
    if let Some(retry_after) = login_blocked(&client) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_after.to_string())],
            Json(json!({"error": "too many login attempts"})),
        )
            .into_response();
    }
    if !password_matches(&app, &body.password) {
        record_login_failure(&client);
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid admin password"})),
        )
            .into_response();
    }
    login_failures().lock().remove(&client);
    let session = issue_session(&app);
    app.sessions.lock().insert(
        session.clone(),
        Instant::now() + Duration::from_secs(12 * 60 * 60),
    );
    let expires_at = chrono::Utc::now().timestamp() as u64 + 12 * 60 * 60;
    let _ = persistent_session_store(&session, expires_at);
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"));
    let cookie = format!(
        "hkgeotiles_session={session}; HttpOnly; SameSite=Lax; Path=/; Max-Age=43200{}",
        if secure { "; Secure" } else { "" }
    );
    let mut response = Json(json!({"ok": true, "token": session})).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let Ok(cookie) = HeaderValue::from_str(&cookie) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "could not create session cookie"})),
        )
            .into_response();
    };
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

async fn auth_logout(State(app): St, headers: HeaderMap) -> Response {
    for session in presented_credentials(&headers) {
        app.sessions.lock().remove(&session);
        let _ = persistent_session_delete(&session);
        let _ = revoke_session(&session);
    }
    let mut response = Json(json!({"ok": true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("hkgeotiles_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0"),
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

const UPLOADED_SOURCE_MARKER: &str = ".hkgeotiles-uploaded-source";

fn cleanup_uploaded_sources(config: &Config, upload_root: &Path) -> Result<Vec<PathBuf>> {
    if !config.mbtiles || config.source != "local" {
        return Ok(Vec::new());
    }
    let upload_root = upload_root.canonicalize()?;
    let mut removed = Vec::new();
    for path in &config.local_paths {
        let path = sources::expand(path);
        let Ok(canonical) = path.canonicalize() else {
            continue;
        };
        if canonical == upload_root || !canonical.starts_with(&upload_root) {
            continue;
        }
        let package = canonical.ancestors().find(|candidate| {
            candidate.parent() == Some(upload_root.as_path())
                && candidate.join(UPLOADED_SOURCE_MARKER).is_file()
        });
        let Some(package) = package else {
            continue;
        };
        let package = package.to_path_buf();
        if !removed.contains(&package) {
            std::fs::remove_dir_all(&package)?;
            removed.push(package);
        }
    }
    Ok(removed)
}

async fn run(State(app): St, Json(b): Json<Value>) -> ApiResult {
    let action = b["action"].as_str().unwrap_or("run").to_string();
    let c: Config = serde_json::from_value(b["config"].clone())?;
    match action.as_str() {
        "run" => {
            c.validate()?;
            let service = app.clone();
            let upload_root = local_source_upload_root(&service);
            app.jobs.start("run", move |ctx| {
                let ctx = ctx.clone().with_publish_hook(publish_hook(service.clone()));
                let result = sources::run(&c, &ctx)?;
                match cleanup_uploaded_sources(&c, &upload_root) {
                    Ok(paths) if paths.is_empty() => {}
                    Ok(paths) => {
                        for path in &paths {
                            ctx.cleaned_source(path);
                        }
                        ctx.log(&format!(
                            "已清理 {} 個已完成轉換的上傳圖源資料夾。",
                            paths.len()
                        ));
                    }
                    Err(error) => {
                        ctx.log(&format!("MBTiles 已完成，但清理上傳圖源失敗：{error:#}"))
                    }
                }
                Ok(result)
            })?
        }
        "pack" => {
            let service = app.clone();
            app.jobs.start("pack", move |ctx| {
                let ctx = ctx.clone().with_publish_hook(publish_hook(service.clone()));
                sources::pack_existing(&c, &ctx)
            })?
        }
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

async fn server_status(State(app): St) -> Json<Value> {
    refresh_services(&app).await;
    let tiles = app.tiles.lock();
    let mbtiles = tiles.len();
    let total_tiles = tiles
        .values()
        .filter_map(|reader| reader.count().ok())
        .sum::<u64>();
    let suggestion = if mbtiles == 0 {
        "尚未註冊 MBTiles；請重新整理輸出或開啟 MBTiles。"
    } else if total_tiles == 0 {
        "已註冊檔案但沒有圖磚；請核對 MBTiles 或重新打包。"
    } else {
        "服務正常；可繼續預覽或下載圖層。"
    };
    Json(json!({
        "status": "online",
        "version": env!("CARGO_PKG_VERSION"),
        "registered_layers": mbtiles,
        "mbtiles": mbtiles,
        "wfs": true,
        "total_tiles": total_tiles,
        "suggestion": suggestion,
        "job": serde_json::to_value(app.jobs.status()).unwrap_or_default(),
    }))
}

fn path_id(p: &Path) -> String {
    hex::encode(&Sha256::digest(p.display().to_string().as_bytes())[..8])
}

fn mbtiles_id(p: &Path) -> Result<String> {
    let conn = rusqlite::Connection::open_with_flags(
        p,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(conn
        .query_row(
            "SELECT value FROM metadata WHERE name='hk_geotiles_id'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .filter(|id| id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or_else(|| path_id(p)))
}

fn tile_id(p: &Path) -> String {
    if p.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mbtiles"))
    {
        mbtiles_id(p).unwrap_or_else(|_| path_id(p))
    } else {
        let Ok(bytes) = std::fs::read(p) else {
            return path_id(p);
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return path_id(p);
        };
        value
            .get("hkgeotiles_id")
            .and_then(Value::as_str)
            .filter(|id| id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .map(str::to_string)
            .unwrap_or_else(|| path_id(p))
    }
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

fn publish_hook(app: Arc<App>) -> crate::jobs::PublishHook {
    Arc::new(move |path| {
        sources::verify_published_mbtiles(path)?;
        register(&app, path).map(|_| ())
    })
}

fn published_files(work: &Path) -> Vec<PathBuf> {
    let mut files = vec![];
    find_files(&work.join("publish"), &[".mbtiles"], 0, &mut files);
    files.retain(|path| sources::verify_published_mbtiles(path).is_ok());
    files
}

fn is_published_reader_path(path: &Path) -> bool {
    path.parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        == Some("publish")
}

fn is_published_reader(reader: &Reader) -> bool {
    reader
        .path()
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        == Some("publish")
}

fn drop_removed_published(app: &App) {
    let stale = app
        .tiles
        .lock()
        .iter()
        .filter_map(|(id, reader)| {
            (is_published_reader(reader) && !reader.path().is_file()).then(|| id.clone())
        })
        .collect::<Vec<_>>();
    if stale.is_empty() {
        return;
    }
    let mut tiles = app.tiles.lock();
    for id in stale {
        tiles.remove(&id);
        app.tile_cache.lock().invalidate(&id);
    }
}

fn refresh_published_services(app: &App) -> usize {
    let files = published_files(&app.work_dir);
    let registered = app
        .tiles
        .lock()
        .iter()
        .map(|(id, reader)| {
            let meta = std::fs::metadata(reader.path()).ok();
            (
                id.clone(),
                (
                    reader.path().to_path_buf(),
                    meta.as_ref().map(|item| item.len()),
                    meta.and_then(|item| item.modified().ok()),
                ),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut live = HashSet::new();
    for path in &files {
        let id = tile_id(path);
        live.insert(id.clone());
        let meta = std::fs::metadata(path).ok();
        let changed = match registered.get(&id) {
            Some((registered_path, len, modified)) => {
                registered_path != path
                    || meta.as_ref().map(|item| item.len()) != *len
                    || meta.and_then(|item| item.modified().ok()) != *modified
            }
            None => true,
        };
        if changed {
            let _ = register(app, path);
        }
    }
    let stale = app
        .tiles
        .lock()
        .iter()
        .filter_map(|(id, reader)| {
            (is_published_reader(reader) && !live.contains(id)).then(|| id.clone())
        })
        .collect::<Vec<_>>();
    let mut tiles = app.tiles.lock();
    for id in stale {
        tiles.remove(&id);
        app.tile_cache.lock().invalidate(&id);
    }
    live.len()
}

async fn refresh_services(app: &Arc<App>) {
    let app = app.clone();
    let _ = blocking(move || {
        refresh_published_services(&app);
        Ok(())
    })
    .await;
}

fn sync_published_services(app: &App, work: &Path) -> usize {
    let files = published_files(work);
    let mut live = HashSet::new();
    for path in &files {
        if let Ok(output) = register(app, path) {
            if let Some(id) = output.get("id").and_then(Value::as_str) {
                live.insert(id.to_string());
            }
        }
    }
    let stale = app
        .tiles
        .lock()
        .iter()
        .filter_map(|(id, reader)| {
            let in_publish = reader
                .path()
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                == Some("publish");
            (in_publish && !live.contains(id)).then(|| id.clone())
        })
        .collect::<Vec<_>>();
    let mut tiles = app.tiles.lock();
    for id in stale {
        tiles.remove(&id);
        app.tile_cache.lock().invalidate(&id);
    }
    live.len()
}

/// Register an MBTiles file with the preview tile server and describe it.
fn register(app: &App, p: &Path) -> Result<Value> {
    // Reopen on every output scan. SQLite handles remain attached to the old
    // inode after atomic MBTiles replacement, so a path-only cache serves stale
    // tiles after repacking.
    let mut r = Arc::new(Reader::open(p)?);
    let persisted = r
        .metadata
        .get("hk_geotiles_id")
        .filter(|id| id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .cloned();
    let mut id = persisted.clone().unwrap_or_else(|| tile_id(p));
    {
        let mut t = app.tiles.lock();
        if t.contains_key(&id) && t.get(&id).is_some_and(|existing| existing.path() != p) {
            let mut n = 0u32;
            id = loop {
                let candidate = if n == 0 {
                    path_id(p)
                } else {
                    hex::encode(&Sha256::digest(format!("{}#{}", p.display(), n).as_bytes())[..8])
                };
                if !t.contains_key(&candidate) {
                    break candidate;
                }
                n = n.saturating_add(1);
            };
            let conn = rusqlite::Connection::open(p)?;
            conn.execute(
                "INSERT INTO metadata(name,value) VALUES('hk_geotiles_id',?1) ON CONFLICT(name) DO UPDATE SET value=excluded.value",
                rusqlite::params![&id],
            )?;
            r = Arc::new(Reader::open(p)?);
        }
        t.insert(id.clone(), r.clone());
        app.tile_cache.lock().invalidate(&id);
    }
    let m = std::fs::metadata(p)?;
    let modified = m.modified().ok();
    let revision = modified
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("{}-{}", d.as_secs(), d.subsec_nanos()))
        .unwrap_or_else(|| "unknown".into());
    let wmts_format = "image/png";
    Ok(json!({
        "id": id, "path": p.display().to_string(), "name": p.file_name().unwrap().to_string_lossy(),
        "size": m.len(), "modified": modified.map(|t| chrono::DateTime::<chrono::Local>::from(t).to_rfc3339()),
        "metadata": r.metadata,         "tiles": format!("/tiles/{id}/{{z}}/{{x}}/{{y}}.{}?v={}-{}", tile_extension(r.format()), m.len(), revision),
        "xyz": xyz_template("", &id, r.format()),
        "download": format!("/api/outputs/{id}/download"),
        "download_gzip": format!("/api/outputs/{id}/download-gzip"),
        "wmts": format!("/geoserver/gwc/service/wmts?SERVICE=WMTS&REQUEST=GetTile&VERSION=1.0.0&LAYER={id}&STYLE=default&TILEMATRIXSET=EPSG:3857&TILEMATRIX={{TileMatrix}}&TILEROW={{TileRow}}&TILECOL={{TileCol}}&FORMAT={wmts_format}"),
        "wms": supports_wms(r.format()).then_some("/geoserver/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap"),
        "crs": "EPSG:3857",
        "projection": "Web Mercator",
    }))
}

async fn download_output(State(app): St, AxPath(id): AxPath<String>) -> ApiResult<Response> {
    download_response(&app, &id, false).await
}

async fn download_output_gzip(State(app): St, AxPath(id): AxPath<String>) -> ApiResult<Response> {
    download_response(&app, &id, true).await
}

async fn download_response(app: &App, id: &str, gzip: bool) -> ApiResult<Response> {
    let reader = reader(&app, &id).ok_or_else(|| anyhow!("unknown output"))?;
    let path = reader.path().to_path_buf();
    let file = tokio::fs::File::open(&path).await?;
    let size = file.metadata().await?.len();
    let body = if gzip {
        Body::from_stream(tokio_util::io::ReaderStream::new(GzipEncoder::new(
            tokio::io::BufReader::new(file),
        )))
    } else {
        Body::from_stream(tokio_util::io::ReaderStream::new(
            tokio::io::BufReader::new(file),
        ))
    };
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
    let filename = if gzip {
        format!("{filename}.gz")
    } else {
        filename
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if gzip {
            "application/gzip"
        } else {
            "application/vnd.sqlite3"
        }),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))?,
    );
    if !gzip {
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&size.to_string())?,
        );
    }
    Ok((headers, body).into_response())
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
        find_files(&work.join("publish"), &[".mbtiles"], 0, &mut files);
        files.sort_by_key(|p| {
            std::cmp::Reverse(std::fs::metadata(p).and_then(|m| m.modified()).ok())
        });
        let scanned = files.len();
        let mut outputs = vec![];
        let mut errors = vec![];
        let mut live = HashSet::new();
        for p in files.iter().take(300) {
            match sources::verify_published_mbtiles(p).and_then(|_| register(&app, p)) {
                Ok(output) => {
                    if let Some(id) = output.get("id").and_then(Value::as_str) {
                        live.insert(id.to_string());
                    }
                    outputs.push(output);
                }
                Err(e) => {
                    errors.push(json!({"path": p.display().to_string(), "error": format!("{e:#}")}))
                }
            }
        }
        let stale = app
            .tiles
            .lock()
            .iter()
            .filter_map(|(id, reader)| {
                let in_publish = reader
                    .path()
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    == Some("publish");
                (in_publish && !live.contains(id)).then(|| id.clone())
            })
            .collect::<Vec<_>>();
        {
            let mut tiles = app.tiles.lock();
            for id in stale {
                tiles.remove(&id);
                app.tile_cache.lock().invalidate(&id);
            }
        }
        Ok(json!({
            "outputs": outputs, "scanned": scanned, "errors": errors, "exists": true,
            "folder": work.join("publish").display().to_string(), "limited": scanned > 300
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

fn is_managed_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["mbtiles", "tif", "tiff", "geojson"]
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
}

fn trash_target(path: &Path) -> Result<PathBuf> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("找不到路徑：{}", path.display()))?;
    if metadata.file_type().is_symlink() || (!metadata.is_dir() && !is_managed_file(path)) {
        bail!("只支援資料夾、MBTiles、GeoTIFF 或 GeoJSON 檔案");
    }
    let path = path.canonicalize()?;
    let parent = path.parent().ok_or_else(|| anyhow!("不可刪除磁碟根目錄"))?;
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or_default();
    if name.is_empty() || name.starts_with('.') || name == ".." {
        bail!("不可刪除隱藏資料夾或系統路徑");
    }
    if parent.file_name().and_then(|v| v.to_str()) == Some(".hkgeotiles-trash") {
        bail!("請使用還原功能處理垃圾箱項目");
    }
    Ok(path)
}

fn move_to_trash(path: &Path) -> Result<PathBuf> {
    let path = trash_target(path)?;
    let parent = path.parent().unwrap();
    let trash = parent.join(".hkgeotiles-trash");
    std::fs::create_dir_all(&trash)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let target = trash.join(format!("{}--{name}", new_token()));
    std::fs::rename(&path, &target)
        .with_context(|| format!("無法移至垃圾箱：{}", path.display()))?;
    Ok(target)
}

fn validated_trash_item(path: &Path) -> Result<(PathBuf, std::fs::Metadata)> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("找不到垃圾箱項目：{}", path.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("垃圾箱項目不可為符號連結");
    }
    let path = path.canonicalize()?;
    let trash = path.parent().ok_or_else(|| anyhow!("垃圾箱路徑無效"))?;
    if trash.file_name().and_then(|v| v.to_str()) != Some(".hkgeotiles-trash") {
        bail!("路徑不在 HKGeotiles 垃圾箱");
    }
    let Some((_, name)) = path
        .file_name()
        .and_then(|v| v.to_str())
        .and_then(|v| v.split_once("--"))
    else {
        bail!("垃圾箱項目名稱無效");
    };
    if name.is_empty()
        || name.contains(['/', '\\'])
        || name == "."
        || name == ".."
        || name.starts_with('.')
    {
        bail!("垃圾箱項目名稱無效");
    }
    if !metadata.is_dir() && !is_managed_file(Path::new(name)) {
        bail!("垃圾箱檔案類型無效");
    }
    Ok((path, metadata))
}

fn restore_from_trash(path: &Path) -> Result<PathBuf> {
    let (path, _) = validated_trash_item(path)?;
    let trash = path.parent().ok_or_else(|| anyhow!("垃圾箱路徑無效"))?;
    let Some((_, name)) = path
        .file_name()
        .and_then(|v| v.to_str())
        .and_then(|v| v.split_once("--"))
    else {
        bail!("垃圾箱項目名稱無效");
    };
    let target = trash
        .parent()
        .ok_or_else(|| anyhow!("垃圾箱位置無效"))?
        .join(name);
    if std::fs::symlink_metadata(&target).is_ok() {
        bail!("原位置已有同名項目：{}", target.display());
    }
    std::fs::rename(&path, &target)?;
    Ok(target)
}

fn purge_trash_item(path: &Path) -> Result<PathBuf> {
    let (path, metadata) = validated_trash_item(path)?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(&path)
            .with_context(|| format!("無法永久刪除：{}", path.display()))?;
    } else {
        std::fs::remove_file(&path).with_context(|| format!("無法永久刪除：{}", path.display()))?;
    }
    Ok(path)
}

fn empty_trash(dir: &Path) -> Result<usize> {
    let dir = dir
        .canonicalize()
        .map_err(|_| anyhow!("找不到資料夾：{}", dir.display()))?;
    if !dir.is_dir() {
        bail!("不是資料夾：{}", dir.display());
    }
    if dir.ancestors().any(|ancestor| {
        ancestor.file_name().and_then(|name| name.to_str()) == Some(".hkgeotiles-trash")
    }) {
        bail!("不可清空垃圾箱內部路徑");
    }
    let trash = dir.join(".hkgeotiles-trash");
    if !trash.is_dir() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in std::fs::read_dir(&trash)?.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let Some((_, name)) = path
            .file_name()
            .and_then(|value| value.to_str())
            .and_then(|value| value.split_once("--"))
        else {
            continue;
        };
        if !(metadata.is_dir() || is_managed_file(Path::new(name))) {
            continue;
        }
        purge_trash_item(&path)?;
        removed += 1;
    }
    if std::fs::read_dir(&trash)?.flatten().next().is_none() {
        let _ = std::fs::remove_dir(&trash);
    }
    Ok(removed)
}

async fn manage_list(Json(b): Json<PathBody>) -> ApiResult {
    let dir = if b.path.trim().is_empty() {
        sources::expand("~")
    } else {
        sources::expand(&b.path)
    };
    let result = blocking(move || {
        let dir = dir
            .canonicalize()
            .map_err(|_| anyhow!("找不到資料夾：{}", dir.display()))?;
        if !dir.is_dir() {
            bail!("不是資料夾：{}", dir.display());
        }
        let mut items = Vec::new();
        for entry in std::fs::read_dir(&dir)?.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                items.push(json!({"name": entry.file_name().to_string_lossy(), "path": path.display().to_string(), "directory": true, "size": Value::Null}));
            } else if metadata.is_file() && is_managed_file(&path) {
                items.push(json!({"name": entry.file_name().to_string_lossy(), "path": path.display().to_string(), "directory": false, "size": metadata.len()}));
            }
        }
        items.sort_by(|a, b| {
            (
                !a["directory"].as_bool().unwrap_or(false),
                a["name"].as_str().unwrap_or("").to_lowercase(),
            )
                .cmp(&(
                    !b["directory"].as_bool().unwrap_or(false),
                    b["name"].as_str().unwrap_or("").to_lowercase(),
                ))
        });
        let trash_dir = dir.join(".hkgeotiles-trash");
        let mut trash = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&trash_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some((_, name)) = path
                    .file_name()
                    .and_then(|v| v.to_str())
                    .and_then(|v| v.split_once("--"))
                else {
                    continue;
                };
                let metadata = entry.metadata()?;
                if metadata.is_dir() || is_managed_file(Path::new(name)) {
                    trash.push(json!({"name": name, "path": path.display().to_string(), "directory": metadata.is_dir(), "size": if metadata.is_file() { json!(metadata.len()) } else { Value::Null }}));
                }
            }
        }
        Ok(json!({"path": dir.display().to_string(), "parent": dir.parent().map(|p| p.display().to_string()), "items": items, "trash": trash}))
    })
    .await?;
    Ok(Json(result))
}

#[derive(Deserialize)]
struct RenamePathBody {
    path: String,
    name: String,
}

fn update_asset_identity(path: &Path, id: &str, display_name: &str) -> Result<()> {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("mbtiles") => {
            let conn = rusqlite::Connection::open(path)?;
            conn.execute(
                "INSERT INTO metadata(name,value) VALUES('hk_geotiles_id',?1) ON CONFLICT(name) DO UPDATE SET value=excluded.value",
                rusqlite::params![id],
            )?;
            conn.execute(
                "INSERT INTO metadata(name,value) VALUES('name',?1) ON CONFLICT(name) DO UPDATE SET value=excluded.value",
                rusqlite::params![display_name],
            )?;
            Ok(())
        }
        Some(extension)
            if extension.eq_ignore_ascii_case("geojson")
                || extension.eq_ignore_ascii_case("json") =>
        {
            let mut document: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            document["hkgeotiles_id"] = json!(id);
            document["name"] = json!(display_name);
            std::fs::write(path, serde_json::to_vec_pretty(&document)?)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

async fn manage_rename(State(app): St, Json(body): Json<RenamePathBody>) -> ApiResult {
    let path = sources::expand(&body.path);
    let original_id = tile_id(&path);
    let name = upload_name(&body.name)?;
    let proposed_name = name.clone();
    let persisted_id = original_id.clone();
    let (old, new) = blocking(move || {
        let old = trash_target(&path)?;
        if old.is_dir() {
            bail!("此重新命名工具只支援 MBTiles、GeoTIFF 或 GeoJSON 檔案");
        }
        let old_extension = old.extension().and_then(|extension| extension.to_str());
        let new_extension = Path::new(&proposed_name)
            .extension()
            .and_then(|extension| extension.to_str());
        if !matches!((old_extension, new_extension), (Some(left), Some(right)) if left.eq_ignore_ascii_case(right)) {
            bail!("重新命名必須保留原始副檔名");
        }
        let parent = old.parent().ok_or_else(|| anyhow!("檔案位置無效"))?;
        let new = parent.join(&proposed_name);
        if new.exists() {
            bail!("同名檔案已存在：{proposed_name}");
        }
        std::fs::rename(&old, &new).with_context(|| format!("無法重新命名：{}", old.display()))?;
        let display_name = new
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(&proposed_name);
        if let Err(error) = update_asset_identity(&new, &persisted_id, display_name) {
            let _ = std::fs::rename(&new, &old);
            return Err(error);
        }
        Ok((old, new))
    })
    .await?;

    let canonical_id = tile_id(&old);
    let was_registered = app
        .tiles
        .lock()
        .keys()
        .any(|id| id == &original_id || id == &canonical_id);
    let removed_ids = app
        .tiles
        .lock()
        .iter()
        .filter(|(id, reader)| reader.path() == old || *id == &original_id || *id == &canonical_id)
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    app.tiles
        .lock()
        .retain(|id, reader| reader.path() != old && id != &original_id && id != &canonical_id);
    {
        let mut cache = app.tile_cache.lock();
        for id in removed_ids {
            cache.invalidate(&id);
        }
    }
    let registered = if was_registered {
        register(&app, &new).is_ok()
    } else if is_published_reader_path(&new) {
        sources::verify_published_mbtiles(&new)
            .and_then(|_| register(&app, &new))
            .is_ok()
    } else {
        false
    };
    if new
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mbtiles"))
    {
        refresh_published_services(&app);
    }
    Ok(Json(json!({
        "ok": true,
        "old_path": old.display().to_string(),
        "path": new.display().to_string(),
        "name": new.file_name().and_then(|name| name.to_str()).unwrap_or(&name),
        "registered": registered
    })))
}

async fn manage_delete(State(app): St, Json(b): Json<PathBody>) -> ApiResult {
    let path = sources::expand(&b.path);
    let (result, deleted, is_directory) = blocking(move || {
        let deleted = trash_target(&path)?;
        let is_directory = std::fs::metadata(&deleted)?.is_dir();
        let trashed = move_to_trash(&deleted)?;
        Ok((
            json!({"ok": true, "path": trashed.display().to_string()}),
            deleted,
            is_directory,
        ))
    })
    .await?;
    let removed_ids = app
        .tiles
        .lock()
        .iter()
        .filter(|(_, reader)| {
            reader.path() == deleted || (is_directory && reader.path().starts_with(&deleted))
        })
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    app.tiles.lock().retain(|_, reader| {
        reader.path() != deleted && !(is_directory && reader.path().starts_with(&deleted))
    });
    let mut cache = app.tile_cache.lock();
    for id in removed_ids {
        cache.invalidate(&id);
    }
    Ok(Json(result))
}

#[derive(Deserialize)]
struct PathsBody {
    paths: Vec<String>,
}

async fn manage_delete_batch(State(app): St, Json(body): Json<PathsBody>) -> ApiResult {
    if body.paths.is_empty() {
        return Err(anyhow!("請選取至少一個項目").into());
    }
    if body.paths.len() > 1000 {
        return Err(anyhow!("一次最多刪除 1,000 個項目").into());
    }
    let paths = body
        .paths
        .iter()
        .map(|path| sources::expand(path).canonicalize())
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    for (index, path) in paths.iter().enumerate() {
        if paths[..index]
            .iter()
            .any(|other| path.starts_with(other) || other.starts_with(path))
        {
            return Err(anyhow!("選取項目互相包含：{}", path.display()).into());
        }
    }
    let removed_ids = app
        .tiles
        .lock()
        .iter()
        .filter(|(_, reader)| {
            let registered = reader
                .path()
                .canonicalize()
                .unwrap_or_else(|_| reader.path().to_path_buf());
            paths
                .iter()
                .any(|path| registered == *path || registered.starts_with(path))
        })
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    let paths = blocking(move || {
        for path in &paths {
            move_to_trash(path)?;
        }
        Ok(paths)
    })
    .await?;
    app.tiles.lock().retain(|id, _| !removed_ids.contains(id));
    let mut cache = app.tile_cache.lock();
    for id in removed_ids {
        cache.invalidate(&id);
    }
    Ok(Json(json!({"ok": true, "deleted": paths.len()})))
}

async fn manage_restore(State(app): St, Json(b): Json<PathBody>) -> ApiResult {
    let path = sources::expand(&b.path);
    let restored = blocking(move || restore_from_trash(&path)).await?;
    let is_mbtiles = restored
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mbtiles"));
    if is_mbtiles {
        register(&app, &restored)?;
    }
    Ok(Json(
        json!({"ok": true, "path": restored.display().to_string()}),
    ))
}

async fn manage_purge(Json(b): Json<PathBody>) -> ApiResult {
    let path = sources::expand(&b.path);
    let removed = blocking(move || purge_trash_item(&path)).await?;
    Ok(Json(
        json!({"ok": true, "path": removed.display().to_string()}),
    ))
}

async fn manage_empty_trash(Json(b): Json<PathBody>) -> ApiResult {
    let dir = if b.path.trim().is_empty() {
        sources::expand("~")
    } else {
        sources::expand(&b.path)
    };
    let removed = blocking(move || empty_trash(&dir)).await?;
    Ok(Json(json!({"ok": true, "removed": removed})))
}

const MAX_UPLOAD_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const MAX_GEOJSON_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_GEOJSON_FEATURES: usize = 100_000;
const MAX_GZIP_EXTRACT_BYTES: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
    #[serde(default)]
    publish: Option<String>,
    #[serde(default)]
    progress: Option<String>,
}

struct ArchiveUpload {
    name: String,
    decoded_name: String,
    is_zip: bool,
    is_tar: bool,
    upload_dir: PathBuf,
    target_dir: PathBuf,
    compressed_size: u64,
}

fn failed_archives() -> &'static Mutex<HashMap<String, ArchiveUpload>> {
    static FAILED: OnceLock<Mutex<HashMap<String, ArchiveUpload>>> = OnceLock::new();
    FAILED.get_or_init(Mutex::default)
}

fn archive_progresses() -> &'static Mutex<HashMap<String, Value>> {
    static PROGRESSES: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
    PROGRESSES.get_or_init(Mutex::default)
}

fn valid_progress_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn set_archive_progress(id: Option<&str>, progress: Value) {
    let Some(id) = id.filter(|id| valid_progress_id(id)) else {
        return;
    };
    let mut progresses = archive_progresses().lock();
    if progresses.len() >= 256 && !progresses.contains_key(id) {
        progresses.retain(|_, value| value["done"].as_bool() != Some(true));
    }
    if progresses.len() < 256 || progresses.contains_key(id) {
        progresses.insert(id.to_string(), progress);
    }
}

async fn upload_progress(AxPath(id): AxPath<String>) -> ApiResult {
    if !valid_progress_id(&id) {
        return Err(anyhow!("無效的上傳進度識別碼").into());
    }
    let progress = archive_progresses()
        .lock()
        .get(&id)
        .cloned()
        .unwrap_or_else(|| json!({"phase":"waiting","done":false,"percent":0}));
    Ok(Json(progress))
}

fn upload_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty()
        || name.starts_with('.')
        || name.contains(['/', '\\', '\0'])
        || Path::new(name).file_name().and_then(|item| item.to_str()) != Some(name)
    {
        bail!("上傳檔名無效");
    }
    Ok(name.to_string())
}

fn cleanup_stale_archive_uploads(root: &Path) -> Result<usize> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(0);
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type()?.is_dir() && name.starts_with('.') && name.contains(".upload-") {
            std::fs::remove_dir_all(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

async fn save_upload(body: Body, path: &Path, content_length: Option<usize>) -> Result<u64> {
    if content_length.is_some_and(|length| length as u64 > MAX_UPLOAD_BYTES) {
        bail!("上傳檔案超過 32 GiB 上限");
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .await
        .with_context(|| format!("無法建立上傳檔案：{}", path.display()))?;
    let mut stream = body.into_data_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_UPLOAD_BYTES {
            let _ = file.shutdown().await;
            drop(file);
            let _ = tokio::fs::remove_file(path).await;
            bail!("上傳檔案超過 32 GiB 上限");
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    file.sync_all().await?;
    Ok(total)
}

fn gzip_destination(name: &str) -> (String, String, bool) {
    let decoded = name
        .strip_suffix(".gz")
        .or_else(|| name.strip_suffix(".GZ"))
        .unwrap_or(name);
    let is_tar = decoded.to_ascii_lowercase().ends_with(".tar");
    let payload = if is_tar {
        decoded
            .strip_suffix(".tar")
            .or_else(|| decoded.strip_suffix(".TAR"))
            .unwrap_or(decoded)
    } else {
        decoded
    };
    let folder = payload
        .strip_suffix(".mbtiles")
        .or_else(|| payload.strip_suffix(".MBTILES"))
        .unwrap_or(payload)
        .to_string();
    (folder, payload.to_string(), is_tar)
}

async fn upload_mbtiles(
    State(app): St,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult {
    let name = upload_name(&query.name)?;
    if !name.to_ascii_lowercase().ends_with(".mbtiles") {
        return Err(anyhow!("只接受 .mbtiles 檔案").into());
    }
    let publish = app.work_dir.join("publish");
    let target = publish.join(&name);
    if target.exists() {
        return Err(anyhow!("publish 已有同名檔案：{name}").into());
    }
    let partial = publish.join(format!(
        "{}-upload-{}.mbtiles",
        name.trim_end_matches(".mbtiles")
            .trim_end_matches(".MBTILES"),
        new_token()
    ));
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    let size = save_upload(body, &partial, length).await?;
    let cleanup_partial = partial.clone();
    let cleanup_target = target.clone();
    let result = blocking(move || {
        sources::verify_published_mbtiles(&partial)?;
        std::fs::hard_link(&partial, &target)
            .with_context(|| format!("publish 已有同名檔案：{name}"))?;
        std::fs::remove_file(&partial)?;
        let output = register(&app, &target)?;
        Ok(json!({"ok": true, "path": target.display().to_string(), "size": size, "output": output}))
    })
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&cleanup_partial).await;
        let _ = tokio::fs::remove_file(&cleanup_target).await;
    }
    Ok(Json(result?))
}

fn normalize_geojson(value: Value) -> Result<Value> {
    match value.get("type").and_then(Value::as_str) {
        Some("FeatureCollection") => {
            let features = value
                .get("features")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("FeatureCollection 缺少 features 陣列"))?;
            if features.len() > MAX_GEOJSON_FEATURES {
                bail!("GeoJSON 超過 {MAX_GEOJSON_FEATURES} 個 features 上限");
            }
            for (index, feature) in features.iter().enumerate() {
                if feature.get("type").and_then(Value::as_str) != Some("Feature") {
                    bail!("features[{index}] 不是 Feature");
                }
                if !feature.get("geometry").is_some_and(Value::is_object) {
                    bail!("features[{index}] 缺少 geometry");
                }
            }
            Ok(value)
        }
        Some("Feature") => {
            if !value.get("geometry").is_some_and(Value::is_object) {
                bail!("Feature 缺少 geometry");
            }
            Ok(json!({"type": "FeatureCollection", "features": [value]}))
        }
        _ => bail!("只接受 GeoJSON Feature 或 FeatureCollection"),
    }
}

fn geojson_collection_path(work_dir: &Path, path: &Path) -> Result<Value> {
    let bytes = std::fs::read(path)?;
    if bytes.len() as u64 > MAX_GEOJSON_UPLOAD_BYTES {
        bail!("GeoJSON 超過 256 MiB 上限");
    }
    let value: Value = serde_json::from_slice(&bytes).context("GeoJSON 不是有效 JSON")?;
    let collection = normalize_geojson(value)?;
    let count = collection["features"].as_array().map_or(0, Vec::len);
    let filename = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("layer.geojson");
    let name = collection
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(filename);
    let id = tile_id(path);
    Ok(json!({
        "id": id,
        "name": name,
        "filename": filename,
        "path": path.display().to_string(),
        "features": count,
        "size": bytes.len(),
        "wfs": format!("/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=hkgeotiles:collection_{id}&OUTPUTFORMAT=application/geo%2Bjson"),
        "download": format!("/api/wfs/collections/{id}/download"),
        "work": work_dir.display().to_string(),
    }))
}

fn geojson_collection_files(work_dir: &Path) -> Vec<PathBuf> {
    let mut files = vec![];
    find_files(&work_dir.join("wfs"), &[".geojson"], 0, &mut files);
    files.sort();
    files
}

async fn upload_geojson(
    State(app): St,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult {
    let name = upload_name(&query.name)?;
    let lower = name.to_ascii_lowercase();
    if !lower.ends_with(".geojson") && !lower.ends_with(".json") {
        return Err(anyhow!("只接受 .geojson 或 .json 檔案").into());
    }
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > MAX_GEOJSON_UPLOAD_BYTES)
    {
        return Err(anyhow!("GeoJSON 超過 256 MiB 上限").into());
    }
    let folder = app.work_dir.join("wfs");
    let published_name = format!(
        "{}.geojson",
        name.rsplit_once('.')
            .map_or(name.as_str(), |(stem, _)| stem)
    );
    let target = folder.join(&published_name);
    if target.exists() {
        return Err(anyhow!("WFS 已有同名集合：{published_name}").into());
    }
    let partial = folder.join(format!(".{published_name}.upload-{}", new_token()));
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    let size = save_upload(body, &partial, length).await?;
    if size > MAX_GEOJSON_UPLOAD_BYTES {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(anyhow!("GeoJSON 超過 256 MiB 上限").into());
    }
    let cleanup_partial = partial.clone();
    let cleanup_target = target.clone();
    let public_name = query
        .publish
        .unwrap_or_else(|| published_name.trim_end_matches(".geojson").to_string());
    validate_wfs_public_name(&public_name)?;
    let result = blocking(move || {
        let mut collection = normalize_geojson(serde_json::from_slice(&std::fs::read(&partial)?)?)?;
        collection["name"] = json!(public_name);
        collection["hkgeotiles_id"] = json!(path_id(&partial));
        std::fs::write(&partial, serde_json::to_vec(&collection)?)?;
        std::fs::hard_link(&partial, &target)
            .with_context(|| format!("WFS 已有同名集合：{published_name}"))?;
        std::fs::remove_file(&partial)?;
        geojson_collection_path(&app.work_dir, &target)
    })
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&cleanup_partial).await;
        let _ = tokio::fs::remove_file(&cleanup_target).await;
    }
    Ok(Json(json!({"ok": true, "collection": result?})))
}

fn validate_wfs_public_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("發布名稱不可空白");
    }
    if name.chars().count() > 120 {
        bail!("發布名稱最多 120 個字元");
    }
    if name.chars().any(char::is_control) {
        bail!("發布名稱包含不允許的控制字元");
    }
    Ok(name.to_string())
}

#[derive(Deserialize)]
struct RenameWfsBody {
    id: String,
    name: String,
}

async fn rename_wfs_collection(State(app): St, Json(body): Json<RenameWfsBody>) -> ApiResult {
    let public_name = validate_wfs_public_name(&body.name)?;
    let work_dir = app.work_dir.clone();
    let collection = blocking(move || {
        let path = geojson_collection_files(&work_dir)
            .into_iter()
            .find(|path| tile_id(path) == body.id)
            .ok_or_else(|| anyhow!("找不到 WFS 集合"))?;
        let mut document: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        document["name"] = json!(public_name);
        std::fs::write(&path, serde_json::to_vec_pretty(&document)?)?;
        geojson_collection_path(&work_dir, &path)
    })
    .await?;
    Ok(Json(json!({"ok": true, "collection": collection})))
}

async fn wfs_collections(State(app): St) -> ApiResult {
    let work_dir = app.work_dir.clone();
    let collections = blocking(move || {
        Ok(geojson_collection_files(&work_dir)
            .iter()
            .filter_map(|path| geojson_collection_path(&work_dir, path).ok())
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(json!({"collections": collections})))
}

async fn download_wfs_collection(
    State(app): St,
    AxPath(id): AxPath<String>,
) -> ApiResult<Response> {
    let work_dir = app.work_dir.clone();
    let path = blocking(move || {
        geojson_collection_files(&work_dir)
            .into_iter()
            .find(|path| tile_id(path) == id)
            .ok_or_else(|| anyhow!("找不到 WFS 集合"))
    })
    .await?;
    let filename = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("layer.geojson")
        .replace('"', "_");
    let body = tokio::fs::read(&path).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/geo+json".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        body,
    )
        .into_response())
}

async fn upload_archive(
    State(app): St,
    Query(query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult {
    let name = upload_name(&query.name)?;
    let lower_name = name.to_ascii_lowercase();
    let is_zip = lower_name.ends_with(".zip");
    if !lower_name.ends_with(".gz") && !is_zip {
        return Err(anyhow!("只接受 .gz 或 .zip 壓縮檔").into());
    }
    let (folder, decoded_name, is_tar) = if is_zip {
        (
            name[..name.len().saturating_sub(4)].to_string(),
            String::new(),
            false,
        )
    } else {
        gzip_destination(&name)
    };
    if folder.is_empty() || (!is_zip && decoded_name.is_empty()) {
        return Err(anyhow!("壓縮檔名稱無效").into());
    }
    let local = local_source_upload_root(&app);
    let target_dir = local.join(&folder);
    if target_dir.exists() {
        return Err(anyhow!("上傳儲存區已有同名資料夾：{folder}").into());
    }
    let upload_dir = local.join(format!(".{folder}.upload-{}", new_token()));
    let compressed = upload_dir.join(&name);
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    let compressed_size = match save_upload(body, &compressed, length).await {
        Ok(size) => size,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&upload_dir).await;
            return Err(error.into());
        }
    };
    let progress_id = query.progress.filter(|id| valid_progress_id(id));
    let upload = ArchiveUpload {
        name,
        decoded_name,
        is_zip,
        is_tar,
        upload_dir,
        target_dir,
        compressed_size,
    };
    let asynchronous = progress_id.is_some();
    set_archive_progress(
        progress_id.as_deref(),
        json!({"phase":"extracting","done":false,"percent":0}),
    );
    let job = extract_uploaded_archive(upload, progress_id);
    if asynchronous {
        tokio::spawn(job);
        Ok(Json(json!({"ok":true,"accepted":true})))
    } else {
        Ok(Json(job.await?))
    }
}

async fn retry_archive(AxPath(id): AxPath<String>) -> ApiResult {
    if !valid_progress_id(&id) {
        return Err(anyhow!("無效的上傳進度識別碼").into());
    }
    let upload = failed_archives()
        .lock()
        .remove(&id)
        .ok_or_else(|| anyhow!("找不到可重試的壓縮檔"))?;
    set_archive_progress(
        Some(&id),
        json!({"phase":"extracting","done":false,"percent":0}),
    );
    tokio::spawn(extract_uploaded_archive(upload, Some(id)));
    Ok(Json(json!({"ok":true,"accepted":true})))
}

async fn extract_uploaded_archive(
    upload: ArchiveUpload,
    progress_id: Option<String>,
) -> Result<Value> {
    set_archive_progress(
        progress_id.as_deref(),
        json!({"phase":"extracting","done":false,"percent":0,"entries":0,"total_entries":0,"extracted_bytes":0}),
    );
    let upload_dir = upload.upload_dir.clone();
    let compressed = upload_dir.join(&upload.name);
    let output_dir = upload_dir.join("contents");
    let extraction_dir = output_dir.clone();
    let extraction_progress_id = progress_id.clone();
    let name = upload.name.clone();
    let decoded_name = upload.decoded_name.clone();
    let is_zip = upload.is_zip;
    let is_tar = upload.is_tar;
    let target_dir = upload.target_dir.clone();
    let compressed_size = upload.compressed_size;
    let extraction = move || {
        use std::io::{Read, Write};
        std::fs::create_dir(&extraction_dir)?;
        let size = if is_zip {
            let mut archive = zip::ZipArchive::new(std::fs::File::open(&compressed)?)?;
            let total_entries = archive.len();
            let mut expected_bytes = 0u64;
            for index in 0..archive.len() {
                expected_bytes = expected_bytes.saturating_add(archive.by_index(index)?.size());
            }
            set_archive_progress(
                extraction_progress_id.as_deref(),
                json!({"phase":"extracting","done":false,"percent":0,"entries":0,"total_entries":total_entries,"extracted_bytes":0,"expected_bytes":expected_bytes}),
            );
            let mut extracted_size = 0u64;
            for index in 0..archive.len() {
                let mut entry = archive.by_index(index)?;
                let relative = entry
                    .enclosed_name()
                    .ok_or_else(|| anyhow!("ZIP 包含不安全路徑：{}", entry.name()))?
                    .to_path_buf();
                if relative.as_os_str().is_empty() {
                    bail!("ZIP 包含空白路徑");
                }
                let destination = extraction_dir.join(relative);
                if entry.is_dir() {
                    std::fs::create_dir_all(&destination)?;
                    continue;
                }
                if !entry.is_file() {
                    bail!("ZIP 只允許一般檔案和資料夾：{}", entry.name());
                }
                if let Some(parent) = destination.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let current = entry.name().to_string();
                let remaining = MAX_GZIP_EXTRACT_BYTES
                    .saturating_sub(extracted_size)
                    .saturating_add(1);
                let mut input = entry.by_ref().take(remaining);
                let mut output = std::fs::File::options()
                    .write(true)
                    .create_new(true)
                    .open(&destination)?;
                let mut buffer = [0u8; 64 * 1024];
                loop {
                    let read = input.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    output.write_all(&buffer[..read])?;
                    extracted_size = extracted_size.saturating_add(read as u64);
                    if extracted_size > MAX_GZIP_EXTRACT_BYTES {
                        bail!("解壓內容超過 64 GiB 上限");
                    }
                    let percent = if expected_bytes == 0 {
                        100
                    } else {
                        (extracted_size.saturating_mul(100) / expected_bytes).min(100)
                    };
                    set_archive_progress(
                        extraction_progress_id.as_deref(),
                        json!({
                            "phase":"extracting", "done":false, "percent":percent,
                            "entries":index + 1, "total_entries":total_entries,
                            "extracted_bytes":extracted_size, "expected_bytes":expected_bytes,
                            "current":current
                        }),
                    );
                }
                output.flush()?;
            }
            extracted_size
        } else {
            let input = std::fs::File::open(&compressed)?;
            let mut decoder = flate2::read::GzDecoder::new(input);
            let decoded_path = extraction_dir.join(if is_tar {
                ".payload.tar"
            } else {
                decoded_name.as_str()
            });
            let mut writer = std::fs::File::create(&decoded_path)?;
            let mut limited =
                std::io::Read::by_ref(&mut decoder).take(MAX_GZIP_EXTRACT_BYTES.saturating_add(1));
            let decoded_size = std::io::copy(&mut limited, &mut writer)?;
            writer.sync_all()?;
            if decoded_size > MAX_GZIP_EXTRACT_BYTES {
                bail!("解壓內容超過 64 GiB 上限");
            }
            if is_tar {
                drop(writer);
                let mut archive = tar::Archive::new(std::fs::File::open(&decoded_path)?);
                for entry in archive.entries()? {
                    let mut entry = entry?;
                    let entry_type = entry.header().entry_type();
                    if !entry_type.is_file() && !entry_type.is_dir() {
                        bail!("TAR 只允許一般檔案和資料夾");
                    }
                    let path = entry.path()?;
                    if path.is_absolute()
                        || path.components().any(|component| {
                            matches!(
                                component,
                                std::path::Component::ParentDir
                                    | std::path::Component::RootDir
                                    | std::path::Component::Prefix(_)
                            )
                        })
                    {
                        bail!("TAR 包含不安全路徑：{}", path.display());
                    }
                    entry.unpack_in(&extraction_dir)?;
                }
                std::fs::remove_file(&decoded_path)?;
            }
            decoded_size
        };
        if is_zip {
            std::fs::write(
                extraction_dir.join(UPLOADED_SOURCE_MARKER),
                format!("Uploaded archive: {name}\n"),
            )?;
        }
        std::fs::rename(&extraction_dir, &target_dir)?;
        Ok(json!({
            "ok": true,
            "folder": target_dir.display().to_string(),
            "file": if is_tar || is_zip { Value::Null } else { json!(target_dir.join(decoded_name).display().to_string()) },
            "archive": is_tar || is_zip,
            "compressed_size": compressed_size,
            "size": size
        }))
    };
    let result = blocking(extraction).await;
    match &result {
        Ok(value) => {
            let _ = tokio::fs::remove_dir_all(&upload_dir).await;
            set_archive_progress(
                progress_id.as_deref(),
                json!({"phase":"complete","done":true,"percent":100,"size":value["size"],"result":value}),
            );
            return result;
        }
        Err(error) => {
            let cleaned =
                tokio::fs::remove_dir_all(&output_dir).await.is_ok() || !output_dir.exists();
            let retryable = if let Some(id) = progress_id
                .as_ref()
                .filter(|_| cleaned && upload.upload_dir.join(&upload.name).is_file())
            {
                let mut failed = failed_archives().lock();
                if failed.len() < 256 {
                    failed.insert(id.clone(), upload);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            set_archive_progress(
                progress_id.as_deref(),
                json!({"phase":"error","done":true,"percent":0,"error":format!("{error:#}"),"retryable":retryable}),
            );
            if retryable {
                return result;
            }
        }
    }
    let _ = tokio::fs::remove_dir_all(&upload_dir).await;
    result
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
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|h| h.to_str().ok())
        .filter(|v| matches!(*v, "http" | "https"))
        .unwrap_or("http");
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
        "tiles": [xyz_template(&format!("{scheme}://{host}"), &id, r.format())],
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
            let format = "image/png";
            let minzoom = reader
                .metadata
                .get("minzoom")
                .and_then(|value| value.parse::<u8>().ok())
                .unwrap_or(0)
                .min(30);
            let maxzoom = reader
                .metadata
                .get("maxzoom")
                .and_then(|value| value.parse::<u8>().ok())
                .unwrap_or(30)
                .clamp(minzoom, 30);
            let bounds_values = reader.metadata.get("bounds").and_then(|value| {
                let values = value
                    .split(',')
                    .filter_map(|item| item.trim().parse::<f64>().ok())
                    .collect::<Vec<_>>();
                (values.len() == 4).then_some(values)
            });
            let limits = bounds_values
                .as_ref()
                .map(|values| {
                    let (west, south) = geo::lonlat_to_merc(values[0], values[1]);
                    let (east, north) = geo::lonlat_to_merc(values[2], values[3]);
                    let extent = [west, south, east, north];
                    (minzoom..=maxzoom)
                        .filter_map(|zoom| {
                            let (min_col, min_row, max_col, max_row) =
                                geo::tile_range(zoom, &extent)?;
                            Some(format!(
                                "<TileMatrixLimits><TileMatrix>{zoom}</TileMatrix><MinTileRow>{min_row}</MinTileRow><MaxTileRow>{max_row}</MaxTileRow><MinTileCol>{min_col}</MinTileCol><MaxTileCol>{max_col}</MaxTileCol></TileMatrixLimits>"
                            ))
                        })
                        .collect::<String>()
                })
                .unwrap_or_else(|| {
                    (minzoom..=maxzoom)
                        .map(|zoom| {
                            let max = (1u64 << zoom) - 1;
                            format!(
                                "<TileMatrixLimits><TileMatrix>{zoom}</TileMatrix><MinTileRow>0</MinTileRow><MaxTileRow>{max}</MaxTileRow><MinTileCol>0</MinTileCol><MaxTileCol>{max}</MaxTileCol></TileMatrixLimits>"
                            )
                        })
                        .collect::<String>()
                });
            let bounds = bounds_values
                .map(|values| {
                    format!(
                        "<ows:WGS84BoundingBox crs=\"urn:ogc:def:crs:OGC:2:84\"><ows:LowerCorner>{} {}</ows:LowerCorner><ows:UpperCorner>{} {}</ows:UpperCorner></ows:WGS84BoundingBox>",
                        values[0], values[1], values[2], values[3]
                    )
                })
                .unwrap_or_default();
            format!(
                "<Layer><ows:Title>{}</ows:Title><ows:Identifier>{}</ows:Identifier>{bounds}<Style isDefault=\"true\"><ows:Identifier>default</ows:Identifier></Style><Format>{format}</Format><TileMatrixSetLink><TileMatrixSet>EPSG:3857</TileMatrixSet><TileMatrixSetLimits>{limits}</TileMatrixSetLimits></TileMatrixSetLink><TileMatrixSetLink><TileMatrixSet>GoogleMapsCompatible</TileMatrixSet><TileMatrixSetLimits>{limits}</TileMatrixSetLimits></TileMatrixSetLink><ResourceURL format=\"{format}\" resourceType=\"tile\" template=\"{base}?SERVICE=WMTS&amp;REQUEST=GetTile&amp;VERSION=1.0.0&amp;LAYER={id}&amp;STYLE=default&amp;TILEMATRIXSET=EPSG:3857&amp;TILEMATRIX={{TileMatrix}}&amp;TILEROW={{TileRow}}&amp;TILECOL={{TileCol}}&amp;FORMAT={format}\"/></Layer>",
                xml_escape(name),
                xml_escape(id),
                id = xml_escape(id),
            )
        })
        .collect::<String>();
    let matrices = (0..=30)
        .map(|z| {
            let width = 1u32 << z;
            let scale = 559_082_264.028_717_8 / f64::from(width);
            format!(
                "<TileMatrix><ows:Identifier>{z}</ows:Identifier><ScaleDenominator>{scale:.12}</ScaleDenominator><TopLeftCorner>-20037508.342789244 20037508.342789244</TopLeftCorner><TileWidth>256</TileWidth><TileHeight>256</TileHeight><MatrixWidth>{width}</MatrixWidth><MatrixHeight>{width}</MatrixHeight></TileMatrix>"
            )
        })
        .collect::<String>();
    let matrix_set =
        format!("<ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>{matrices}");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Capabilities xmlns=\"http://www.opengis.net/wmts/1.0\" xmlns:ows=\"http://www.opengis.net/ows/1.1\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" version=\"1.0.0\"><ows:ServiceIdentification><ows:Title>HKGeotiles WMTS</ows:Title><ows:ServiceType>OGC WMTS</ows:ServiceType><ows:ServiceTypeVersion>1.0.0</ows:ServiceTypeVersion></ows:ServiceIdentification><ows:OperationsMetadata><ows:Operation name=\"GetCapabilities\"><ows:DCP><ows:HTTP><ows:Get xlink:href=\"{base}\"/></ows:HTTP></ows:DCP></ows:Operation><ows:Operation name=\"GetTile\"><ows:DCP><ows:HTTP><ows:Get xlink:href=\"{base}\"/></ows:HTTP></ows:DCP></ows:Operation></ows:OperationsMetadata><Contents>{layers}<TileMatrixSet><ows:Title>Web Mercator (EPSG:3857)</ows:Title><ows:Identifier>EPSG:3857</ows:Identifier>{matrix_set}</TileMatrixSet><TileMatrixSet><ows:Title>Google Maps Compatible</ows:Title><ows:Identifier>GoogleMapsCompatible</ows:Identifier>{matrix_set}</TileMatrixSet></Contents></Capabilities>"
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
        refresh_services(&app).await;
        return (
            [
                (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            ],
            wmts_capabilities(&app, &xml_escape(&base)),
        )
            .into_response();
    }
    drop_removed_published(&app);
    if !request.eq_ignore_ascii_case("GetTile")
        || query_value(&query, "SERVICE").is_some_and(|s| !s.eq_ignore_ascii_case("WMTS"))
        || query_value(&query, "TILEMATRIXSET").is_some_and(|s| {
            !s.eq_ignore_ascii_case("GoogleMapsCompatible") && !s.eq_ignore_ascii_case("EPSG:3857")
        })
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
    let (Some(z), Some(x), Some(tms_y)) = parsed else {
        return (StatusCode::BAD_REQUEST, "invalid tile matrix coordinates").into_response();
    };
    let y = tms_y;
    let requested = match query_value(&query, "FORMAT") {
        Some(value) => match parse_requested_format(value) {
            Ok(format) => Some(format),
            Err(()) => {
                return (StatusCode::BAD_REQUEST, "unsupported image FORMAT").into_response();
            }
        },
        None => Some(ImageFormat::Png),
    };
    serve_tile(app, id.to_string(), z, x, y, requested).await
}

fn wms_capabilities(app: &App, base: &str) -> String {
    let layers = app
        .tiles
        .lock()
        .iter()
        .filter(|(_, reader)| supports_wms(reader.format()))
        .map(|(id, reader)| {
            let name = reader
                .metadata
                .get("name")
                .map(String::as_str)
                .unwrap_or(id);
            let formats = advertised_mimes(reader.format())
                .iter()
                .map(|format| format!("<Format>{format}</Format>"))
                .collect::<String>();
            format!(
                "<Layer queryable=\"0\"><Name>{}</Name><Title>{}</Title><CRS>EPSG:3857</CRS>{formats}</Layer>",
                xml_escape(id),
                xml_escape(name)
            )
        })
        .collect::<String>();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><WMS_Capabilities xmlns=\"http://www.opengis.net/wms\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" version=\"1.3.0\"><Service><Name>WMS</Name><Title>HKGeotiles WMS</Title><OnlineResource xlink:href=\"{base}\"/></Service><Capability><Request><GetCapabilities><Format>text/xml</Format><DCPType><HTTP><Get><OnlineResource xlink:href=\"{base}\"/></Get></HTTP></DCPType></GetCapabilities><GetMap><Format>image/png</Format><Format>image/jpeg</Format><Format>image/webp</Format><DCPType><HTTP><Get><OnlineResource xlink:href=\"{base}\"/></Get></HTTP></DCPType></GetMap></Request><Exception><Format>XML</Format></Exception><Layer queryable=\"0\"><Title>HKGeotiles</Title><CRS>EPSG:3857</CRS>{layers}</Layer></Capability></WMS_Capabilities>"
    )
}

fn render_wms(
    reader: &Reader,
    requested_bbox: [f64; 4],
    width: u32,
    height: u32,
    format: ImageFormat,
) -> Result<Vec<u8>> {
    let bbox = [
        requested_bbox[0].max(-geo::HALF),
        requested_bbox[1].max(-geo::HALF),
        requested_bbox[2].min(geo::HALF),
        requested_bbox[3].min(geo::HALF),
    ];
    if bbox[0] >= bbox[2] || bbox[1] >= bbox[3] {
        bail!("BBOX is outside the Web Mercator world");
    }
    let resolution =
        ((bbox[2] - bbox[0]) / f64::from(width)).max((bbox[3] - bbox[1]) / f64::from(height));
    let min_zoom = reader
        .metadata
        .get("minzoom")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0)
        .clamp(0, 22);
    let max_zoom = reader
        .metadata
        .get("maxzoom")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(22)
        .clamp(min_zoom, 22);
    let zoom = ((156_543.033_928_040_97 / resolution).log2().round() as i32)
        .clamp(min_zoom, max_zoom) as u8;
    let (x0, y0, x1, y1) = geo::tile_range(zoom, &bbox).ok_or_else(|| anyhow!("empty WMS BBOX"))?;
    let columns = x1 - x0 + 1;
    let rows = y1 - y0 + 1;
    if u64::from(columns) * u64::from(rows) > 512 {
        bail!("WMS request spans too many tiles");
    }
    let mut mosaic = RgbaImage::new(columns * 256, rows * 256);
    for y in y0..=y1 {
        for x in x0..=x1 {
            if let Some(data) = reader.tile(zoom, x, y)? {
                let tile = image::load_from_memory(&data)?.to_rgba8();
                let tile = if tile.dimensions() == (256, 256) {
                    tile
                } else {
                    imageops::resize(&tile, 256, 256, imageops::FilterType::Lanczos3)
                };
                imageops::overlay(
                    &mut mosaic,
                    &tile,
                    i64::from((x - x0) * 256),
                    i64::from((y - y0) * 256),
                );
            }
        }
    }
    let world_pixels = 256.0 * (1u64 << zoom) as f64;
    let pixel_x = |x: f64| (x + geo::HALF) / (2.0 * geo::HALF) * world_pixels;
    let pixel_y = |y: f64| (geo::HALF - y) / (2.0 * geo::HALF) * world_pixels;
    let left = (pixel_x(bbox[0]).floor() as i64 - i64::from(x0) * 256)
        .clamp(0, i64::from(mosaic.width()) - 1) as u32;
    let top = (pixel_y(bbox[3]).floor() as i64 - i64::from(y0) * 256)
        .clamp(0, i64::from(mosaic.height()) - 1) as u32;
    let right = (pixel_x(bbox[2]).ceil() as i64 - i64::from(x0) * 256)
        .clamp(i64::from(left + 1), i64::from(mosaic.width())) as u32;
    let bottom = (pixel_y(bbox[1]).ceil() as i64 - i64::from(y0) * 256)
        .clamp(i64::from(top + 1), i64::from(mosaic.height())) as u32;
    let crop = imageops::crop_imm(&mosaic, left, top, right - left, bottom - top).to_image();
    let output = imageops::resize(&crop, width, height, imageops::FilterType::Lanczos3);
    let mut cursor = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(output).write_to(&mut cursor, format)?;
    Ok(cursor.into_inner())
}

async fn wms(
    State(app): St,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if query_value(&query, "SERVICE").is_some_and(|s| !s.eq_ignore_ascii_case("WMS")) {
        return (StatusCode::BAD_REQUEST, "unsupported WMS service").into_response();
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|v| matches!(*v, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    let base = format!("{scheme}://{host}/geoserver/wms");
    let request = query_value(&query, "REQUEST").unwrap_or("GetCapabilities");
    if request.eq_ignore_ascii_case("GetCapabilities") {
        refresh_services(&app).await;
        return (
            [
                (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            ],
            wms_capabilities(&app, &xml_escape(&base)),
        )
            .into_response();
    }
    drop_removed_published(&app);
    if !request.eq_ignore_ascii_case("GetMap") {
        return (StatusCode::BAD_REQUEST, "unsupported WMS request").into_response();
    }
    let crs = query_value(&query, "CRS")
        .or_else(|| query_value(&query, "SRS"))
        .unwrap_or("EPSG:3857");
    if !matches!(
        crs.to_ascii_uppercase().as_str(),
        "EPSG:3857" | "EPSG:900913"
    ) {
        return (StatusCode::BAD_REQUEST, "WMS supports EPSG:3857 only").into_response();
    }
    let Some(id) = query_value(&query, "LAYERS") else {
        return (StatusCode::BAD_REQUEST, "missing LAYERS").into_response();
    };
    if id.contains(',') {
        return (StatusCode::BAD_REQUEST, "request one WMS layer at a time").into_response();
    }
    let Some(reader) = reader(&app, id) else {
        return (StatusCode::NOT_FOUND, "unknown WMS layer").into_response();
    };
    if !supports_wms(reader.format()) {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "WMS is not advertised for WebP MBTiles; use XYZ or WMTS",
        )
            .into_response();
    }
    let Some(bbox) = query_value(&query, "BBOX").and_then(|value| {
        let values = value
            .split(',')
            .map(str::trim)
            .map(str::parse::<f64>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()?;
        (values.len() == 4 && values.iter().all(|v| v.is_finite()))
            .then(|| [values[0], values[1], values[2], values[3]])
    }) else {
        return (StatusCode::BAD_REQUEST, "invalid BBOX").into_response();
    };
    let dimensions = (
        query_value(&query, "WIDTH").and_then(|v| v.parse::<u32>().ok()),
        query_value(&query, "HEIGHT").and_then(|v| v.parse::<u32>().ok()),
    );
    let (Some(width), Some(height)) = dimensions else {
        return (StatusCode::BAD_REQUEST, "invalid WIDTH or HEIGHT").into_response();
    };
    if !(1..=2048).contains(&width) || !(1..=2048).contains(&height) {
        return (StatusCode::BAD_REQUEST, "WIDTH and HEIGHT must be 1..2048").into_response();
    }
    let format = match query_value(&query, "FORMAT")
        .unwrap_or("image/png")
        .to_ascii_lowercase()
        .as_str()
    {
        "image/png" => ImageFormat::Png,
        "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::WebP,
        _ => return (StatusCode::BAD_REQUEST, "unsupported image FORMAT").into_response(),
    };
    let body = match blocking(move || render_wms(&reader, bbox, width, height, format)).await {
        Ok(body) => body,
        Err(error) => return (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
    };
    let mime = match format {
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        _ => "image/png",
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        Body::from(body),
    )
        .into_response()
}

fn wfs_capabilities(base: &str, work_dir: &Path) -> String {
    let collections = geojson_collection_files(work_dir)
        .iter()
        .filter_map(|path| geojson_collection_path(work_dir, path).ok())
        .map(|collection| {
            let id = collection["id"].as_str().unwrap_or_default();
            let title = collection["name"].as_str().unwrap_or(id);
            format!(
                "<wfs:FeatureType><wfs:Name>hkgeotiles:collection_{id}</wfs:Name><wfs:Title>{}</wfs:Title><wfs:DefaultCRS>urn:ogc:def:crs:OGC:1.3:CRS84</wfs:DefaultCRS></wfs:FeatureType>",
                xml_escape(title)
            )
        })
        .collect::<String>();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><wfs:WFS_Capabilities xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:ows="http://www.opengis.net/ows/1.1" xmlns:fes="http://www.opengis.net/fes/2.0" xmlns:xlink="http://www.w3.org/1999/xlink" version="2.0.0"><ows:ServiceIdentification><ows:Title>HKGeotiles WFS</ows:Title><ows:ServiceType>WFS</ows:ServiceType><ows:ServiceTypeVersion>2.0.0</ows:ServiceTypeVersion></ows:ServiceIdentification><ows:OperationsMetadata><ows:Operation name="GetCapabilities"><ows:DCP><ows:HTTP><ows:Get xlink:href="{base}"/></ows:HTTP></ows:DCP></ows:Operation><ows:Operation name="DescribeFeatureType"><ows:DCP><ows:HTTP><ows:Get xlink:href="{base}"/></ows:HTTP></ows:DCP></ows:Operation><ows:Operation name="GetFeature"><ows:DCP><ows:HTTP><ows:Get xlink:href="{base}"/></ows:HTTP></ows:DCP><ows:Parameter name="outputFormat"><ows:AllowedValues><ows:Value>application/json</ows:Value><ows:Value>application/geo+json</ows:Value></ows:AllowedValues></ows:Parameter></ows:Operation></ows:OperationsMetadata><wfs:FeatureTypeList><wfs:FeatureType><wfs:Name>hkgeotiles:uploaded_features</wfs:Name><wfs:Title>All uploaded GeoJSON features</wfs:Title><wfs:DefaultCRS>urn:ogc:def:crs:OGC:1.3:CRS84</wfs:DefaultCRS></wfs:FeatureType>{collections}</wfs:FeatureTypeList></wfs:WFS_Capabilities>"#
    )
}

fn wfs_collection_type(type_name: &str) -> Option<String> {
    let local = type_name
        .split_once(':')
        .map_or(type_name, |(_, local)| local);
    let id = local.strip_prefix("collection_")?;
    (id.len() == 16 && id.chars().all(|character| character.is_ascii_hexdigit()))
        .then(|| id.to_ascii_lowercase())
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
            wfs_capabilities(&xml_escape(&base), &app.work_dir),
        )
            .into_response();
    }
    if request.eq_ignore_ascii_case("DescribeFeatureType") {
        let requested_type = query_value(&query, "TYPENAMES")
            .or_else(|| query_value(&query, "TYPENAME"))
            .unwrap_or("hkgeotiles:uploaded_features");
        let uploaded_local = if wfs_collection_type(requested_type).is_some() {
            requested_type
                .split_once(':')
                .map_or(requested_type, |(_, local)| local)
        } else if requested_type.eq_ignore_ascii_case("hkgeotiles:uploaded_features")
            || requested_type.eq_ignore_ascii_case("uploaded_features")
        {
            "uploaded_features"
        } else {
            return (StatusCode::BAD_REQUEST, "unknown feature type").into_response();
        };
        let schema = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><xsd:schema xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" xmlns:gml=\"http://www.opengis.net/gml/3.2\" xmlns:hkgeotiles=\"https://hkgeotiles.local/feature\" targetNamespace=\"https://hkgeotiles.local/feature\" elementFormDefault=\"qualified\"><xsd:import namespace=\"http://www.opengis.net/gml/3.2\" schemaLocation=\"http://schemas.opengis.net/gml/3.2.1/gml.xsd\"/><xsd:element name=\"{uploaded_local}\" type=\"hkgeotiles:uploaded_featuresType\" substitutionGroup=\"gml:AbstractFeature\"/><xsd:complexType name=\"uploaded_featuresType\"><xsd:complexContent><xsd:extension base=\"gml:AbstractFeatureType\"><xsd:sequence><xsd:element name=\"collection_id\" type=\"xsd:string\"/><xsd:element name=\"collection_name\" type=\"xsd:string\"/><xsd:element name=\"geometry\" type=\"gml:GeometryPropertyType\" minOccurs=\"0\"/></xsd:sequence></xsd:extension></xsd:complexContent></xsd:complexType></xsd:schema>"
        );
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
    refresh_services(&app).await;
    let type_name = query_value(&query, "TYPENAMES")
        .or_else(|| query_value(&query, "TYPENAME"))
        .unwrap_or("hkgeotiles:uploaded_features");
    let requested_collection = wfs_collection_type(type_name);
    let uploaded_features = type_name.eq_ignore_ascii_case("hkgeotiles:uploaded_features")
        || type_name.eq_ignore_ascii_case("uploaded_features")
        || requested_collection.is_some();
    if !uploaded_features {
        return (StatusCode::BAD_REQUEST, "unknown feature type").into_response();
    }
    let output_format = query_value(&query, "OUTPUTFORMAT").unwrap_or("application/geo+json");
    if !output_format.eq_ignore_ascii_case("application/json")
        && !output_format.eq_ignore_ascii_case("application/geo+json")
    {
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
    let collection_filter =
        requested_collection.or_else(|| query_value(&query, "COLLECTION").map(str::to_string));
    let mut features = vec![];
    for path in geojson_collection_files(&app.work_dir) {
        let collection_id = tile_id(&path);
        if collection_filter
            .as_ref()
            .is_some_and(|wanted| wanted != &collection_id)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(collection) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(source_features) = collection.get("features").and_then(Value::as_array) else {
            continue;
        };
        let collection_name = collection
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| path.file_name().and_then(|value| value.to_str()))
            .unwrap_or("layer.geojson");
        for (index, feature) in source_features.iter().enumerate() {
            let mut published = feature.clone();
            let source_id = feature.get("id").and_then(Value::as_str).unwrap_or("");
            published["id"] = json!(if source_id.is_empty() {
                format!("{collection_id}.{index}")
            } else {
                format!("{collection_id}.{source_id}")
            });
            let properties = published.as_object_mut().and_then(|feature| {
                feature
                    .entry("properties")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
            });
            if let Some(properties) = properties {
                properties.insert("collection_id".into(), json!(collection_id));
                properties.insert("collection_name".into(), json!(collection_name));
            }
            features.push(published);
            if features.len() >= limit {
                return (
                    [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
                    Json(json!({"type": "FeatureCollection", "features": features})),
                )
                    .into_response();
            }
        }
    }
    (
        [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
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
        service if service.eq_ignore_ascii_case("WMS") => {
            wms(State(app), Query(query), headers).await
        }
        service if service.eq_ignore_ascii_case("WMTS") => {
            wmts(State(app), Query(query), headers).await
        }
        service if service.eq_ignore_ascii_case("WFS") => {
            wfs(State(app), Query(query), headers).await
        }
        _ => (StatusCode::BAD_REQUEST, "unsupported OGC service").into_response(),
    }
}

fn overzoom_tile(r: &Reader, z: u8, x: u32, y: u32) -> Result<Option<Vec<u8>>> {
    let maxzoom = r
        .metadata
        .get("maxzoom")
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(22)
        .clamp(0, 30);
    if z <= maxzoom {
        return r.tile(z, x, y);
    }
    let delta = z.saturating_sub(maxzoom);
    if delta > 8 || z > 30 {
        return Ok(None);
    }
    let scale = 1u32 << delta;
    let px = x / scale;
    let py = y / scale;
    let Some(parent) = r.tile(maxzoom, px, py)? else {
        return Ok(None);
    };
    let image_format = match r.format().to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::WebP,
        _ => ImageFormat::Png,
    };
    let source = image::load_from_memory(&parent)?.to_rgba8();
    let sub = 256u32 / scale;
    let left = (x % scale) * sub;
    let top = (y % scale) * sub;
    let quadrant = imageops::crop_imm(&source, left, top, sub, sub).to_image();
    let enlarged = imageops::resize(&quadrant, 256, 256, imageops::FilterType::Lanczos3);
    let mut cursor = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(enlarged).write_to(&mut cursor, image_format)?;
    Ok(Some(cursor.into_inner()))
}

fn tile_image_format(value: &str) -> ImageFormat {
    match value.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "image/jpg" | "image/jpeg" => ImageFormat::Jpeg,
        "webp" | "image/webp" => ImageFormat::WebP,
        _ => ImageFormat::Png,
    }
}

fn tile_mime(format: &str) -> &'static str {
    match tile_image_format(format) {
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        _ => "image/png",
    }
}

fn supports_wms(format: &str) -> bool {
    !matches!(tile_image_format(format), ImageFormat::WebP)
}

fn tile_extension(format: &str) -> &'static str {
    match tile_image_format(format) {
        ImageFormat::Jpeg => "jpg",
        ImageFormat::WebP => "webp",
        _ => "png",
    }
}

fn xyz_template(prefix: &str, id: &str, format: &str) -> String {
    format!(
        "{prefix}/xyz/{id}/{{z}}/{{x}}/{{y}}.{}",
        tile_extension(format)
    )
}

fn advertised_mimes(format: &str) -> [&'static str; 3] {
    match tile_image_format(format) {
        ImageFormat::Jpeg => ["image/jpeg", "image/png", "image/webp"],
        ImageFormat::WebP => ["image/webp", "image/png", "image/jpeg"],
        _ => ["image/png", "image/jpeg", "image/webp"],
    }
}

fn parse_requested_format(value: &str) -> Result<ImageFormat, ()> {
    match value
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "png" | "image/png" => Ok(ImageFormat::Png),
        "jpg" | "jpeg" | "image/jpg" | "image/jpeg" => Ok(ImageFormat::Jpeg),
        "webp" | "image/webp" => Ok(ImageFormat::WebP),
        _ => Err(()),
    }
}

fn parse_xyz_y(value: &str) -> Result<(u32, Option<ImageFormat>), ()> {
    let (number, extension) = value.split_once('.').unwrap_or((value, ""));
    let y = number.parse().map_err(|_| ())?;
    if extension.is_empty() {
        return Ok((y, None));
    }
    Ok((y, Some(parse_requested_format(extension)?)))
}

fn format_tag(format: ImageFormat) -> u8 {
    match format {
        ImageFormat::Jpeg => 1,
        ImageFormat::WebP => 2,
        _ => 0,
    }
}

fn output_mime(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        _ => "image/png",
    }
}

fn transcode_tile(bytes: &[u8], format: ImageFormat) -> Result<Vec<u8>> {
    let image = image::load_from_memory(bytes)?;
    let mut output = std::io::Cursor::new(Vec::new());
    match format {
        ImageFormat::Jpeg => {
            DynamicImage::ImageRgb8(image.to_rgb8()).write_to(&mut output, ImageFormat::Jpeg)?
        }
        other => image.write_to(&mut output, other)?,
    }
    Ok(output.into_inner())
}

fn tile_response(mime: &'static str, body: Body) -> Response {
    (
        [
            (header::CONTENT_TYPE, mime),
            (
                header::CACHE_CONTROL,
                "public, max-age=86400, s-maxage=604800, stale-while-revalidate=86400",
            ),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

async fn tile(
    State(app): St,
    AxPath((id, z, x, y)): AxPath<(String, u8, u32, String)>,
) -> Response {
    let (y, requested) = match parse_xyz_y(&y) {
        Ok(parsed) => parsed,
        Err(()) => return StatusCode::BAD_REQUEST.into_response(),
    };
    drop_removed_published(&app);
    serve_tile(app, id, z, x, y, requested).await
}

async fn serve_tile(
    app: Arc<App>,
    id: String,
    z: u8,
    x: u32,
    y: u32,
    requested: Option<ImageFormat>,
) -> Response {
    let Some(r) = reader(&app, &id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if z > 30 || x >= (1u32 << z) || y >= (1u32 << z) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let stored = tile_image_format(r.format());
    let output = requested.unwrap_or(stored);
    let mime = output_mime(output);
    let cache_key = (id, z, x, y, format_tag(output));
    if let Some(cached) = app.tile_cache.lock().get(&cache_key) {
        return tile_response(mime, Body::from(cached.as_ref().clone()));
    }
    match tokio::task::spawn_blocking(move || {
        let Some(data) = overzoom_tile(&r, z, x, y)? else {
            return Ok(None);
        };
        if format_tag(output) == format_tag(stored) {
            Ok(Some(data))
        } else {
            transcode_tile(&data, output).map(Some)
        }
    })
    .await
    {
        Ok(Ok(Some(data))) => {
            let data = Arc::new(data);
            app.tile_cache.lock().insert(cache_key, data.clone());
            tile_response(mime, Body::from(data.as_ref().clone()))
        }
        Ok(Ok(None)) => (
            StatusCode::NO_CONTENT,
            [
                (header::CACHE_CONTROL, "public, max-age=300, s-maxage=900"),
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            ],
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
    let (admin_password, generated_password) = match configured_admin_password() {
        Some(password) => (password, false),
        None if public => bail!("HKGEOTILES_ADMIN_PASSWORD must be set for public deployments"),
        None => (new_token(), true),
    };
    let admin_hash = password_digest(&admin_password);
    let admin_fold_hash = password_fold_digest(&admin_password);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let addr: SocketAddr = format!("{host}:{port}").parse()?;
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| anyhow!("無法使用 {addr}：{e}（可改用 --port）"))?;
        let port = listener.local_addr()?.port();
        let work_dir = sources::Config::default().work_dir();
        let ip_blocks = load_ip_blocks(&work_dir);
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: public,
            port,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: Some(admin_hash),
            admin_fold_hash: Some(admin_fold_hash),
            sessions: Mutex::default(),
            ip_blocks: Mutex::new(ip_blocks),
            work_dir,
        });
        let upload_root = local_source_upload_root(&app);
        match cleanup_stale_archive_uploads(&upload_root) {
            Ok(0) => {}
            Ok(count) => eprintln!("已清理 {count} 個未完成的 ZIP 上傳資料夾。"),
            Err(error) => eprintln!("清理未完成 ZIP 上傳資料夾失敗：{error:#}"),
        }
        let url = format!("http://127.0.0.1:{port}/");
        eprintln!(
            "HKGeotiles Tool {} — {url}  (Ctrl+C to quit)",
            env!("CARGO_PKG_VERSION")
        );
        if generated_password {
            eprintln!("Standalone local mode — admin access is enabled automatically.");
        }
        if browser {
            let _ = open::that_detached(&url);
        }
        let published = sync_published_services(&app, &app.work_dir);
        if published > 0 {
            eprintln!("已從 publish 發布 {published} 個 MBTiles 至服務");
        }
        axum::serve(listener, router(app))
            .with_graceful_shutdown(shutdown())
            .await?;
        Ok(())
    })
}

fn single_mbtiles_router(app: Arc<App>) -> Router {
    Router::new()
        .route("/tiles/{id}/tilejson.json", get(tilejson))
        .route("/tiles/{id}/{z}/{x}/{y}", get(tile))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .layer(middleware::from_fn(public_service_cors))
        .with_state(app)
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
        let app = Arc::new(App { jobs: Jobs::default(), token: new_token(), lan, port, tiles: Mutex::default(), tile_cache: Mutex::default(), admin_hash: None, admin_fold_hash: None, sessions: Mutex::default(), ip_blocks: Mutex::default(), work_dir: PathBuf::from("/tmp/hkgeotiles-single-file") });
        let info = register(&app, &p)?;
        eprintln!("Serving {} ({} tiles)", p.display(), app.tiles.lock().values().next().map(|r| r.count().unwrap_or(0)).unwrap_or(0));
        eprintln!("XYZ:      http://{host}:{port}{}", info["xyz"].as_str().unwrap_or(""));
        eprintln!("TileJSON: http://{host}:{port}/tiles/{}/tilejson.json", info["id"].as_str().unwrap());
        if lan {
            eprintln!("LAN mode: replace {host} with this computer's IP address. Read-only tile routes only.");
        }
        axum::serve(listener, single_mbtiles_router(app)).with_graceful_shutdown(shutdown()).await?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app_with_format(path: &Path, format: ImageFormat) -> (Arc<App>, String) {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             INSERT INTO metadata VALUES ('name', 'Test layer');
             INSERT INTO metadata VALUES ('minzoom', '0');
             INSERT INTO metadata VALUES ('maxzoom', '0');
             INSERT INTO metadata VALUES ('bounds', '113,22,115,24');",
        )
        .unwrap();
        let stored = match format {
            ImageFormat::Jpeg => "jpg",
            ImageFormat::WebP => "webp",
            _ => "png",
        };
        db.execute(
            "INSERT INTO metadata VALUES ('format', ?1)",
            rusqlite::params![stored],
        )
        .unwrap();
        let mut cursor = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            256,
            256,
            image::Rgba([40, 120, 200, 255]),
        ))
        .write_to(&mut cursor, format)
        .unwrap();
        db.execute(
            "INSERT INTO tiles VALUES (0, 0, 0, ?1)",
            rusqlite::params![cursor.into_inner()],
        )
        .unwrap();
        drop(db);
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: PathBuf::from("/tmp/hkgeotiles-unused-work"),
        });
        let output = register(&app, path).unwrap();
        (app, output["id"].as_str().unwrap().to_string())
    }

    fn test_app(path: &Path) -> (Arc<App>, String) {
        test_app_with_format(path, ImageFormat::Png)
    }

    #[tokio::test]
    async fn public_map_services_support_cors() {
        let temp = tempfile::tempdir().unwrap();
        let (app, id) = test_app(&temp.path().join("test.mbtiles"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let main_app = app.clone();
        let server =
            tokio::spawn(async move { axum::serve(listener, router(main_app)).await.unwrap() });
        let client = reqwest::Client::new();
        for path in [
            "/health".to_string(),
            "/public/services".to_string(),
            "/wfs?REQUEST=GetFeature".to_string(),
            "/wfs?REQUEST=invalid".to_string(),
            "/geoserver/ows?SERVICE=WFS&REQUEST=GetFeature".to_string(),
            "/wmts?REQUEST=invalid".to_string(),
            "/geoserver/gwc/service/wmts?REQUEST=GetCapabilities".to_string(),
            "/wms?REQUEST=invalid".to_string(),
            "/geoserver/wms?REQUEST=GetCapabilities".to_string(),
            format!("/tiles/{id}/tilejson.json"),
            format!("/tiles/{id}/0/0/0"),
            "/xyz/missing/0/0/0".to_string(),
        ] {
            let response = client
                .get(format!("http://{address}{path}"))
                .header(header::ORIGIN, "https://viewer.example")
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "*",
                "{path}"
            );
        }
        let response = client
            .request(Method::OPTIONS, format!("http://{address}/wfs"))
            .header(header::ORIGIN, "https://viewer.example")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "x-example")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, HEAD, OPTIONS"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "*"
        );
        let response = client
            .get(format!("http://{address}/api/auth/session"))
            .header(header::ORIGIN, "https://viewer.example")
            .send()
            .await
            .unwrap();
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
        server.abort();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, single_mbtiles_router(app))
                .await
                .unwrap()
        });
        for path in [
            format!("/tiles/{id}/tilejson.json"),
            "/tiles/missing/0/0/0".to_string(),
        ] {
            let response = client
                .get(format!("http://{address}{path}"))
                .header(header::ORIGIN, "https://viewer.example")
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                "*",
                "{path}"
            );
        }
        let response = client
            .request(
                Method::OPTIONS,
                format!("http://{address}/tiles/{id}/tilejson.json"),
            )
            .header(header::ORIGIN, "https://viewer.example")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        server.abort();
    }

    #[tokio::test]
    async fn uploads_mbtiles_to_publish_and_extracts_gzip_to_local() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.mbtiles");
        let (_source_app, _) = test_app(&source);
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().join("HK-Geotiles-Output"),
        });

        let bytes = std::fs::read(&source).unwrap();
        let Json(uploaded) = upload_mbtiles(
            State(app.clone()),
            Query(UploadQuery {
                name: "Published Map.mbtiles".into(),
                publish: None,
                progress: None,
            }),
            HeaderMap::new(),
            Body::from(bytes.clone()),
        )
        .await
        .unwrap();
        assert_eq!(uploaded["size"], bytes.len());
        let published = temp
            .path()
            .join("HK-Geotiles-Output/publish/Published Map.mbtiles");
        assert!(published.is_file());
        assert!(sources::verify_published_mbtiles(&published).is_ok());
        assert!(
            app.tiles
                .lock()
                .contains_key(uploaded["output"]["id"].as_str().unwrap())
        );

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        use std::io::Write;
        encoder.write_all(b"decompressed local data").unwrap();
        let compressed = encoder.finish().unwrap();
        let Json(extracted) = upload_archive(
            State(app),
            Query(UploadQuery {
                name: "cache.mbtiles.gz".into(),
                publish: None,
                progress: None,
            }),
            HeaderMap::new(),
            Body::from(compressed),
        )
        .await
        .unwrap();
        let extracted_file = temp.path().join("local/cache/cache.mbtiles");
        assert_eq!(
            std::fs::read(&extracted_file).unwrap(),
            b"decompressed local data"
        );
        assert_eq!(
            extracted["file"].as_str().unwrap(),
            extracted_file.display().to_string()
        );
    }

    #[tokio::test]
    async fn uploads_geojson_and_publishes_it_as_wfs_features() {
        let temp = tempfile::tempdir().unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().join("HK-Geotiles-Output"),
        });
        let document = json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": {"name": "Central"},
                "geometry": {
                    "type": "Point",
                    "coordinates": [114.158, 22.282]
                }
            }]
        });
        let Json(uploaded) = upload_geojson(
            State(app.clone()),
            Query(UploadQuery {
                name: "districts.json".into(),
                publish: Some("Hong Kong Districts".into()),
                progress: None,
            }),
            HeaderMap::new(),
            Body::from(serde_json::to_vec(&document).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(uploaded["collection"]["features"], 1);
        assert_eq!(uploaded["collection"]["name"], "Hong Kong Districts");
        let collection_id = uploaded["collection"]["id"].as_str().unwrap().to_string();
        let Json(renamed) = rename_wfs_collection(
            State(app.clone()),
            Json(RenameWfsBody {
                id: collection_id.clone(),
                name: "District Boundaries 2026".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(renamed["collection"]["id"], collection_id);
        assert_eq!(renamed["collection"]["name"], "District Boundaries 2026");

        let response = wfs(
            State(app.clone()),
            Query(HashMap::from([
                ("REQUEST".into(), "GetFeature".into()),
                ("TYPENAMES".into(), "hkgeotiles:uploaded_features".into()),
                ("OUTPUTFORMAT".into(), "application/geo+json".into()),
                ("COUNT".into(), "1".into()),
                (
                    "COLLECTION".into(),
                    uploaded["collection"]["id"].as_str().unwrap().into(),
                ),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["features"].as_array().unwrap().len(), 1);
        assert_eq!(result["features"][0]["properties"]["name"], "Central");
        assert_eq!(
            result["features"][0]["properties"]["collection_id"],
            uploaded["collection"]["id"]
        );

        let collection_type = format!("hkgeotiles:collection_{collection_id}");
        let capabilities = wfs(
            State(app.clone()),
            Query(HashMap::from([(
                "REQUEST".into(),
                "GetCapabilities".into(),
            )])),
            HeaderMap::new(),
        )
        .await;
        let capabilities = axum::body::to_bytes(capabilities.into_body(), usize::MAX)
            .await
            .unwrap();
        let capabilities = String::from_utf8_lossy(&capabilities);
        assert!(capabilities.contains(&collection_type));
        assert!(capabilities.contains("District Boundaries 2026"));

        let schema = wfs(
            State(app.clone()),
            Query(HashMap::from([
                ("REQUEST".into(), "DescribeFeatureType".into()),
                ("TYPENAMES".into(), collection_type.clone()),
            ])),
            HeaderMap::new(),
        )
        .await;
        let schema = axum::body::to_bytes(schema.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&schema).contains(&format!("collection_{collection_id}")));

        let direct = wfs(
            State(app.clone()),
            Query(HashMap::from([
                ("REQUEST".into(), "GetFeature".into()),
                ("TYPENAMES".into(), collection_type),
                ("OUTPUTFORMAT".into(), "application/geo+json".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(direct.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let direct = axum::body::to_bytes(direct.into_body(), usize::MAX)
            .await
            .unwrap();
        let direct: Value = serde_json::from_slice(&direct).unwrap();
        assert_eq!(direct["features"].as_array().unwrap().len(), 1);

        let empty = wfs(
            State(app.clone()),
            Query(HashMap::from([
                ("REQUEST".into(), "GetFeature".into()),
                ("COLLECTION".into(), "missing".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(empty.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let empty = axum::body::to_bytes(empty.into_body(), usize::MAX)
            .await
            .unwrap();
        let empty: Value = serde_json::from_slice(&empty).unwrap();
        assert!(empty["features"].as_array().unwrap().is_empty());

        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("maps.example"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let Json(services) = public_services(State(app), headers).await;
        assert_eq!(services["wfs_collections"], 1);
        assert_eq!(services["registered_layers"], 1);
        assert!(
            services["endpoints"]["wfs_features"]
                .as_str()
                .unwrap()
                .contains("uploaded_features")
        );
        assert_eq!(services["wfs_layers"].as_array().unwrap().len(), 1);
        assert_eq!(
            services["wfs_layers"][0]["name"],
            "District Boundaries 2026"
        );
        assert!(
            services["wfs_layers"][0]["wfs"]
                .as_str()
                .unwrap()
                .starts_with("https://maps.example/wfs?")
        );
    }

    #[tokio::test]
    async fn uploads_and_extracts_tar_gzip_into_local_folder() {
        let temp = tempfile::tempdir().unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().join("HK-Geotiles-Output"),
        });
        let mut tar_bytes = Vec::new();
        {
            let mut archive = tar::Builder::new(&mut tar_bytes);
            let data = b"nested archive content";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive
                .append_data(&mut header, "nested/example.txt", &data[..])
                .unwrap();
            archive.finish().unwrap();
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        use std::io::Write;
        encoder.write_all(&tar_bytes).unwrap();
        let Json(uploaded) = upload_archive(
            State(app),
            Query(UploadQuery {
                name: "bundle.tar.gz".into(),
                publish: None,
                progress: None,
            }),
            HeaderMap::new(),
            Body::from(encoder.finish().unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(uploaded["archive"], true);
        assert_eq!(
            std::fs::read(temp.path().join("local/bundle/nested/example.txt")).unwrap(),
            b"nested archive content"
        );
        assert!(uploaded["file"].is_null());
    }

    #[tokio::test]
    async fn uploads_and_extracts_zip_into_local_folder() {
        let temp = tempfile::tempdir().unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().join("HK-Geotiles-Output"),
        });
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        use std::io::Write;
        archive
            .start_file(
                "nested/example.txt",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        archive.write_all(b"zip archive content").unwrap();
        let zip_bytes = archive.finish().unwrap().into_inner();

        let Json(uploaded) = upload_archive(
            State(app),
            Query(UploadQuery {
                name: "bundle.zip".into(),
                publish: None,
                progress: None,
            }),
            HeaderMap::new(),
            Body::from(zip_bytes),
        )
        .await
        .unwrap();

        assert_eq!(uploaded["archive"], true);
        assert_eq!(
            std::fs::read(temp.path().join("local/bundle/nested/example.txt")).unwrap(),
            b"zip archive content"
        );
        assert!(uploaded["file"].is_null());
    }

    #[tokio::test]
    async fn archive_progress_reports_background_results_and_errors() {
        let temp = tempfile::tempdir().unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().join("HK-Geotiles-Output"),
        });
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        use std::io::Write;
        archive
            .start_file("example.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"content").unwrap();
        let zip_bytes = archive.finish().unwrap().into_inner();

        for (name, id, bytes, succeeds) in [
            ("good.zip", "test-progress-good", zip_bytes, true),
            ("bad.zip", "test-progress-bad", b"not a zip".to_vec(), false),
        ] {
            let Json(accepted) = upload_archive(
                State(app.clone()),
                Query(UploadQuery {
                    name: name.into(),
                    publish: None,
                    progress: Some(id.into()),
                }),
                HeaderMap::new(),
                Body::from(bytes),
            )
            .await
            .unwrap();
            assert_eq!(accepted["accepted"], true);
            let progress = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let Json(progress) = upload_progress(AxPath(id.into())).await.unwrap();
                    if progress["done"] == true {
                        break progress;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            if succeeds {
                assert_eq!(progress["phase"], "complete");
                assert_eq!(progress["result"]["archive"], true);
                assert_eq!(
                    std::fs::read(temp.path().join("local/good/example.txt")).unwrap(),
                    b"content"
                );
            } else {
                assert_eq!(progress["phase"], "error");
                assert!(
                    progress["error"]
                        .as_str()
                        .is_some_and(|error| !error.is_empty())
                );
                assert!(!temp.path().join("local/bad").exists());
            }
        }
    }

    #[tokio::test]
    async fn failed_archive_extraction_can_retry_without_uploading_again() {
        let temp = tempfile::tempdir().unwrap();
        let upload_dir = temp.path().join(".bundle.upload-test");
        let target_dir = temp.path().join("bundle");
        std::fs::create_dir(&upload_dir).unwrap();
        std::fs::write(&target_dir, b"temporary conflict").unwrap();
        let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        use std::io::Write;
        archive
            .start_file("example.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(b"content").unwrap();
        let bytes = archive.finish().unwrap().into_inner();
        std::fs::write(upload_dir.join("bundle.zip"), &bytes).unwrap();
        let id = "test-retry-archive";
        let upload = ArchiveUpload {
            name: "bundle.zip".into(),
            decoded_name: String::new(),
            is_zip: true,
            is_tar: false,
            upload_dir: upload_dir.clone(),
            target_dir: target_dir.clone(),
            compressed_size: bytes.len() as u64,
        };
        assert!(
            extract_uploaded_archive(upload, Some(id.into()))
                .await
                .is_err()
        );
        let Json(failed) = upload_progress(AxPath(id.into())).await.unwrap();
        assert_eq!(failed["retryable"], true);
        assert!(upload_dir.join("bundle.zip").is_file());
        assert!(!upload_dir.join("contents").exists());

        std::fs::remove_file(&target_dir).unwrap();
        let Json(accepted) = retry_archive(AxPath(id.into())).await.unwrap();
        assert_eq!(accepted["accepted"], true);
        let progress = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let Json(progress) = upload_progress(AxPath(id.into())).await.unwrap();
                if progress["done"] == true {
                    break progress;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(progress["phase"], "complete");
        assert_eq!(
            std::fs::read(target_dir.join("example.txt")).unwrap(),
            b"content"
        );
        assert!(!upload_dir.exists());
        assert!(retry_archive(AxPath(id.into())).await.is_err());
    }

    #[tokio::test]
    async fn services_drop_published_mbtiles_after_the_file_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let publish = temp.path().join("publish");
        std::fs::create_dir(&publish).unwrap();
        let path = publish.join("layer.mbtiles");
        let (app, id) = test_app(&path);
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: app.token.clone(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().to_path_buf(),
        });
        register(&app, &path).unwrap();

        let listed = wmts(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetCapabilities".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        let listed = axum::body::to_bytes(listed.into_body(), usize::MAX)
            .await
            .unwrap();
        let listed = String::from_utf8_lossy(&listed);
        assert!(listed.contains(&id));
        assert!(listed.contains("<Format>image/png</Format>"));
        assert!(!listed.contains("<Format>image/jpeg</Format>"));
        assert!(
            listed
                .contains("<TileMatrixLimits><TileMatrix>0</TileMatrix><MinTileRow>0</MinTileRow>")
        );
        assert!(listed.contains("<ows:WGS84BoundingBox"));

        std::fs::remove_file(&path).unwrap();
        let removed = wmts(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetCapabilities".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        let removed = axum::body::to_bytes(removed.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&removed).contains(&id));

        let tile_response = tile(
            State(app.clone()),
            AxPath((id.clone(), 0, 0, "0.png".into())),
        )
        .await;
        assert_eq!(tile_response.status(), StatusCode::NOT_FOUND);
        let wms = wms(
            State(app),
            Query(HashMap::from([
                ("SERVICE".into(), "WMS".into()),
                ("REQUEST".into(), "GetMap".into()),
                ("LAYERS".into(), id),
                ("CRS".into(), "EPSG:3857".into()),
                (
                    "BBOX".into(),
                    "-20037508,-20037508,20037508,20037508".into(),
                ),
                ("WIDTH".into(), "16".into()),
                ("HEIGHT".into(), "16".into()),
                ("FORMAT".into(), "image/png".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(wms.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn wmts_tiles_do_not_publish_wfs_footprints() {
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
        let capabilities = String::from_utf8_lossy(&capabilities);
        assert!(capabilities.contains(&id));
        assert!(capabilities.contains("<ows:Identifier>EPSG:3857</ows:Identifier>"));
        assert!(capabilities.contains("Web Mercator (EPSG:3857)"));

        let tile = wmts(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetTile".into()),
                ("LAYER".into(), id.clone()),
                ("TILEMATRIXSET".into(), "EPSG:3857".into()),
                ("TILEMATRIX".into(), "0".into()),
                ("TILEROW".into(), "0".into()),
                ("TILECOL".into(), "0".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(tile.status(), StatusCode::OK);
        let exact = axum::body::to_bytes(tile.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(exact[..8], [137, 80, 78, 71, 13, 10, 26, 10]);

        let overzoom = wmts(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetTile".into()),
                ("LAYER".into(), id.clone()),
                ("TILEMATRIXSET".into(), "GoogleMapsCompatible".into()),
                ("TILEMATRIX".into(), "1".into()),
                ("TILEROW".into(), "1".into()),
                ("TILECOL".into(), "0".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(overzoom.status(), StatusCode::OK);
        let overzoom = axum::body::to_bytes(overzoom.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(overzoom[..8], [137, 80, 78, 71, 13, 10, 26, 10]);

        let wms_capabilities = wms(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMS".into()),
                ("REQUEST".into(), "GetCapabilities".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        let wms_capabilities = axum::body::to_bytes(wms_capabilities.into_body(), usize::MAX)
            .await
            .unwrap();
        let wms_capabilities = String::from_utf8_lossy(&wms_capabilities);
        assert!(wms_capabilities.contains("WMS_Capabilities"));
        assert!(wms_capabilities.contains(&format!(
            "<Name>{id}</Name><Title>Test layer</Title><CRS>EPSG:3857</CRS><Format>image/png</Format><Format>image/jpeg</Format>"
        )));

        let capabilities = wfs(
            State(app.clone()),
            Query(HashMap::from([(
                "REQUEST".into(),
                "GetCapabilities".into(),
            )])),
            HeaderMap::new(),
        )
        .await;
        let capabilities = axum::body::to_bytes(capabilities.into_body(), usize::MAX)
            .await
            .unwrap();
        let capabilities = String::from_utf8_lossy(&capabilities);
        assert!(!capabilities.contains("tile_layers"));
        assert!(!capabilities.contains("Published tile layer footprints"));
        assert!(capabilities.contains("uploaded_features"));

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
        assert_eq!(features.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn public_services_lists_status_and_copyable_protocol_urls() {
        let temp = tempfile::tempdir().unwrap();
        let (app, id) = test_app(&temp.path().join("public.mbtiles"));
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("maps.example"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let Json(services) = public_services(State(app), headers).await;
        assert_eq!(services["status"], "online");
        assert_eq!(services["registered_layers"], 1);
        assert_eq!(services["mbtiles"], 1);
        assert_eq!(services["wfs"], true);
        assert!(
            services["endpoints"]["wfs"]
                .as_str()
                .unwrap()
                .contains("REQUEST=GetCapabilities")
        );
        assert_eq!(services["total_tiles"], 1);
        assert!(services["suggestion"].is_string());
        assert!(
            services["endpoints"]["xyz"]
                .as_str()
                .unwrap()
                .contains("/xyz/{layer_id}/{z}/{x}/{y}")
        );
        let layer = &services["layers"][0];
        assert_eq!(layer["id"], id);
        assert!(layer["xyz"].as_str().unwrap().ends_with(".png"));
        assert!(layer["wms"].as_str().unwrap().contains("FORMAT=image/png"));
        assert!(layer["wmts"].as_str().unwrap().contains("FORMAT=image/png"));
        assert!(
            layer["wmts"]
                .as_str()
                .unwrap()
                .contains("TILEMATRIXSET=EPSG:3857")
        );
        assert_eq!(layer["crs"], "EPSG:3857");
        assert_eq!(layer["projection"], "Web Mercator");
        for protocol in ["xyz", "wmts", "wms"] {
            let endpoint = layer[protocol].as_str().unwrap();
            assert!(endpoint.starts_with("https://maps.example/"));
        }
        assert!(layer.get("wfs").is_none());
    }

    #[tokio::test]
    async fn webp_mbtiles_are_not_advertised_or_served_as_wms() {
        let temp = tempfile::tempdir().unwrap();
        let (app, id) =
            test_app_with_format(&temp.path().join("webp-service.mbtiles"), ImageFormat::WebP);

        let path = app.tiles.lock()[&id].path().to_path_buf();
        let output = register(&app, &path).unwrap();
        assert!(output["wms"].is_null());
        assert!(output.get("wfs").is_none());
        assert!(output["xyz"].as_str().unwrap().ends_with(".webp"));

        let capabilities = wms(
            State(app.clone()),
            Query(HashMap::from([
                ("SERVICE".into(), "WMS".into()),
                ("REQUEST".into(), "GetCapabilities".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        let capabilities = axum::body::to_bytes(capabilities.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&capabilities).contains(&id));

        let response = wms(
            State(app),
            Query(HashMap::from([
                ("SERVICE".into(), "WMS".into()),
                ("REQUEST".into(), "GetMap".into()),
                ("LAYERS".into(), id),
                ("CRS".into(), "EPSG:3857".into()),
                (
                    "BBOX".into(),
                    "-20037508,-20037508,20037508,20037508".into(),
                ),
                ("WIDTH".into(), "16".into()),
                ("HEIGHT".into(), "16".into()),
                ("FORMAT".into(), "image/png".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn xyz_extension_transcodes_png_tile_to_jpeg() {
        let temp = tempfile::tempdir().unwrap();
        let (app, id) = test_app(&temp.path().join("format.mbtiles"));
        let response = tile(
            State(app.clone()),
            AxPath((id.clone(), 0, 0, "0.jpg".into())),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]));

        let native = tile(State(app), AxPath((id, 0, 0, "0.png".into()))).await;
        assert_eq!(native.headers()[header::CONTENT_TYPE], "image/png");
    }

    #[tokio::test]
    async fn gzip_download_stream_restores_original_mbtiles_bytes() {
        use std::io::Read;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("compressed-test.mbtiles");
        let (app, id) = test_app(&path);
        let original = std::fs::read(&path).unwrap();
        let response = match download_output_gzip(State(app), AxPath(id)).await {
            Ok(response) => response,
            Err(_) => panic!("gzip MBTiles download failed"),
        };
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/gzip");
        assert!(
            response.headers()[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .ends_with("compressed-test.mbtiles.gz\"")
        );

        let compressed = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut decoder = flate2::read::GzDecoder::new(compressed.as_ref());
        let mut restored = Vec::new();
        decoder.read_to_end(&mut restored).unwrap();
        assert_eq!(restored, original);
    }

    #[tokio::test]
    async fn wmts_transcodes_webp_mbtiles_to_png_for_gis_clients() {
        let temp = tempfile::tempdir().unwrap();
        let (app, id) = test_app_with_format(&temp.path().join("webp.mbtiles"), ImageFormat::WebP);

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
        let capabilities = String::from_utf8_lossy(&capabilities);
        assert!(capabilities.contains("<Format>image/png</Format>"));
        assert!(!capabilities.contains("<Format>image/webp</Format>"));
        assert!(capabilities.contains("FORMAT=image/png"));

        let response = wmts(
            State(app),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetTile".into()),
                ("LAYER".into(), id),
                ("TILEMATRIXSET".into(), "GoogleMapsCompatible".into()),
                ("TILEMATRIX".into(), "0".into()),
                ("TILEROW".into(), "0".into()),
                ("TILECOL".into(), "0".into()),
                ("FORMAT".into(), "image/png".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..8], [137, 80, 78, 71, 13, 10, 26, 10]);
    }

    #[tokio::test]
    async fn wmts_preserves_google_maps_tile_row_direction() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rows.mbtiles");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             INSERT INTO metadata VALUES ('name', 'Rows');
             INSERT INTO metadata VALUES ('format', 'png');
             INSERT INTO metadata VALUES ('minzoom', '1');
             INSERT INTO metadata VALUES ('maxzoom', '1');",
        )
        .unwrap();
        for (tms_row, color) in [(0, [255, 0, 0, 255]), (1, [0, 0, 255, 255])] {
            let mut cursor = std::io::Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(256, 256, image::Rgba(color)))
                .write_to(&mut cursor, ImageFormat::Png)
                .unwrap();
            db.execute(
                "INSERT INTO tiles VALUES (1, 0, ?1, ?2)",
                rusqlite::params![tms_row, cursor.into_inner()],
            )
            .unwrap();
        }
        drop(db);
        let (app, id) = {
            let app = Arc::new(App {
                jobs: Jobs::default(),
                token: new_token(),
                lan: true,
                port: 8765,
                tiles: Mutex::default(),
                tile_cache: Mutex::default(),
                admin_hash: None,
                admin_fold_hash: None,
                sessions: Mutex::default(),
                ip_blocks: Mutex::default(),
                work_dir: temp.path().to_path_buf(),
            });
            let output = register(&app, &path).unwrap();
            (app, output["id"].as_str().unwrap().to_string())
        };
        let response = wmts(
            State(app),
            Query(HashMap::from([
                ("SERVICE".into(), "WMTS".into()),
                ("REQUEST".into(), "GetTile".into()),
                ("LAYER".into(), id),
                ("TILEMATRIXSET".into(), "GoogleMapsCompatible".into()),
                ("TILEMATRIX".into(), "1".into()),
                ("TILEROW".into(), "0".into()),
                ("TILECOL".into(), "0".into()),
                ("FORMAT".into(), "image/png".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let pixel = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert_eq!(pixel.get_pixel(0, 0).0, [0, 0, 255, 255]);
    }

    #[tokio::test]
    async fn wms_getmap_renders_registered_png_tiles() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wms-test.mbtiles");
        let mut tile = RgbaImage::new(256, 256);
        for pixel in tile.pixels_mut() {
            *pixel = image::Rgba([220, 30, 40, 255]);
        }
        let mut cursor = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(tile)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);
             INSERT INTO metadata VALUES ('name', 'WMS test');
             INSERT INTO metadata VALUES ('format', 'png');
             INSERT INTO metadata VALUES ('minzoom', '0');
             INSERT INTO metadata VALUES ('maxzoom', '0');
             INSERT INTO metadata VALUES ('bounds', '-180,-85,180,85');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO tiles VALUES (0, 0, 0, ?1)",
            rusqlite::params![cursor.into_inner()],
        )
        .unwrap();
        drop(db);
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: PathBuf::from("/tmp/hkgeotiles-unused-work"),
        });
        let output = register(&app, &path).unwrap();
        let id = output["id"].as_str().unwrap().to_string();
        let response = wms(
            State(app),
            Query(HashMap::from([
                ("SERVICE".into(), "WMS".into()),
                ("REQUEST".into(), "GetMap".into()),
                ("LAYERS".into(), id),
                ("CRS".into(), "EPSG:3857".into()),
                (
                    "BBOX".into(),
                    format!("{},{},{},{}", -geo::HALF, -geo::HALF, geo::HALF, geo::HALF),
                ),
                ("WIDTH".into(), "16".into()),
                ("HEIGHT".into(), "16".into()),
                ("FORMAT".into(), "image/png".into()),
            ])),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let rendered = image::load_from_memory(&body).unwrap().to_rgba8();
        assert_eq!(rendered.get_pixel(8, 8), &image::Rgba([220, 30, 40, 255]));
    }

    #[test]
    fn managed_files_and_folders_can_be_restored_from_trash() {
        let temp = tempfile::tempdir().unwrap();
        let mbtiles = temp.path().join("map.mbtiles");
        std::fs::write(&mbtiles, b"mbtiles").unwrap();
        let mbtiles = mbtiles.canonicalize().unwrap();
        let trashed_file = move_to_trash(&mbtiles).unwrap();
        assert!(!mbtiles.exists());
        let restored_file = restore_from_trash(&trashed_file).unwrap();
        assert_eq!(restored_file, mbtiles);
        assert_eq!(std::fs::read(&restored_file).unwrap(), b"mbtiles");

        let geotiff = temp.path().join("scan.TIFF");
        std::fs::write(&geotiff, b"geotiff").unwrap();
        let geotiff = geotiff.canonicalize().unwrap();
        let trashed_tiff = move_to_trash(&geotiff).unwrap();
        assert_eq!(restore_from_trash(&trashed_tiff).unwrap(), geotiff);

        let folder = temp.path().join("survey");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("notes.txt"), b"kept with folder").unwrap();
        let folder = folder.canonicalize().unwrap();
        let trashed_folder = move_to_trash(&folder).unwrap();
        assert!(!folder.exists());
        let restored_folder = restore_from_trash(&trashed_folder).unwrap();
        assert_eq!(restored_folder, folder);
        assert_eq!(
            std::fs::read(restored_folder.join("notes.txt")).unwrap(),
            b"kept with folder"
        );
    }

    #[tokio::test]
    async fn published_geojson_file_rename_updates_wfs_title_and_preserves_id() {
        let temp = tempfile::tempdir().unwrap();
        let wfs = temp.path().join("wfs");
        std::fs::create_dir_all(&wfs).unwrap();
        let path = wfs.join("boundaries.geojson");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "type": "FeatureCollection",
                "name": "Boundary layer",
                "hkgeotiles_id": "0123456789abcdef",
                "features": []
            }))
            .unwrap(),
        )
        .unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: "token".into(),
            lan: false,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().to_path_buf(),
        });
        let _ = manage_rename(
            State(app.clone()),
            Json(RenamePathBody {
                path: path.display().to_string(),
                name: "districts.geojson".into(),
            }),
        )
        .await
        .unwrap();
        let renamed = wfs.join("districts.geojson");
        let metadata = geojson_collection_path(temp.path(), &renamed).unwrap();
        assert_eq!(metadata["id"], "0123456789abcdef");
        assert_eq!(metadata["name"], "districts");
        let capabilities = wfs_capabilities("http://localhost/wfs", temp.path());
        assert!(capabilities.contains("<wfs:Title>districts</wfs:Title>"));
    }

    #[tokio::test]
    async fn managed_file_can_be_renamed_without_changing_type() {
        let temp = tempfile::tempdir().unwrap();
        let mbtiles = temp.path().join("original.mbtiles");
        let (app, old_id) = test_app_with_format(&mbtiles, ImageFormat::Png);
        let Json(result) = manage_rename(
            State(app.clone()),
            Json(RenamePathBody {
                path: mbtiles.display().to_string(),
                name: "renamed.mbtiles".into(),
            }),
        )
        .await
        .unwrap();
        let renamed = temp.path().join("renamed.mbtiles");
        assert!(!mbtiles.exists());
        assert!(renamed.exists());
        assert_eq!(tile_id(&renamed), old_id);
        let renamed_reader = Reader::open(&renamed).unwrap();
        assert_eq!(renamed_reader.metadata["name"], "renamed");
        let capabilities = wmts_capabilities(&app, "http://localhost/wmts");
        assert!(capabilities.contains("<ows:Title>renamed</ows:Title>"));
        assert!(capabilities.contains(&format!("<ows:Identifier>{old_id}</ows:Identifier>")));
        let wms_capabilities = wms_capabilities(&app, "http://localhost/wms");
        assert!(wms_capabilities.contains("<Title>renamed</Title>"));
        assert_eq!(
            result["path"],
            renamed.canonicalize().unwrap().display().to_string()
        );
        assert!(result["registered"] == true);
        assert!(app.tiles.lock().contains_key(&old_id));

        let result = manage_rename(
            State(app),
            Json(RenamePathBody {
                path: renamed.display().to_string(),
                name: "wrong.geojson".into(),
            }),
        )
        .await;
        assert!(result.is_err());
        assert!(renamed.exists());
    }

    #[tokio::test]
    async fn manage_delete_batch_moves_multiple_items_and_unregisters_services() {
        let temp = tempfile::tempdir().unwrap();
        let mbtiles = temp.path().join("batch.mbtiles");
        let (app, id) = test_app_with_format(&mbtiles, ImageFormat::Png);
        let folder = temp.path().join("survey");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("keep.txt"), b"folder content").unwrap();

        let Json(result) = manage_delete_batch(
            State(app.clone()),
            Json(PathsBody {
                paths: vec![mbtiles.display().to_string(), folder.display().to_string()],
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["deleted"], 2);
        assert!(!mbtiles.exists());
        assert!(!folder.exists());
        assert!(!app.tiles.lock().contains_key(&id));
        let trash = temp.path().join(".hkgeotiles-trash");
        assert_eq!(std::fs::read_dir(trash).unwrap().count(), 2);
    }

    #[test]
    fn trash_rejects_unsupported_and_hidden_paths() {
        let temp = tempfile::tempdir().unwrap();
        let unsupported = temp.path().join("notes.txt");
        std::fs::write(&unsupported, b"keep").unwrap();
        assert!(move_to_trash(&unsupported).is_err());
        let hidden = temp.path().join(".private");
        std::fs::create_dir(&hidden).unwrap();
        assert!(move_to_trash(&hidden).is_err());
        assert!(hidden.exists());
    }

    #[test]
    fn trash_can_be_emptied_without_touching_live_files() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("keep.mbtiles");
        std::fs::write(&live, b"live").unwrap();
        let doomed = temp.path().join("old.mbtiles");
        std::fs::write(&doomed, b"old").unwrap();
        let folder = temp.path().join("archive");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("inside.tif"), b"tif").unwrap();
        move_to_trash(&doomed).unwrap();
        move_to_trash(&folder).unwrap();
        std::fs::write(
            temp.path().join(".hkgeotiles-trash").join("notes.txt"),
            b"stray",
        )
        .unwrap();

        assert_eq!(empty_trash(temp.path()).unwrap(), 2);
        assert_eq!(std::fs::read(&live).unwrap(), b"live");
        assert!(!doomed.exists());
        assert!(!folder.exists());
        assert_eq!(
            std::fs::read(temp.path().join(".hkgeotiles-trash").join("notes.txt")).unwrap(),
            b"stray"
        );
        assert_eq!(empty_trash(temp.path()).unwrap(), 0);

        let another = temp.path().join("gone.tiff");
        std::fs::write(&another, b"tiff").unwrap();
        let trashed = move_to_trash(&another).unwrap();
        purge_trash_item(&trashed).unwrap();
        assert!(!trashed.exists());
        assert!(purge_trash_item(&live).is_err());
        assert!(empty_trash(&temp.path().join(".hkgeotiles-trash")).is_err());
    }

    #[test]
    fn xml_values_are_escaped() {
        assert_eq!(xml_escape("a&<b>\"'"), "a&amp;&lt;b&gt;&quot;&apos;");
    }

    #[test]
    fn processing_and_ui_settings_survive_reload() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.db");
        let mut config = Config::default();
        config.mbtiles_name = "Shared layer".into();
        config.tile_workers = 7;
        let ui = json!({"lang":"en","theme":"dark","basemap":"esri","workspace":"map"});
        persist_settings_to(&path, &config, &ui).unwrap();
        let (loaded_config, loaded_ui) = load_persisted_settings_from(&path).unwrap();
        let loaded_config = loaded_config.unwrap();
        assert_eq!(loaded_config.mbtiles_name, "Shared layer");
        assert_eq!(loaded_config.tile_workers, 7);
        assert_eq!(loaded_ui, ui);
    }

    #[test]
    fn login_failures_lock_after_five_attempts_and_can_reset() {
        let client = format!("login-test-{}", uuid::Uuid::new_v4());
        login_failures().lock().remove(&client);
        for _ in 0..4 {
            record_login_failure(&client);
            assert!(login_blocked(&client).is_none());
        }
        record_login_failure(&client);
        assert!(login_blocked(&client).is_some());

        login_failures().lock().remove(&client);
        assert!(login_blocked(&client).is_none());
    }

    #[test]
    fn client_ip_uses_and_normalizes_the_proxy_reported_address() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", HeaderValue::from_static("2001:0db8::1"));
        assert_eq!(client_ip(&headers).as_deref(), Some("2001:db8::1"));
    }

    #[test]
    fn manual_ip_blocks_persist_and_ignore_expired_entries() {
        let temp = tempfile::tempdir().unwrap();
        let active = IpBlock {
            ip: "203.0.113.8".into(),
            created_at: 100,
            expires_at: None,
            reason: "scanner traffic".into(),
        };
        let expired = IpBlock {
            ip: "203.0.113.9".into(),
            created_at: 100,
            expires_at: Some(101),
            reason: String::new(),
        };
        let blocks = HashMap::from([
            (active.ip.clone(), active.clone()),
            (expired.ip.clone(), expired.clone()),
        ]);
        save_ip_blocks(temp.path(), &blocks).unwrap();
        assert_eq!(load_ip_blocks(temp.path()), blocks);

        let app = App {
            jobs: Jobs::default(),
            token: "launch".into(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::new(blocks),
            work_dir: temp.path().to_path_buf(),
        };
        assert_eq!(active_ip_block(&app, &active.ip), Some(active));
        assert_eq!(active_ip_block(&app, &expired.ip), None);
    }

    #[test]
    fn active_ip_block_supports_cidr_ranges() {
        let temp = tempfile::tempdir().unwrap();
        let app = App {
            jobs: Jobs::default(),
            token: "token".into(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::new(HashMap::from([(
                "203.0.113.0/24".into(),
                IpBlock {
                    ip: "203.0.113.0/24".into(),
                    created_at: 0,
                    expires_at: None,
                    reason: "test network".into(),
                },
            )])),
            work_dir: temp.path().to_path_buf(),
        };
        assert!(active_ip_block(&app, "203.0.113.42").is_some());
        assert!(active_ip_block(&app, "203.0.114.42").is_none());
    }

    #[tokio::test]
    async fn admin_can_add_and_remove_a_persistent_ip_block() {
        let temp = tempfile::tempdir().unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: "launch".into(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().to_path_buf(),
        });
        let Json(added) = manage_ip_block(
            State(app.clone()),
            Json(IpBlockRequest {
                action: None,
                ip: "203.0.113.12".into(),
                duration_seconds: Some(0),
                reason: Some("repeated scanner requests".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(added["block"]["expires_at"], Value::Null);
        assert!(active_ip_block(&app, "203.0.113.12").is_some());
        assert!(load_ip_blocks(temp.path()).contains_key("203.0.113.12"));

        let Json(removed) = manage_ip_block(
            State(app.clone()),
            Json(IpBlockRequest {
                action: Some("remove".into()),
                ip: "203.0.113.12".into(),
                duration_seconds: None,
                reason: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(removed["removed"], true);
        assert!(active_ip_block(&app, "203.0.113.12").is_none());
        assert!(!load_ip_blocks(temp.path()).contains_key("203.0.113.12"));
    }

    #[tokio::test]
    async fn failed_ip_block_persistence_does_not_activate_the_block() {
        let temp = tempfile::tempdir().unwrap();
        let work_dir = temp.path().join("not-a-directory");
        std::fs::write(&work_dir, b"file").unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: "launch".into(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir,
        });
        let result = manage_ip_block(
            State(app.clone()),
            Json(IpBlockRequest {
                action: None,
                ip: "203.0.113.13".into(),
                duration_seconds: Some(0),
                reason: None,
            }),
        )
        .await;
        assert!(result.is_err());
        assert!(active_ip_block(&app, "203.0.113.13").is_none());
    }

    #[tokio::test]
    async fn security_status_includes_recent_scanner_events() {
        let temp = tempfile::tempdir().unwrap();
        let app = Arc::new(App {
            jobs: Jobs::default(),
            token: "launch".into(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: temp.path().to_path_buf(),
        });
        let scanner = Arc::new(blocker::Blocker::default());
        scanner.record(
            "203.0.113.7".parse().unwrap(),
            "/.env",
            StatusCode::NOT_FOUND.as_u16(),
            Instant::now(),
        );

        let Json(status) = security_status(State(app), Extension(scanner), HeaderMap::new()).await;
        assert_eq!(status["scanner_events"].as_array().unwrap().len(), 1);
        assert_eq!(status["scanner_events"][0]["path"], "/.env");
        assert_eq!(status["scanner_events"][0]["blocked"], false);
    }

    #[test]
    fn public_private_server_uses_private_local_upload_root() {
        let app = App {
            jobs: Jobs::default(),
            token: new_token(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: None,
            admin_fold_hash: None,
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: PathBuf::from("/private/HK-Geotiles-Output"),
        };
        assert_eq!(
            local_source_upload_root(&app),
            PathBuf::from("/private/local")
        );
    }

    #[test]
    fn uploaded_source_folder_is_removed_after_mbtiles_job() {
        let temp = tempfile::tempdir().unwrap();
        let upload_root = temp.path().join("local");
        let uploaded = upload_root.join("source-package");
        std::fs::create_dir_all(&uploaded).unwrap();
        std::fs::write(uploaded.join(UPLOADED_SOURCE_MARKER), "uploaded").unwrap();
        std::fs::write(uploaded.join("map.tif"), b"source").unwrap();
        let mut config = Config::default();
        config.source = "local".into();
        config.work = temp.path().join("HK-Geotiles-Output").display().to_string();
        config.local_paths = vec![uploaded.display().to_string()];

        let canonical_uploaded = uploaded.canonicalize().unwrap();
        let removed = cleanup_uploaded_sources(&config, &upload_root).unwrap();
        assert_eq!(removed, vec![canonical_uploaded]);
        assert!(!uploaded.exists());

        let nested_upload = upload_root.join("nested-source");
        let nested_input = nested_upload.join("top-level/maps");
        std::fs::create_dir_all(&nested_input).unwrap();
        std::fs::write(nested_upload.join(UPLOADED_SOURCE_MARKER), "uploaded").unwrap();
        std::fs::write(nested_input.join("map.tif"), b"source").unwrap();
        config.local_paths = vec![nested_input.display().to_string()];
        let nested_canonical = nested_upload.canonicalize().unwrap();
        let removed = cleanup_uploaded_sources(&config, &upload_root).unwrap();
        assert_eq!(removed, vec![nested_canonical]);
        assert!(!nested_upload.exists());
    }

    #[test]
    fn only_passwordless_local_runs_use_standalone_auto_auth() {
        assert!(standalone_auto_auth_for(false, false));
        assert!(!standalone_auto_auth_for(false, true));
        assert!(!standalone_auto_auth_for(true, false));
        assert!(!standalone_auto_auth_for(true, true));
    }

    #[test]
    fn admin_password_accepts_case_spacing_and_fullwidth_characters() {
        let configured = "Secret@5354";
        let app = App {
            jobs: Jobs::default(),
            token: "launch".into(),
            lan: true,
            port: 8765,
            tiles: Mutex::default(),
            tile_cache: Mutex::default(),
            admin_hash: Some(password_digest(configured)),
            admin_fold_hash: Some(password_fold_digest(configured)),
            sessions: Mutex::default(),
            ip_blocks: Mutex::default(),
            work_dir: PathBuf::from("/tmp/hkgeotiles-unused-work"),
        };
        assert!(password_matches(&app, configured));
        assert!(password_matches(&app, "  secret@5354  "));
        assert!(password_matches(&app, "SECRET＠5354"));
        assert!(!password_matches(&app, "Secret@5355"));
        let session = issue_session(&app);
        assert!(signed_session_valid(&app, &session));
        assert!(!signed_session_valid(&app, "1.nonce.00"));
    }
}
