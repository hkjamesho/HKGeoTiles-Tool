//! Coordinate systems, Web-Mercator tile math and footprint geometry.
use anyhow::{Result, anyhow, bail};
use proj4rs::proj::Proj;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

pub const HALF: f64 = 20037508.342789244;
pub const TILE: u32 = 256;

pub const HK80_PROJ: &str = "+proj=tmerc +lat_0=22.31213333333334 +lon_0=114.1785555555556 +k=1 \
+x_0=836694.05 +y_0=819069.8 +ellps=intl \
+towgs84=-162.619,-276.959,-161.764,0.067753,-2.243649,-1.158827,-1.094246 +units=m +no_defs";
const WGS84_PROJ: &str = "+proj=longlat +datum=WGS84 +no_defs";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Crs {
    Hk80,
    Wgs84,
    WebMercator,
}

impl Crs {
    pub fn from_epsg(code: u32) -> Option<Crs> {
        match code {
            2326 => Some(Crs::Hk80),
            4326 => Some(Crs::Wgs84),
            3857 | 900913 | 3785 => Some(Crs::WebMercator),
            _ => None,
        }
    }
    pub fn epsg(self) -> u32 {
        match self {
            Crs::Hk80 => 2326,
            Crs::Wgs84 => 4326,
            Crs::WebMercator => 3857,
        }
    }
}

struct Projs {
    hk80: Proj,
    wgs84: Proj,
}
// proj4rs `Proj` is immutable after construction and only read during transforms.
unsafe impl Sync for Projs {}
unsafe impl Send for Projs {}

fn projs() -> &'static Projs {
    static P: OnceLock<Projs> = OnceLock::new();
    P.get_or_init(|| Projs {
        hk80: Proj::from_proj_string(HK80_PROJ).expect("HK80 definition"),
        wgs84: Proj::from_proj_string(WGS84_PROJ).expect("WGS84 definition"),
    })
}

pub fn hk80_to_lonlat(e: f64, n: f64) -> Result<(f64, f64)> {
    let p = projs();
    let mut pt = (e, n, 0.0);
    proj4rs::transform::transform(&p.hk80, &p.wgs84, &mut pt).map_err(|e| anyhow!("{e:?}"))?;
    Ok((pt.0.to_degrees(), pt.1.to_degrees()))
}

pub fn lonlat_to_hk80(lon: f64, lat: f64) -> Result<(f64, f64)> {
    let p = projs();
    let mut pt = (lon.to_radians(), lat.to_radians(), 0.0);
    proj4rs::transform::transform(&p.wgs84, &p.hk80, &mut pt).map_err(|e| anyhow!("{e:?}"))?;
    Ok((pt.0, pt.1))
}

