//! Source catalogues, selection planning and job execution for every map source.
use crate::geo::{self, Bounds, Footprint};
use crate::geotiff::GeoTiff;
use crate::jobs::Ctx;
use crate::mbtiles;
use crate::net::{self, Item};
use crate::render::{self, RenderOpts, Resampling, Source, TileFormat};
use anyhow::{Context, Result, anyhow, bail};
use chrono::TimeZone;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, mpsc};

#[derive(Embed)]
#[folder = "assets/indexes/"]
struct Indexes;

fn asset(name: &str) -> Result<Vec<u8>> {
    Ok(Indexes::get(name)
        .ok_or_else(|| anyhow!("missing bundled index {name}"))?
        .data
        .into_owned())
}

// ----------------------------------------------------------------------------------------------
// Configuration (keys and defaults follow the V4.7 app)
// ----------------------------------------------------------------------------------------------

fn d_work() -> String {
    if std::env::var_os("RAILWAY_PROJECT_ID").is_some()
        || std::env::var_os("RAILWAY_ENVIRONMENT").is_some()
    {
        "/private/HK-Geotiles-Output".into()
    } else {
        "~/Desktop/HK-Geotiles-Output".into()
    }
}
fn d_name() -> String {
    "Map".into()
}
fn d_zmin() -> u8 {
    12
}
fn d_zmax() -> u8 {
    16
}
fn d_maxc() -> u64 {
    10_000_000
}
fn d_kib() -> f64 {
    64.0
}
fn d_p() -> String {
    "P".into()
}
fn d_single() -> String {
    "single".into()
}
fn d_light() -> String {
    "light".into()
}
fn d_dop() -> String {
    "dop".into()
}
fn d_old600() -> String {
    "old600".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub source: String,
    pub work: String,
    pub zmin: u8,
    pub zmax: u8,
    pub mbtiles: bool,
    pub mbtiles_name: String,
    pub dl_workers: usize,
    pub tile_workers: usize,
    pub tile_format: TileFormat,
    /// Also write JPEG tiles from the rendered pyramid, without a second warp.
    pub export_jpeg: bool,
    /// Also write lossless WebP tiles from the rendered pyramid, without a second warp.
    pub export_webp: bool,
    pub resampling: Resampling,
    pub sharpen: String,
    pub hk80: bool,
    pub max_candidates: u64,
    pub zoom_batch_mode: String,
    pub zoom_batch_ranges: String,
    pub estimate_tile_kib: f64,
    pub test_z: u8,
    pub test_x: Option<u32>,
    pub test_y: Option<u32>,
    pub master_cutlines: String,
    // DOP1000
    pub years: Vec<String>,
    pub variant: String,
    pub bbox: Value,
    pub limit: usize,
    /// Sheet names chosen on the index map. Empty keeps the live bbox/limit query.
    pub dop_sheets: String,
    // Orthophoto
    pub ortho_products: Vec<String>,
    pub ortho_limit: usize,
    pub ortho_sheets: String,
    pub ortho_bbox: Value,
    pub ortho_convert: bool,
    pub ortho_naming: String,
    // iB
    pub ib_limit: usize,
    pub ib_sheets: String,
    pub ib_bbox: Value,
    pub ib_convert: bool,
    // Survey / OLD600
    pub survey_catalog: String,
    pub survey_years: Vec<String>,
    pub survey_limit: usize,
    pub survey_bbox: Value,
    pub survey_sheets: String,
    pub survey_clip: bool,
    pub survey_border_px: u32,
    pub survey_skip_invalid: bool,
    pub survey_naming: String,
    pub survey_convert: bool,
    pub v31_mode: String,
    pub v31_priority: String,
    pub v31_yearmode: String,
    pub hp1c_mode: String,
    pub hp1c_yearmode: String,
    pub old600_years: Vec<String>,
    pub old600_limit: usize,
    pub old600_bbox: Value,
    pub old600_sheets: String,
    pub old600_clip: bool,
    pub old600_border_px: u32,
    pub old600_convert: bool,
    // Historical
    pub historical_ids: Vec<String>,
    pub historical_convert: bool,
    pub historical_layout: String,
    // CEDD airborne LiDAR DSM / DTM
    pub lidar_products: Vec<String>,
    pub lidar_limit: usize,
    pub lidar_sheets: String,
    pub lidar_bbox: Value,
    pub lidar_style: String,
    // Local
    pub local_paths: Vec<String>,
    pub local_layout: String,
    pub dop_unknown_variant: String,
    pub layer_name: String,
    pub local_naming: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            source: d_dop(),
            work: d_work(),
            zmin: d_zmin(),
            zmax: d_zmax(),
            mbtiles: true,
            mbtiles_name: d_name(),
            dl_workers: 4,
            tile_workers: 0,
            tile_format: TileFormat::Png,
            export_jpeg: false,
            export_webp: false,
            resampling: Resampling::Auto,
            sharpen: d_light(),
            hk80: true,
            max_candidates: d_maxc(),
            zoom_batch_mode: d_single(),
            zoom_batch_ranges: String::new(),
            estimate_tile_kib: d_kib(),
            test_z: 12,
            test_x: None,
            test_y: None,
            master_cutlines: String::new(),
            years: vec!["1963".into()],
            variant: d_p(),
            bbox: Value::Null,
            limit: 1,
            dop_sheets: String::new(),
            ortho_products: vec!["DOP5000".into()],
            ortho_limit: 1,
            ortho_sheets: String::new(),
            ortho_bbox: Value::Null,
            ortho_convert: false,
            ortho_naming: "source".into(),
            ib_limit: 1,
            ib_sheets: String::new(),
            ib_bbox: Value::Null,
            ib_convert: true,
            survey_catalog: d_old600(),
            survey_years: vec![],
            survey_limit: 2,
            survey_bbox: Value::Null,
            survey_sheets: String::new(),
            survey_clip: true,
            survey_border_px: 0,
            survey_skip_invalid: false,
            survey_naming: "year".into(),
            survey_convert: true,
            v31_mode: "combined".into(),
            v31_priority: "latest".into(),
            v31_yearmode: "selected".into(),
            hp1c_mode: "combined".into(),
            hp1c_yearmode: "selected".into(),
            old600_years: vec!["1922".into()],
            old600_limit: 2,
            old600_bbox: Value::Null,
            old600_sheets: String::new(),
            old600_clip: true,
            old600_border_px: 0,
            old600_convert: true,
            historical_ids: vec![],
            historical_convert: false,
            historical_layout: "separate".into(),
            lidar_products: vec!["DSM_2020".into()],
            lidar_limit: 2,
            lidar_sheets: String::new(),
            lidar_bbox: Value::Null,
            lidar_style: "hillshade".into(),
            local_paths: vec![],
            local_layout: "auto".into(),
            dop_unknown_variant: "separate".into(),
            layer_name: "Local-GeoTIFF".into(),
            local_naming: "filename".into(),
        }
    }
}

impl Config {
    pub fn work_dir(&self) -> PathBuf {
        let path = expand(&self.work);
        if std::env::var_os("RAILWAY_PROJECT_ID").is_some()
            || std::env::var_os("RAILWAY_ENVIRONMENT").is_some()
        {
            if path.starts_with("/private") {
                path
            } else {
                PathBuf::from("/private/HK-Geotiles-Output")
            }
        } else {
            path
        }
    }
    pub fn validate(&self) -> Result<()> {
        if !(self.zmin <= self.zmax && self.zmax <= 22) {
            bail!("Zoom 範圍須為 0–22，最小值不得大於最大值");
        }
        if !(1..=10_000_000).contains(&self.max_candidates) {
            bail!("候選圖磚上限須為 1–10,000,000");
        }
        if !(1.0..=4096.0).contains(&self.estimate_tile_kib) {
            bail!("每磚估算大小須為 1–4096 KiB");
        }
        if !matches!(self.sharpen.as_str(), "light" | "none" | "off") {
            bail!("銳化選項不合法");
        }
        if self.survey_border_px > 512 || self.old600_border_px > 512 {
            bail!("去邊像素須為 0–512");
        }
        if !matches!(self.lidar_style.as_str(), "hillshade" | "terrain-rgb") {
            bail!("LiDAR 輸出樣式須為 hillshade 或 terrain-rgb");
        }
        if self.source == "lidar"
            && self.lidar_style == "terrain-rgb"
            && (self.tile_format != TileFormat::Png || self.export_jpeg || self.export_webp)
        {
            bail!("Terrain-RGB 必須使用 PNG，請關閉 JPEG／WebP 另存，以免破壞高程數值");
        }
        if !self.mbtiles_name.trim().is_empty() {
            mbtiles::validate_output_name(&self.mbtiles_name)?;
        }
        Ok(())
    }
    fn sharpen(&self) -> bool {
        self.sharpen == "light"
    }
    pub fn extra_formats(&self) -> Vec<TileFormat> {
        let mut out = Vec::new();
        if self.export_jpeg && self.tile_format != TileFormat::Jpeg {
            out.push(TileFormat::Jpeg);
        }
        if self.export_webp && self.tile_format != TileFormat::Webp {
            out.push(TileFormat::Webp);
        }
        out
    }

    pub fn render_opts(&self) -> RenderOpts {
        RenderOpts {
            zmin: self.zmin,
            zmax: self.zmax,
            format: self.tile_format,
            resampling: self.resampling,
            sharpen: self.sharpen(),
            workers: self.tile_workers,
            max_candidates: self.max_candidates,
        }
    }
    fn custom(&self, base: &str) -> Result<String> {
        if self.auto_name() {
            Ok(base.to_string())
        } else {
            Ok(format!(
                "{}-{base}",
                mbtiles::validate_output_name(&self.mbtiles_name)?
            ))
        }
    }
    fn auto_name(&self) -> bool {
        self.mbtiles_name.trim().is_empty() || self.mbtiles_name.eq_ignore_ascii_case("Map")
    }
    /// Is this a mode that renders tiles (vs download only)?
    pub fn rendering(&self) -> bool {
        match self.source.as_str() {
            "historical" => self.historical_convert,
            s if s.starts_with("ib") => self.ib_convert,
            "ortho37" => self.ortho_convert,
            "survey" => self.survey_convert,
            "old600" => self.old600_convert,
            _ => true,
        }
    }
}

pub fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| (p == "~").then_some("")) {
        if let Some(h) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(h).join(rest);
        }
    }
    PathBuf::from(p)
}

fn digest<T: Serialize>(v: &T) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(v).unwrap_or_default()))
}

fn sanitize(s: &str) -> String {
    let out: String = s
        .replace('&', "and")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let re = regex::Regex::new("-+").unwrap();
    re.replace_all(&out, "-").trim_matches('-').to_string()
}

fn split_sheets(s: &str) -> BTreeSet<String> {
    s.split(|c: char| c == ',' || c == '，' || c.is_whitespace())
        .filter(|x| !x.is_empty())
        .map(|x| x.trim().to_uppercase())
        .collect()
}

fn limit<T>(mut v: Vec<T>, n: usize) -> Vec<T> {
    if n > 0 {
        v.truncate(n);
    }
    v
}

// ----------------------------------------------------------------------------------------------
// Zoom batches
// ----------------------------------------------------------------------------------------------

pub fn zoom_batches(c: &Config) -> Result<Vec<(u8, u8)>> {
    let (lo, hi) = (c.zmin, c.zmax);
    if lo > hi || hi > 22 {
        bail!("Zoom 範圍須為 0–22，最小值不得大於最大值");
    }
    match c.zoom_batch_mode.as_str() {
        "single" => Ok(vec![(lo, hi)]),
        "per-level" => Ok((lo..=hi).map(|z| (z, z)).collect()),
        "custom" => {
            let re =
                regex::Regex::new(r"^\s*[zZ]?(\d{1,2})(?:\s*[-–]\s*[zZ]?(\d{1,2}))?\s*$").unwrap();
            let mut groups = vec![];
            for t in c
                .zoom_batch_ranges
                .split(|ch| ",，;；\n".contains(ch))
                .filter(|t| !t.trim().is_empty())
            {
                let m = re.captures(t).ok_or_else(|| {
                    anyhow!("Zoom 分組格式不合法；請用逗號分隔，例如 10-18, 19, 20")
                })?;
                let a: u8 = m[1].parse()?;
                let b: u8 = m
                    .get(2)
                    .map(|x| x.as_str().parse())
                    .transpose()?
                    .unwrap_or(a);
                if !(lo <= a && a <= b && b <= hi) {
                    bail!("各 Zoom 分組必須位於所選最小／最大 Zoom 內");
                }
                groups.push((a, b));
            }
            let levels: Vec<u8> = groups.iter().flat_map(|&(a, b)| a..=b).collect();
            if levels != (lo..=hi).collect::<Vec<_>>() {
                bail!("Zoom 分組須按升序、不重疊，並完整涵蓋所選 Zoom 範圍");
            }
            Ok(groups)
        }
        _ => bail!("Zoom 分批模式不合法"),
    }
}

// ----------------------------------------------------------------------------------------------
// Plans
// ----------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub item: Item,
    /// Exclusive footprint (HK80) used when clipping to the index neatline.
    #[serde(skip)]
    pub footprint: Option<Footprint>,
    #[serde(skip)]
    pub ring: Option<Vec<[f64; 2]>>,
    pub year: String,
    pub date: String,
    pub catalog: String,
    #[serde(default)]
    pub grid_aliases: Vec<String>,
    #[serde(skip)]
    pub local: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Group {
    pub name: String,
    pub key: String,
    #[serde(skip)]
    pub cache: PathBuf,
    #[serde(skip)]
    pub out: PathBuf,
    pub entries: Vec<Entry>,
    pub clip: bool,
    pub border_px: u32,
    pub superseded: usize,
    pub note: String,
    /// When `true`, each downloaded TIFF becomes its own layer (historical "separate").
    pub per_file: bool,
    pub extra_meta: Vec<(String, String)>,
}

impl Group {
    fn new(name: String, key: String, cache: PathBuf, out: PathBuf) -> Group {
        Group {
            name,
            key,
            cache,
            out,
            entries: vec![],
            clip: false,
            border_px: 0,
            superseded: 0,
            note: String::new(),
            per_file: false,
            extra_meta: vec![],
        }
    }
}

pub fn plans(c: &Config, ctx: Option<&Ctx>) -> Result<Vec<Group>> {
    c.validate()?;
    match c.source.as_str() {
        "dop" => plan_dop(c, ctx),
        "ortho37" => plan_ortho(c),
        "ib1000" | "ib5000" | "ib10000" | "ib20000" => plan_ib(c),
        "survey" => plan_survey(c),
        "old600" => plan_old600(c),
        "historical" => plan_historical(c),
        "lidar" => plan_lidar(c, ctx),
        "local" => plan_local(c),
        s => bail!("未知圖源模式：{s}"),
    }
}

// ----- DOP1000 (live CSDI query) ---------------------------------------------------------------

pub const DOP_DATASETS: [(&str, &str); 3] = [
    ("1963", "landsd_rcd_1637306686961_88197"),
    ("1976", "landsd_rcd_1758165513952_61997"),
    ("1982", "landsd_rcd_1631602354652_89898"),
];

