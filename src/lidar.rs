//! CEDD airborne LiDAR DSM/DTM footprints and download URLs from the CSDI WFS.
use crate::{geo::Footprint, net};
use anyhow::{Context, Result, anyhow, bail};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

pub const PRODUCTS: [&str; 4] = ["DSM_2020", "DTM_2020", "DSM_2010", "DTM_2010"];
const WFS: &str = "https://portal.csdi.gov.hk/server/services/common/cedd_rcd_1629267205233_87895/MapServer/WFSServer";
const DOWNLOAD_PREFIX: &str = "https://bulkdata.csdi.gov.hk/cedd/lidar/";

#[derive(Clone, Debug)]
pub struct LidarRow {
    pub oid: i64,
    pub sheet: String,
    pub url: String,
    pub product: String,
    pub ring_ll: Vec<[f64; 2]>,
    pub footprint: Footprint,
    /// Official 1 km grid aliases embedded in the download filename.
    pub grid_aliases: Vec<String>,
}

fn grid_aliases(url: &str, filename: &str) -> Result<Vec<String>> {
    let re = regex::Regex::new(r"(?i)(e\d{3}n\d{3})").unwrap();
    let mut out: Vec<String> = re
        .captures_iter(filename)
        .map(|m| m[1].to_uppercase())
        .collect();
    if out.is_empty() {
        let parsed = url::Url::parse(url)?;
        let leaf = parsed
            .path_segments()
            .and_then(|mut p| p.next_back())
            .unwrap_or("");
        out = re
            .captures_iter(leaf)
            .map(|m| m[1].to_uppercase())
            .collect();
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn parse_rows(product: &str, doc: &Value) -> Result<Vec<LidarRow>> {
    let features = doc["features"]
        .as_array()
        .ok_or_else(|| anyhow!("LiDAR WFS 沒有回傳 FeatureCollection"))?;
    if features.is_empty() {
        bail!("LiDAR WFS 沒有 {product} 圖幅");
    }
    let mut rows = Vec::with_capacity(features.len());
    for f in features {
        let p = &f["properties"];
        let sheet = p["TILE_NAME"]
            .as_str()
            .ok_or_else(|| anyhow!("{product} 索引缺少 TILE_NAME"))?
            .to_uppercase();
        net::safe_sheet(&sheet)?;
        let url = p["URL"]
            .as_str()
            .ok_or_else(|| anyhow!("{sheet} 缺少下載網址"))?
            .to_string();
        if !url.starts_with(DOWNLOAD_PREFIX) || !url.ends_with(".zip") {
            bail!("{sheet} 不是預期的 CEDD LiDAR ZIP 下載網址");
        }
        let coordinates = match f["geometry"]["type"].as_str() {
            Some("Polygon") => f["geometry"]["coordinates"][0].clone(),
            Some("MultiPolygon") => f["geometry"]["coordinates"][0][0].clone(),
            other => bail!("{sheet} 索引幾何不是 Polygon／MultiPolygon：{other:?}"),
        };
        let ring_ll: Vec<[f64; 2]> =
            serde_json::from_value(coordinates).with_context(|| format!("{sheet} 索引幾何無效"))?;
        let footprint = Footprint::from_lonlat_ring(&ring_ll)?;
        let grid_aliases = grid_aliases(&url, p["Filename"].as_str().unwrap_or(""))?;
        rows.push(LidarRow {
            oid: p["OBJECTID_1"].as_i64().unwrap_or(0),
            sheet,
            url,
            product: product.into(),
            ring_ll,
            footprint,
            grid_aliases,
        });
    }
    rows.sort_by(|a, b| (&a.sheet, a.oid).cmp(&(&b.sheet, b.oid)));
    let unique = rows
        .windows(2)
        .all(|w| w[0].sheet != w[1].sheet || w[0].url == w[1].url);
    if !unique {
        bail!("{product} 索引內同一圖幅有多個不同下載網址");
    }
    rows.dedup_by(|a, b| a.sheet == b.sheet);
    Ok(rows)
}

/// Fetch one product index. Successful responses are reused by map selection, preview and run.
pub fn rows(product: &str) -> Result<Arc<Vec<LidarRow>>> {
    if !PRODUCTS.contains(&product) {
        bail!("未知 LiDAR 產品：{product}");
    }
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<Vec<LidarRow>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(rows) = cache.lock().get(product).cloned() {
        return Ok(rows);
    }
    let doc = net::get_json(
        WFS,
        &[
            ("service", "WFS".into()),
            ("version", "2.0.0".into()),
            ("request", "GetFeature".into()),
            ("typeNames", format!("csdi:{product}")),
            ("outputFormat", "GEOJSON".into()),
            ("count", "10000".into()),
            ("srsName", "EPSG:4326".into()),
        ],
    )?;
    let rows = Arc::new(parse_rows(product, &doc)?);
    cache.lock().insert(product.into(), rows.clone());
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_wfs_multipolygon_and_download_link() {
        let doc = json!({"type":"FeatureCollection","features":[{
            "type":"Feature",
            "geometry":{"type":"MultiPolygon","coordinates":[[[[114.2,22.3],[114.2,22.29],[114.21,22.29],[114.21,22.3],[114.2,22.3]]]]},
            "properties":{"OBJECTID_1":1,"TILE_NAME":"11NE14D","URL":"https://bulkdata.csdi.gov.hk/cedd/lidar/2020dsm/11NE14D.zip"}
        }]});
        let rows = parse_rows("DSM_2020", &doc).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sheet, "11NE14D");
        assert_eq!(rows[0].ring_ll.len(), 5);
    }

    #[test]
    fn rejects_non_csdi_download_links() {
        let doc = json!({"features":[{"properties":{"TILE_NAME":"A","URL":"https://example.com/a.zip"},"geometry":{"type":"Polygon","coordinates":[]}}]});
        assert!(parse_rows("DSM_2020", &doc).is_err());
    }

    #[test]
    fn extracts_official_grid_aliases_from_download_urls() {
        let url = "https://bulkdata.csdi.gov.hk/cedd/lidar/2020dtm/8NE11C(e852n832,e853n833).zip";
        assert_eq!(grid_aliases(url, "").unwrap(), ["E852N832", "E853N833"]);
        let url = "https://bulkdata.csdi.gov.hk/cedd/lidar/2010dtm/e801n807_DTM.zip";
        assert_eq!(grid_aliases(url, "").unwrap(), ["E801N807"]);
    }
}