pub fn lonlat_to_merc(lon: f64, lat: f64) -> (f64, f64) {
    let lat = lat.clamp(-85.05112878, 85.05112878);
    let x = lon.to_radians() * 6378137.0;
    let y = (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
        .tan()
        .ln()
        * 6378137.0;
    (x, y)
}

pub fn merc_to_lonlat(x: f64, y: f64) -> (f64, f64) {
    let lon = (x / 6378137.0).to_degrees();
    let lat = (2.0 * (y / 6378137.0).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
    (lon, lat)
}

/// Convert a point from Web Mercator into `crs`.
pub fn from_merc(crs: Crs, x: f64, y: f64) -> Result<(f64, f64)> {
    match crs {
        Crs::WebMercator => Ok((x, y)),
        Crs::Wgs84 => Ok(merc_to_lonlat(x, y)),
        Crs::Hk80 => {
            let (lon, lat) = merc_to_lonlat(x, y);
            lonlat_to_hk80(lon, lat)
        }
    }
}

pub fn to_lonlat(crs: Crs, x: f64, y: f64) -> Result<(f64, f64)> {
    match crs {
        Crs::WebMercator => Ok(merc_to_lonlat(x, y)),
        Crs::Wgs84 => Ok((x, y)),
        Crs::Hk80 => hk80_to_lonlat(x, y),
    }
}

pub fn to_hk80(crs: Crs, x: f64, y: f64) -> Result<(f64, f64)> {
    match crs {
        Crs::Hk80 => Ok((x, y)),
        _ => {
            let (lon, lat) = to_lonlat(crs, x, y)?;
            lonlat_to_hk80(lon, lat)
        }
    }
}

/// Bounds `[minx, miny, maxx, maxy]`.
pub type Bounds = [f64; 4];

pub fn bounds_intersect(a: &Bounds, b: &Bounds) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

pub fn union(a: Option<Bounds>, b: &Bounds) -> Bounds {
    match a {
        None => *b,
        Some(a) => [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ],
    }
}

/// Transform a bounds box into Web Mercator by densifying its edges.
pub fn bounds_to_merc(crs: Crs, b: &Bounds) -> Result<Bounds> {
    let mut out: Option<Bounds> = None;
    for i in 0..=16 {
        let t = i as f64 / 16.0;
        for (x, y) in [
            (b[0] + (b[2] - b[0]) * t, b[1]),
            (b[0] + (b[2] - b[0]) * t, b[3]),
            (b[0], b[1] + (b[3] - b[1]) * t),
            (b[2], b[1] + (b[3] - b[1]) * t),
        ] {
            let (lon, lat) = to_lonlat(crs, x, y)?;
            let (mx, my) = lonlat_to_merc(lon, lat);
            out = Some(union(out, &[mx, my, mx, my]));
        }
    }
    Ok(out.unwrap())
}

pub fn tile_bounds(z: u8, x: u32, y: u32) -> Bounds {
    let span = 2.0 * HALF / (1u64 << z) as f64;
    [
        -HALF + x as f64 * span,
        HALF - (y + 1) as f64 * span,
        -HALF + (x + 1) as f64 * span,
        HALF - y as f64 * span,
    ]
}

/// Inclusive tile index range `(x0, y0, x1, y1)` covering Web-Mercator bounds.
pub fn tile_range(z: u8, b: &Bounds) -> Option<(u32, u32, u32, u32)> {
    let n = 1u64 << z;
    let span = 2.0 * HALF / n as f64;
    let max = (n - 1) as f64;
    let x0 = ((b[0] + HALF) / span).floor().clamp(0.0, max);
    let x1 = ((b[2] + HALF) / span).ceil() - 1.0;
    let y0 = ((HALF - b[3]) / span).floor().clamp(0.0, max);
    let y1 = ((HALF - b[1]) / span).ceil() - 1.0;
    let (x1, y1) = (x1.clamp(0.0, max), y1.clamp(0.0, max));
    if x1 < x0 || y1 < y0 || b[2] <= b[0] || b[3] <= b[1] {
        return None;
    }
    Some((x0 as u32, y0 as u32, x1 as u32, y1 as u32))
}

pub fn count_tiles(zmin: u8, zmax: u8, b: &Bounds) -> u64 {
    (zmin..=zmax)
        .filter_map(|z| tile_range(z, b))
        .map(|(x0, y0, x1, y1)| (x1 - x0 + 1) as u64 * (y1 - y0 + 1) as u64)
        .sum()
}

/// Ray-casting point-in-polygon test (ring may or may not be closed).
pub fn point_in_ring(ring: &[[f64; 2]], x: f64, y: f64) -> bool {
    let mut inside = false;
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = (ring[i][0], ring[i][1]);
        let (xj, yj) = (ring[j][0], ring[j][1]);
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Area in squared units (shoelace).
pub fn ring_area(ring: &[[f64; 2]]) -> f64 {
    let n = ring.len();
    let mut s = 0.0;
    for i in 0..n {
        let j = (i + 1) % n;
        s += ring[i][0] * ring[j][1] - ring[j][0] * ring[i][1];
    }
    s.abs() / 2.0
}

/// A footprint in HK80 metres: a half-open rectangle, optionally refined by polygons.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Footprint {
    pub bounds: Bounds,
    /// Outer rings (each polygon's holes are ignored, as in index sheets).
    #[serde(default)]
    pub polygons: Vec<Vec<[f64; 2]>>,
}

impl Footprint {
    pub fn rect(b: Bounds) -> Self {
        Footprint {
            bounds: b,
            polygons: vec![],
        }
    }

    /// Build from a WGS84 ring; snaps to an axis-aligned rectangle when the ring is one
    /// (millimetre rounding removes inverse-projection drift on shared sheet edges).
    pub fn from_lonlat_ring(ring: &[[f64; 2]]) -> Result<Self> {
        let mut pts: Vec<[f64; 2]> = Vec::new();
        for p in ring {
            let (e, n) = lonlat_to_hk80(p[0], p[1])?;
            let q = [(e * 1000.0).round() / 1000.0, (n * 1000.0).round() / 1000.0];
            if pts.last() != Some(&q) {
                pts.push(q);
            }
        }
        Self::from_hk80_ring(pts)
    }

    pub fn from_hk80_ring(mut pts: Vec<[f64; 2]>) -> Result<Self> {
        while pts.len() > 1 && pts.first() == pts.last() {
            pts.pop();
        }
        if pts.len() < 3 {
            bail!("footprint ring has fewer than 3 vertices");
        }
        let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for p in &pts {
            b = [
                b[0].min(p[0]),
                b[1].min(p[1]),
                b[2].max(p[0]),
                b[3].max(p[1]),
            ];
        }
        if !(b[0] < b[2] && b[1] < b[3]) || b.iter().any(|v| !v.is_finite()) {
            bail!("invalid footprint bounds");
        }
        let box_area = (b[2] - b[0]) * (b[3] - b[1]);
        let tol = 0.05;
        let on_edge = pts.iter().all(|p| {
            (p[0] - b[0])
                .abs()
                .min((p[0] - b[2]).abs())
                .min((p[1] - b[1]).abs())
                .min((p[1] - b[3]).abs())
                <= tol
        });
        if on_edge && (ring_area(&pts) - box_area).abs() <= (box_area * 1e-6).max(0.5) {
            return Ok(Footprint::rect(b));
        }
        Ok(Footprint {
            bounds: b,
            polygons: vec![pts],
        })
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        let b = &self.bounds;
        if !(x >= b[0] && x < b[2] && y >= b[1] && y < b[3]) {
            return false;
        }
        self.polygons.is_empty() || self.polygons.iter().any(|r| point_in_ring(r, x, y))
    }

    pub fn to_lonlat_ring(&self) -> Result<Vec<[f64; 2]>> {
        let ring: Vec<[f64; 2]> = if let Some(p) = self.polygons.first() {
            p.clone()
        } else {
            let b = self.bounds;
            vec![[b[0], b[1]], [b[2], b[1]], [b[2], b[3]], [b[0], b[3]]]
        };
        let mut out = Vec::with_capacity(ring.len() + 1);
        for p in &ring {
            let (lon, lat) = hk80_to_lonlat(p[0], p[1])?;
            out.push([lon, lat]);
        }
        out.push(out[0]);
        Ok(out)
    }
}

/// Parse "minLon,minLat,maxLon,maxLat" and require it within Hong Kong's envelope.
pub fn parse_bbox(v: &serde_json::Value) -> Result<Option<Bounds>> {
    let vals: Vec<f64> = match v {
        serde_json::Value::Null => return Ok(None),
        serde_json::Value::String(s) if s.trim().is_empty() => return Ok(None),
        serde_json::Value::String(s) => s
            .split(|c: char| c == ',' || c == '，' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<f64>()
                    .map_err(|_| anyhow!("範圍格式應為 west,south,east,north"))
            })
            .collect::<Result<_>>()?,
        serde_json::Value::Array(a) => a
            .iter()
            .map(|x| x.as_f64().ok_or_else(|| anyhow!("bbox number")))
            .collect::<Result<_>>()?,
        _ => bail!("範圍格式應為 west,south,east,north"),
    };
    if vals.len() != 4 {
        bail!("範圍需要 4 個數值（west,south,east,north）");
    }
    let b = [vals[0], vals[1], vals[2], vals[3]];
    if !(113.0..=116.0).contains(&b[0])
        || !(113.0..=116.0).contains(&b[2])
        || !(21.0..=24.0).contains(&b[1])
        || !(21.0..=24.0).contains(&b[3])
        || b[0] >= b[2]
        || b[1] >= b[3]
    {
        bail!("範圍須在香港附近（113–116E，21–24N）且 west<east、south<north");
    }
    Ok(Some(b))
}

pub fn ring_intersects_bbox(ring: &[[f64; 2]], b: &Bounds) -> bool {
    let mut rb: Option<Bounds> = None;
    for p in ring {
        rb = Some(union(rb, &[p[0], p[1], p[0], p[1]]));
    }
    match rb {
        Some(rb) => bounds_intersect(&rb, b),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hk80_roundtrip_matches_known_point() {
        // HK80 origin (22°18'43.68"N 114°10'42.80"E on HK80 datum) is ≈ -5.5" lat / +8.8" lon in WGS84.
        let (lon, lat) = hk80_to_lonlat(836694.05, 819069.8).unwrap();
        assert!((lon - 114.18100).abs() < 0.0003, "{lon}");
        assert!((lat - 22.31061).abs() < 0.0003, "{lat}");
        let (e, n) = lonlat_to_hk80(lon, lat).unwrap();
        assert!((e - 836694.05).abs() < 0.01 && (n - 819069.8).abs() < 0.01);
    }

    #[test]
    fn tile_range_is_half_open() {
        let b = tile_bounds(10, 300, 400);
        assert_eq!(tile_range(10, &b), Some((300, 400, 300, 400)));
        assert_eq!(tile_range(11, &b), Some((600, 800, 601, 801)));
        assert_eq!(count_tiles(10, 11, &b), 5);
    }

    #[test]
    fn footprint_snaps_rectangles() {
        let f = Footprint::from_hk80_ring(vec![
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 5.0],
            [5.0, 5.0],
            [0.0, 5.0],
            [0.0, 0.0],
        ])
        .unwrap();
        assert!(f.polygons.is_empty());
        assert!(f.contains(0.0, 0.0) && !f.contains(10.0, 2.0));
        let tri = Footprint::from_hk80_ring(vec![[0.0, 0.0], [10.0, 0.0], [0.0, 10.0]]).unwrap();
        assert!(tri.contains(1.0, 1.0) && !tri.contains(8.0, 8.0));
    }
}