#[derive(Clone)]
struct DopSheet {
    sheet: String,
    bounds: Bounds,
    ring_ll: Vec<[f64; 2]>,
}

fn dop_indexes() -> &'static BTreeMap<&'static str, Vec<DopSheet>> {
    static INDEX: OnceLock<BTreeMap<&'static str, Vec<DopSheet>>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut out = BTreeMap::new();
        for (year, _) in DOP_DATASETS {
            let bytes = asset(&format!("dop1000/{year}.json")).expect("bundled DOP1000 index");
            let doc: Value = serde_json::from_slice(&bytes).expect("DOP1000 index JSON");
            let mut rows = Vec::new();
            for row in doc["sheets"].as_array().expect("DOP1000 sheets") {
                let a = row.as_array().expect("DOP1000 sheet");
                let bounds = [
                    a[1].as_f64().expect("east"),
                    a[2].as_f64().expect("north"),
                    a[3].as_f64().expect("east"),
                    a[4].as_f64().expect("north"),
                ];
                rows.push(DopSheet {
                    sheet: a[0].as_str().expect("sheet").to_string(),
                    ring_ll: Footprint::rect(bounds)
                        .to_lonlat_ring()
                        .expect("DOP1000 sheet ring"),
                    bounds,
                });
            }
            out.insert(year, rows);
        }
        out
    })
}

fn dop_service(year: &str, variant: &str) -> Result<(String, &'static str)> {
    let ds = DOP_DATASETS
        .iter()
        .find(|d| d.0 == year)
        .ok_or_else(|| anyhow!("支援年份為 1963、1976、1982"))?
        .1;
    let field = match variant {
        "P" => "DOWNLOAD_LINK_PLAIN_IMAGE_VERSION",
        "G" => "DOWNLOAD_LINK_GRID_VERSION",
        _ => bail!("版本須為 P（無格網）或 G（格網）"),
    };
    Ok((
        format!(
            "https://portal.csdi.gov.hk/server/rest/services/common/{ds}/FeatureServer/0/query"
        ),
        field,
    ))
}

