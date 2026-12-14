//! Pure-Rust GeoTIFF access: georeferencing, chunk cache and RGBA windows.
use crate::geo::{self, Bounds, Crs};
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tiff::ColorType;
use tiff::decoder::{Decoder, DecodingResult, Limits};
use tiff::tags::Tag;

type Dec = Decoder<BufReader<File>>;

/// GDAL-style affine geotransform `[x0, dx, rx, y0, ry, dy]`.
pub type GeoTransform = [f64; 6];

#[derive(Debug, Clone, Copy, PartialEq)]
enum PixelKind {
    Gray,
    GrayA,
    Rgb,
    Rgba,
    YCbCr,
    Palette,
}

pub struct GeoTiff {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub crs: Crs,
    pub gt: GeoTransform,
    inv: GeoTransform,
    kind: PixelKind,
    bits: u8,
    samples: usize,
    palette: Vec<[u8; 3]>,
    nodata: Option<f64>,
    tiled: bool,
    chunk_w: u32,
    chunk_h: u32,
    chunks_across: u32,
    pub metadata: HashMap<String, String>,
    pool: Mutex<Vec<Dec>>,
    cache: Mutex<ChunkCache>,
}

struct ChunkCache {
    map: HashMap<u32, (Arc<Vec<u8>>, u64)>,
    tick: u64,
    bytes: usize,
    budget: usize,
}

impl ChunkCache {
    fn get(&mut self, k: u32) -> Option<Arc<Vec<u8>>> {
        self.tick += 1;
        let t = self.tick;
        self.map.get_mut(&k).map(|e| {
            e.1 = t;
            e.0.clone()
        })
    }
    fn put(&mut self, k: u32, v: Arc<Vec<u8>>) {
        self.tick += 1;
        self.bytes += v.len();
        if let Some(old) = self.map.insert(k, (v, self.tick)) {
            self.bytes -= old.0.len();
        }
        while self.bytes > self.budget && self.map.len() > 1 {
            let (&oldest, _) = self.map.iter().min_by_key(|(_, e)| e.1).unwrap();
            if let Some(e) = self.map.remove(&oldest) {
                self.bytes -= e.0.len();
            }
        }
    }
}

fn open_decoder(path: &Path) -> Result<Dec> {
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    Ok(Decoder::new(BufReader::with_capacity(1 << 16, f))?.with_limits(Limits::unlimited()))
}

fn invert(gt: &GeoTransform) -> Result<GeoTransform> {
    let det = gt[1] * gt[5] - gt[2] * gt[4];
    if det.abs() < 1e-18 {
        bail!("degenerate geotransform");
    }
    let (a, b, d, e) = (gt[5] / det, -gt[2] / det, -gt[4] / det, gt[1] / det);
    Ok([
        -(a * gt[0] + b * gt[3]),
        a,
        b,
        -(d * gt[0] + e * gt[3]),
        d,
        e,
    ])
}

fn read_world_file(path: &Path) -> Option<GeoTransform> {
    for ext in ["tfw", "wld", "TFW", "WLD"] {
        let p = path.with_extension(ext);
        if let Ok(s) = std::fs::read_to_string(&p) {
            let v: Vec<f64> = s
                .split_whitespace()
                .filter_map(|t| t.parse().ok())
                .collect();
            if v.len() >= 6 {
                // World files reference the centre of the upper-left pixel.
                return Some([
                    v[4] - v[0] / 2.0 - v[2] / 2.0,
                    v[0],
                    v[2],
                    v[5] - v[1] / 2.0 - v[3] / 2.0,
                    v[1],
                    v[3],
                ]);
            }
        }
    }
    None
}

fn parse_gdal_metadata(xml: &str) -> HashMap<String, String> {
    let re = regex::Regex::new(r#"<Item\s+name="([^"]+)"[^>]*>([^<]*)</Item>"#).unwrap();
    re.captures_iter(xml)
        .map(|c| {
            (
                c[1].to_string(),
                c[2].replace("&amp;", "&")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\""),
            )
        })
        .collect()
}

