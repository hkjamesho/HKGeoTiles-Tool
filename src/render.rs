//! XYZ tile pyramid builder: per-pixel inverse warp from GeoTIFF sources into Web Mercator.
use crate::geo::{self, Bounds, Crs, Footprint, TILE};
use crate::geotiff::{ElevationMode, GeoTiff, decode_terrain_height, encode_terrain_height};
use crate::jobs::Ctx;
use anyhow::{Context, Result, bail};
use image::{ImageBuffer, Rgba, RgbaImage};
use parking_lot::Mutex;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resampling {
    Auto,
    Average,
    Lanczos,
    Cubic,
    Bilinear,
    Nearest,
    Legacy,
}

const MAX_WORKERS: usize = 2048;
const AUTOMATIC_WORKER_MEMORY_BYTES: u64 = 256 << 20;

fn cpu_workers() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(1, MAX_WORKERS)
}

fn available_memory_bytes() -> Option<u64> {
    let mut system = sysinfo::System::new().ok()?;
    system.refresh_memory();
    Some(system.available_memory()).filter(|&bytes| bytes > 0)
}

fn automatic_worker_count(available_bytes: u64, cpus: usize) -> usize {
    let memory_limit = usize::try_from(available_bytes / AUTOMATIC_WORKER_MEMORY_BYTES)
        .unwrap_or(usize::MAX)
        .clamp(1, MAX_WORKERS);
    cpus.clamp(1, MAX_WORKERS).min(memory_limit)
}

pub fn worker_count(requested: usize) -> usize {
    if requested == 0 {
        available_memory_bytes()
            .map(|bytes| automatic_worker_count(bytes, cpu_workers()))
            .unwrap_or_else(cpu_workers)
    } else {
        requested.clamp(1, MAX_WORKERS)
    }
}