fn dop_collect_links(
    url: &str,
    field: &str,
    base: &[(&str, String)],
    ids: &str,
) -> Result<BTreeMap<String, String>> {
    let mut p = base.to_vec();
    p.push(("objectIds", ids.to_string()));
    p.push(("outFields", format!("SHEETNO,{field}")));
    let d = net::get_json(url, &p)?;
    let mut seen = BTreeMap::new();
    for f in d["features"].as_array().cloned().unwrap_or_default() {
        let sheet = f["attributes"]["SHEETNO"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let u = f["attributes"][field].as_str().unwrap_or("").to_string();
        net::safe_sheet(&sheet)?;
        if !u.starts_with("https://") {
            bail!("下載來源必須使用 HTTPS");
        }
        if seen.get(&sheet).is_some_and(|x| x != &u) {
            bail!("圖幅名稱衝突：{sheet}");
        }
        seen.insert(sheet, u);
    }
    Ok(seen)
}

pub fn dop_query(
    year: &str,
    variant: &str,
    bbox: Option<Bounds>,
    lim: usize,
) -> Result<Vec<(String, String)>> {
    let (url, field) = dop_service(year, variant)?;
    let mut base: Vec<(&str, String)> = vec![
        ("f", "json".into()),
        ("where", "1=1".into()),
        ("returnGeometry", "false".into()),
    ];
    if let Some(b) = bbox {
        base.push(("geometry", format!("{},{},{},{}", b[0], b[1], b[2], b[3])));
        base.push(("geometryType", "esriGeometryEnvelope".into()));
        base.push(("inSR", "4326".into()));
        base.push(("spatialRel", "esriSpatialRelIntersects".into()));
    }
    let mut p = base.clone();
    p.push(("returnIdsOnly", "true".into()));
    let ids = net::get_json(&url, &p)?;
    let mut ids: Vec<i64> = ids["objectIds"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    ids.sort();
    let ids = limit(ids, lim);
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for chunk in ids.chunks(200) {
        let listed = chunk
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let got = dop_collect_links(&url, field, &base, &listed)?;
        if got.len() != chunk.len() {
            bail!("官方索引不完整，請重試");
        }
        for (sheet, u) in got {
            if seen.get(&sheet).is_some_and(|x| x != &u) {
                bail!("圖幅名稱衝突：{sheet}");
            }
            seen.insert(sheet, u);
        }
    }
    if seen.is_empty() {
        bail!("所選範圍沒有圖幅");
    }
    Ok(seen.into_iter().collect())
}

fn dop_links(year: &str, variant: &str, sheets: &[String]) -> Result<Vec<(String, String)>> {
    let (url, field) = dop_service(year, variant)?;
    let base = [("f", "json".into()), ("returnGeometry", "false".into())];
    let mut found = BTreeMap::new();
    for chunk in sheets.chunks(80) {
        for sheet in chunk {
            net::safe_sheet(sheet)?;
        }
        let listed = chunk
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(",");
        let mut p = base.to_vec();
        p.push(("where", format!("SHEETNO IN ({listed})")));
        p.push(("outFields", format!("SHEETNO,{field}")));
        let d = net::get_json(&url, &p)?;
        for f in d["features"].as_array().cloned().unwrap_or_default() {
            let sheet = f["attributes"]["SHEETNO"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let u = f["attributes"][field].as_str().unwrap_or("").to_string();
            net::safe_sheet(&sheet)?;
            if !u.starts_with("https://") {
                bail!("下載來源必須使用 HTTPS");
            }
            found.insert(sheet, u);
        }
    }
    let mut out = Vec::new();
    for sheet in sheets {
        let url = found
            .get(sheet)
            .ok_or_else(|| anyhow!("官方索引沒有圖幅 {sheet}"))?;
        out.push((sheet.clone(), url.clone()));
    }
    Ok(out)
}

fn dop_entry(year: &str, sheet: String, url: String, index: &BTreeMap<&str, &DopSheet>) -> Entry {
    let known = index.get(sheet.as_str());
    Entry {
        item: Item {
            id: sheet.clone(),
            sheet,
            url,
            cache: None,
        },
        footprint: known.map(|s| Footprint::rect(s.bounds)),
        ring: known.map(|s| s.ring_ll.clone()),
        year: year.to_string(),
        date: String::new(),
        catalog: "dop1000".into(),
        grid_aliases: vec![],
        local: None,
    }
}

fn dop_layer_name(c: &Config, year: &str) -> Result<String> {
    let series = format!("DOP1000-{year}{}", c.variant);
    if c.auto_name()
        || c.mbtiles_name
            .eq_ignore_ascii_case(&format!("DOP1000-{year}"))
    {
        Ok(series)
    } else {
        c.custom(&series)
    }
}

fn plan_dop(c: &Config, ctx: Option<&Ctx>) -> Result<Vec<Group>> {
    if c.years.is_empty() {
        bail!("請選擇至少一個 DOP1000 年份");
    }
    if !matches!(c.variant.as_str(), "P" | "G") {
        bail!("版本須為 P（無格網）或 G（格網）");
    }
    let bbox = geo::parse_bbox(&c.bbox)?;
    let wanted = split_sheets(&c.dop_sheets);
    let indexes = dop_indexes();
    if !wanted.is_empty() {
        let known: BTreeSet<String> = c
            .years
            .iter()
            .filter_map(|y| indexes.get(y.as_str()))
            .flat_map(|rows| rows.iter().map(|s| s.sheet.to_uppercase()))
            .collect();
        let unknown: Vec<_> = wanted.difference(&known).cloned().collect();
        if !unknown.is_empty() {
            bail!("索引內沒有圖幅：{}", unknown.join(", "));
        }
    }
    let mut out = vec![];
    for y in &c.years {
        let index = indexes
            .get(y.as_str())
            .ok_or_else(|| anyhow!("支援年份為 1963、1976、1982"))?;
        let by_name: BTreeMap<&str, &DopSheet> =
            index.iter().map(|s| (s.sheet.as_str(), s)).collect();
        let rows = if wanted.is_empty() {
            if let Some(ctx) = ctx {
                ctx.log(&format!("查詢 CSDI DOP1000 {y}{} 索引…", c.variant));
            }
            dop_query(y, &c.variant, bbox, c.limit)?
        } else {
            let mut selected: Vec<&DopSheet> = index
                .iter()
                .filter(|s| wanted.contains(&s.sheet.to_uppercase()))
                .filter(|s| bbox.is_none_or(|b| geo::ring_intersects_bbox(&s.ring_ll, &b)))
                .collect();
            selected.sort_by(|a, b| a.sheet.cmp(&b.sheet));
            let selected = limit(selected, c.limit);
            if selected.is_empty() {
                continue;
            }
            if let Some(ctx) = ctx {
                ctx.log(&format!(
                    "查詢 CSDI DOP1000 {y}{} 已選 {} 幅…",
                    c.variant,
                    selected.len()
                ));
            }
            dop_links(
                y,
                &c.variant,
                &selected.iter().map(|s| s.sheet.clone()).collect::<Vec<_>>(),
            )?
        };
        let series = format!("DOP1000-{y}{}", c.variant);
        let name = dop_layer_name(c, y)?;
        let folder = c.work_dir().join(&series);
        let key = digest(&rows)[..20].to_string();
        let mut g = Group::new(
            name,
            key.clone(),
            folder.clone(),
            folder.join("Selections").join(&key),
        );
        g.entries = rows
            .into_iter()
            .map(|(sheet, url)| dop_entry(y, sheet, url, &by_name))
            .collect();
        g.clip = true;
        g.note = "逐幅按索引邊界處理，移除 GeoTIFF 重疊邊框。".into();
        out.push(g);
    }
    if out.is_empty() {
        bail!("所選範圍沒有圖幅");
    }
    Ok(out)
}

// ----- Orthophoto (bundled HK80 indexes) -------------------------------------------------------

pub const ORTHO: [(&str, &str, &str); 3] = [
    ("DOP5000", "landsd_rcd_1637306839277_11815", "0.2 m"),
    ("DOP5000-1982", "landsd_rcd_1671589976272_67085", "0.3 m"),
    ("TDOP", "landsd_rcd_1701762716904_4826", "0.25 m"),
];

#[derive(Clone, Debug)]
pub struct IndexRow {
    pub oid: i64,
    pub sheet: String,
    pub url: String,
    pub year: String,
    pub date: String,
    pub edition: i64,
    pub ring_ll: Vec<[f64; 2]>,
    pub footprint: Option<Footprint>,
    pub catalog: String,
    pub variant: String,
    pub grid_aliases: Vec<String>,
}

fn ortho_rows(c: &Config, product: &str) -> Result<Vec<IndexRow>> {
    let local = c
        .work_dir()
        .join("OrthophotosV37/Indexes")
        .join(format!("{product}.json"));
    let bytes =
        std::fs::read(&local).or_else(|_| asset(&format!("ortho-indexes/{product}.json")))?;
    let d: Value = serde_json::from_slice(&bytes)?;
    let mut rows = vec![];
    for f in d["features"]
        .as_array()
        .ok_or_else(|| anyhow!("ortho index"))?
    {
        let a = &f["attributes"];
        let ring: Vec<[f64; 2]> = serde_json::from_value(f["geometry"]["rings"][0].clone())?;
        let fp = Footprint::from_hk80_ring(ring.clone())?;
        let ring_ll = fp.to_lonlat_ring()?;
        rows.push(IndexRow {
            oid: a["OBJECTID"].as_i64().unwrap_or(0),
            sheet: a["SHEETNO"].as_str().unwrap_or("").to_string(),
            url: a["DOWNLOAD_LINK"].as_str().unwrap_or("").to_string(),
            year: a["YEAR_OF_RELEASE"]
                .as_i64()
                .map(|y| y.to_string())
                .unwrap_or_default(),
            date: a["DATE_OF_PHOTOGRAPH"].as_str().unwrap_or("").to_string(),
            edition: 0,
            ring_ll,
            footprint: Some(fp),
            catalog: product.into(),
            variant: String::new(),
            grid_aliases: vec![],
        });
    }
    Ok(rows)
}

fn filter_rows(rows: Vec<IndexRow>, sheets: &str, bbox: &Value) -> Result<Vec<IndexRow>> {
    let wanted = split_sheets(sheets);
    let bbox = geo::parse_bbox(bbox)?;
    let known: BTreeSet<String> = rows
        .iter()
        .flat_map(|r| {
            r.sheet
                .split(',')
                .map(|s| s.trim().to_uppercase())
                .chain(r.grid_aliases.iter().map(|s| s.to_uppercase()))
                .collect::<Vec<_>>()
        })
        .collect();
    let unknown: Vec<_> = wanted.difference(&known).cloned().collect();
    if !unknown.is_empty() {
        bail!("索引內沒有圖幅：{}", unknown.join(", "));
    }
    Ok(rows
        .into_iter()
        .filter(|r| {
            wanted.is_empty()
                || r.sheet
                    .split(',')
                    .any(|s| wanted.contains(&s.trim().to_uppercase()))
                || r.grid_aliases
                    .iter()
                    .any(|s| wanted.contains(&s.to_uppercase()))
        })
        .filter(|r| bbox.is_none_or(|b| geo::ring_intersects_bbox(&r.ring_ll, &b)))
        .collect())
}

fn plan_ortho(c: &Config) -> Result<Vec<Group>> {
    if c.ortho_products.is_empty() {
        bail!("請選擇至少一個正射影像產品");
    }
    let mut out = vec![];
    for p in &c.ortho_products {
        if !ORTHO.iter().any(|o| o.0 == p) {
            bail!("未知正射影像產品：{p}");
        }
        let mut rows = filter_rows(ortho_rows(c, p)?, &c.ortho_sheets, &c.ortho_bbox)?;
        rows.sort_by(|a, b| (&a.sheet, a.oid).cmp(&(&b.sheet, b.oid)));
        let rows = limit(rows, c.ortho_limit);
        let mut by_year: BTreeMap<String, Vec<IndexRow>> = BTreeMap::new();
        for r in rows {
            by_year.entry(r.year.clone()).or_default().push(r);
        }
        for (year, rows) in by_year {
            let label = format!("{p}-{year}");
            let name = if c.ortho_naming == "custom" {
                c.custom(&label)?
            } else {
                label.clone()
            };
            let key = digest(
                &rows
                    .iter()
                    .map(|r| (&r.sheet, &r.url, r.oid))
                    .collect::<Vec<_>>(),
            )[..20]
                .to_string();
            let cache = c.work_dir().join("OrthophotosV37").join(p).join("Cache");
            let out_base = c
                .work_dir()
                .join("OrthophotosV37")
                .join(p)
                .join(&label)
                .join(format!("Selection-{key}"));
            let mut g = Group::new(name, key, cache, out_base);
            g.note = format!("{p} 發佈年份 {year}；白色不視作透明");
            g.entries = rows.into_iter().map(|r| entry_from(r, None)).collect();
            out.push(g);
        }
    }
    if out.is_empty() {
        bail!("所選範圍沒有正射影像圖幅");
    }
    Ok(out)
}

fn entry_from(r: IndexRow, cache: Option<String>) -> Entry {
    Entry {
        item: Item {
            id: if r.oid != 0 {
                r.oid.to_string()
            } else {
                r.sheet.clone()
            },
            sheet: r.sheet.replace(',', "_"),
            url: r.url,
            cache,
        },
        footprint: r.footprint,
        ring: Some(r.ring_ll),
        year: r.year,
        date: r.date,
        catalog: r.catalog,
        grid_aliases: r.grid_aliases,
        local: None,
    }
}

// ----- CEDD airborne LiDAR (WFS footprints + bulk elevation GeoTIFFs) -------------------------

fn lidar_index_rows(product: &str) -> Result<Vec<IndexRow>> {
    let year = product
        .split_once('_')
        .map(|(_, year)| year.to_string())
        .unwrap_or_default();
    Ok(crate::lidar::rows(product)?
        .iter()
        .map(|r| IndexRow {
            oid: r.oid,
            sheet: r.sheet.clone(),
            url: r.url.clone(),
            year: year.clone(),
            date: String::new(),
            edition: 0,
            ring_ll: r.ring_ll.clone(),
            footprint: Some(r.footprint.clone()),
            catalog: r.product.clone(),
            variant: String::new(),
            grid_aliases: r.grid_aliases.clone(),
        })
        .collect())
}

fn plan_lidar(c: &Config, ctx: Option<&Ctx>) -> Result<Vec<Group>> {
    if c.lidar_products.is_empty() {
        bail!("請選擇至少一個 DSM／DTM 產品");
    }
    let style = if c.lidar_style == "terrain-rgb" {
        "TerrainRGB"
    } else {
        "Hillshade"
    };
    let mut out = vec![];
    for product in &c.lidar_products {
        if let Some(ctx) = ctx {
            ctx.log(&format!("查詢 CEDD LiDAR {product} WFS 圖幅索引…"));
        }
        let mut rows = filter_rows(lidar_index_rows(product)?, &c.lidar_sheets, &c.lidar_bbox)?;
        rows.sort_by(|a, b| (&a.sheet, a.oid).cmp(&(&b.sheet, b.oid)));
        let rows = limit(rows, c.lidar_limit);
        if rows.is_empty() {
            continue;
        }
        let label = format!("LiDAR-{product}-{style}");
        let name = if c.auto_name() {
            label.clone()
        } else {
            c.custom(&label)?
        };
        let key = digest(
            &rows
                .iter()
                .map(|r| (&r.sheet, &r.url, r.oid))
                .collect::<Vec<_>>(),
        )[..20]
            .to_string();
        let base = c.work_dir().join("LiDAR").join(product);
        let mut g = Group::new(
            name,
            key.clone(),
            base.join("Cache"),
            base.join(style).join(format!("Selection-{key}")),
        );
        g.note = format!(
            "CEDD {product}；HK80 EPSG:2326；香港主水平基準米；WFS 只提供圖幅索引，ZIP 內為高程 GeoTIFF"
        );
        g.extra_meta = vec![
            (
                "attribution".into(),
                "Civil Engineering and Development Department, HKSAR Government (CSDI)".into(),
            ),
            ("hk_geotiles_lidar_product".into(), product.clone()),
            ("hk_geotiles_elevation".into(), c.lidar_style.clone()),
            ("vertical_datum".into(), "Hong Kong Principal Datum".into()),
            ("vertical_units".into(), "metre".into()),
        ];
        if c.lidar_style == "terrain-rgb" {
            g.extra_meta.push(("encoding".into(), "mapbox".into()));
        }
        g.entries = rows.into_iter().map(|r| entry_from(r, None)).collect();
        out.push(g);
    }
    if out.is_empty() {
        bail!("所選範圍沒有 LiDAR 圖幅");
    }
    Ok(out)
}

// ----- iB topographic maps -------------------------------------------------------------------

pub const IB: [(&str, &str); 4] = [
    ("ib1000", "iB1000"),
    ("ib5000", "iB5000"),
    ("ib10000", "iB10000"),
    ("ib20000", "iB20000"),
];

pub fn ib_rows(kind: &str) -> Result<Vec<IndexRow>> {
    let d: Value = serde_json::from_slice(&asset(&format!("ib-indexes/{kind}.json"))?)?;
    let product = IB
        .iter()
        .find(|x| x.0 == kind)
        .ok_or_else(|| anyhow!("未知 iB 產品"))?
        .1;
    let mut rows = vec![];
    for f in d["features"]
        .as_array()
        .ok_or_else(|| anyhow!("ib index"))?
    {
        let p = &f["properties"];
        let ring: Vec<[f64; 2]> = serde_json::from_value(f["geometry"]["coordinates"][0].clone())?;
        // iB sheets are HK80 grid rectangles: snap the projected index bounds to whole metres.
        let mut fp = Footprint::from_lonlat_ring(&ring)?;
        fp = Footprint::rect(fp.bounds.map(f64::round));
        let rev = p["REVISIONDATE"].as_str().unwrap_or("");
        let date = rev.split('/').rev().collect::<Vec<_>>().join("");
        rows.push(IndexRow {
            oid: p["OBJECTID"].as_i64().unwrap_or(0),
            sheet: p["SHEETNO"].as_str().unwrap_or("").to_string(),
            url: p["TIFF"].as_str().unwrap_or("").to_string(),
            year: date.get(..4).unwrap_or("").to_string(),
            date,
            edition: 0,
            ring_ll: ring,
            footprint: Some(fp),
            catalog: product.into(),
            variant: String::new(),
            grid_aliases: vec![],
        });
    }
    Ok(rows)
}

fn plan_ib(c: &Config) -> Result<Vec<Group>> {
    let product = IB.iter().find(|x| x.0 == c.source).unwrap().1;
    let mut rows = filter_rows(ib_rows(&c.source)?, &c.ib_sheets, &c.ib_bbox)?;
    rows.sort_by(|a, b| a.sheet.cmp(&b.sheet));
    let rows = limit(rows, c.ib_limit);
    if rows.is_empty() {
        bail!("所選範圍沒有 iB 圖幅");
    }
    let key =
        digest(&rows.iter().map(|r| (&r.sheet, &r.url)).collect::<Vec<_>>())[..20].to_string();
    let base = c.work_dir().join("IBMapsV42").join(product);
    let name = if c.auto_name() {
        product.to_string()
    } else {
        c.custom(product)?
    };
    let mut g = Group::new(
        name,
        key.clone(),
        base.join("Cache"),
        base.join(format!("Selection-{key}")),
    );
    g.clip = true;
    g.entries = rows.into_iter().map(|r| entry_from(r, None)).collect();
    Ok(vec![g])
}

// ----- Survey sheets ------------------------------------------------------------------------

pub struct CatalogSpec {
    pub key: &'static str,
    pub dataset: &'static str,
    pub title: &'static str,
    pub product: &'static str,
    pub layer: &'static str,
    pub storage: &'static str,
    pub variant: &'static str,
}

pub const CATALOGS: [CatalogSpec; 8] = [
    CatalogSpec {
        key: "old600",
        dataset: "landsd_rcd_1631584892859_72892",
        title: "1:600 · OLD600（1922、1935）",
        product: "OLD600",
        layer: "OLD600",
        storage: "old600",
        variant: "standard",
    },
    CatalogSpec {
        key: "t600-supplied",
        dataset: "user-supplied-T600",
        title: "1:600 · T600（使用者提供索引）",
        product: "T600",
        layer: "T600",
        storage: "t600-supplied",
        variant: "standard",
    },
    CatalogSpec {
        key: "t1200",
        dataset: "landsd_rcd_1639990901210_47291",
        title: "1:1,200 · T1200（1950–1980s）",
        product: "T1200",
        layer: "T1200",
        storage: "t1200",
        variant: "standard",
    },
    CatalogSpec {
        key: "t1200-contour",
        dataset: "landsd_rcd_1639990901210_47291",
        title: "1:1,200 · T1200 等高線版",
        product: "T1200",
        layer: "T1200-contour",
        storage: "t1200",
        variant: "contour",
    },
    CatalogSpec {
        key: "t1200-detail",
        dataset: "landsd_rcd_1639990901210_47291",
        title: "1:1,200 · T1200 詳圖版",
        product: "T1200",
        layer: "T1200-detail",
        storage: "t1200",
        variant: "detail",
    },
    CatalogSpec {
        key: "hp1c-60",
        dataset: "landsd_rcd_1640047202071_61921",
        title: "1:1,000 · HP1C（1960–1970s）",
        product: "HP1C",
        layer: "HP1C-1960s1970s",
        storage: "hp1c-60",
        variant: "standard",
    },
    CatalogSpec {
        key: "hp1c-80",
        dataset: "landsd_rcd_1640047456225_68329",
        title: "1:1,000 · HP1C（1980–1990s）",
        product: "HP1C",
        layer: "HP1C-1980s1990s",
        storage: "hp1c-80",
        variant: "standard",
    },
    CatalogSpec {
        key: "hp1c-2000",
        dataset: "landsd_rcd_1671592436814_1059",
        title: "1:1,000 · HP1C（2000 起）",
        product: "HP1C",
        layer: "HP1C-2000s",
        storage: "hp1c-2000",
        variant: "standard",
    },
];

pub fn spec(key: &str) -> Result<&'static CatalogSpec> {
    CATALOGS
        .iter()
        .find(|s| s.key == key)
        .ok_or_else(|| anyhow!("請選擇有效的官方舊測量圖系列"))
}

#[derive(Clone, Debug, Serialize)]
pub struct Invalid {
    pub oid: i64,
    pub sheet: String,
    pub year: String,
    pub reason: String,
}

pub struct Catalog {
    pub rows: Vec<IndexRow>,
    pub invalid: Vec<Invalid>,
    #[allow(dead_code)]
    pub retrieved: String,
}

fn hk_date(ms: f64) -> String {
    chrono_tz::Asia::Hong_Kong
        .timestamp_millis_opt(ms as i64)
        .single()
        .map(|d| d.format("%Y%m%d").to_string())
        .unwrap_or_default()
}

fn normalize_survey(f: &Value, s: &CatalogSpec) -> Result<IndexRow> {
    let a = &f["attributes"];
    let sheet = a["SHEETNO"]
        .as_str()
        .ok_or_else(|| anyhow!("SHEETNO"))?
        .to_uppercase();
    let re_sheet = regex::Regex::new(r"^[A-Z0-9]+(?:-[A-Z0-9]+)+$").unwrap();
    if !sheet.split(',').all(|p| re_sheet.is_match(p.trim())) {
        bail!("不安全的圖幅名稱");
    }
    let url_s = a["GeoTiff"].as_str().ok_or_else(|| anyhow!("GeoTiff"))?;
    let date = hk_date(
        a["EDITION_DATE"]
            .as_f64()
            .ok_or_else(|| anyhow!("EDITION_DATE"))?,
    );
    let u = url::Url::parse(url_s)?;
    let q: HashMap<String, String> = u.query_pairs().into_owned().collect();
    let ed = q.get("editionDate").cloned().unwrap_or_default();
    let re =
        regex::Regex::new(r"(?i)^(\d{4})(\d{2})?(\d{2})?([A-Z])?(?:_(contour|detail))?$").unwrap();
    let m = re
        .captures(&ed)
        .ok_or_else(|| anyhow!("官方網址 editionDate 不合法：{sheet}"))?;
    let datepart: String = (1..=3)
        .filter_map(|i| m.get(i))
        .map(|x| x.as_str())
        .collect();
    let variant = m
        .get(5)
        .map(|x| x.as_str().to_lowercase())
        .unwrap_or_else(|| "standard".into());
    let dl_sheet = q.get("sheetName").cloned().unwrap_or_default();
    if u.scheme() != "https"
        || u.host_str() != Some("open.hkmapservice.gov.hk")
        || u.path() != "/OpenData/directDownload"
        || q.get("productName").map(String::as_str) != Some(s.product)
        || !sheet.split(',').any(|p| p.trim() == dl_sheet)
        || ed.get(..4) != date.get(..4)
        || q.get("productFormat").map(String::as_str).unwrap_or("TIFF") != "TIFF"
    {
        bail!("官方舊測量圖網址／版本年與索引不符：{sheet}");
    }
    let mut precision = datepart[..4].to_string();
    if datepart.len() >= 6 && &datepart[4..6] != "00" {
        precision.push_str(&datepart[4..6]);
    }
    if datepart.len() == 8 && &datepart[6..] != "00" {
        precision = datepart.clone();
    }
    if !date.starts_with(&precision) {
        bail!("下載版本日期與索引日期不符：{sheet}");
    }
    let rings = f["geometry"]["rings"]
        .as_array()
        .ok_or_else(|| anyhow!("geometry"))?;
    if rings.len() != 1 {
        bail!("只支援單環圖幅 Polygon");
    }
    let ring: Vec<[f64; 2]> = serde_json::from_value(rings[0].clone())?;
    if ring.len() < 4
        || ring
            .iter()
            .any(|p| !(113.0 < p[0] && p[0] < 116.0 && 21.0 < p[1] && p[1] < 24.0))
    {
        bail!("舊測量圖坐標不合理");
    }
    Ok(IndexRow {
        oid: a["OBJECTID"].as_i64().unwrap_or(0),
        sheet,
        url: url_s.into(),
        year: date[..4].into(),
        date,
        edition: a["EDITION"].as_i64().unwrap_or(0),
        footprint: None,
        ring_ll: ring,
        catalog: s.key.into(),
        variant,
        grid_aliases: vec![],
    })
}

/// A local index that is still an iCloud placeholder must not be read: `read`
/// waits for the download and the year list never appears. Use the bundled copy.
fn local_index_ready(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        const SF_DATALESS: u32 = 0x40000000;
        if let Ok(meta) = path.metadata() {
            use std::os::macos::fs::MetadataExt;
            if meta.st_flags() & SF_DATALESS != 0 {
                return false;
            }
        }
    }
    true
}

pub fn catalog(key: &str, work: Option<&Path>) -> Result<Arc<Catalog>> {
    static CACHE: OnceLock<
        parking_lot::Mutex<HashMap<String, (Option<std::time::SystemTime>, Arc<Catalog>)>>,
    > = OnceLock::new();
    let s = spec(key)?;
    let local = work
        .map(|w| w.join("SurveyIndex").join(format!("{}.json.gz", s.storage)))
        .filter(|p| local_index_ready(p) && s.key != "t600-supplied");
    let mtime = local
        .as_ref()
        .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    let ck = format!("{key}|{:?}", local);
    if let Some((t, c)) = CACHE.get_or_init(Default::default).lock().get(&ck) {
        if *t == mtime {
            return Ok(c.clone());
        }
    }
    let gz = match &local {
        Some(p) => std::fs::read(p)?,
        None => asset(&format!("survey-catalogs/{}.json.gz", s.storage))?,
    };
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&gz[..]), &mut text)?;
    let d: Value = serde_json::from_str(&text)?;
    if d["dataset"].as_str() != Some(s.dataset) {
        bail!("官方索引系列不符");
    }
    let feats = d["features"]
        .as_array()
        .ok_or_else(|| anyhow!("features"))?;
    let oids: BTreeSet<i64> = feats
        .iter()
        .filter_map(|f| f["attributes"]["OBJECTID"].as_i64())
        .collect();
    if oids.len() != feats.len() {
        bail!("官方索引存在重複 OBJECTID");
    }
    let (mut rows, mut invalid) = (vec![], vec![]);
    for f in feats {
        match normalize_survey(f, s) {
            Ok(r) if r.variant == s.variant => rows.push(r),
            Ok(_) => {}
            Err(e) => {
                let a = &f["attributes"];
                let date = hk_date(a["EDITION_DATE"].as_f64().unwrap_or(0.0));
                if s.variant == "standard" {
                    invalid.push(Invalid {
                        oid: a["OBJECTID"].as_i64().unwrap_or(0),
                        sheet: a["SHEETNO"].as_str().unwrap_or("").into(),
                        year: date.get(..4).unwrap_or("").into(),
                        reason: e.to_string(),
                    });
                }
            }
        }
    }
    let cat = Arc::new(Catalog {
        rows,
        invalid,
        retrieved: d["retrievedAt"].as_str().unwrap_or("").into(),
    });
    CACHE
        .get_or_init(Default::default)
        .lock()
        .insert(ck, (mtime, cat.clone()));
    Ok(cat)
}