impl GeoTiff {
    /// Open a GeoTIFF. `assume_hk80` enables the HK80 fallback for files with missing CRS keys
    /// whose coordinates lie inside the HK80 grid.
    pub fn open(path: &Path, assume_hk80: bool) -> Result<GeoTiff> {
        let mut d = open_decoder(path)?;
        let (width, height) = d.dimensions()?;
        if d.find_tag_unsigned::<u16>(Tag::PlanarConfiguration)?
            .unwrap_or(1)
            == 2
        {
            bail!(
                "{}: planar-separate TIFFs are not supported",
                path.display()
            );
        }
        let (kind, bits, samples) = match d.colortype()? {
            ColorType::Gray(b) => (PixelKind::Gray, b, 1),
            ColorType::GrayA(b) => (PixelKind::GrayA, b, 2),
            ColorType::RGB(b) => (PixelKind::Rgb, b, 3),
            ColorType::RGBA(b) => (PixelKind::Rgba, b, 4),
            ColorType::YCbCr(b) => (PixelKind::YCbCr, b, 3),
            ColorType::Palette(b) => (PixelKind::Palette, b, 1),
            ColorType::Multiband {
                bit_depth,
                num_samples,
            } if num_samples >= 3 => (
                if num_samples >= 4 {
                    PixelKind::Rgba
                } else {
                    PixelKind::Rgb
                },
                bit_depth,
                num_samples as usize,
            ),
            ColorType::Multiband {
                bit_depth,
                num_samples: 2,
            } => (PixelKind::GrayA, bit_depth, 2),
            other => bail!("{}: unsupported colour type {other:?}", path.display()),
        };
        if !matches!(bits, 1 | 2 | 4 | 8 | 16) {
            bail!("{}: unsupported bit depth {bits}", path.display());
        }
        let palette = if kind == PixelKind::Palette {
            let cm = d.get_tag_u16_vec(Tag::ColorMap)?;
            let n = cm.len() / 3;
            (0..n)
                .map(|i| {
                    [
                        (cm[i] >> 8) as u8,
                        (cm[n + i] >> 8) as u8,
                        (cm[2 * n + i] >> 8) as u8,
                    ]
                })
                .collect()
        } else {
            vec![]
        };
        let nodata = match d.find_tag(Tag::GdalNodata)? {
            Some(v) => v
                .into_string()
                .ok()
                .and_then(|s| s.trim_matches(char::from(0)).trim().parse::<f64>().ok()),
            None => None,
        };
        let metadata = match d.find_tag(Tag::Unknown(42112))? {
            Some(v) => v
                .into_string()
                .map(|s| parse_gdal_metadata(&s))
                .unwrap_or_default(),
            None => HashMap::new(),
        };

        // Georeferencing.
        let keys = d
            .find_tag(Tag::GeoKeyDirectoryTag)?
            .map(|v| v.into_u16_vec())
            .transpose()?
            .unwrap_or_default();
        let mut geokeys: HashMap<u16, u16> = HashMap::new();
        if keys.len() >= 4 {
            for k in keys[4..].chunks_exact(4) {
                if k[1] == 0 {
                    geokeys.insert(k[0], k[3]);
                }
            }
        }
        let pixel_is_point = geokeys.get(&1025) == Some(&2);
        let mut gt: Option<GeoTransform> = None;
        if let Some(m) = d
            .find_tag(Tag::ModelTransformationTag)?
            .map(|v| v.into_f64_vec())
            .transpose()?
        {
            if m.len() >= 8 {
                gt = Some([m[3], m[0], m[1], m[7], m[4], m[5]]);
            }
        }
        if gt.is_none() {
            let scale = d
                .find_tag(Tag::ModelPixelScaleTag)?
                .map(|v| v.into_f64_vec())
                .transpose()?;
            let tie = d
                .find_tag(Tag::ModelTiepointTag)?
                .map(|v| v.into_f64_vec())
                .transpose()?;
            if let (Some(s), Some(t)) = (scale, tie) {
                if s.len() >= 2 && t.len() >= 6 {
                    gt = Some([
                        t[3] - t[0] * s[0],
                        s[0],
                        0.0,
                        t[4] + t[1] * s[1],
                        0.0,
                        -s[1],
                    ]);
                }
            }
        }
        if let (Some(g), true) = (gt.as_mut(), pixel_is_point) {
            g[0] -= g[1] / 2.0 + g[2] / 2.0;
            g[3] -= g[4] / 2.0 + g[5] / 2.0;
        }
        let gt = match gt.or_else(|| read_world_file(path)) {
            Some(g) => g,
            None => bail!(
                "{}: no georeferencing (GeoTIFF tags or .tfw/.wld)",
                path.display()
            ),
        };
        let epsg = geokeys
            .get(&3072)
            .or_else(|| geokeys.get(&2048))
            .copied()
            .map(u32::from);
        let mut crs = epsg.and_then(Crs::from_epsg);
        if crs.is_none() {
            let prj = std::fs::read_to_string(path.with_extension("prj")).unwrap_or_default();
            if prj.contains("Hong_Kong_1980") || prj.contains("Hong Kong 1980") {
                crs = Some(Crs::Hk80);
            }
        }
        let corners = [
            (gt[0], gt[3]),
            (
                gt[0] + gt[1] * width as f64 + gt[2] * height as f64,
                gt[3] + gt[4] * width as f64 + gt[5] * height as f64,
            ),
        ];
        let in_hk80 = corners.iter().all(|&(x, y)| {
            (700000.0..=1000000.0).contains(&x) && (700000.0..=1000000.0).contains(&y)
        });
        let in_lonlat = corners
            .iter()
            .all(|&(x, y)| (113.0..=116.0).contains(&x) && (21.0..=24.0).contains(&y));
        let crs = match crs {
            Some(c) => c,
            None if assume_hk80 && in_hk80 => Crs::Hk80,
            None if in_lonlat => Crs::Wgs84,
            None => bail!(
                "{}: CRS is not EPSG:2326/4326/3857 and HK80 fallback {} (bounds must lie inside 700000–1000000 m)",
                path.display(),
                if assume_hk80 {
                    "did not apply"
                } else {
                    "is disabled"
                }
            ),
        };

        let tiled = matches!(d.get_chunk_type(), tiff::decoder::ChunkType::Tile);
        let (chunk_w, chunk_h) = d.chunk_dimensions();
        let chunks_across = if tiled { width.div_ceil(chunk_w) } else { 1 };
        Ok(GeoTiff {
            path: path.to_path_buf(),
            width,
            height,
            crs,
            inv: invert(&gt)?,
            gt,
            kind,
            bits,
            samples,
            palette,
            nodata,
            tiled,
            chunk_w,
            chunk_h: chunk_h.max(1),
            chunks_across,
            metadata,
            pool: Mutex::new(vec![d]),
            cache: Mutex::new(ChunkCache {
                map: HashMap::new(),
                tick: 0,
                bytes: 0,
                budget: 384 << 20,
            }),
        })
    }