impl Resampling {
    pub const ALL: [Resampling; 6] = [
        Resampling::Auto,
        Resampling::Average,
        Resampling::Lanczos,
        Resampling::Cubic,
        Resampling::Bilinear,
        Resampling::Nearest,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Resampling::Auto => "auto",
            Resampling::Average => "average",
            Resampling::Lanczos => "lanczos",
            Resampling::Cubic => "cubic",
            Resampling::Bilinear => "bilinear",
            Resampling::Nearest => "nearest",
            Resampling::Legacy => "legacy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TileFormat {
    Png,
    #[serde(alias = "jpg")]
    Jpeg,
    Webp,
}

impl TileFormat {
    pub fn ext(self) -> &'static str {
        match self {
            TileFormat::Png => "png",
            TileFormat::Jpeg => "jpg",
            TileFormat::Webp => "webp",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderOpts {
    pub zmin: u8,
    pub zmax: u8,
    pub format: TileFormat,
    pub resampling: Resampling,
    pub sharpen: bool,
    pub workers: usize,
    pub max_candidates: u64,
}

/// One raster contributing to a layer. Earlier sources own overlapping pixels.
#[derive(Clone)]
pub struct Source {
    path: PathBuf,
    assume_hk80: bool,
    tiff: Arc<Mutex<Option<Arc<GeoTiff>>>>,
    merc_extent: OnceLock<Bounds>,
    /// Exclusive map area in HK80 metres (index neatline); `None` = whole raster.
    pub footprint: Option<Footprint>,
    /// Optional user cutline (can only shrink the footprint).
    pub cutline: Option<Footprint>,
    /// Trim this many raster pixels from every edge (scan collars).
    pub border_px: u32,
    /// Used only by floating-point elevation GeoTIFFs.
    pub elevation: ElevationMode,
    pub elevation_only: bool,
    pub label: String,
}

impl Source {
    pub fn deferred(path: &Path, assume_hk80: bool) -> Self {
        let label = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Source {
            path: path.to_path_buf(),
            assume_hk80,
            tiff: Arc::new(Mutex::new(None)),
            merc_extent: OnceLock::new(),
            footprint: None,
            cutline: None,
            border_px: 0,
            elevation: ElevationMode::Hillshade,
            elevation_only: false,
            label,
        }
    }

    #[cfg(test)]
    pub fn new(tiff: Arc<GeoTiff>) -> Self {
        let s = Self::deferred(&tiff.path, true);
        *s.tiff.lock() = Some(tiff);
        s
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn tiff(&self) -> Result<Arc<GeoTiff>> {
        let mut cached = self.tiff.lock();
        if let Some(tiff) = cached.as_ref() {
            return Ok(tiff.clone());
        }
        let tiff = Arc::new(GeoTiff::open(&self.path, self.assume_hk80)?);
        *cached = Some(tiff.clone());
        Ok(tiff)
    }

    pub fn release_resources(&self) {
        let cached = self.tiff.lock().take();
        if let Some(tiff) = cached {
            tiff.release_resources();
        }
    }

    #[cfg(test)]
    fn has_cached_tiff(&self) -> bool {
        self.tiff.lock().is_some()
    }

    /// Web-Mercator extent of the part of the raster that can be drawn.
    /// This is immutable for a prepared Source, so do not reproject it for every tile.
    pub fn merc_bounds(&self) -> Result<Bounds> {
        if let Some(b) = self.merc_extent.get() {
            return Ok(*b);
        }
        let cached = self.tiff.lock().clone();
        let mut b = if let Some(tiff) = cached {
            tiff.merc_bounds()?
        } else {
            GeoTiff::open(&self.path, self.assume_hk80)?.merc_bounds()?
        };
        for f in [&self.footprint, &self.cutline].into_iter().flatten() {
            let fb = geo::bounds_to_merc(Crs::Hk80, &f.bounds)?;
            b = [
                b[0].max(fb[0]),
                b[1].max(fb[1]),
                b[2].min(fb[2]),
                b[3].min(fb[3]),
            ];
        }
        let _ = self.merc_extent.set(b);
        Ok(b)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct BuildState {
    signature: String,
    #[serde(rename = "completedZooms")]
    completed_zooms: Vec<u8>,
    #[serde(default, rename = "progressiveSources")]
    progressive_sources: Vec<PathBuf>,
    #[serde(default, rename = "progressiveBounds")]
    progressive_bounds: Option<Bounds>,
    #[serde(default, rename = "progressiveSignature")]
    progressive_signature: String,
    #[serde(default, rename = "progressiveSourceSignatures")]
    progressive_source_signatures: Vec<String>,
}

pub struct BuildResult {
    pub xyz: PathBuf,
    pub tiles: u64,
    pub zmin: u8,
    pub zmax: u8,
}

const PAD: usize = 8;
const GRID: usize = 16;

/// Bilinearly-interpolated coordinate transform over a tile (17×17 exact samples).
struct Grid {
    size: usize,
    pts: Vec<(f64, f64)>,
}

impl Grid {
    fn build(
        origin: (f64, f64),
        px: f64,
        size: usize,
        f: impl Fn(f64, f64) -> Result<(f64, f64)>,
    ) -> Result<Grid> {
        let mut pts = Vec::with_capacity((GRID + 1) * (GRID + 1));
        for j in 0..=GRID {
            for i in 0..=GRID {
                let x = origin.0 + (i as f64 * size as f64 / GRID as f64) * px;
                let y = origin.1 - (j as f64 * size as f64 / GRID as f64) * px;
                pts.push(f(x, y)?);
            }
        }
        Ok(Grid { size, pts })
    }
    #[inline]
    fn at(&self, u: f64, v: f64) -> (f64, f64) {
        let s = GRID as f64 / self.size as f64;
        let (gu, gv) = (
            (u * s).clamp(0.0, GRID as f64),
            (v * s).clamp(0.0, GRID as f64),
        );
        let (i, j) = ((gu as usize).min(GRID - 1), (gv as usize).min(GRID - 1));
        let (fu, fv) = (gu - i as f64, gv - j as f64);
        let p = |i: usize, j: usize| self.pts[j * (GRID + 1) + i];
        let (a, b, c, d) = (p(i, j), p(i + 1, j), p(i, j + 1), p(i + 1, j + 1));
        (
            a.0 * (1.0 - fu) * (1.0 - fv)
                + b.0 * fu * (1.0 - fv)
                + c.0 * (1.0 - fu) * fv
                + d.0 * fu * fv,
            a.1 * (1.0 - fu) * (1.0 - fv)
                + b.1 * fu * (1.0 - fv)
                + c.1 * (1.0 - fu) * fv
                + d.1 * fu * fv,
        )
    }
}

fn kernel(mode: Resampling, x: f64) -> f64 {
    let x = x.abs();
    match mode {
        Resampling::Bilinear => (1.0 - x).max(0.0),
        Resampling::Cubic => {
            let a = -0.5;
            if x < 1.0 {
                (a + 2.0) * x.powi(3) - (a + 3.0) * x.powi(2) + 1.0
            } else if x < 2.0 {
                a * x.powi(3) - 5.0 * a * x.powi(2) + 8.0 * a * x - 4.0 * a
            } else {
                0.0
            }
        }
        Resampling::Lanczos => {
            if x < 1e-9 {
                1.0
            } else if x < 3.0 {
                let p = std::f64::consts::PI * x;
                3.0 * p.sin() * (p / 3.0).sin() / (p * p)
            } else {
                0.0
            }
        }
        _ => {
            if x < 0.5 {
                1.0
            } else {
                0.0
            }
        }
    }
}

fn support(mode: Resampling) -> f64 {
    match mode {
        Resampling::Bilinear => 1.0,
        Resampling::Cubic => 2.0,
        Resampling::Lanczos => 3.0,
        _ => 0.5,
    }
}

/// Sample an RGBA window at continuous pixel position (sx, sy) with filter scale `scale`
/// (source pixels per destination pixel). Returns straight-alpha RGBA.
fn sample(
    win: &[u8],
    ww: usize,
    wh: usize,
    sx: f64,
    sy: f64,
    mode: Resampling,
    scale: f64,
) -> [u8; 4] {
    if matches!(mode, Resampling::Nearest | Resampling::Legacy) {
        let (x, y) = (sx.floor(), sy.floor());
        if x < 0.0 || y < 0.0 || x >= ww as f64 || y >= wh as f64 {
            return [0; 4];
        }
        let o = (y as usize * ww + x as usize) * 4;
        return [win[o], win[o + 1], win[o + 2], win[o + 3]];
    }
    let fs = scale.max(1.0);
    let r = support(mode) * fs;
    let (cx, cy) = (sx - 0.5, sy - 0.5);
    let (x0, x1) = (
        (cx - r).ceil().max(0.0) as i64,
        ((cx + r).floor() as i64).min(ww as i64 - 1),
    );
    let (y0, y1) = (
        (cy - r).ceil().max(0.0) as i64,
        ((cy + r).floor() as i64).min(wh as i64 - 1),
    );
    if x1 < x0 || y1 < y0 {
        return [0; 4];
    }
    // gdal2tiles-style kernels keep weights on the stack. A per-pixel Vec here
    // dominates runtime once many workers allocate at once.
    let n = (x1 - x0 + 1) as usize;
    let mut stack = [0.0f64; 48];
    let heap;
    let wx: &[f64] = if n <= stack.len() {
        for (i, x) in (x0..=x1).enumerate() {
            stack[i] = kernel(mode, (x as f64 - cx) / fs);
        }
        &stack[..n]
    } else {
        heap = (x0..=x1)
            .map(|x| kernel(mode, (x as f64 - cx) / fs))
            .collect::<Vec<_>>();
        &heap
    };
    let mut acc = [0.0f64; 4];
    let mut wsum = 0.0;
    for y in y0..=y1 {
        let wy = kernel(mode, (y as f64 - cy) / fs);
        if wy == 0.0 {
            continue;
        }
        let row = y as usize * ww;
        for (i, x) in (x0..=x1).enumerate() {
            let w = wx[i] * wy;
            if w == 0.0 {
                continue;
            }
            let o = (row + x as usize) * 4;
            let a = win[o + 3] as f64;
            acc[0] += win[o] as f64 * a * w;
            acc[1] += win[o + 1] as f64 * a * w;
            acc[2] += win[o + 2] as f64 * a * w;
            acc[3] += a * w;
            wsum += w;
        }
    }
    if wsum <= 0.0 || acc[3] <= 0.5 * wsum.abs() {
        return [0; 4];
    }
    let a = acc[3];
    let c = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    [c(acc[0] / a), c(acc[1] / a), c(acc[2] / a), c(a / wsum)]
}

/// Unsharp mask (radius .7, 50 %, threshold 3), skipped wherever the 5×5 neighbourhood has
/// any transparency so that map edges and clip lines never get halos.
pub fn sharpen_light(buf: &mut [u8], w: usize, h: usize) {
    let sigma: f64 = 0.7;
    let k: Vec<f64> = (-2i32..=2)
        .map(|i| (-(i * i) as f64 / (2.0 * sigma * sigma)).exp())
        .collect();
    let ks: f64 = k.iter().sum();
    let k: Vec<f64> = k.iter().map(|v| v / ks).collect();
    let src = buf.to_vec();
    let at = |x: i64, y: i64, c: usize| -> f64 {
        src[((y.clamp(0, h as i64 - 1) as usize) * w + x.clamp(0, w as i64 - 1) as usize) * 4 + c]
            as f64
    };
    let mut tmp = vec![0.0f64; w * h * 3];
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            for c in 0..3 {
                tmp[(y as usize * w + x as usize) * 3 + c] = (-2..=2)
                    .map(|i| k[(i + 2) as usize] * at(x + i, y, c))
                    .sum();
            }
        }
    }
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let mut opaque = true;
            'n: for dy in -2..=2 {
                for dx in -2..=2 {
                    let (xx, yy) = (x + dx, y + dy);
                    if xx >= 0
                        && yy >= 0
                        && xx < w as i64
                        && yy < h as i64
                        && src[(yy as usize * w + xx as usize) * 4 + 3] < 255
                    {
                        opaque = false;
                        break 'n;
                    }
                }
            }
            if !opaque {
                continue;
            }
            for c in 0..3 {
                let blur: f64 = (-2..=2)
                    .map(|j| {
                        k[(j + 2) as usize]
                            * tmp
                                [((y + j).clamp(0, h as i64 - 1) as usize * w + x as usize) * 3 + c]
                    })
                    .sum();
                let orig = at(x, y, c);
                let diff = orig - blur;
                if diff.abs() >= 3.0 {
                    buf[(y as usize * w + x as usize) * 4 + c] =
                        (orig + 0.5 * diff).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

/// Render one tile directly from sources. Returns `None` when fully transparent.
pub fn render_tile(
    sources: &[Source],
    z: u8,
    x: u32,
    y: u32,
    mode: Resampling,
    sharpen: bool,
) -> Result<Option<RgbaImage>> {
    let tb = geo::tile_bounds(z, x, y);
    let px = (tb[2] - tb[0]) / TILE as f64;
    let padded = [
        tb[0] - PAD as f64 * px,
        tb[1] - PAD as f64 * px,
        tb[2] + PAD as f64 * px,
        tb[3] + PAD as f64 * px,
    ];
    let mut active = Vec::new();
    for source in sources {
        if geo::bounds_intersect(&source.merc_bounds()?, &padded) {
            active.push(source);
        }
    }
    render_tile_active(&active, z, x, y, mode, sharpen)
}

/// Render an already filtered set of sources without rescanning the whole catalogue.
/// `base` is the existing rendered tile; an earlier source owns its opaque pixels.
pub fn render_tile_composite(
    active: &[&Source],
    z: u8,
    x: u32,
    y: u32,
    mode: Resampling,
    sharpen: bool,
    base: Option<RgbaImage>,
) -> Result<Option<RgbaImage>> {
    let Some(new) = render_tile_active(active, z, x, y, mode, sharpen)? else {
        return Ok(base);
    };
    let Some(mut old) = base else {
        return Ok(Some(new));
    };
    image::imageops::overlay(&mut old, &new, 0, 0);
    Ok(Some(old))
}

fn render_tile_active(
    active: &[&Source],
    z: u8,
    x: u32,
    y: u32,
    mode: Resampling,
    sharpen: bool,
) -> Result<Option<RgbaImage>> {
    let tb = geo::tile_bounds(z, x, y);
    let terrain = active
        .iter()
        .any(|s| s.elevation == ElevationMode::TerrainRgb);
    let sharpen = sharpen && !terrain;
    let pad = if sharpen { PAD } else { 0 };
    let size = TILE as usize + 2 * pad;
    let px = (tb[2] - tb[0]) / TILE as f64;
    let origin = (tb[0] - pad as f64 * px, tb[3] + pad as f64 * px);

    if active.is_empty() {
        return Ok(None);
    }
    let needs_hk80 = active
        .iter()
        .any(|s| s.footprint.is_some() || s.cutline.is_some());
    let mut grids: HashMap<Crs, Grid> = HashMap::new();
    for crs in active
        .iter()
        .map(|s| s.tiff().map(|t| t.crs))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .chain(needs_hk80.then_some(Crs::Hk80))
    {
        if let std::collections::hash_map::Entry::Vacant(e) = grids.entry(crs) {
            e.insert(Grid::build(origin, px, size, |mx, my| {
                geo::from_merc(crs, mx, my)
            })?);
        }
    }

    struct Prepared<'a> {
        s: &'a Source,
        tiff: Arc<GeoTiff>,
        win: Vec<u8>,
        wx0: f64,
        wy0: f64,
        ww: usize,
        wh: usize,
        step: f64,
        scale: f64,
        mode: Resampling,
    }
    let mut prepared = Vec::new();
    for s in active {
        let tiff = s.tiff()?;
        if s.elevation_only && !tiff.is_elevation() {
            bail!("{} 不是 Float32 單波段高程 GeoTIFF", s.path.display());
        }
        let g = &grids[&tiff.crs];
        let (mut c0, mut r0, mut c1, mut r1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for &(wx, wy) in &g.pts {
            let (c, r) = tiff.world_to_pixel(wx, wy);
            c0 = c0.min(c);
            r0 = r0.min(r);
            c1 = c1.max(c);
            r1 = r1.max(r);
        }
        let scale = ((c1 - c0).max(r1 - r0) / size as f64).max(1e-9);
        let mode = if s.elevation == ElevationMode::TerrainRgb {
            // Interpolating encoded RGB bytes can cross base-256 carry boundaries and
            // produce invalid heights. Elevation averaging happens before encoding.
            Resampling::Nearest
        } else {
            match mode {
                Resampling::Auto if scale > 1.0 => Resampling::Average,
                Resampling::Auto => Resampling::Cubic,
                m => m,
            }
        };
        // Pre-decimate large reductions; the remaining factor is filtered by the kernel.
        let step = if scale >= 4.0 {
            (scale / 2.0).floor().max(1.0)
        } else {
            1.0
        };
        let margin = (support(mode) * scale.max(1.0) + 2.0 * step).ceil();
        let (wx0, wy0) = (
            (c0 - margin).floor().max(0.0),
            (r0 - margin).floor().max(0.0),
        );
        let (wx1, wy1) = (
            (c1 + margin).ceil().min(tiff.width as f64),
            (r1 + margin).ceil().min(tiff.height as f64),
        );
        if wx1 <= wx0 || wy1 <= wy0 {
            continue;
        }
        let (w, h) = ((wx1 - wx0) as usize, (wy1 - wy0) as usize);
        let win =
            tiff.read_window_mode(wx0 as i64, wy0 as i64, w, h, step as usize, s.elevation)?;
        let st = step as usize;
        prepared.push(Prepared {
            s,
            tiff,
            win,
            wx0,
            wy0,
            ww: w.div_ceil(st),
            wh: h.div_ceil(st),
            step,
            scale: scale / step,
            mode,
        });
    }

    let mut buf = vec![0u8; size * size * 4];
    let mut any = false;
    for j in 0..size {
        for i in 0..size {
            let (u, v) = (i as f64 + 0.5, j as f64 + 0.5);
            let hk = needs_hk80.then(|| grids[&Crs::Hk80].at(u, v));
            for p in &prepared {
                if let Some((e, n)) = hk {
                    if p.s.footprint.as_ref().is_some_and(|f| !f.contains(e, n))
                        || p.s.cutline.as_ref().is_some_and(|f| !f.contains(e, n))
                    {
                        continue;
                    }
                }
                let (wx, wy) = grids[&p.tiff.crs].at(u, v);
                let (c, r) = p.tiff.world_to_pixel(wx, wy);
                let bp = p.s.border_px as f64;
                if c < bp
                    || r < bp
                    || c >= p.tiff.width as f64 - bp
                    || r >= p.tiff.height as f64 - bp
                {
                    continue;
                }
                let px = sample(
                    &p.win,
                    p.ww,
                    p.wh,
                    (c - p.wx0) / p.step,
                    (r - p.wy0) / p.step,
                    p.mode,
                    p.scale,
                );
                if px[3] > 0 {
                    buf[(j * size + i) * 4..(j * size + i) * 4 + 4].copy_from_slice(&px);
                    any = true;
                    break;
                }
            }
        }
    }
    if !any {
        return Ok(None);
    }
    if sharpen {
        sharpen_light(&mut buf, size, size);
    }
    let mut out = RgbaImage::new(TILE, TILE);
    for j in 0..TILE as usize {
        let s = ((j + pad) * size + pad) * 4;
        out.as_mut()[j * TILE as usize * 4..(j + 1) * TILE as usize * 4]
            .copy_from_slice(&buf[s..s + TILE as usize * 4]);
    }
    if out.pixels().all(|p| p[3] == 0) {
        return Ok(None);
    }
    Ok(Some(out))
}

pub fn encode(img: &RgbaImage, fmt: TileFormat) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match fmt {
        TileFormat::Png => image::codecs::png::PngEncoder::new_with_quality(
            &mut out,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Adaptive,
        )
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
        )?,
        TileFormat::Jpeg => {
            let rgb = image::RgbImage::from_fn(img.width(), img.height(), |x, y| {
                let px = img.get_pixel(x, y).0;
                let alpha = px[3] as u16;
                image::Rgb(std::array::from_fn(|i| {
                    ((px[i] as u16 * alpha + 255 * (255 - alpha)) / 255) as u8
                }))
            });
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )?;
        }
        TileFormat::Webp => image::codecs::webp::WebPEncoder::new_lossless(&mut out).encode(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
        )?,
    }
    Ok(out)
}
use image::ImageEncoder;

fn tile_path(xyz: &Path, z: u8, x: u32, y: u32, fmt: TileFormat) -> PathBuf {
    xyz.join(z.to_string())
        .join(x.to_string())
        .join(format!("{y}.{}", fmt.ext()))
}

fn same_format(stored: &str, fmt: TileFormat) -> bool {
    stored.eq_ignore_ascii_case(fmt.ext())
        || (fmt == TileFormat::Jpeg && stored.eq_ignore_ascii_case("jpeg"))
}

fn tile_y(name: &str, fmt: &str) -> Option<u32> {
    let (stem, ext) = name.rsplit_once('.')?;
    let ok = ext.eq_ignore_ascii_case(fmt)
        || ((fmt.eq_ignore_ascii_case("jpg") || fmt.eq_ignore_ascii_case("jpeg"))
            && (ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")));
    ok.then(|| stem.parse().ok()).flatten()
}

/// Re-encode an existing XYZ pyramid. Skips tiles that are already present.
pub fn transcode_xyz(
    src: &Path,
    dst: &Path,
    to: TileFormat,
    workers: usize,
    ctx: &Ctx,
) -> Result<u64> {
    let raw =
        std::fs::read(src.join("metadata.json")).context("缺少 XYZ metadata.json，請先完成轉磚")?;
    let mut meta: serde_json::Value = serde_json::from_slice(&raw)?;
    let from = meta["format"].as_str().unwrap_or("png").to_string();
    if same_format(&from, to) {
        bail!("來源已是 {}，無需另存", to.ext());
    }
    let mut tiles = Vec::new();
    for zdir in std::fs::read_dir(src)?.flatten() {
        let Some(z) = zdir.file_name().to_str().and_then(|s| s.parse::<u8>().ok()) else {
            continue;
        };
        for col in std::fs::read_dir(zdir.path())?.flatten() {
            let Some(x) = col.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            for file in std::fs::read_dir(col.path())?.flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if let Some(y) = tile_y(&name, &from) {
                    tiles.push((z, x, y, file.path()));
                }
            }
        }
    }
    if tiles.is_empty() {
        bail!("XYZ 資料夾沒有可轉出的圖磚：{}", src.display());
    }
    let n = tiles.len() as u64;
    let workers = worker_count(workers);
    ctx.log(&format!("另存 {}：{n} 個圖磚，{workers} workers", to.ext()));
    let done = AtomicU64::new(0);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        tiles
            .par_iter()
            .map(|&(z, x, y, ref path)| {
                ctx.check()?;
                let out = tile_path(dst, z, x, y, to);
                if out.is_file() {
                    let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if d % 250 == 0 || d == n {
                        ctx.progress(d, n);
                    }
                    return Ok(());
                }
                let img = image::open(path)
                    .with_context(|| format!("無法讀取圖磚 {}", path.display()))?
                    .to_rgba8();
                write_atomic(&out, &encode(&img, to)?)?;
                let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                if d % 250 == 0 || d == n {
                    ctx.progress(d, n);
                }
                Ok(())
            })
            .collect()
    });
    for result in results {
        result?;
    }
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("format".into(), serde_json::json!(to.ext()));
    }
    std::fs::create_dir_all(dst)?;
    std::fs::write(dst.join("metadata.json"), serde_json::to_vec_pretty(&meta)?)?;
    Ok(n)
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension(format!(
        "{}.tmp{}",
        path.extension().unwrap().to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 2×2 box reduction of four children into a parent tile. Terrain-RGB is decoded
/// before averaging so byte carry boundaries cannot introduce false elevation jumps.
fn downsample(children: [Option<RgbaImage>; 4], terrain: bool) -> Option<RgbaImage> {
    if children.iter().all(Option::is_none) {
        return None;
    }
    let half = TILE / 2;
    if terrain {
        let mut out = RgbaImage::new(TILE, TILE);
        for (k, child) in children.iter().enumerate() {
            let Some(c) = child else { continue };
            let (ox, oy) = ((k as u32 % 2) * half, (k as u32 / 2) * half);
            for y in 0..half {
                for x in 0..half {
                    let mut sum = 0.0f32;
                    let mut count = 0u8;
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        if let Some(z) =
                            decode_terrain_height(c.get_pixel(2 * x + dx, 2 * y + dy).0)
                        {
                            sum += z;
                            count += 1;
                        }
                    }
                    if count > 0 {
                        let [r, g, b] = encode_terrain_height(sum / count as f32);
                        out.put_pixel(ox + x, oy + y, Rgba([r, g, b, 255]));
                    }
                }
            }
        }
        return out.pixels().any(|p| p[3] > 0).then_some(out);
    }
    let mut out: RgbaImage = ImageBuffer::from_pixel(TILE, TILE, Rgba([0, 0, 0, 0]));
    for (k, child) in children.iter().enumerate() {
        let Some(c) = child else { continue };
        let (ox, oy) = ((k as u32 % 2) * half, (k as u32 / 2) * half);
        for y in 0..half {
            for x in 0..half {
                let mut acc = [0u32; 4];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let p = c.get_pixel(2 * x + dx, 2 * y + dy);
                    let a = p[3] as u32;
                    acc[0] += p[0] as u32 * a;
                    acc[1] += p[1] as u32 * a;
                    acc[2] += p[2] as u32 * a;
                    acc[3] += a;
                }
                if acc[3] > 0 {
                    out.put_pixel(
                        ox + x,
                        oy + y,
                        Rgba([
                            (acc[0] / acc[3]) as u8,
                            (acc[1] / acc[3]) as u8,
                            (acc[2] / acc[3]) as u8,
                            ((acc[3] + 2) / 4) as u8,
                        ]),
                    );
                }
            }
        }
    }
    out.pixels().any(|p| p[3] > 0).then_some(out)
}

fn progressive_signature(opts: &RenderOpts, zmax: u8) -> String {
    let mut h = Sha256::new();
    h.update(format!(
        "{:?}|{:?}|{}|{zmax}|{:?}\n",
        opts.format, opts.resampling, opts.sharpen, opts.max_candidates,
    ));
    hex::encode(h.finalize())
}

fn progressive_source_signature(source: &Source) -> String {
    let mut h = Sha256::new();
    h.update(format!(
        "{}|{:?}|{:?}|{:?}\n",
        source.border_px,
        serde_json::to_string(&source.footprint).unwrap_or_default(),
        serde_json::to_string(&source.cutline).unwrap_or_default(),
        source.elevation,
    ));
    hex::encode(h.finalize())
}

pub fn signature(sources: &[Source], opts: &RenderOpts, zmin: u8, zmax: u8) -> String {
    let mut h = Sha256::new();
    for s in sources {
        let meta = std::fs::metadata(&s.path).ok();
        h.update(format!(
            "{}|{:?}|{:?}|{:?}|{}|{:?}|{:?}\n",
            s.path.display(),
            meta.as_ref().map(|m| m.len()),
            meta.and_then(|m| m.modified().ok()),
            serde_json::to_string(&s.footprint).unwrap_or_default(),
            s.border_px,
            serde_json::to_string(&s.cutline).unwrap_or_default(),
            s.elevation,
        ));
    }
    h.update(format!(
        "{:?}|{:?}|{}|{zmin}|{zmax}|v7",
        opts.format, opts.resampling, opts.sharpen
    ));
    hex::encode(h.finalize())
}

/// Render one downloaded source into a staging XYZ base zoom. A later completed
/// build promotes the complete progressive pyramid without rendering the same
/// high-zoom tiles again.
pub fn append_xyz_source(
    source: &Source,
    xyz: &Path,
    opts: &RenderOpts,
    zmax: u8,
    ctx: &Ctx,
) -> Result<()> {
    std::fs::create_dir_all(xyz)?;
    let state_path = xyz.join("build-state.json");
    let mut state: BuildState = std::fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let settings = progressive_signature(opts, zmax);
    let source_settings = progressive_source_signature(source);
    let existing = state
        .progressive_sources
        .iter()
        .position(|path| path == &source.path);
    let source_changed = existing.is_some_and(|index| {
        state
            .progressive_source_signatures
            .get(index)
            .is_none_or(|signature| signature != &source_settings)
    });
    if (!state.progressive_signature.is_empty() && state.progressive_signature != settings)
        || !state.signature.is_empty()
        || source_changed
    {
        ctx.log("轉磚設定已改變：清除舊的 staged XYZ，重新處理目前圖幅。");
        state = BuildState::default();
        for z in 0..=22u8 {
            let _ = std::fs::remove_dir_all(xyz.join(z.to_string()));
        }
    }
    if state.progressive_sources.contains(&source.path) {
        ctx.log(&format!("已接續轉磚：{}（Z{zmax}）", source.label));
        return Ok(());
    }
    state.progressive_signature = settings;
    let bounds = source.merc_bounds().with_context(|| source.label.clone())?;
    if bounds[0] >= bounds[2] || bounds[1] >= bounds[3] {
        state.progressive_sources.push(source.path.clone());
        state.progressive_source_signatures.push(source_settings);
        std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
        return Ok(());
    }
    state.progressive_bounds = Some(geo::union(state.progressive_bounds, &bounds));
    let Some((x0, y0, x1, y1)) = geo::tile_range(zmax, &bounds) else {
        state.progressive_sources.push(source.path.clone());
        state.progressive_source_signatures.push(source_settings);
        std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
        return Ok(());
    };
    let coords: Vec<(u32, u32)> = (y0..=y1)
        .flat_map(|y| (x0..=x1).map(move |x| (x, y)))
        .collect();
    let total = coords.len() as u64;
    if total > opts.max_candidates {
        bail!(
            "Z{zmax} 圖幅／圖磚交集 {total} 超過上限 {}；請縮小範圍或降低最大 Zoom",
            opts.max_candidates
        );
    }
    ctx.log(&format!(
        "下載完成後立即轉磚 Z{zmax}：{}（{total} 個候選圖磚）",
        source.label
    ));
    let workers = worker_count(opts.workers);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;
    let done = AtomicU64::new(0);
    let format = opts.format;
    let results: Vec<Result<()>> = pool.install(|| {
        coords
            .par_iter()
            .map(|&(x, y)| {
                ctx.check()?;
                let path = tile_path(xyz, zmax, x, y, format);
                let base = if path.is_file() {
                    Some(
                        image::open(&path)
                            .with_context(|| format!("無法讀取圖磚 {}", path.display()))?
                            .to_rgba8(),
                    )
                } else {
                    None
                };
                if let Some(image) = render_tile_composite(
                    &[source],
                    zmax,
                    x,
                    y,
                    opts.resampling,
                    opts.sharpen,
                    base,
                )? {
                    write_atomic(&path, &encode(&image, format)?)?;
                }
                let completed = done.fetch_add(1, Ordering::Relaxed) + 1;
                if completed % 250 == 0 || completed == total {
                    ctx.progress(completed, total);
                }
                Ok(())
            })
            .collect()
    });
    for result in results {
        result?;
    }
    source.release_resources();
    state.progressive_sources.push(source.path.clone());
    state
        .progressive_source_signatures
        .push(progressive_source_signature(source));
    std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
    Ok(())
}

/// Render z = `zmax` one GeoTIFF at a time, then build `zmin..zmax-1` by 2×2 reduction.
/// Resumable only after a complete base zoom; this scheduler cannot safely mix old partial tiles.
pub fn build_xyz(
    sources: &[Source],
    xyz: &Path,
    opts: &RenderOpts,
    zmin: u8,
    zmax: u8,
    ctx: &Ctx,
) -> Result<BuildResult> {
    std::fs::create_dir_all(xyz)?;
    let sig = signature(sources, opts, zmin, zmax);
    let source_paths = sources
        .iter()
        .map(|source| source.path.clone())
        .collect::<Vec<_>>();
    let state_path = xyz.join("build-state.json");
    let mut state: BuildState = std::fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let progressive_complete = state.progressive_sources == source_paths
        && progressive_signature(opts, zmax) == state.progressive_signature
        && state.progressive_source_signatures
            == sources
                .iter()
                .map(progressive_source_signature)
                .collect::<Vec<_>>();
    let mut extent = if progressive_complete {
        state.progressive_bounds
    } else {
        None
    };
    if extent.is_none() {
        for source in sources {
            let bounds = source.merc_bounds()?;
            if bounds[0] < bounds[2] && bounds[1] < bounds[3] {
                extent = Some(geo::union(extent, &bounds));
            }
        }
    }
    let Some(extent) = extent else {
        bail!("沒有可渲染的圖源範圍")
    };
    let candidates = geo::count_tiles(zmax, zmax, &extent);
    if candidates > opts.max_candidates {
        bail!(
            "Z{zmax} 候選圖磚 {candidates} 超過上限 {}；請縮小範圍或降低最大 Zoom",
            opts.max_candidates
        );
    };
    if state.signature != sig {
        if progressive_complete {
            state.signature = sig;
            if !state.completed_zooms.contains(&zmax) {
                state.completed_zooms.push(zmax);
            }
            std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
        } else {
            if !state.signature.is_empty() || !state.progressive_sources.is_empty() {
                ctx.log("設定或圖源已改變：清除舊的 XYZ 再重新渲染。");
                for z in 0..=22u8 {
                    let _ = std::fs::remove_dir_all(xyz.join(z.to_string()));
                }
            }
            state = BuildState {
                signature: sig,
                completed_zooms: vec![],
                progressive_sources: vec![],
                progressive_bounds: None,
                progressive_signature: String::new(),
                progressive_source_signatures: vec![],
            };
            std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
        }
    }
    let workers = worker_count(opts.workers);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()?;
    if opts.workers == 0 {
        if let Some(bytes) = available_memory_bytes() {
            ctx.log(&format!(
                "轉磚並行：{workers} workers（CPU 上限 {}；可用 RAM {} MiB，每 worker 預留 256 MiB）",
                cpu_workers(),
                bytes >> 20
            ));
        } else {
            ctx.log(&format!(
                "轉磚並行：{workers} workers（按 CPU；無法讀取可用 RAM）"
            ));
        }
    } else {
        ctx.log(&format!("轉磚並行：{workers} workers（手動設定）"));
    }
    let fmt = opts.format;
    let terrain = sources
        .iter()
        .any(|s| s.elevation == ElevationMode::TerrainRgb);

    // Base zoom: only generate the tile range of the current source. Earlier sources
    // own overlapping opaque pixels; later sources are composited underneath them.
    let mut written = if state.completed_zooms.contains(&zmax) {
        let existing = existing_tiles(xyz, zmax, fmt);
        ctx.log(&format!("Z{zmax} 已完成（續做），略過渲染。"));
        existing
    } else {
        let mut source_jobs = Vec::new();
        let mut total = 0u64;
        for (i, source) in sources.iter().enumerate() {
            let b = source.merc_bounds()?;
            if b[0] >= b[2] || b[1] >= b[3] {
                continue;
            }
            let Some(range) = geo::tile_range(zmax, &b) else {
                continue;
            };
            let n = (range.2 - range.0 + 1) as u64 * (range.3 - range.1 + 1) as u64;
            total += n;
            source_jobs.push((i, source, range, n));
        }
        if total > opts.max_candidates {
            bail!(
                "Z{zmax} 圖幅／圖磚交集 {total} 超過上限 {}；請縮小範圍或降低最大 Zoom",
                opts.max_candidates
            );
        }
        ctx.log(&format!(
            "Z{zmax}：逐幅渲染 {} 個 GeoTIFF（{}，{}）…",
            source_jobs.len(),
            opts.resampling.as_str(),
            if opts.sharpen {
                "light 銳化"
            } else {
                "不銳化"
            }
        ));
        ctx.progress(0, total);
        let mut offset = 0u64;
        for (job, source, range, n) in source_jobs {
            ctx.check()?;
            ctx.log(&format!(
                "Z{zmax}：第 {job}/{} 幅 {}（{n} 個候選圖磚）",
                sources.len(),
                source.label
            ));
            let (x0, y0, x1, y1) = range;
            let coords: Vec<(u32, u32)> = (y0..=y1)
                .flat_map(|y| (x0..=x1).map(move |x| (x, y)))
                .collect();
            let done = AtomicU64::new(0);
            let results: Vec<Result<()>> = pool.install(|| {
                coords
                    .par_iter()
                    .map(|&(x, y)| {
                        ctx.check()?;
                        let path = tile_path(xyz, zmax, x, y, fmt);
                        let base = if path.is_file() {
                            Some(
                                image::open(&path)
                                    .with_context(|| format!("無法讀取圖磚 {}", path.display()))?
                                    .to_rgba8(),
                            )
                        } else {
                            None
                        };
                        let active = [source];
                        if let Some(img) = render_tile_composite(
                            &active,
                            zmax,
                            x,
                            y,
                            opts.resampling,
                            opts.sharpen,
                            base,
                        )? {
                            write_atomic(&path, &encode(&img, fmt)?)?;
                        }
                        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                        if d % 250 == 0 || d == n {
                            ctx.progress(offset + d, total);
                        }
                        Ok(())
                    })
                    .collect()
            });
            for result in results {
                result?;
            }
            offset += n;
            source.release_resources();
        }
        state.completed_zooms.push(zmax);
        std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
        existing_tiles(xyz, zmax, fmt)
    };
    let mut count = written.len() as u64;
    ctx.log(&format!("Z{zmax}：{} 個圖磚", written.len()));

    for z in (zmin..zmax).rev() {
        ctx.check()?;
        let parents: BTreeSet<(u32, u32)> = written.iter().map(|&(x, y)| (x / 2, y / 2)).collect();
        if state.completed_zooms.contains(&z) {
            written = existing_tiles(xyz, z, fmt);
            count += written.len() as u64;
            continue;
        }
        let list: Vec<(u32, u32)> = parents.into_iter().collect();
        let n = list.len() as u64;
        let done = AtomicU64::new(0);
        let results: Vec<Result<Option<(u32, u32)>>> = pool.install(|| {
            list.par_iter()
                .map(|&(x, y)| {
                    ctx.check()?;
                    let kids = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| {
                        image::open(tile_path(xyz, z + 1, 2 * x + dx, 2 * y + dy, fmt))
                            .ok()
                            .map(|i| i.to_rgba8())
                    });
                    let r = if let Some(img) = downsample(kids, terrain) {
                        let path = tile_path(xyz, z, x, y, fmt);
                        write_atomic(&path, &encode(&img, fmt)?)?;
                        Some((x, y))
                    } else {
                        None
                    };
                    let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if d % 250 == 0 || d == n {
                        ctx.progress(d, n);
                    }
                    Ok(r)
                })
                .collect()
        });
        written = results
            .into_iter()
            .try_fold(BTreeSet::new(), |mut found, r| {
                if let Some(tile) = r? {
                    found.insert(tile);
                }
                Ok::<_, anyhow::Error>(found)
            })?;
        count += written.len() as u64;
        ctx.log(&format!(
            "Z{z}：{} 個圖磚（由 Z{} 縮減）",
            written.len(),
            z + 1
        ));
        state.completed_zooms.push(z);
        std::fs::write(&state_path, serde_json::to_vec_pretty(&state)?)?;
    }