/// Latest dated edition (then highest edition number) per sheet within the same year.
pub fn latest(rows: Vec<IndexRow>) -> Result<Vec<IndexRow>> {
    let mut g: BTreeMap<(String, String), IndexRow> = BTreeMap::new();
    for r in rows {
        let k = (r.year.clone(), r.sheet.clone());
        match g.get(&k) {
            None => {
                g.insert(k, r);
            }
            Some(o) => {
                let (rn, on) = ((&r.date, r.edition), (&o.date, o.edition));
                if rn > on {
                    g.insert(k, r);
                } else if rn == on && r.url != o.url {
                    bail!("同年同圖幅同日期／版次有不同下載，須人工核對：{}", r.sheet);
                }
            }
        }
    }
    Ok(g.into_values().collect())
}

fn with_footprints(rows: Vec<IndexRow>) -> Result<Vec<IndexRow>> {
    rows.into_iter()
        .map(|mut r| {
            r.footprint = Some(
                Footprint::from_lonlat_ring(&r.ring_ll)
                    .with_context(|| format!("{} 有效地圖範圍不合法", r.sheet))?,
            );
            Ok(r)
        })
        .collect()
}

struct SurveySel<'a> {
    years: &'a [String],
    sheets: &'a str,
    bbox: &'a Value,
    limit: usize,
    skip_invalid: bool,
}