    pub fn bounds(&self) -> Bounds {
        let mut b: Option<Bounds> = None;
        for (c, r) in [
            (0.0, 0.0),
            (self.width as f64, 0.0),
            (0.0, self.height as f64),
            (self.width as f64, self.height as f64),
        ] {
            let (x, y) = self.pixel_to_world(c, r);
            b = Some(geo::union(b, &[x, y, x, y]));
        }
        b.unwrap()
    }

    /// Footprint of the raster in HK80 metres.
    pub fn hk80_bounds(&self) -> Result<Bounds> {
        let b = self.bounds();
        if self.crs == Crs::Hk80 {
            return Ok(b);
        }
        let mut out: Option<Bounds> = None;
        for i in 0..=8 {
            let t = i as f64 / 8.0;
            for (x, y) in [
                (b[0] + (b[2] - b[0]) * t, b[1]),
                (b[0] + (b[2] - b[0]) * t, b[3]),
                (b[0], b[1] + (b[3] - b[1]) * t),
                (b[2], b[1] + (b[3] - b[1]) * t),
            ] {
                let (e, n) = geo::to_hk80(self.crs, x, y)?;
                out = Some(geo::union(out, &[e, n, e, n]));
            }
        }
        Ok(out.unwrap())
    }

    pub fn merc_bounds(&self) -> Result<Bounds> {
        geo::bounds_to_merc(self.crs, &self.bounds())
    }

    pub fn pixel_to_world(&self, c: f64, r: f64) -> (f64, f64) {
        let g = &self.gt;
        (g[0] + c * g[1] + r * g[2], g[3] + c * g[4] + r * g[5])
    }

