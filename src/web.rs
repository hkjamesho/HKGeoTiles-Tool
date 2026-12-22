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

#[derive(RustEmbed)]
#[folder = "ui/"]
struct Ui;

pub struct App {
    jobs: Jobs,
    token: String,
    lan: bool,
    port: u16,
    tiles: Mutex<HashMap<String, Arc<Reader>>>,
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
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let name = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    if !app.lan && !matches!(name, "127.0.0.1" | "localhost" | "[::1]") {
        return (StatusCode::FORBIDDEN, "host not allowed").into_response();
    }
    if req.method() == Method::POST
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
        .route("/ui/{*path}", get(static_file))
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
        "app": "HKGeotiles Tool", "version": env!("CARGO_PKG_VERSION"), "token": app.token,
        "public": app.lan, "defaults": Config::default(), "attribution": crate::ATTRIBUTION, "os": std::env::consts::OS,
        "historical": sources::historical_catalog().unwrap_or_default(),
    }))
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
    Ok(json!({
        "id": id, "path": p.display().to_string(), "name": p.file_name().unwrap().to_string_lossy(),
        "size": m.len(), "modified": modified.map(|t| chrono::DateTime::<chrono::Local>::from(t).to_rfc3339()),
        "metadata": r.metadata, "tiles": format!("/tiles/{id}/{{z}}/{{x}}/{{y}}?v={}-{}", m.len(), revision),
        "download": format!("/api/outputs/{id}/download"),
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
        });
        let url = format!("http://127.0.0.1:{port}/");
        eprintln!(
            "HKGeotiles Tool {} — {url}  (Ctrl+C to quit)",
            env!("CARGO_PKG_VERSION")
        );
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
        let app = Arc::new(App { jobs: Jobs::default(), token: new_token(), lan, port, tiles: Mutex::default() });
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