    let ll = |x: f64, y: f64| geo::merc_to_lonlat(x, y);
    let (w, s) = ll(extent[0], extent[1]);
    let (e, n) = ll(extent[2], extent[3]);
    let meta = serde_json::json!({
        "scheme": "xyz", "crs": "EPSG:3857", "format": fmt.ext(), "tileSize": 256,
        "minzoom": zmin, "maxzoom": zmax, "attribution": crate::ATTRIBUTION,
        "tiles": count, "resampling": opts.resampling.as_str(), "sharpen": if opts.sharpen { "light" } else { "none" },
        "encoding": if terrain { "mapbox" } else { "" },
        "bounds": [w, s, e, n], "generator": concat!("hkgeotiles-tool ", env!("CARGO_PKG_VERSION")),
    });
    std::fs::write(xyz.join("metadata.json"), serde_json::to_vec_pretty(&meta)?)?;
    Ok(BuildResult {
        xyz: xyz.to_path_buf(),
        tiles: count,
        zmin,
        zmax,
    })
}

fn existing_tiles(xyz: &Path, z: u8, fmt: TileFormat) -> BTreeSet<(u32, u32)> {
    let mut out = BTreeSet::new();
    let Ok(cols) = std::fs::read_dir(xyz.join(z.to_string())) else {
        return out;
    };
    for c in cols.flatten() {
        let Some(x) = c.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        for f in std::fs::read_dir(c.path()).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if let Some(y) = name
                .strip_suffix(&format!(".{}", fmt.ext()))
                .and_then(|s| s.parse::<u32>().ok())
            {
                out.insert((x, y));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geotiff::{RawGeoTags, write_rgba};

    fn synthetic(
        dir: &Path,
        name: &str,
        colour: [u8; 4],
        gt: [f64; 6],
        w: u32,
        h: u32,
    ) -> Arc<GeoTiff> {
        let p = dir.join(name);
        let px: Vec<u8> = (0..w * h).flat_map(|_| colour).collect();
        write_rgba(&p, w, h, &px, &gt, &RawGeoTags::default(), Crs::Hk80, &[]).unwrap();
        Arc::new(GeoTiff::open(&p, true).unwrap())
    }

    #[test]
    fn renders_and_respects_ownership() {
        let dir = tempfile::tempdir().unwrap();
        // Two overlapping 400 m sheets near Central; red is listed first and owns the overlap.
        let red = synthetic(
            dir.path(),
            "a.tif",
            [255, 0, 0, 255],
            [833000.0, 2.0, 0.0, 817000.0, 0.0, -2.0],
            200,
            200,
        );
        let blue = synthetic(
            dir.path(),
            "b.tif",
            [0, 0, 255, 255],
            [833200.0, 2.0, 0.0, 817000.0, 0.0, -2.0],
            200,
            200,
        );
        let sources = vec![Source::new(red), Source::new(blue)];
        let ctx = Ctx::detached();
        let opts = RenderOpts {
            zmin: 14,
            zmax: 16,
            format: TileFormat::Png,
            resampling: Resampling::Auto,
            sharpen: true,
            workers: 2,
            max_candidates: 1000,
        };
        let out = dir.path().join("xyz");
        let r = build_xyz(&sources, &out, &opts, 14, 16, &ctx).unwrap();
        assert!(r.tiles >= 3);
        for source in &sources {
            assert!(!source.has_cached_tiff());
        }
        let (lon, lat) = geo::hk80_to_lonlat(833300.0, 816900.0).unwrap();
        let (mx, my) = geo::lonlat_to_merc(lon, lat);
        let (x, y, _, _) = geo::tile_range(16, &[mx, my, mx + 1.0, my + 1.0]).unwrap();
        let img = render_tile(&sources, 16, x, y, Resampling::Nearest, false)
            .unwrap()
            .unwrap();
        let tb = geo::tile_bounds(16, x, y);
        let (i, j) = (
            ((mx - tb[0]) / (tb[2] - tb[0]) * 256.0) as u32,
            ((tb[3] - my) / (tb[3] - tb[1]) * 256.0) as u32,
        );
        assert_eq!(img.get_pixel(i, j).0, [255, 0, 0, 255]);
        // Resume: second run is a no-op that reports the same tiles.
        let r2 = build_xyz(&sources, &out, &opts, 14, 16, &ctx).unwrap();
        assert_eq!(r.tiles, r2.tiles);
        assert!(out.join("metadata.json").exists());
    }

    #[test]
    fn progressive_sources_are_reused_by_the_final_build() {
        let dir = tempfile::tempdir().unwrap();
        let red = synthetic(
            dir.path(),
            "progress-red.tif",
            [255, 0, 0, 255],
            [833000.0, 2.0, 0.0, 817000.0, 0.0, -2.0],
            200,
            200,
        );
        let blue = synthetic(
            dir.path(),
            "progress-blue.tif",
            [0, 0, 255, 255],
            [833200.0, 2.0, 0.0, 817000.0, 0.0, -2.0],
            200,
            200,
        );
        let sources = vec![Source::new(red), Source::new(blue)];
        let ctx = Ctx::detached();
        let opts = RenderOpts {
            zmin: 14,
            zmax: 16,
            format: TileFormat::Png,
            resampling: Resampling::Auto,
            sharpen: true,
            workers: 2,
            max_candidates: 1000,
        };
        let out = dir.path().join("progressive-xyz");
        append_xyz_source(&sources[0], &out, &opts, 16, &ctx).unwrap();
        append_xyz_source(&sources[1], &out, &opts, 16, &ctx).unwrap();
        assert!(out.join("16").is_dir());
        assert!(!out.join("metadata.json").exists());
        assert!(sources.iter().all(|source| !source.has_cached_tiff()));

        let result = build_xyz(&sources, &out, &opts, 14, 16, &ctx).unwrap();
        assert!(result.tiles >= 3);
        assert!(out.join("metadata.json").exists());
        assert!(sources.iter().all(|source| !source.has_cached_tiff()));
        let state: BuildState =
            serde_json::from_slice(&std::fs::read(out.join("build-state.json")).unwrap()).unwrap();
        assert!(state.completed_zooms.contains(&16));
        assert_eq!(state.progressive_sources.len(), sources.len());
        assert!(state.progressive_bounds.is_some());
    }

    #[test]
    fn progressive_settings_change_invalidates_staged_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source::new(synthetic(
            dir.path(),
            "settings.tif",
            [30, 60, 90, 255],
            [833000.0, 2.0, 0.0, 817000.0, 0.0, -2.0],
            200,
            200,
        ));
        let ctx = Ctx::detached();
        let mut opts = RenderOpts {
            zmin: 14,
            zmax: 16,
            format: TileFormat::Png,
            resampling: Resampling::Auto,
            sharpen: true,
            workers: 2,
            max_candidates: 1000,
        };
        let out = dir.path().join("settings-xyz");
        append_xyz_source(&source, &out, &opts, 16, &ctx).unwrap();
        assert!(!existing_tiles(&out, 16, TileFormat::Png).is_empty());

        opts.sharpen = false;
        append_xyz_source(&source, &out, &opts, 16, &ctx).unwrap();
        let state: BuildState =
            serde_json::from_slice(&std::fs::read(out.join("build-state.json")).unwrap()).unwrap();
        assert_eq!(state.progressive_sources, vec![source.path.clone()]);
        assert_eq!(
            state.progressive_signature,
            progressive_signature(&opts, 16)
        );
        assert_eq!(state.progressive_source_signatures.len(), 1);
    }

    #[test]
    fn terrain_downsample_averages_heights_not_encoded_bytes() {
        let z = [-0.1f32, 0.0, 0.1, 0.2];
        let child = RgbaImage::from_fn(TILE, TILE, |x, y| {
            let [r, g, b] = encode_terrain_height(z[((y % 2) * 2 + x % 2) as usize]);
            Rgba([r, g, b, 255])
        });
        let parent = downsample([Some(child), None, None, None], true).unwrap();
        let decoded = decode_terrain_height(parent.get_pixel(0, 0).0).unwrap();
        assert!((decoded - 0.05).abs() < 0.051, "{decoded}");
    }

    #[test]
    fn worker_count_limits_explicit_values_and_auto_uses_memory() {
        assert_eq!(worker_count(2048), 2048);
        assert_eq!(worker_count(5000), 2048);
        assert_eq!(automatic_worker_count(2 * 1024 << 20, 10), 8);
        assert_eq!(automatic_worker_count(1024 << 20, 4), 4);
        assert_eq!(automatic_worker_count(16 * 1024 << 20, 128), 64);
        assert_eq!(automatic_worker_count(2048 * 1024 << 20, 4096), 2048);
        assert_eq!(automatic_worker_count(0, 10), 1);
    }

    #[test]
    fn encodes_all_supported_tile_formats() {
        let image = RgbaImage::from_pixel(2, 2, Rgba([20, 40, 60, 255]));
        let png = encode(&image, TileFormat::Png).unwrap();
        let jpeg = encode(&image, TileFormat::Jpeg).unwrap();
        let webp = encode(&image, TileFormat::Webp).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
        assert_eq!(&webp[..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
    }

    #[test]
    fn transcodes_png_pyramid_to_jpeg_and_webp() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("png/xyz");
        let tile = src.join("1/0");
        std::fs::create_dir_all(&tile).unwrap();
        let image = RgbaImage::from_pixel(2, 2, Rgba([10, 20, 30, 128]));
        std::fs::write(tile.join("0.png"), encode(&image, TileFormat::Png).unwrap()).unwrap();
        std::fs::write(
            src.join("metadata.json"),
            br#"{"format":"png","minzoom":1,"maxzoom":1}"#,
        )
        .unwrap();
        let ctx = crate::jobs::Ctx::detached();
        let jpeg = dir.path().join("jpeg/xyz");
        let webp = dir.path().join("webp/xyz");
        assert_eq!(
            transcode_xyz(&src, &jpeg, TileFormat::Jpeg, 1, &ctx).unwrap(),
            1
        );
        assert_eq!(
            transcode_xyz(&src, &webp, TileFormat::Webp, 1, &ctx).unwrap(),
            1
        );
        let jpg = std::fs::read(jpeg.join("1/0/0.jpg")).unwrap();
        let web = std::fs::read(webp.join("1/0/0.webp")).unwrap();
        assert_eq!(&jpg[..2], &[0xff, 0xd8]);
        assert_eq!(&web[..4], b"RIFF");
        let meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(jpeg.join("metadata.json")).unwrap()).unwrap();
        assert_eq!(meta["format"], "jpg");
        assert_eq!(
            transcode_xyz(&src, &jpeg, TileFormat::Jpeg, 1, &ctx).unwrap(),
            1
        );
    }

    #[test]
    fn sharpen_skips_transparent_neighbourhood() {
        let (w, h) = (8, 8);
        let mut buf = vec![128u8; w * h * 4];
        buf[3] = 0;
        let before = buf.clone();
        sharpen_light(&mut buf, w, h);
        assert_eq!(buf, before);
    }
}