    pub fn world_to_pixel(&self, x: f64, y: f64) -> (f64, f64) {
        let g = &self.inv;
        (g[0] + x * g[1] + y * g[2], g[3] + x * g[4] + y * g[5])
    }

    /// Approximate ground size of one pixel in the raster CRS units.
    pub fn pixel_size(&self) -> f64 {
        ((self.gt[1].powi(2) + self.gt[4].powi(2)).sqrt()
            * (self.gt[2].powi(2) + self.gt[5].powi(2)).sqrt())
        .sqrt()
    }

    fn chunk_rgba(&self, idx: u32) -> Result<Arc<Vec<u8>>> {
        if let Some(c) = self.cache.lock().get(idx) {
            return Ok(c);
        }
        let mut dec = match self.pool.lock().pop() {
            Some(d) => d,
            None => open_decoder(&self.path)?,
        };
        let (cw, ch) = dec.chunk_data_dimensions(idx);
        let res = dec.read_chunk(idx);
        self.pool.lock().push(dec);
        let data = res.with_context(|| format!("{}: read chunk {idx}", self.path.display()))?;
        let rgba = Arc::new(self.to_rgba(data, cw as usize, ch as usize)?);
        self.cache.lock().put(idx, rgba.clone());
        Ok(rgba)
    }

    fn to_rgba(&self, data: DecodingResult, w: usize, h: usize) -> Result<Vec<u8>> {
        let n = w * h;
        let mut out = vec![0u8; n * 4];
        let ns = self.samples;
        let nodata = self.nodata;
        let is_nodata = |v: &[f64]| -> bool {
            match nodata {
                Some(nd) => v.iter().all(|x| (*x - nd).abs() < 1e-9),
                None => false,
            }
        };
        // Sub-byte rows are padded to whole bytes.
        let unpack = |bytes: &[u8], x: usize, y: usize| -> u8 {
            let bits = self.bits as usize;
            let row_bytes = (w * bits).div_ceil(8);
            let bit = x * bits;
            let byte = bytes[y * row_bytes + bit / 8];
            let shift = 8 - bits - (bit % 8);
            (byte >> shift) & ((1u16 << bits) - 1) as u8
        };
        let samples_f: Vec<f64>;
        let samples: &[f64] = match &data {
            DecodingResult::U8(v) if self.bits >= 8 => {
                samples_f = v.iter().map(|&x| x as f64).collect();
                &samples_f
            }
            DecodingResult::U8(v) => {
                samples_f = (0..h)
                    .flat_map(|y| (0..w).map(move |x| (x, y)))
                    .map(|(x, y)| unpack(v, x, y) as f64)
                    .collect();
                &samples_f
            }
            DecodingResult::U16(v) => {
                samples_f = v.iter().map(|&x| x as f64).collect();
                &samples_f
            }
            _ => bail!(
                "{}: only 1–16 bit unsigned samples are supported",
                self.path.display()
            ),
        };
        let scale = |v: f64| -> u8 {
            match self.bits {
                16 => (v / 257.0).round() as u8,
                8 => v as u8,
                b => (v * 255.0 / ((1u32 << b) - 1) as f64).round() as u8,
            }
        };
        for i in 0..n {
            let s = &samples[i * ns..i * ns + ns];
            let px: [u8; 4] = match self.kind {
                PixelKind::Gray => {
                    let g = scale(s[0]);
                    [g, g, g, 255]
                }
                PixelKind::GrayA => {
                    let g = scale(s[0]);
                    [g, g, g, scale(s[1])]
                }
                PixelKind::Rgb => [scale(s[0]), scale(s[1]), scale(s[2]), 255],
                PixelKind::Rgba => [scale(s[0]), scale(s[1]), scale(s[2]), scale(s[3])],
                PixelKind::YCbCr => {
                    let (y, cb, cr) = (
                        scale(s[0]) as f64,
                        scale(s[1]) as f64 - 128.0,
                        scale(s[2]) as f64 - 128.0,
                    );
                    let c = |v: f64| v.round().clamp(0.0, 255.0) as u8;
                    [
                        c(y + 1.402 * cr),
                        c(y - 0.344136 * cb - 0.714136 * cr),
                        c(y + 1.772 * cb),
                        255,
                    ]
                }
                PixelKind::Palette => {
                    let p = self
                        .palette
                        .get(s[0] as usize)
                        .copied()
                        .unwrap_or([0, 0, 0]);
                    [p[0], p[1], p[2], 255]
                }
            };
            let px = if is_nodata(
                &s[..ns.min(if matches!(self.kind, PixelKind::Rgba) {
                    3
                } else {
                    ns
                })],
            ) {
                [0, 0, 0, 0]
            } else {
                px
            };
            out[i * 4..i * 4 + 4].copy_from_slice(&px);
        }
        Ok(out)
    }