fn select_survey(
    cat: &Catalog,
    sel: &SurveySel,
    all_years: bool,
) -> Result<(BTreeMap<String, (Vec<IndexRow>, usize)>, Vec<Invalid>)> {
    let available: BTreeSet<&str> = cat.rows.iter().map(|r| r.year.as_str()).collect();
    let years: Vec<String> = if all_years {
        available.iter().map(|s| s.to_string()).collect()
    } else {
        sel.years.to_vec()
    };
    if years.is_empty() || years.iter().any(|y| !available.contains(y.as_str())) {
        bail!("請選擇此系列索引內的版本年份");
    }
    let wanted = split_sheets(sel.sheets);
    let bbox = geo::parse_bbox(sel.bbox)?;
    let in_years = |y: &str| years.iter().any(|x| x == y);
    let known: BTreeSet<String> = cat
        .rows
        .iter()
        .filter(|r| in_years(&r.year))
        .flat_map(|r| {
            r.sheet
                .split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    let unknown: Vec<_> = wanted.difference(&known).cloned().collect();
    if !unknown.is_empty() {
        bail!("所選年份未有圖幅：{}", unknown.join(", "));
    }
    let hit = |r: &IndexRow| {
        (wanted.is_empty() || r.sheet.split(',').any(|s| wanted.contains(s.trim())))
            && bbox.is_none_or(|b| geo::ring_intersects_bbox(&r.ring_ll, &b))
    };
    let affected: Vec<Invalid> = cat
        .invalid
        .iter()
        .filter(|i| {
            in_years(&i.year)
                && (wanted.is_empty() || i.sheet.split(',').any(|s| wanted.contains(s.trim())))
        })
        .cloned()
        .collect();
    if !affected.is_empty() && !sel.skip_invalid {
        bail!(
            "官方索引含無效下載記錄：{}；請先核對並勾選「略過異常圖幅」。不會改猜網址或以舊版本補圖。",
            affected
                .iter()
                .map(|i| format!("{} / {}", i.sheet, i.year))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let blocked: BTreeSet<(String, String)> = cat
        .invalid
        .iter()
        .map(|i| (i.year.clone(), i.sheet.clone()))
        .collect();
    let mut out = BTreeMap::new();
    for y in years.iter().collect::<BTreeSet<_>>() {
        let raw: Vec<IndexRow> = cat
            .rows
            .iter()
            .filter(|r| {
                &r.year == y && !blocked.contains(&(r.year.clone(), r.sheet.clone())) && hit(r)
            })
            .cloned()
            .collect();
        let n_raw = raw.len();
        let sel_rows = limit(latest(raw)?, sel.limit);
        if sel_rows.is_empty() {
            if all_years {
                continue;
            }
            bail!("{y} 年沒有符合篩選的圖幅；請調整範圍或取消該年");
        }
        let superseded = n_raw.saturating_sub(sel_rows.len());
        out.insert(y.clone(), (with_footprints(sel_rows)?, superseded));
    }
    Ok((out, affected))
}

fn survey_group(
    c: &Config,
    name: String,
    cache: PathBuf,
    out: PathBuf,
    rows: Vec<IndexRow>,
    clip: bool,
    border: u32,
    cache_by_oid: bool,
) -> Group {
    let key = digest(&json!({"records": rows.iter().map(|r| (&r.sheet, &r.url, r.oid, &r.catalog)).collect::<Vec<_>>(), "clip": clip, "border": border, "policy": "v26-same-year-map-only-exclusive-pixels"}))[..20].to_string();
    let mut g = Group::new(name, key.clone(), cache, out.join(&key));
    g.clip = clip;
    g.border_px = border;
    let _ = c;
    g.entries = rows
        .into_iter()
        .map(|r| {
            let cache = cache_by_oid.then(|| format!("Revisions/{}", r.oid));
            let mut e = entry_from(r.clone(), cache);
            e.item.id = format!("{}:{}", r.catalog, r.oid);
            e
        })
        .collect();
    g
}

fn plan_survey(c: &Config) -> Result<Vec<Group>> {
    let work = c.work_dir();
    match c.survey_catalog.as_str() {
        "combined-v31" => {
            return plan_composite(
                c,
                &["t600-supplied", "t1200"],
                "CompositeV31",
                "T600-T1200",
                &c.v31_mode,
                c.v31_yearmode == "all",
            );
        }
        "hp1c-v34" => {
            return plan_composite(
                c,
                &["hp1c-60", "hp1c-80", "hp1c-2000"],
                "CompositeV34",
                "HP1C",
                &c.hp1c_mode,
                c.hp1c_yearmode == "all",
            );
        }
        _ => {}
    }
    let s = spec(&c.survey_catalog)?;
    let cat = catalog(s.key, Some(&work))?;
    let sel = SurveySel {
        years: &c.survey_years,
        sheets: &c.survey_sheets,
        bbox: &c.survey_bbox,
        limit: c.survey_limit,
        skip_invalid: c.survey_skip_invalid,
    };
    let (years, _) = select_survey(&cat, &sel, false)?;
    let mut out = vec![];
    for (y, (rows, superseded)) in years {
        let layer = format!("{}-{y}", s.layer);
        let name = match c.survey_naming.as_str() {
            "custom" => c.custom(&layer)?,
            "year" => layer,
            _ => bail!("舊測量圖命名選項不合法"),
        };
        let base = work.join("SurveySheets").join(s.key).join(&y);
        let mut g = survey_group(
            c,
            name,
            base.clone(),
            base.join("Merged"),
            rows,
            c.survey_clip,
            c.survey_border_px,
            true,
        );
        g.superseded = superseded;
        g.note = format!(
            "{} 幅 → 同一圖層；同年較舊修訂略過 {superseded} 筆",
            g.entries.len()
        );
        out.push(g);
    }
    Ok(out)
}

fn plan_old600(c: &Config) -> Result<Vec<Group>> {
    let work = c.work_dir();
    let cat = catalog("old600", Some(&work))?;
    let sel = SurveySel {
        years: &c.old600_years,
        sheets: &c.old600_sheets,
        bbox: &c.old600_bbox,
        limit: c.old600_limit,
        skip_invalid: true,
    };
    let (years, _) = select_survey(&cat, &sel, false)?;
    let mut out = vec![];
    for (y, (rows, superseded)) in years {
        let layer = format!("OLD600-{y}");
        let name = if c.auto_name() {
            layer
        } else {
            c.custom(&layer)?
        };
        let base = work.join("OLD600").join(&y);
        let mut g = survey_group(
            c,
            name,
            base.clone(),
            base.join("Merged"),
            rows,
            c.old600_clip,
            c.old600_border_px,
            false,
        );
        g.superseded = superseded;
        out.push(g);
    }
    Ok(out)
}

/// T600+T1200 (V3.1) and multi-period HP1C (V3.4) composites: ownership follows the priority order.
fn plan_composite(
    c: &Config,
    keys: &[&str],
    folder: &str,
    label: &str,
    mode: &str,
    all_years: bool,
) -> Result<Vec<Group>> {
    let work = c.work_dir();
    let mut per_cat: Vec<(&CatalogSpec, BTreeMap<String, (Vec<IndexRow>, usize)>)> = vec![];
    for k in keys {
        let s = spec(k)?;
        let cat = catalog(k, Some(&work))?;
        let avail: BTreeSet<String> = cat.rows.iter().map(|r| r.year.clone()).collect();
        let years: Vec<String> = c
            .survey_years
            .iter()
            .filter(|y| avail.contains(*y))
            .cloned()
            .collect();
        if years.is_empty() && !all_years {
            continue;
        }
        let sel = SurveySel {
            years: &years,
            sheets: "",
            bbox: &c.survey_bbox,
            limit: 0,
            skip_invalid: true,
        };
        let wanted = split_sheets(&c.survey_sheets);
        let (mut ys, _) = select_survey(&cat, &sel, all_years)?;
        if !wanted.is_empty() {
            for (rows, _) in ys.values_mut() {
                rows.retain(|r| r.sheet.split(',').any(|x| wanted.contains(x.trim())));
            }
            ys.retain(|_, v| !v.0.is_empty());
        }
        per_cat.push((s, ys));
    }
    if per_cat.iter().all(|(_, y)| y.is_empty()) {
        bail!("所選年份／範圍沒有圖幅");
    }
    let prio = |r: &IndexRow| -> (i32, std::cmp::Reverse<String>) {
        let cat_rank = if c.v31_priority == "t600" && r.catalog == "t600-supplied" {
            0
        } else {
            1
        };
        (cat_rank, std::cmp::Reverse(r.date.clone()))
    };
    let base = work.join("SurveySheets").join(folder);
    let mut out = vec![];
    let mut push = |name: String, mut rows: Vec<IndexRow>| -> Result<()> {
        rows.sort_by(|a, b| prio(a).cmp(&prio(b)).then(a.sheet.cmp(&b.sheet)));
        let rows = limit(rows, c.survey_limit);
        let name = if c.survey_naming == "custom" {
            c.custom(&name)?
        } else {
            name
        };
        let mut g = survey_group(
            c,
            name,
            base.join("Cache"),
            base.clone(),
            rows,
            c.survey_clip,
            c.survey_border_px,
            false,
        );
        for e in &mut g.entries {
            e.item.cache = Some(format!("{}/{}", e.catalog, e.item.id.replace(':', "-")));
        }
        g.note = "混合圖層：重疊處由優先次序較高的版本擁有（不混色）".into();
        out.push(g);
        Ok(())
    };
    let separate = matches!(mode, "separate" | "separate-years");
    if separate {
        for (s, ys) in &per_cat {
            for (y, (rows, _)) in ys {
                push(format!("{}-{y}", s.layer), rows.clone())?;
            }
        }
    } else {
        let rows: Vec<IndexRow> = per_cat
            .iter()
            .flat_map(|(_, ys)| ys.values().flat_map(|(r, _)| r.clone()))
            .collect();
        let years: BTreeSet<&String> = per_cat.iter().flat_map(|(_, ys)| ys.keys()).collect();
        let span = match (years.first(), years.last()) {
            (Some(a), Some(b)) if a != b => format!("{a}-{b}"),
            (Some(a), _) => a.to_string(),
            _ => String::new(),
        };
        push(format!("{label}-{span}"), rows)?;
    }
    Ok(out)
}

// ----- Historical maps --------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistRecord {
    pub id: String,
    pub title: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub resource_url: String,
}

pub fn historical_catalog() -> Result<Vec<HistRecord>> {
    let d: Value = serde_json::from_slice(&asset("historical_catalog.json")?)?;
    Ok(serde_json::from_value(d["records"].clone())?)
}

/// Validate an UrbanTown catalogue id and return its `UrbanTown-{Title-YYYY}` prefix.
pub fn urban_town_prefix(id: &str) -> Result<String> {
    let r = historical_catalog()?
        .into_iter()
        .find(|r| r.id == id && id.starts_with("UrbanTown-"))
        .ok_or_else(|| anyhow!("請選擇有效的舊市區／市鎮地圖版本。"))?;
    let t = sanitize(&r.title.replace('·', "-"));
    if !regex::Regex::new("-[0-9]{4}$").unwrap().is_match(&t) {
        bail!("市鎮地圖索引缺少明確版本年份。");
    }
    Ok(format!("UrbanTown-{t}"))
}

pub fn layer_id(name: &str) -> String {
    let h = hex::encode(Sha256::digest(name.as_bytes()));
    format!(
        "{}-{}",
        sanitize(name).chars().take(80).collect::<String>(),
        &h[..8]
    )
}

fn plan_historical(c: &Config) -> Result<Vec<Group>> {
    let cat = historical_catalog()?;
    if c.historical_ids.is_empty() {
        bail!("請選擇至少一個歷史地圖下載包");
    }
    if !matches!(c.historical_layout.as_str(), "separate" | "merged") {
        bail!("歷史地圖圖層選項不合法");
    }
    let mut out = vec![];
    for id in &c.historical_ids {
        let r = cat
            .iter()
            .find(|r| &r.id == id)
            .ok_or_else(|| anyhow!("歷史下載包選取不合法：{id}"))?;
        let base = c.work_dir().join("Historical").join(&r.id);
        let name = if r.id.starts_with("UrbanTown-") {
            let n = format!("UrbanTown-{}", sanitize(&r.title));
            if c.auto_name() { n } else { c.custom(&n)? }
        } else if c.auto_name() {
            r.id.clone()
        } else {
            c.custom(&r.id)?
        };
        let merged = c.historical_layout == "merged";
        let mut g = Group::new(
            name.clone(),
            r.id.clone(),
            base.clone(),
            if merged {
                base.join("Merged").join(format!("{}-Merged", r.id))
            } else {
                base.join("Layers")
            },
        );
        g.per_file = !merged;
        g.note = r.title.clone();
        g.entries.push(Entry {
            item: Item {
                id: r.id.clone(),
                sheet: r.id.clone(),
                url: r.url.clone(),
                cache: None,
            },
            footprint: None,
            ring: None,
            year: String::new(),
            date: String::new(),
            catalog: "historical".into(),
            grid_aliases: vec![],
            local: None,
        });
        if r.id.starts_with("UrbanTown-") {
            g.extra_meta
                .push(("hk_geotiles_urbantown".into(), r.id.clone()));
        }
        out.push(g);
    }
    Ok(out)
}

// ----- Local GeoTIFFs ---------------------------------------------------------------------

pub const MAX_LOCAL_TIFFS: usize = 10000;

pub fn local_paths(inputs: &[String]) -> Result<Vec<PathBuf>> {
    let mut out = BTreeSet::new();
    for i in inputs {
        let p = expand(i.trim());
        if p.is_dir() {
            walk(&p, &mut out, 0)?;
        } else if p.is_file() {
            out.insert(p);
        } else if !i.trim().is_empty() {
            bail!("找不到檔案或資料夾：{}", p.display());
        }
        if out.len() > MAX_LOCAL_TIFFS {
            bail!("超過 {MAX_LOCAL_TIFFS} 個 GeoTIFF；請分批或縮小資料夾範圍。");
        }
    }
    Ok(out.into_iter().collect())
}

fn walk(dir: &Path, out: &mut BTreeSet<PathBuf>, depth: usize) -> Result<()> {
    if depth > 8 {
        return Ok(());
    }
    for e in std::fs::read_dir(dir)?.flatten() {
        let p = e.path();
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with('.') || n == "xyz" {
            continue;
        }
        if p.is_dir() {
            walk(&p, out, depth + 1)?;
        } else if p
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("tif") || x.eq_ignore_ascii_case("tiff"))
        {
            out.insert(p);
            if out.len() > MAX_LOCAL_TIFFS {
                bail!("超過 {MAX_LOCAL_TIFFS} 個 GeoTIFF；請分批或縮小資料夾範圍。");
            }
        }
    }
    Ok(())
}

fn plan_local(c: &Config) -> Result<Vec<Group>> {
    let files = local_paths(&c.local_paths)?;
    if files.is_empty() {
        bail!("請加入本機 GeoTIFF 檔案或資料夾");
    }
    let dop = regex::Regex::new(r"^DOP1000-(\d{4})([PG])?$").unwrap();
    let suffix = regex::Regex::new(r"(?i)[-_ ]*(sheet|tile|part|圖幅)?[-_ ]*\d+$").unwrap();
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for f in &files {
        let stem = f.file_stem().unwrap().to_string_lossy().to_string();
        let key = match c.local_layout.as_str() {
            "separate" => stem.clone(),
            "merged" | "legacy" => {
                let name = c.layer_name.trim();
                if name.is_empty() {
                    "Local-GeoTIFF".into()
                } else {
                    name.to_string()
                }
            }
            "auto" => {
                let anc = f
                    .ancestors()
                    .filter_map(|a| a.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .find(|n| dop.is_match(n));
                match anc {
                    Some(a) => {
                        let m = dop.captures(&a).unwrap();
                        let v = m
                            .get(2)
                            .map(|x| x.as_str().to_string())
                            .or_else(|| {
                                (c.dop_unknown_variant != "separate")
                                    .then(|| c.dop_unknown_variant.clone())
                            })
                            .unwrap_or_default();
                        format!("DOP1000-{}{v}", &m[1])
                    }
                    None => {
                        let base = suffix.replace(&stem, "").to_string();
                        let parent = f
                            .parent()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default();
                        format!(
                            "{parent}\u{1}{}",
                            if base.is_empty() { stem.clone() } else { base }
                        )
                    }
                }
            }
            _ => bail!("本機圖層選項不合法"),
        };
        groups.entry(key).or_default().push(f.clone());
    }
    let mut out = vec![];
    for (k, paths) in groups {
        let label = k.rsplit('\u{1}').next().unwrap_or(&k).to_string();
        let label = if c.local_naming == "custom" {
            c.custom(&label)?
        } else {
            mbtiles::validate_output_name(&sanitize_name(&label))?
        };
        let key = digest(
            &paths
                .iter()
                .map(|p| {
                    let m = std::fs::metadata(p).ok();
                    (
                        p.display().to_string(),
                        m.as_ref().map(|m| m.len()),
                        m.and_then(|m| m.modified().ok()).map(|t| format!("{t:?}")),
                    )
                })
                .collect::<Vec<_>>(),
        )[..20]
            .to_string();
        let out_dir = c.work_dir().join("Local/V2").join(&label);
        let mut g = Group::new(label.clone(), key, out_dir.clone(), out_dir);
        for p in paths {
            let t = GeoTiff::open(&p, c.hk80).with_context(|| p.display().to_string())?;
            if let Some(u) = t.metadata.get("HKGEOTILES_URBANTOWN_ID") {
                g.extra_meta
                    .push(("hk_geotiles_urbantown".into(), u.clone()));
            }
            let ring = t
                .hk80_bounds()
                .ok()
                .map(Footprint::rect)
                .and_then(|f| f.to_lonlat_ring().ok());
            g.entries.push(Entry {
                item: Item {
                    id: p.display().to_string(),
                    sheet: p.file_stem().unwrap().to_string_lossy().into(),
                    url: String::new(),
                    cache: None,
                },
                footprint: None,
                ring,
                year: String::new(),
                date: String::new(),
                catalog: "local".into(),
                grid_aliases: vec![],
                local: Some(p),
            });
        }
        out.push(g);
    }
    Ok(out)
}

fn sanitize_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if "/\\:*?\"<>|".contains(c) || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

// ----------------------------------------------------------------------------------------------
// Cutlines
// ----------------------------------------------------------------------------------------------

/// Parse master cutlines (GeoJSON, EPSG:2326) keyed by sheet [+catalog/year].
pub fn load_cutlines(
    path: &str,
) -> Result<Vec<(String, Option<String>, Option<String>, Footprint)>> {
    if path.trim().is_empty() {
        return Ok(vec![]);
    }
    let p = expand(path.trim());
    if std::fs::metadata(&p)?.len() > 8 * 1024 * 1024 {
        bail!("切割線 GeoJSON 超過 8MB");
    }
    let d: Value = serde_json::from_slice(&std::fs::read(&p)?)?;
    let mut out = vec![];
    for f in d["features"]
        .as_array()
        .ok_or_else(|| anyhow!("切割線須為 FeatureCollection"))?
    {
        let props = &f["properties"];
        let sheet = props["sheet"]
            .as_str()
            .ok_or_else(|| anyhow!("切割線缺少 properties.sheet"))?
            .to_uppercase();
        let polys: Vec<Value> = match f["geometry"]["type"].as_str() {
            Some("Polygon") => vec![f["geometry"]["coordinates"].clone()],
            Some("MultiPolygon") => f["geometry"]["coordinates"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            _ => bail!("切割線只支援 Polygon／MultiPolygon"),
        };
        let mut fp: Option<Footprint> = None;
        for poly in polys {
            let ring: Vec<[f64; 2]> = serde_json::from_value(poly[0].clone())?;
            if ring.iter().any(|p| {
                !(700000.0..=1000000.0).contains(&p[0]) || !(700000.0..=1000000.0).contains(&p[1])
            }) {
                bail!("切割線坐標須為 HK80（EPSG:2326）米");
            }
            let one = Footprint::from_hk80_ring(ring.clone())?;
            fp = Some(match fp {
                None => Footprint {
                    bounds: one.bounds,
                    polygons: vec![ring],
                },
                Some(mut a) => {
                    a.bounds = geo::union(Some(a.bounds), &one.bounds);
                    a.polygons.push(ring);
                    a
                }
            });
        }
        if let Some(fp) = fp {
            out.push((
                sheet,
                props["catalog"].as_str().map(String::from),
                props["year"]
                    .as_str()
                    .map(String::from)
                    .or_else(|| props["year"].as_i64().map(|y| y.to_string())),
                fp,
            ));
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------------------------------------
// Preview / estimate
// ----------------------------------------------------------------------------------------------

pub fn quality_base(c: &Config, base: &Path) -> PathBuf {
    let sharp = if c.sharpen() { "light" } else { "none" };
    if c.resampling == Resampling::Legacy && !c.sharpen() {
        base.to_path_buf()
    } else {
        base.join("Quality")
            .join(format!("q1-{}-{sharp}", c.resampling.as_str()))
    }
}

pub fn format_dir(base: &Path, fmt: TileFormat) -> PathBuf {
    match fmt {
        TileFormat::Jpeg => base.join("Formats/jpeg"),
        TileFormat::Webp => base.join("Formats/webp"),
        TileFormat::Png => base.to_path_buf(),
    }
}

fn format_name(name: &str, fmt: TileFormat) -> String {
    let label = match fmt {
        TileFormat::Png => "PNG",
        TileFormat::Jpeg => "JPEG",
        TileFormat::Webp => "WebP",
    };
    format!("{label}-{name}")
}

pub fn quality_dir(c: &Config, base: &Path) -> PathBuf {
    format_dir(&quality_base(c, base), c.tile_format)
}

fn batch_dir(c: &Config, base: &Path, a: u8, b: u8) -> PathBuf {
    if c.zoom_batch_mode == "single" {
        base.to_path_buf()
    } else {
        base.join("ZoomRangesV38").join(format!("Render-Z{a}-Z{b}"))
    }
}

pub fn preview(c: &Config) -> Result<Value> {
    let groups = plans(c, None)?;
    let batches = zoom_batches(c)?;
    let rendering = c.rendering();
    let mut feats = vec![];
    let mut gj = vec![];
    let mut total_tiles = 0u64;
    let mut estimable = true;
    for g in &groups {
        let mut ext: Option<Bounds> = None;
        for e in &g.entries {
            if let Some(r) = &e.ring {
                let b = geo::bounds_to_merc(geo::Crs::Wgs84, &ring_bounds(r))?;
                ext = Some(geo::union(ext, &b));
                feats.push(json!({"type": "Feature", "properties": {"sheet": e.item.sheet, "group": g.name, "year": e.year, "date": e.date, "gridAliases": e.grid_aliases}, "geometry": {"type": "Polygon", "coordinates": [r]}}));
            }
        }
        let tiles = ext.map(|b| geo::count_tiles(c.zmin, c.zmax, &b));
        match tiles {
            Some(t) => total_tiles += t,
            None => estimable = false,
        }
        let extras = c.extra_formats();
        gj.push(json!({
            "layer": g.name, "count": g.entries.len(), "superseded": g.superseded, "note": g.note, "clip": g.clip,
            "tiles": tiles,
            "mbtiles": if rendering && c.mbtiles {
                batches.iter().flat_map(|(a, b)| {
                    let mut names = vec![mbtiles::file_name(&format_name(&g.name, c.tile_format), *a, *b)];
                    for fmt in &extras {
                        names.push(mbtiles::file_name(&format_name(&g.name, *fmt), *a, *b));
                    }
                    names
                }).collect::<Vec<_>>()
            } else { vec![] },
            "sheets": g.entries.iter().map(|e| json!({"sheet": e.item.sheet, "date": e.date, "year": e.year, "url": e.item.url})).collect::<Vec<_>>(),
        }));
    }
    let sig = digest(&groups.iter().map(|g| (&g.name, &g.key)).collect::<Vec<_>>());
    Ok(json!({
        "count": groups.iter().map(|g| g.entries.len()).sum::<usize>(),
        "groupCount": groups.len(), "groups": gj, "signature": sig,
        "zoomBatches": batches.iter().map(|(a, b)| json!({"zmin": a, "zmax": b})).collect::<Vec<_>>(),
        "downloadOnly": !rendering,
        "sizeEstimate": if estimable && rendering {
            let copies = 1 + c.extra_formats().len() as u64;
            json!({"tiles": total_tiles.saturating_mul(copies), "bytes": (total_tiles as f64 * copies as f64 * c.estimate_tile_kib * 1024.0) as u64, "upperBound": true})
        } else { Value::Null },
        "footprints": {"type": "FeatureCollection", "features": feats},
    }))
}

fn ring_bounds(r: &[[f64; 2]]) -> Bounds {
    let mut b: Option<Bounds> = None;
    for p in r {
        b = Some(geo::union(b, &[p[0], p[1], p[0], p[1]]));
    }
    b.unwrap_or([0.0; 4])
}

// ----------------------------------------------------------------------------------------------
// Execution
// ----------------------------------------------------------------------------------------------

/// Exclusive lock on the work folder for the duration of a job.
pub struct WorkLock(#[allow(dead_code)] std::fs::File);
impl WorkLock {
    pub fn acquire(work: &Path) -> Result<WorkLock> {
        std::fs::create_dir_all(work)
            .with_context(|| format!("無法建立工作資料夾 {}", work.display()))?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(work.join(".hkgeotiles.lock"))?;
        fs4::fs_std::FileExt::try_lock_exclusive(&f)
            .map_err(|_| anyhow!("另一個工作正在使用此工作資料夾"))?;
        Ok(WorkLock(f))
    }
}

fn sources_for(
    c: &Config,
    g: &Group,
    files: &[(Entry, Vec<PathBuf>)],
    cutlines: &[(String, Option<String>, Option<String>, Footprint)],
) -> Result<Vec<Source>> {
    let mut out = vec![];
    let mut files: Vec<&(Entry, Vec<PathBuf>)> = files.iter().collect();
    if g.clip && !g.note.starts_with("混合") {
        // Neatline priority: sheet identifier ascending owns overlaps (no blending).
        files.sort_by(|a, b| a.0.item.sheet.cmp(&b.0.item.sheet));
    }
    for (e, paths) in files {
        for p in paths {
            let mut s = Source::deferred(p, c.hk80);
            s.label = e.item.sheet.clone();
            if c.source == "lidar" {
                s.elevation_only = true;
                s.elevation = if c.lidar_style == "terrain-rgb" {
                    crate::geotiff::ElevationMode::TerrainRgb
                } else {
                    crate::geotiff::ElevationMode::Hillshade
                };
            }
            if g.clip {
                s.footprint = e.footprint.clone();
                s.border_px = g.border_px;
            }
            if let Some((_, _, _, fp)) = cutlines.iter().find(|(sh, cat, yr, _)| {
                sh == &e.item.sheet.to_uppercase()
                    && cat.as_ref().is_none_or(|x| x == &e.catalog)
                    && yr.as_ref().is_none_or(|x| x == &e.year)
            }) {
                s.cutline = Some(fp.clone());
            }
            out.push(s);
        }
    }
    Ok(out)
}

/// Read-only inputs for the quality test: first planned group, local files or existing cache only.
pub fn quality_sources(c: &Config) -> Result<(Vec<Source>, String)> {
    let groups = plans(c, None)?;
    let g = groups.first().ok_or_else(|| anyhow!("沒有可測試的圖幅"))?;
    let cutlines = load_cutlines(&c.master_cutlines)?;
    let mut files = vec![];
    for e in &g.entries {
        if let Some(p) = &e.local {
            files.push((e.clone(), vec![p.clone()]));
            continue;
        }
        let dir = g.cache.join("geotiff").join(&e.item.sheet);
        if let Ok(paths) = local_paths(&[dir.display().to_string()]) {
            if !paths.is_empty() {
                files.push((e.clone(), paths));
            }
        }
    }
    if files.is_empty() {
        bail!("尚無已下載 GeoTIFF；請先下載原圖，或改用本機 GeoTIFF 模式。");
    }
    if g.per_file {
        files.truncate(1);
        files[0].1.truncate(1);
    }
    let label = format!(
        "{}（首個圖層；{} 個已快取圖檔）",
        g.name,
        files.iter().map(|f| f.1.len()).sum::<usize>()
    );
    Ok((sources_for(c, g, &files, &cutlines)?, label))
}

fn render_group(
    c: &Config,
    g: &Group,
    name: &str,
    out_base: &Path,
    sources: &[Source],
    ctx: &Ctx,
) -> Result<Vec<String>> {
    let qdir = quality_dir(c, out_base);
    let mut done = vec![];
    let opts = c.render_opts();
    for (a, b) in zoom_batches(c)? {
        ctx.check()?;
        let dir = batch_dir(c, &qdir, a, b);
        ctx.log(&format!("{name}：渲染 Z{a}–Z{b} → {}", dir.display()));
        let r = render::build_xyz(sources, &dir.join("xyz"), &opts, a, b, ctx)?;
        ctx.log(&format!(
            "{name}：Z{}–Z{} 共 {} 個圖磚",
            r.zmin, r.zmax, r.tiles
        ));
        let mut meta = g.extra_meta.clone();
        meta.push((
            "hk_geotiles_sources".into(),
            serde_json::to_string(&g.entries.iter().map(|e| &e.item.sheet).collect::<Vec<_>>())?,
        ));
        let mut published = vec![];
        let (label, path) = publish_tiles(
            c,
            &dir,
            &r.xyz,
            &format_name(name, c.tile_format),
            &meta,
            ctx,
        )?;
        done.push(label);
        published.push(path);
        let mut processes = vec![dir.clone()];
        let qbase = quality_base(c, out_base);
        for fmt in c.extra_formats() {
            ctx.check()?;
            let edir = format_dir(&qbase, fmt);
            let extra_dir = batch_dir(c, &edir, a, b);
            ctx.log(&format!(
                "{name}：另存 {} Z{a}–Z{b} → {}",
                fmt.ext(),
                extra_dir.display()
            ));
            render::transcode_xyz(&r.xyz, &extra_dir.join("xyz"), fmt, opts.workers, ctx)?;
            let (label, path) = publish_tiles(
                c,
                &extra_dir,
                &extra_dir.join("xyz"),
                &format_name(name, fmt),
                &meta,
                ctx,
            )?;
            done.push(label);
            published.push(path);
            processes.push(extra_dir);
        }
        if c.mbtiles {
            finish_published(ctx, &published, &processes)?;
        }
    }
    Ok(done)
}

fn publish_folder(work: &Path) -> PathBuf {
    work.join("publish")
}

fn relocate_mbtiles(work: &Path, packed: &Path) -> Result<PathBuf> {
    let folder = publish_folder(work);
    std::fs::create_dir_all(&folder)?;
    let name = packed
        .file_name()
        .ok_or_else(|| anyhow!("MBTiles 名稱無效"))?;
    let label = name.to_string_lossy();
    if label.contains(['/', '\\']) || label.starts_with('.') {
        bail!("MBTiles 名稱無效");
    }
    let dest = folder.join(name);
    if packed
        .canonicalize()
        .unwrap_or_else(|_| packed.to_path_buf())
        == dest.canonicalize().unwrap_or_else(|_| dest.clone())
    {
        let expected = std::fs::metadata(&dest)?.len();
        confirm_moved(&dest, packed, expected)?;
        return Ok(dest);
    }
    let staging = folder.join(format!(".{label}.partial"));
    let _ = std::fs::remove_file(&staging);
    let expected = std::fs::metadata(packed)
        .with_context(|| format!("無法讀取已完成的 MBTiles：{}", packed.display()))?
        .len();
    if std::fs::rename(packed, &staging).is_err() {
        std::fs::copy(packed, &staging)
            .with_context(|| format!("無法複製至 publish：{}", packed.display()))?;
        std::fs::remove_file(packed)
            .with_context(|| format!("已複製但無法刪除原 MBTiles：{}", packed.display()))?;
    }
    if dest.exists() {
        let backup = dest.with_extension("mbtiles.backup");
        let _ = std::fs::remove_file(&backup);
        std::fs::rename(&dest, &backup)
            .with_context(|| format!("無法替換 publish 內的舊檔：{}", dest.display()))?;
        if let Err(error) = std::fs::rename(&staging, &dest) {
            let _ = std::fs::rename(&backup, &dest);
            return Err(error).with_context(|| format!("無法移至 publish：{}", dest.display()));
        }
        let _ = std::fs::remove_file(&backup);
    } else if let Err(error) = std::fs::rename(&staging, &dest) {
        let _ = std::fs::remove_file(&staging);
        return Err(error).with_context(|| format!("無法移至 publish：{}", dest.display()));
    }
    if let Err(error) = confirm_moved(&dest, packed, expected) {
        if !packed.exists() {
            let _ = std::fs::rename(&dest, packed);
        }
        return Err(error);
    }
    Ok(dest)
}

/// A publish file is ready only when it is a complete, readable MBTiles database.
pub fn verify_published_mbtiles(path: &Path) -> Result<u64> {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let lowered = name.to_ascii_lowercase();
    if name.starts_with('.')
        || lowered.contains(".partial")
        || lowered.ends_with(".backup")
        || lowered.ends_with(".tmp")
        || !lowered.ends_with(".mbtiles")
    {
        bail!("不是已完成的 publish MBTiles：{}", path.display());
    }
    let parent = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if parent != "publish" {
        bail!("MBTiles 不在 publish，未發布服務：{}", path.display());
    }
    let meta = std::fs::metadata(path)
        .with_context(|| format!("找不到 publish MBTiles：{}", path.display()))?;
    if !meta.is_file() || meta.len() < 16 {
        bail!("publish MBTiles 不完整：{}", path.display());
    }
    let mut header = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut header))
        .with_context(|| format!("無法讀取 publish MBTiles：{}", path.display()))?;
    if &header != b"SQLite format 3\0" {
        bail!("publish MBTiles 不是完整資料庫：{}", path.display());
    }
    let reader = mbtiles::Reader::open(path)
        .with_context(|| format!("無法開啟 publish MBTiles：{}", path.display()))?;
    reader
        .count()
        .with_context(|| format!("無法核對 publish 圖磚數：{}", path.display()))
}

fn confirm_moved(dest: &Path, packed: &Path, expected: u64) -> Result<()> {
    let actual = std::fs::metadata(dest)
        .with_context(|| format!("移至 publish 後找不到檔案：{}", dest.display()))?
        .len();
    if actual != expected || expected < 16 {
        bail!("移至 publish 後大小不符：{actual} != {expected}");
    }
    if packed.exists()
        && packed.canonicalize().ok().as_deref() != dest.canonicalize().ok().as_deref()
    {
        bail!("原 MBTiles 仍在，移動未完成：{}", packed.display());
    }
    verify_published_mbtiles(dest)?;
    Ok(())
}

fn delete_process_folder(dir: &Path, ctx: &Ctx) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let dir = dir.canonicalize()?;
    if !dir.is_dir() {
        bail!("處理資料夾不是資料夾：{}", dir.display());
    }
    let name = dir
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if name.is_empty() || matches!(name, "publish" | "geotiff" | ".state") {
        bail!("拒絕刪除受保護資料夾：{}", dir.display());
    }
    if dir.join("geotiff").exists() || dir.join(".state").exists() {
        bail!("處理資料夾含下載快取，已停止刪除：{}", dir.display());
    }
    if !dir.join("xyz").is_dir() {
        bail!("不是處理資料夾：{}", dir.display());
    }
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let filename = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if filename.ends_with(".tif") || filename.ends_with(".tiff") {
            bail!("處理資料夾含 GeoTIFF，已停止刪除：{}", dir.display());
        }
    }
    ctx.log(&format!("刪除處理資料夾：{}", dir.display()));
    std::fs::remove_dir_all(&dir)
        .with_context(|| format!("無法刪除處理資料夾：{}", dir.display()))?;
    let mut parent = dir.parent();
    while let Some(current) = parent {
        let current_name = current
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if !matches!(
            current_name,
            "ZoomRangesV38" | "jpeg" | "webp" | "Formats" | "Quality"
        ) {
            break;
        }
        if std::fs::read_dir(current)
            .ok()
            .and_then(|mut entries| entries.next())
            .is_some()
        {
            break;
        }
        if std::fs::remove_dir(current).is_err() {
            break;
        }
        parent = current.parent();
    }
    Ok(())
}

fn pack_and_publish(
    c: &Config,
    dir: &Path,
    xyz: &Path,
    name: &str,
    meta: &[(String, String)],
    ctx: &Ctx,
) -> Result<PathBuf> {
    let info = mbtiles::pack(xyz, dir, name, meta, ctx)?;
    ctx.log(&format!("{}：{} 個圖磚", info.name, info.tiles));
    let published = relocate_mbtiles(&c.work_dir(), &info.path)?;
    ctx.log(&format!(
        "已移至 publish，尚未發布服務：{}",
        published.display()
    ));
    Ok(published)
}

fn publish_tiles(
    c: &Config,
    dir: &Path,
    xyz: &Path,
    name: &str,
    meta: &[(String, String)],
    ctx: &Ctx,
) -> Result<(String, Option<PathBuf>)> {
    if c.mbtiles {
        let path = pack_and_publish(c, dir, xyz, name, meta, ctx)?;
        Ok((path.display().to_string(), Some(path)))
    } else {
        Ok((xyz.display().to_string(), None))
    }
}

fn finish_published(ctx: &Ctx, published: &[Option<PathBuf>], processes: &[PathBuf]) -> Result<()> {
    cleanup_finished_processes(processes, ctx)?;
    release_published(ctx, published)
}

/// Delete process folders only after the move is on disk, then check again before service registration.
fn release_published(ctx: &Ctx, published: &[Option<PathBuf>]) -> Result<()> {
    for path in published.iter().flatten() {
        let tiles = verify_published_mbtiles(path).with_context(|| {
            format!(
                "處理資料夾已刪除，但 publish 核對失敗，未發布服務：{}",
                path.display()
            )
        })?;
        ctx.log(&format!(
            "publish 核對完成：{}（{tiles} 磚）",
            path.display()
        ));
        ctx.release_to_service(path).with_context(|| {
            format!("MBTiles 已在 publish，但未能發布至服務：{}", path.display())
        })?;
        ctx.log(&format!("已發布至服務：{}", path.display()));
    }
    Ok(())
}

fn cleanup_finished_processes(dirs: &[PathBuf], ctx: &Ctx) -> Result<()> {
    for dir in dirs.iter().rev() {
        delete_process_folder(dir, ctx)?;
    }
    Ok(())
}

fn progressive_id(g: &Group, path: Option<&Path>) -> String {
    if !g.per_file {
        return "merged".into();
    }
    let key = path
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "unknown".into());
    format!(
        "layer-{}",
        &hex::encode(Sha256::digest(key.as_bytes()))[..16]
    )
}

fn progressive_xyz(_c: &Config, g: &Group, path: Option<&Path>, a: u8, b: u8) -> PathBuf {
    g.cache
        .join(".tile-pipeline")
        .join(&g.key)
        .join(progressive_id(g, path))
        .join(format!("Z{a}-Z{b}"))
        .join("xyz")
}

fn stage_download(
    c: &Config,
    g: &Group,
    entry: &Entry,
    paths: &[PathBuf],
    cutlines: &[(String, Option<String>, Option<String>, Footprint)],
    ctx: &Ctx,
) -> Result<()> {
    if !c.rendering() {
        return Ok(());
    }
    let opts = c.render_opts();
    let sources = sources_for(c, g, &[(entry.clone(), paths.to_vec())], cutlines)?;
    for source in &sources {
        for (a, b) in zoom_batches(c)? {
            ctx.check()?;
            let xyz = progressive_xyz(c, g, g.per_file.then_some(source.path()), a, b);
            render::append_xyz_source(source, &xyz, &opts, b, ctx)?;
        }
    }
    Ok(())
}

fn promote_progressive_xyz(
    c: &Config,
    g: &Group,
    path: Option<&Path>,
    out_base: &Path,
    ctx: &Ctx,
) -> Result<()> {
    for (a, b) in zoom_batches(c)? {
        let staged = progressive_xyz(c, g, path, a, b);
        if !staged.exists() {
            continue;
        }
        let target = batch_dir(c, &quality_dir(c, out_base), a, b).join("xyz");
        ctx.log(&format!(
            "接續已下載並轉好的 Z{b} 圖磚：{}",
            staged.display()
        ));
        if target.exists() {
            std::fs::remove_dir_all(&target)?;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&staged, &target).with_context(|| {
            format!(
                "無法接續圖磚管線 {} → {}",
                staged.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

fn stage_download_event(
    c: &Config,
    g: &Group,
    event: net::DownloadProgress,
    by_id: &HashMap<&str, &Entry>,
    cutlines: &[(String, Option<String>, Option<String>, Footprint)],
    ctx: &Ctx,
) -> Result<()> {
    let net::DownloadProgress::Complete(item, paths) = event else {
        return Ok(());
    };
    let entry = by_id
        .get(item.id.as_str())
        .copied()
        .ok_or_else(|| anyhow!("下載結果沒有對應圖幅：{}", item.id))?;
    if g.per_file {
        for path in &paths {
            stage_download(c, g, entry, std::slice::from_ref(path), cutlines, ctx)?;
        }
    } else {
        stage_download(c, g, entry, &paths, cutlines, ctx)?;
    }
    Ok(())
}

fn download_and_stage(
    c: &Config,
    g: &Group,
    cutlines: &[(String, Option<String>, Option<String>, Footprint)],
    ctx: &Ctx,
) -> Result<(Vec<(Item, Vec<PathBuf>)>, Vec<net::Skipped>)> {
    let items = g
        .entries
        .iter()
        .map(|entry| entry.item.clone())
        .collect::<Vec<_>>();
    let by_id = g
        .entries
        .iter()
        .map(|entry| (entry.item.id.as_str(), entry))
        .collect::<HashMap<_, _>>();
    let cached = g
        .entries
        .iter()
        .filter(|entry| {
            g.cache
                .join(".state")
                .join(&entry.item.sheet)
                .join("complete.json")
                .is_file()
        })
        .count();
    ctx.log(&format!(
        "檢查 {} 個圖幅：{} 個已有完成標記，{} 個需要下載或重新檢查；使用 GeoTIFF 快取時只讀取檔案資訊。",
        g.entries.len(),
        cached,
        g.entries.len() - cached
    ));
    let mut order = (0..g.entries.len()).collect::<Vec<_>>();
    if g.clip && !g.note.starts_with("混合") {
        order.sort_by(|a, b| g.entries[*a].item.sheet.cmp(&g.entries[*b].item.sheet));
    }
    let rank = order
        .iter()
        .enumerate()
        .map(|(rank, index)| (g.entries[*index].item.id.as_str(), rank))
        .collect::<HashMap<_, _>>();
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            net::download_many_with_progress(&items, &g.cache, c.dl_workers, ctx, move |event| {
                tx.send(event)
                    .map_err(|_| anyhow!("圖磚管線已停止接收下載結果"))
            })
        });
        let mut pending = BTreeMap::new();
        let mut next = 0;
        let mut render_error = None;
        for event in rx {
            if render_error.is_some() {
                continue;
            }
            if g.per_file {
                if let Err(error) = stage_download_event(c, g, event, &by_id, cutlines, ctx) {
                    render_error = Some(error);
                }
                continue;
            }
            let event_rank = match &event {
                net::DownloadProgress::Complete(item, _) => rank[item.id.as_str()],
                net::DownloadProgress::Skipped(skipped) => rank[skipped.id.as_str()],
            };
            pending.insert(event_rank, event);
            while let Some(ready) = pending.remove(&next) {
                next += 1;
                if let Err(error) = stage_download_event(c, g, ready, &by_id, cutlines, ctx) {
                    render_error = Some(error);
                    break;
                }
            }
        }
        let downloaded = worker.join().map_err(|_| anyhow!("下載工作執行緒中止"))?;
        if let Some(error) = render_error {
            return Err(error);
        }
        downloaded
    })
}

pub fn run(c: &Config, ctx: &Ctx) -> Result<String> {
    let work = c.work_dir();
    let _lock = WorkLock::acquire(&work)?;
    let groups = plans(c, Some(ctx))?;
    let cutlines = load_cutlines(&c.master_cutlines)?;
    let mut outputs = vec![];
    let mut warnings = vec![];
    for g in &groups {
        ctx.check()?;
        ctx.log(&format!(
            "{}：{} 筆{}",
            g.name,
            g.entries.len(),
            if g.note.is_empty() {
                String::new()
            } else {
                format!("（{}）", g.note)
            }
        ));
        let (files, out_base): (Vec<(Entry, Vec<PathBuf>)>, PathBuf) =
            if g.entries.iter().all(|e| e.local.is_some()) {
                (
                    g.entries
                        .iter()
                        .map(|e| (e.clone(), vec![e.local.clone().unwrap()]))
                        .collect(),
                    g.out.clone(),
                )
            } else {
                let items: Vec<Item> = g.entries.iter().map(|e| e.item.clone()).collect();
                let (ok, skipped) = download_and_stage(c, g, &cutlines, ctx)?;
                let avail: Vec<Item> = ok.iter().map(|(i, _)| i.clone()).collect();
                let out_base = net::save_report(
                    &g.cache.join("Reports").join(&g.key),
                    &g.name,
                    &items,
                    &avail,
                    &skipped,
                    &g.out,
                    ctx,
                )?;
                if !skipped.is_empty() {
                    warnings.push(format!("{} 略過 {} 幅", g.name, skipped.len()));
                }
                let by_id: HashMap<&str, &Entry> =
                    g.entries.iter().map(|e| (e.item.id.as_str(), e)).collect();
                (
                    ok.into_iter()
                        .map(|(i, p)| ((*by_id[i.id.as_str()]).clone(), p))
                        .collect(),
                    out_base,
                )
            };
        if files.is_empty() {
            ctx.log(&format!("{}：沒有成功下載的圖幅，不生成圖磚。", g.name));
            continue;
        }
        if !c.rendering() {
            outputs.push(format!("{}（只下載）", g.cache.display()));
            continue;
        }
        if g.per_file {
            for (e, paths) in &files {
                for p in paths {
                    let stem = p.file_stem().unwrap().to_string_lossy().to_string();
                    let name = if g.name.starts_with("UrbanTown-") {
                        format!("{}-{}", g.name, sanitize(&stem))
                    } else {
                        sanitize_name(&stem)
                    };
                    let srcs = sources_for(c, g, &[(e.clone(), vec![p.clone()])], &cutlines)?;
                    let layer_base = out_base.join(layer_id(&stem));
                    promote_progressive_xyz(c, g, Some(p), &layer_base, ctx)?;
                    outputs.extend(render_group(c, g, &name, &layer_base, &srcs, ctx)?);
                }
            }
        } else {
            let srcs = sources_for(c, g, &files, &cutlines)?;
            promote_progressive_xyz(c, g, None, &out_base, ctx)?;
            outputs.extend(render_group(c, g, &g.name, &out_base, &srcs, ctx)?);
        }
        let _ = std::fs::remove_dir_all(g.cache.join(".tile-pipeline").join(&g.key));
    }
    let mut msg = if outputs.is_empty() {
        "沒有可處理的圖幅，未產生輸出".to_string()
    } else {
        format!("完成：\n{}", outputs.join("\n"))
    };
    if !warnings.is_empty() {
        msg.push_str(&format!("\n警告：不完整覆蓋；{}", warnings.join("；")));
    }
    Ok(msg)
}

/// Re-pack existing XYZ outputs of the current selection without downloading or rendering.
pub fn pack_existing(c: &Config, ctx: &Ctx) -> Result<String> {
    let work = c.work_dir();
    let _lock = WorkLock::acquire(&work)?;
    let mut done = vec![];
    for g in plans(c, Some(ctx))? {
        let mut bases = vec![quality_base(c, &g.out)];
        if let Ok(rd) = std::fs::read_dir(&g.out) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("Partial-") {
                    bases.push(quality_base(c, &e.path()));
                }
            }
        }
        for base in bases {
            let q = format_dir(&base, c.tile_format);
            for (a, b) in zoom_batches(c)? {
                let dir = batch_dir(c, &q, a, b);
                let xyz = dir.join("xyz");
                if xyz.join("metadata.json").is_file() {
                    let mut processes = vec![dir.clone()];
                    let mut published = vec![Some(pack_and_publish(
                        c,
                        &dir,
                        &xyz,
                        &format_name(&g.name, c.tile_format),
                        &g.extra_meta,
                        ctx,
                    )?)];
                    for fmt in c.extra_formats() {
                        ctx.check()?;
                        let edir = format_dir(&base, fmt);
                        let extra_dir = batch_dir(c, &edir, a, b);
                        render::transcode_xyz(
                            &xyz,
                            &extra_dir.join("xyz"),
                            fmt,
                            render::worker_count(c.tile_workers),
                            ctx,
                        )?;
                        published.push(Some(pack_and_publish(
                            c,
                            &extra_dir,
                            &extra_dir.join("xyz"),
                            &format_name(&g.name, fmt),
                            &g.extra_meta,
                            ctx,
                        )?));
                        processes.push(extra_dir);
                    }
                    finish_published(ctx, &published, &processes)?;
                    done.extend(
                        published
                            .into_iter()
                            .flatten()
                            .map(|path| path.display().to_string()),
                    );
                }
            }
        }
    }
    if done.is_empty() {
        bail!("未找到相同選取／品質／格式的完整 XYZ；請先轉磚");
    }
    Ok(format!("MBTiles 完成：\n{}", done.join("\n")))
}

/// Refresh a survey (or orthophoto) index from the official CSDI service into the work folder.
pub fn refresh_index(c: &Config, ctx: &Ctx) -> Result<String> {
    let work = c.work_dir();
    let (dataset, out, fields, sr): (&str, PathBuf, &str, u32) = if c.source == "ortho37" {
        let p = c
            .ortho_products
            .first()
            .ok_or_else(|| anyhow!("請選擇產品"))?;
        let ds = ORTHO
            .iter()
            .find(|o| o.0 == p)
            .ok_or_else(|| anyhow!("未知產品"))?
            .1;
        (
            ds,
            work.join("OrthophotosV37/Indexes")
                .join(format!("{p}.json")),
            "OBJECTID,SHEETNO,DOWNLOAD_LINK,YEAR_OF_RELEASE,DATE_OF_PHOTOGRAPH",
            2326,
        )
    } else {
        let s = spec(if c.source == "old600" {
            "old600"
        } else {
            &c.survey_catalog
        })?;
        if s.key == "t600-supplied" {
            bail!("使用者提供的 T600 索引不能從官方服務更新");
        }
        (
            s.dataset,
            work.join("SurveyIndex")
                .join(format!("{}.json.gz", s.storage)),
            "OBJECTID,SHEETNO,EDITION_DATE,EDITION,GeoTiff",
            4326,
        )
    };
    let url = format!(
        "https://portal.csdi.gov.hk/server/rest/services/common/{dataset}/FeatureServer/0/query"
    );
    ctx.log(&format!("更新官方索引：{dataset}"));
    let ids = net::get_json(
        &url,
        &[
            ("f", "json".into()),
            ("where", "1=1".into()),
            ("returnIdsOnly", "true".into()),
        ],
    )?;
    let mut ids: Vec<i64> = ids["objectIds"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    ids.sort();
    let mut feats = vec![];
    for chunk in ids.chunks(500) {
        ctx.check()?;
        let d = net::get_json(
            &url,
            &[
                ("f", "json".into()),
                (
                    "where",
                    format!(
                        "OBJECTID >= {} AND OBJECTID <= {}",
                        chunk[0],
                        chunk[chunk.len() - 1]
                    ),
                ),
                ("orderByFields", "OBJECTID".into()),
                ("resultRecordCount", "500".into()),
                ("outFields", fields.into()),
                ("outSR", sr.to_string()),
                ("returnGeometry", "true".into()),
            ],
        )?;
        feats.extend(d["features"].as_array().cloned().unwrap_or_default());
        ctx.progress(feats.len() as u64, ids.len() as u64);
    }
    if feats.len() != ids.len() {
        bail!("官方索引不完整（{} / {}），請重試", feats.len(), ids.len());
    }
    std::fs::create_dir_all(out.parent().unwrap())?;
    let now = chrono::Utc::now().to_rfc3339();
    let doc = if c.source == "ortho37" {
        json!({"product": c.ortho_products[0], "datasetId": dataset, "queryUrl": url, "features": feats, "spatialReference": {"wkid": 2326}, "fetchedAtUTC": now})
    } else {
        json!({"dataset": dataset, "retrievedAt": now, "features": feats})
    };
    let tmp = out.with_extension("partial");
    let bytes = serde_json::to_vec(&doc)?;
    if out.extension().is_some_and(|e| e == "gz") {
        let mut enc = flate2::write::GzEncoder::new(
            std::fs::File::create(&tmp)?,
            flate2::Compression::default(),
        );
        std::io::Write::write_all(&mut enc, &bytes)?;
        enc.finish()?;
    } else {
        std::fs::write(&tmp, &bytes)?;
    }
    std::fs::rename(&tmp, &out)?;
    Ok(format!(
        "索引已更新：{} 筆 → {}",
        feats.len(),
        out.display()
    ))
}

// ----------------------------------------------------------------------------------------------
// Catalogue / index views for the UI
// ----------------------------------------------------------------------------------------------

fn survey_year_counts(s: &CatalogSpec, work: &Path) -> Result<(String, Vec<Value>)> {
    let local = work
        .join("SurveyIndex")
        .join(format!("{}.json.gz", s.storage));
    let gz = if local_index_ready(&local) && s.key != "t600-supplied" {
        std::fs::read(&local)?
    } else {
        asset(&format!("survey-catalogs/{}.json.gz", s.storage))?
    };
    let mut text = String::new();
    std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&gz[..]), &mut text)?;
    let d: Value = serde_json::from_str(&text)?;
    let mut years: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
    for f in d["features"].as_array().unwrap_or(&Vec::new()) {
        let a = &f["attributes"];
        let date = hk_date(a["EDITION_DATE"].as_f64().unwrap_or(0.0));
        let Some(year) = date.get(..4).filter(|y| y.len() == 4) else {
            continue;
        };
        let sheet = a["SHEETNO"].as_str().unwrap_or("");
        if sheet.is_empty() {
            continue;
        }
        let e = years.entry(year.to_string()).or_default();
        e.0 += 1;
        e.1.insert(sheet.to_string());
    }
    Ok((
        d["retrievedAt"].as_str().unwrap_or("").to_string(),
        years
            .iter()
            .map(|(y, (n, sh))| json!({"year": y, "editions": n, "count": sh.len()}))
            .collect(),
    ))
}

pub fn catalogs_summary(work: &Path) -> Result<Value> {
    let mut survey = vec![];
    for s in &CATALOGS {
        let (retrieved, years) = survey_year_counts(s, work)?;
        survey.push(json!({
            "key": s.key, "title": s.title, "layer": s.layer, "retrievedAt": retrieved,
            "years": years,
        }));
    }
    Ok(json!({
        "dop": DOP_DATASETS.iter().map(|(y, d)| json!({"year": y, "dataset": d})).collect::<Vec<_>>(),
        "ortho": ORTHO.iter().map(|(p, d, r)| json!({"product": p, "dataset": d, "resolution": r})).collect::<Vec<_>>(),
        "ib": IB.iter().map(|(k, p)| json!({"key": k, "product": p})).collect::<Vec<_>>(),
        "survey": survey,
        "historical": historical_catalog()?,
    }))
}

fn year_rows(mut rows: Vec<IndexRow>, years: &[String]) -> Vec<IndexRow> {
    if years.is_empty() {
        return rows;
    }
    let chosen: BTreeSet<&str> = years.iter().map(String::as_str).collect();
    rows.retain(|r| chosen.contains(r.year.as_str()));
    rows
}

/// All index sheets of a source as GeoJSON (for the selection map).
pub fn index_geojson(c: &Config) -> Result<Value> {
    let rows: Vec<IndexRow> = match c.source.as_str() {
        "dop" => {
            let mut v = vec![];
            let indexes = dop_indexes();
            for (year, _) in DOP_DATASETS {
                if !c.years.iter().any(|y| y == year) {
                    continue;
                }
                for s in indexes.get(year).into_iter().flatten() {
                    v.push(IndexRow {
                        oid: 0,
                        sheet: s.sheet.clone(),
                        url: String::new(),
                        year: year.to_string(),
                        date: String::new(),
                        edition: 0,
                        ring_ll: s.ring_ll.clone(),
                        footprint: Some(Footprint::rect(s.bounds)),
                        catalog: "dop1000".into(),
                        variant: String::new(),
                        grid_aliases: vec![],
                    });
                }
            }
            v
        }
        "ortho37" => {
            let mut v = vec![];
            for p in &c.ortho_products {
                v.extend(ortho_rows(c, p)?);
            }
            v
        }
        "lidar" => {
            let mut v = vec![];
            for p in &c.lidar_products {
                v.extend(lidar_index_rows(p)?);
            }
            v
        }
        s if s.starts_with("ib") => ib_rows(s)?,
        "old600" => year_rows(
            catalog("old600", Some(&c.work_dir()))?.rows.clone(),
            &c.old600_years,
        ),
        "survey" => {
            let keys: Vec<&str> = match c.survey_catalog.as_str() {
                "combined-v31" => vec!["t600-supplied", "t1200"],
                "hp1c-v34" => vec!["hp1c-60", "hp1c-80", "hp1c-2000"],
                k => vec![k],
            };
            let mut v = vec![];
            for k in keys {
                v.extend(catalog(k, Some(&c.work_dir()))?.rows.iter().cloned());
            }
            year_rows(v, &c.survey_years)
        }
        _ => vec![],
    };
    // Survey and OLD600 keep one polygon per sheet-year so a click can select that year.
    // Other sources aggregate every year of the same sheet.
    let per_year = matches!(c.source.as_str(), "survey" | "old600");
    let mut agg: BTreeMap<String, (String, Vec<[f64; 2]>, BTreeSet<String>)> = BTreeMap::new();
    for r in &rows {
        let key = if per_year {
            format!("{}\0{}", r.sheet, r.year)
        } else {
            r.sheet.clone()
        };
        let e = agg
            .entry(key)
            .or_insert_with(|| (r.sheet.clone(), r.ring_ll.clone(), BTreeSet::new()));
        if !r.year.is_empty() {
            e.2.insert(r.year.clone());
        }
    }
    let round = |r: &Vec<[f64; 2]>| {
        r.iter()
            .map(|p| [(p[0] * 1e6).round() / 1e6, (p[1] * 1e6).round() / 1e6])
            .collect::<Vec<_>>()
    };
    Ok(
        json!({"type": "FeatureCollection", "features": agg.values().map(|(s, r, y)| json!({
        "type": "Feature", "properties": {"sheet": s, "years": y.iter().cloned().collect::<Vec<_>>().join(","), "gridAliases": rows.iter().find(|row| row.sheet == *s).map(|row| &row.grid_aliases)},
        "geometry": {"type": "Polygon", "coordinates": [round(r)]}})).collect::<Vec<_>>()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_mbtiles_move_to_publish_and_process_folder_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path();
        let process = work.join("SurveySheets/job/Quality/ZoomRangesV38/Render-Z1-Z2");
        let xyz = process.join("xyz/1/0");
        std::fs::create_dir_all(&xyz).unwrap();
        std::fs::write(xyz.join("0.png"), b"tile").unwrap();
        std::fs::write(process.join("xyz/metadata.json"), br#"{"format":"png"}"#).unwrap();
        let cache = work.join("SurveySheets/job");
        std::fs::create_dir_all(cache.join("geotiff")).unwrap();
        std::fs::write(cache.join("geotiff/keep.tif"), b"source").unwrap();

        let packed = mbtiles::pack(
            &process.join("xyz"),
            &process,
            "Layer",
            &[],
            &Ctx::detached(),
        )
        .unwrap();
        let published = relocate_mbtiles(work, &packed.path).unwrap();
        assert_eq!(
            published,
            work.join("publish").join(packed.path.file_name().unwrap())
        );
        assert!(published.is_file());
        assert!(!packed.path.exists());
        delete_process_folder(&process, &Ctx::detached()).unwrap();
        assert!(!process.exists());
        assert!(!work.join("SurveySheets/job/Quality/ZoomRangesV38").exists());
        assert!(published.is_file());
        assert_eq!(
            std::fs::read(cache.join("geotiff/keep.tif")).unwrap(),
            b"source"
        );

        std::fs::create_dir_all(cache.join("xyz")).unwrap();
        assert!(delete_process_folder(&cache, &Ctx::detached()).is_err());
        assert!(cache.join("geotiff/keep.tif").is_file());
    }

    #[test]
    fn service_publish_runs_only_after_process_folder_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path();
        let process = work.join("SurveySheets/job/Quality/ZoomRangesV38/Render-Z1-Z2");
        let xyz = process.join("xyz/1/0");
        std::fs::create_dir_all(&xyz).unwrap();
        std::fs::write(xyz.join("0.png"), b"tile").unwrap();
        std::fs::write(process.join("xyz/metadata.json"), br#"{"format":"png"}"#).unwrap();
        let packed = mbtiles::pack(
            &process.join("xyz"),
            &process,
            "Layer",
            &[],
            &Ctx::detached(),
        )
        .unwrap();
        let published = relocate_mbtiles(work, &packed.path).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_hook = seen.clone();
        let process_check = process.clone();
        let ctx = Ctx::detached().with_publish_hook(Arc::new(move |path| {
            assert!(
                !process_check.exists(),
                "process folder must be removed before the service is published"
            );
            seen_hook.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }));
        finish_published(&ctx, &[Some(published.clone())], &[process.clone()]).unwrap();
        assert!(!process.exists());
        assert_eq!(seen.lock().unwrap().as_slice(), &[published]);
        assert!(verify_published_mbtiles(&work.join("publish/incomplete.mbtiles")).is_err());
    }

    #[test]
    fn zoom_batch_plans() {
        let mut c = Config {
            zmin: 10,
            zmax: 20,
            zoom_batch_mode: "custom".into(),
            zoom_batch_ranges: "10-18, 19, z20".into(),
            ..Default::default()
        };
        assert_eq!(
            zoom_batches(&c).unwrap(),
            vec![(10, 18), (19, 19), (20, 20)]
        );
        c.zoom_batch_ranges = "10-17, 19, 20".into();
        assert!(zoom_batches(&c).is_err());
        c.zoom_batch_mode = "per-level".into();
        assert_eq!(zoom_batches(&c).unwrap().len(), 11);
    }

    #[test]
    fn bundled_catalogs_parse() {
        let c = catalog("old600", None).unwrap();
        assert!(c.rows.len() > 100);
        let years: BTreeSet<_> = c.rows.iter().map(|r| r.year.as_str()).collect();
        assert!(years.contains("1922") && years.contains("1935"));
        let filtered = index_geojson(&Config {
            source: "old600".into(),
            old600_years: vec!["1922".into()],
            work: "/nonexistent-hkgt".into(),
            ..Default::default()
        })
        .unwrap();
        let feats = filtered["features"].as_array().unwrap();
        assert!(!feats.is_empty());
        assert!(feats.iter().all(|f| f["properties"]["years"] == "1922"));
        let all = index_geojson(&Config {
            source: "old600".into(),
            old600_years: vec![],
            work: "/nonexistent-hkgt".into(),
            ..Default::default()
        })
        .unwrap();
        let years_shown: BTreeSet<_> = all["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["properties"]["years"].as_str().unwrap_or(""))
            .collect();
        assert!(years_shown.contains("1922") && years_shown.contains("1935"));
        let t = catalog("t1200", None).unwrap();
        assert!(t.rows.len() > 1000);
        assert_eq!(historical_catalog().unwrap().len(), 33);
        assert!(ib_rows("ib20000").unwrap().len() > 5);
    }

    #[test]
    fn survey_plan_picks_latest_edition_and_clips() {
        let c = Config {
            source: "old600".into(),
            old600_years: vec!["1922".into()],
            old600_limit: 3,
            work: "/nonexistent-hkgt".into(),
            ..Default::default()
        };
        let gs = plans(&c, None).unwrap();
        assert_eq!(gs.len(), 1);
        assert_eq!(gs[0].name, "OLD600-1922");
        assert_eq!(gs[0].entries.len(), 3);
        assert!(gs[0].clip && gs[0].entries.iter().all(|e| e.footprint.is_some()));
        let p = preview(&c).unwrap();
        assert_eq!(
            p["groups"][0]["mbtiles"][0],
            "PNG-OLD600-1922-Z12-Z16.mbtiles"
        );
    }

    #[test]
    fn lidar_grid_aliases_select_matching_sheets() {
        let rows = vec![
            IndexRow {
                oid: 1,
                sheet: "8NE11C".into(),
                url:
                    "https://bulkdata.csdi.gov.hk/cedd/lidar/2020dtm/8NE11C(e852n832,e853n833).zip"
                        .into(),
                year: "2020".into(),
                date: String::new(),
                edition: 0,
                ring_ll: vec![],
                footprint: None,
                catalog: "DTM_2020".into(),
                variant: String::new(),
                grid_aliases: vec!["E852N832".into(), "E853N833".into()],
            },
            IndexRow {
                oid: 2,
                sheet: "8NE11D".into(),
                url:
                    "https://bulkdata.csdi.gov.hk/cedd/lidar/2020dtm/8NE11D(e853n832,e854n833).zip"
                        .into(),
                year: "2020".into(),
                date: String::new(),
                edition: 0,
                ring_ll: vec![],
                footprint: None,
                catalog: "DTM_2020".into(),
                variant: String::new(),
                grid_aliases: vec!["E853N833".into(), "E854N833".into()],
            },
        ];
        let hits = filter_rows(rows, "E853N833", &Value::Null).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(
            hits.iter()
                .all(|r| r.sheet == "8NE11C" || r.sheet == "8NE11D")
        );
    }

    #[test]
    fn ortho_and_ib_plans() {
        let c = Config {
            source: "ortho37".into(),
            ortho_products: vec!["TDOP".into()],
            ortho_limit: 2,
            work: "/nonexistent-hkgt".into(),
            ..Default::default()
        };
        let g = plans(&c, None).unwrap();
        assert_eq!(g.iter().map(|g| g.entries.len()).sum::<usize>(), 2);
        let c = Config {
            source: "ib20000".into(),
            ib_limit: 1,
            ..Default::default()
        };
        let g = plans(&c, None).unwrap();
        assert_eq!(g[0].name, "iB20000");
        let fp = g[0].entries[0].footprint.as_ref().unwrap();
        assert!(fp.polygons.is_empty() && fp.bounds[0] > 790000.0);
    }

    #[test]
    fn dop1000_layer_name_avoids_redundant_year_prefix() {
        let c = Config {
            mbtiles_name: "dop1000-1963".into(),
            ..Default::default()
        };
        let name = dop_layer_name(&c, "1963").unwrap();
        assert_eq!(
            mbtiles::file_name(&format_name(&name, TileFormat::Webp), 10, 16),
            "WebP-DOP1000-1963P-Z10-Z16.mbtiles"
        );
        assert_eq!(
            mbtiles::file_name(&format_name(&name, TileFormat::Png), 10, 16),
            "PNG-DOP1000-1963P-Z10-Z16.mbtiles"
        );
        assert_eq!(
            mbtiles::file_name(&format_name(&name, TileFormat::Jpeg), 10, 16),
            "JPEG-DOP1000-1963P-Z10-Z16.mbtiles"
        );
        assert_eq!(
            dop_layer_name(&c, "1976").unwrap(),
            "dop1000-1963-DOP1000-1976P"
        );
    }

    #[test]
    fn blank_mbtiles_name_uses_automatic_source_names() {
        let c = Config {
            mbtiles_name: "  ".into(),
            ..Default::default()
        };
        assert!(c.validate().is_ok());
        assert_eq!(dop_layer_name(&c, "1963").unwrap(), "DOP1000-1963P");
        assert_eq!(c.custom("Survey-HP1C").unwrap(), "Survey-HP1C");
    }

    #[test]
    fn dop1000_index_places_known_sheet() {
        let indexes = dop_indexes();
        assert_eq!(indexes["1963"].len(), 2776);
        assert_eq!(indexes["1976"].len(), 782);
        assert_eq!(indexes["1982"].len(), 1137);
        let sheet = indexes["1963"]
            .iter()
            .find(|s| s.sheet == "T11-NE-11D")
            .unwrap();
        assert_eq!(sheet.bounds, [838250.0, 820400.0, 839000.0, 821000.0]);
        assert!(indexes["1976"].iter().any(|s| s.sheet == "T11-NE-11D"));
        assert!(indexes["1963"].iter().any(|s| s.sheet == "T13-SE-11B"));
        assert!(!indexes["1976"].iter().any(|s| s.sheet == "T13-SE-11B"));
        let (lon, lat) = geo::hk80_to_lonlat(838250.0, 820400.0).unwrap();
        let sw = sheet
            .ring_ll
            .iter()
            .min_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])))
            .unwrap();
        assert!((sw[0] - lon).abs() < 1e-6 && (sw[1] - lat).abs() < 1e-6);

        let c = Config {
            source: "dop".into(),
            years: vec!["1963".into(), "1976".into()],
            ..Default::default()
        };
        let gj = index_geojson(&c).unwrap();
        let feats = gj["features"].as_array().unwrap();
        // 1976 adds six sheets that 1963 does not cover.
        assert_eq!(feats.len(), 2782);
        let both = feats
            .iter()
            .find(|f| f["properties"]["sheet"] == "T11-NE-11D")
            .unwrap();
        assert_eq!(both["properties"]["years"], "1963,1976");
        let only = feats
            .iter()
            .find(|f| f["properties"]["sheet"] == "T13-SE-11B")
            .unwrap();
        assert_eq!(only["properties"]["years"], "1963");
        let err = plans(
            &Config {
                source: "dop".into(),
                years: vec!["1976".into()],
                dop_sheets: "T13-SE-11B".into(),
                ..Default::default()
            },
            None,
        );
        assert!(err.unwrap_err().to_string().contains("T13-SE-11B"));
    }

    #[test]
    fn local_preview_and_quality_accept_10000_geotiffs() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..MAX_LOCAL_TIFFS {
            let p = dir.path().join(format!("{i:04}.tif"));
            crate::geotiff::write_rgba(
                &p,
                2,
                2,
                &[100; 16],
                &[830000.0, 1.0, 0.0, 820000.0, 0.0, -1.0],
                &crate::geotiff::RawGeoTags::default(),
                geo::Crs::Hk80,
                &[],
            )
            .unwrap();
        }
        let c = Config {
            source: "local".into(),
            local_paths: vec![dir.path().display().to_string()],
            local_layout: "merged".into(),
            layer_name: String::new(),
            work: dir.path().join("work").display().to_string(),
            ..Default::default()
        };
        let p = preview(&c).unwrap();
        assert_eq!(p["count"], MAX_LOCAL_TIFFS);
        assert_eq!(p["groupCount"], 1);
        assert_eq!(
            p["footprints"]["features"].as_array().unwrap().len(),
            MAX_LOCAL_TIFFS
        );
        let (sources, _) = quality_sources(&c).unwrap();
        assert_eq!(sources.len(), MAX_LOCAL_TIFFS);
        assert_eq!(
            sources[0].tiff().unwrap().retained_resources_for_test(),
            (0, 0)
        );
    }

    #[test]
    fn local_discovery_accepts_10000_and_rejects_more() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..MAX_LOCAL_TIFFS {
            std::fs::write(dir.path().join(format!("{i:04}.tif")), b"").unwrap();
        }
        let inputs = vec![dir.path().display().to_string()];
        assert_eq!(local_paths(&inputs).unwrap().len(), MAX_LOCAL_TIFFS);
        std::fs::write(dir.path().join("extra.tiff"), b"").unwrap();
        assert!(local_paths(&inputs).is_err());
    }

    #[test]
    fn hk_dates_respect_historic_dst() {
        // 1966-01-01 00:00 HKT
        assert_eq!(hk_date(-126259200000.0), "19660101");
        // 1973-07-01 00:00 HKT during summer time (UTC+9) must not fall back to 30 June.
        assert_eq!(hk_date(110300400000.0), "19730701");
    }
}