    /// Read an RGBA window. With `step > 1`, each output pixel is the alpha-weighted
    /// mean of a `step × step` block (anti-aliased decimation for low zooms).
    /// Pixels outside the raster are transparent.
    pub fn read_window(
        &self,
        x0: i64,
        y0: i64,
        w: usize,
        h: usize,
        step: usize,
    ) -> Result<Vec<u8>> {
        let step = step.max(1);
        let (ow, oh) = (w.div_ceil(step), h.div_ceil(step));
        let mut acc = vec![0u32; ow * oh * 5];
        let (cw, ch) = (self.chunk_w as i64, self.chunk_h as i64);
        let (sx0, sy0) = (x0.max(0), y0.max(0));
        let (sx1, sy1) = (
            (x0 + w as i64).min(self.width as i64),
            (y0 + h as i64).min(self.height as i64),
        );
        if sx0 < sx1 && sy0 < sy1 {
            let (cx0, cx1) = if self.tiled {
                (sx0 / cw, (sx1 - 1) / cw)
            } else {
                (0, 0)
            };
            for cy in sy0 / ch..=(sy1 - 1) / ch {
                for cx in cx0..=cx1 {
                    let idx = if self.tiled {
                        (cy as u32) * self.chunks_across + cx as u32
                    } else {
                        cy as u32
                    };
                    let chunk = self.chunk_rgba(idx)?;
                    let chunk_w = if self.tiled { cw } else { self.width as i64 };
                    let (bx, by) = (if self.tiled { cx * cw } else { 0 }, cy * ch);
                    let rows = (chunk.len() / 4) as i64 / chunk_w;
                    let (ix0, ix1) = (sx0.max(bx), sx1.min(bx + chunk_w));
                    let (iy0, iy1) = (sy0.max(by), sy1.min(by + rows));
                    for y in iy0..iy1 {
                        let orow = ((y - y0) as usize) / step;
                        let src_row = ((y - by) * chunk_w) as usize * 4;
                        for x in ix0..ix1 {
                            let s = src_row + (x - bx) as usize * 4;
                            let a = chunk[s + 3] as u32;
                            let o = (orow * ow + ((x - x0) as usize) / step) * 5;
                            acc[o] += chunk[s] as u32 * a;
                            acc[o + 1] += chunk[s + 1] as u32 * a;
                            acc[o + 2] += chunk[s + 2] as u32 * a;
                            acc[o + 3] += a;
                            acc[o + 4] += 1;
                        }
                    }
                }
            }
        }
        let full = (step * step) as u32;
        let mut out = vec![0u8; ow * oh * 4];
        for i in 0..ow * oh {
            let a = &acc[i * 5..i * 5 + 5];
            if a[3] > 0 {
                out[i * 4] = ((a[0] + a[3] / 2) / a[3]) as u8;
                out[i * 4 + 1] = ((a[1] + a[3] / 2) / a[3]) as u8;
                out[i * 4 + 2] = ((a[2] + a[3] / 2) / a[3]) as u8;
                out[i * 4 + 3] = ((a[3] + full / 2) / full) as u8;
            }
        }
        Ok(out)
    }

    /// Raw GeoTIFF keys for copying georeferencing into a derived file.
    pub fn raw_geo_tags(&self) -> Result<RawGeoTags> {
        let mut d = open_decoder(&self.path)?;
        let f64v = |d: &mut Dec, t| -> Result<Option<Vec<f64>>> {
            Ok(d.find_tag(t)?.map(|v| v.into_f64_vec()).transpose()?)
        };
        Ok(RawGeoTags {
            keys: d
                .find_tag(Tag::GeoKeyDirectoryTag)?
                .map(|v| v.into_u16_vec())
                .transpose()?,
            doubles: f64v(&mut d, Tag::GeoDoubleParamsTag)?,
            ascii: d
                .find_tag(Tag::GeoAsciiParamsTag)?
                .map(|v| v.into_string())
                .transpose()?,
        })
    }
}

#[derive(Default)]
pub struct RawGeoTags {
    pub keys: Option<Vec<u16>>,
    pub doubles: Option<Vec<f64>>,
    pub ascii: Option<String>,
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Write an RGBA GeoTIFF (deflate) with north-up georeferencing and GDAL metadata items.
pub fn write_rgba(
    path: &Path,
    w: u32,
    h: u32,
    rgba: &[u8],
    gt: &GeoTransform,
    geo: &RawGeoTags,
    crs: Crs,
    meta: &[(String, String)],
) -> Result<()> {
    use tiff::encoder::{Compression, DeflateLevel, Predictor, TiffEncoder, colortype};
    let tmp = path.with_extension("tif.partial");
    {
        let f = std::io::BufWriter::new(File::create(&tmp)?);
        let mut enc = TiffEncoder::new(f)?
            .with_compression(Compression::Deflate(DeflateLevel::Balanced))
            .with_predictor(Predictor::Horizontal);
        let mut img = enc.new_image::<colortype::RGBA8>(w, h)?;
        let e = img.encoder();
        e.write_tag(Tag::ModelPixelScaleTag, &[gt[1], -gt[5], 0.0][..])?;
        e.write_tag(
            Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, gt[0], gt[3], 0.0][..],
        )?;
        match &geo.keys {
            Some(k) => e.write_tag(Tag::GeoKeyDirectoryTag, &k[..])?,
            None => {
                let code = crs.epsg() as u16;
                let (model, key) = if crs == Crs::Wgs84 {
                    (2u16, 2048u16)
                } else {
                    (1, 3072)
                };
                e.write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 3, 1024, 0, 1, model, 1025, 0, 1, 1, key, 0, 1, code,
                    ][..],
                )?;
            }
        }
        if let Some(d) = &geo.doubles {
            e.write_tag(Tag::GeoDoubleParamsTag, &d[..])?;
        }
        if let Some(a) = &geo.ascii {
            e.write_tag(Tag::GeoAsciiParamsTag, a.as_str())?;
        }
        if !meta.is_empty() {
            let mut xml = String::from("<GDALMetadata>\n");
            for (k, v) in meta {
                xml.push_str(&format!(
                    "  <Item name=\"{}\">{}</Item>\n",
                    xml_escape(k),
                    xml_escape(v)
                ));
            }
            xml.push_str("</GDALMetadata>");
            e.write_tag(Tag::Unknown(42112), xml.as_str())?;
        }
        img.write_data(rgba)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.tif");
        let (w, h) = (40u32, 30u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for (i, c) in px.chunks_mut(4).enumerate() {
            c.copy_from_slice(&[(i % 256) as u8, 100, 200, 255]);
        }
        let gt = [830000.0, 2.0, 0.0, 820000.0, 0.0, -2.0];
        write_rgba(
            &p,
            w,
            h,
            &px,
            &gt,
            &RawGeoTags::default(),
            Crs::Hk80,
            &[("HKGEOTILES_CROP".into(), "1".into())],
        )
        .unwrap();
        let g = GeoTiff::open(&p, false).unwrap();
        assert_eq!((g.width, g.height, g.crs), (w, h, Crs::Hk80));
        assert_eq!(g.bounds(), [830000.0, 819940.0, 830080.0, 820000.0]);
        assert_eq!(
            g.metadata.get("HKGEOTILES_CROP").map(String::as_str),
            Some("1")
        );
        let win = g.read_window(-1, 0, 3, 1, 1).unwrap();
        assert_eq!(&win[..4], &[0, 0, 0, 0]);
        assert_eq!(&win[4..12], &[0, 100, 200, 255, 1, 100, 200, 255]);
        let half = g.read_window(0, 0, 4, 2, 2).unwrap();
        assert_eq!(half.len(), 2 * 4);
    }
}
