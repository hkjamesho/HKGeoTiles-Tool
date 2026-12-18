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
const CEDD_INDEX: &str =
    "https://sdportal.cedd.gov.hk/webmap/server/rest/services/ODoLIDAR/MapIndex/MapServer";

/// Portal product IDs for Raster-DTM / Raster-DSM GeoTIFF downloads.
fn portal_product(product: &str) -> Result<(u8, u32)> {
    match product {
        "DTM_2020" => Ok((1, 38)),
        "DSM_2020" => Ok((1, 39)),
        "DTM_2010" => Ok((0, 15)),
        "DSM_2010" => Ok((0, 18)),
        _ => bail!("未知 LiDAR 產品：{product}"),
    }
}

#[derive(Clone, Debug, Default)]
pub struct PortalTile {
    pub id: u64,
    pub bytes: u64,
}

/// CEDD Spatial Data Portal uses its own product-tile IDs and estimated ZIP sizes.
pub fn portal_tiles(product: &str) -> Result<HashMap<String, PortalTile>> {
    let (layer, kind) = portal_product(product)?;
    let url = format!("{CEDD_INDEX}/{layer}/query");
    let id = format!("LPT_ID_{kind}");
    let size = format!("LFS_{kind}");
    let mut out = HashMap::new();
    for page in 0..20u32 {
        let d = net::get_json(
            &url,
            &[
                ("where", "1=1".into()),
                ("outFields", format!("TILE_NAME,{id},{size}")),
                ("returnGeometry", "false".into()),
                ("resultRecordCount", "2000".into()),
                ("resultOffset", (page * 2000).to_string()),
                ("orderByFields", "TILE_NAME".into()),
            ],
        )?;
        let features = d["features"].as_array().cloned().unwrap_or_default();
        let count = features.len();
        for f in features {
            let a = &f["attributes"];
            let sheet = a["TILE_NAME"].as_str().unwrap_or("").to_uppercase();
            net::safe_sheet(&sheet)?;
            let id = a[&id].as_u64().unwrap_or(0);
            let bytes = a[&size].as_u64().unwrap_or(0);
            if id == 0 {
                continue;
            }
            if out
                .insert(sheet.clone(), PortalTile { id, bytes })
                .is_some()
            {
                bail!("CEDD 索引圖幅重複：{sheet}");
            }
        }
        if count < 2000 {
            break;
        }
        if page == 19 {
            bail!("CEDD 索引超過 40,000 幅，請分批處理");
        }
    }
    if out.is_empty() {
        bail!("CEDD 下載平台沒有 {product} GeoTIFF 圖幅 ID");
    }
    Ok(out)
}

/// CEDD authorization is session-specific; it is never saved in job settings.
pub struct PortalSession {
    client: reqwest::blocking::Client,
    token: String,
    role: String,
}

fn authorized_client(token: &str) -> Result<reqwest::blocking::Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {token}").parse()?,
    );
    headers.insert(
        reqwest::header::COOKIE,
        format!("x-auth-token={token}").parse()?,
    );
    Ok(reqwest::blocking::Client::builder()
        .user_agent(net::USER_AGENT)
        .default_headers(headers)
        .connect_timeout(std::time::Duration::from_secs(20))
        .timeout(std::time::Duration::from_secs(120))
        .build()?)
}

impl PortalSession {
    pub fn captcha() -> Result<(String, Vec<u8>)> {
        let client = net::client()
            .get("https://sdportal.cedd.gov.hk/idmos/service/api/captcha")
            .timeout(std::time::Duration::from_secs(60))
            .send()?
            .error_for_status()?;
        let d: Value = client.json()?;
        let code = d["CaptchaCode"].as_str().unwrap_or("");
        let image = d["CaptchaByteData"].as_str().unwrap_or("");
        if code.is_empty() || code.len() > 512 || image.is_empty() {
            bail!("CEDD CAPTCHA 回應格式不合法");
        }
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, image)?;
        Ok((code.into(), bytes))
    }

    pub fn authorize(cookie: &str, role: &str, answer: &str) -> Result<PortalSession> {
        if cookie.is_empty()
            || cookie.len() > 4096
            || !matches!(role, "CON" | "GOV" | "EDU" | "OTH")
        {
            bail!("請先取得新的 CEDD CAPTCHA 並選擇使用者類型");
        }
        if answer.is_empty() || answer.len() > 32 {
            bail!("CAPTCHA 答案格式不合法");
        }
        let client = reqwest::blocking::Client::builder()
            .user_agent(net::USER_AGENT)
            .connect_timeout(std::time::Duration::from_secs(20))
            .timeout(std::time::Duration::from_secs(120))
            .build()?;
        let r = client
            .post(format!(
                "https://sdportal.cedd.gov.hk/idmos/service/api/captcha/validate?orgType={role}"
            ))
            .json(&serde_json::json!({"user": answer, "system": cookie}))
            .send()?;
        let status = r.status();
        let d: Value = r.json().unwrap_or(Value::Null);
        if !status.is_success() {
            bail!(
                "CEDD CAPTCHA 未通過（HTTP {status}）：{}",
                d["Message"].as_str().unwrap_or("請重新取得 CAPTCHA")
            );
        }
        let token = d.as_str().unwrap_or("").to_string();
        if token.is_empty() || token.len() > 8192 {
            bail!("CEDD 沒有發出授權 token：{d}");
        }
        Ok(PortalSession {
            client: authorized_client(&token)?,
            token,
            role: role.into(),
        })
    }

    fn submit(&self, ids: &[u64]) -> Result<String> {
        let r = self
            .client
            .post("https://sdportal.cedd.gov.hk/webapi/submit")
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.token),
            )
            .json(&serde_json::json!({"LutProductTileId": ids, "OrgType": self.role}))
            .send()?;
        let status = r.status();
        let d: Value = r.json().unwrap_or(Value::Null);
        if !status.is_success() {
            bail!(
                "CEDD 批次提交失敗（HTTP {status}）：{}",
                d["Message"].as_str().unwrap_or("請重新授權")
            );
        }
        let order = d["orderId"].as_str().unwrap_or("").to_string();
        if order.is_empty()
            || order.len() > 100
            || !order.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            bail!("CEDD 回傳無效 orderId：{d}");
        }
        Ok(order)
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn from_token(token: &str, role: &str) -> Result<PortalSession> {
        if token.is_empty() || token.len() > 8192 || !matches!(role, "CON" | "GOV" | "EDU" | "OTH")
        {
            bail!("請先在 LiDAR 設定中完成 CEDD CAPTCHA 授權。");
        }
        Ok(PortalSession {
            client: authorized_client(token)?,
            token: token.into(),
            role: role.into(),
        })
    }

    pub fn download_batch(
        &self,
        ids: &[u64],
        tmp: &std::path::Path,
        ctx: &crate::jobs::Ctx,
    ) -> Result<()> {
        let order = self.submit(ids)?;
        ctx.log(&format!("CEDD 批次 {order} 已建立，開始下載合併 ZIP。"));
        let url = format!("https://sdportal.cedd.gov.hk/webapi/download/download-{order}.zip");
        let guard = net::Guards::default().for_url(&url)?;
        net::fetch_zip_with_client(&self.client, &url, tmp, &order, ctx, &guard)
    }
}

/// Download selected sheets in CEDD's large combined archives. `max_gib` defaults
/// to 5 GiB; the official portal's hard order ceiling is 10 GB.
pub fn download_many(
    items: &[net::Item],
    base: &std::path::Path,
    max_gib: u64,
    session: &PortalSession,
    ctx: &crate::jobs::Ctx,
) -> Result<(Vec<(net::Item, Vec<std::path::PathBuf>)>, Vec<net::Skipped>)> {
    let mut cached = Vec::new();
    let mut pending = Vec::new();
    let mut products = std::collections::BTreeMap::new();
    for item in items {
        if let Some(paths) = net::cached_lidar_sheet(&item.sheet, &item.url, base, ctx)? {
            cached.push((item.clone(), paths));
            continue;
        }
        let product = batch_product(item)?;
        products
            .entry(product)
            .or_insert_with(Vec::new)
            .push(item.clone());
        pending.push(item.clone());
    }
    let mut batches: Vec<(HashMap<String, PortalTile>, Vec<net::Item>)> = Vec::new();
    for (product, items) in products {
        let ids = portal_tiles(product)?;
        let mut batch: Vec<net::Item> = Vec::new();
        let mut bytes = 0u64;
        for item in items {
            let tile = ids
                .get(&item.sheet)
                .ok_or_else(|| anyhow!("CEDD 平台缺少 {} 的 GeoTIFF ID", item.sheet))?;
            let next = bytes.saturating_add(tile.bytes);
            if !batch.is_empty() && next > max_gib.saturating_mul(1 << 30) {
                batches.push((ids.clone(), std::mem::take(&mut batch)));
                bytes = 0;
            }
            bytes = bytes.saturating_add(tile.bytes);
            batch.push(item);
        }
        if !batch.is_empty() {
            batches.push((ids, batch));
        }
    }
    ctx.log(&format!(
        "CEDD 合併下載：{} 幅快取、{} 幅待下載、{} 批。",
        cached.len(),
        pending.len(),
        batches.len()
    ));
    let mut ok = cached;
    let mut skipped = Vec::new();
    let dir = base.join(".state").join("cedd-batches");
    std::fs::create_dir_all(&dir)?;
    for (index, (tiles, batch)) in batches.into_iter().enumerate() {
        ctx.check()?;
        let ids: Vec<u64> = batch.iter().map(|item| tiles[&item.sheet].id).collect();
        let tmp = dir.join(format!("batch-{}.partial", index + 1));
        let result = session.download_batch(&ids, &tmp, ctx).and_then(|()| {
            let extracted = net::extract_lidar_batch(&tmp, &batch, &base.join(".state"))?;
            for item in &batch {
                let stage = base
                    .join(".state")
                    .join(&item.sheet)
                    .join("extract.partial");
                let paths = net::import_lidar_sheet(
                    &item.sheet,
                    &item.url,
                    base,
                    &stage,
                    &extracted[&item.sheet],
                    &tmp,
                    ctx,
                )?;
                ok.push((item.clone(), paths));
            }
            Ok(())
        });
        if let Err(e) = result {
            if e.is::<crate::jobs::Stopped>() {
                return Err(e);
            }
            ctx.log(&format!(
                "CEDD 批次 {} 失敗：{e:#}；改用官方逐幅下載。",
                index + 1
            ));
            let (mut fallback, mut fail) = net::download_many(&batch, base, 1, ctx)?;
            ok.append(&mut fallback);
            skipped.append(&mut fail);
        }
        let _ = std::fs::remove_file(&tmp);
        ctx.progress(ok.len() as u64, items.len() as u64);
    }
    Ok((ok, skipped))
}

fn batch_product(item: &net::Item) -> Result<&'static str> {
    if item.url.contains("/2020dtm/") {
        Ok("DTM_2020")
    } else if item.url.contains("/2020dsm/") {
        Ok("DSM_2020")
    } else if item.url.contains("/2010dtm/") {
        Ok("DTM_2010")
    } else if item.url.contains("/2010dsm/") {
        Ok("DSM_2010")
    } else {
        bail!("無法辨認 LiDAR 產品")
    }
}

#[derive(Clone, Debug)]
pub struct LidarRow {
    pub oid: i64,
    pub sheet: String,
    pub url: String,
    pub product: String,
    pub ring_ll: Vec<[f64; 2]>,
    pub footprint: Footprint,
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
        rows.push(LidarRow {
            oid: p["OBJECTID_1"].as_i64().unwrap_or(0),
            sheet,
            url,
            product: product.into(),
            ring_ll,
            footprint,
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
    fn portal_product_ids_match_official_raster_products() {
        assert_eq!(portal_product("DTM_2020").unwrap(), (1, 38));
        assert_eq!(portal_product("DSM_2020").unwrap(), (1, 39));
        assert_eq!(portal_product("DTM_2010").unwrap(), (0, 15));
        assert_eq!(portal_product("DSM_2010").unwrap(), (0, 18));
    }

    #[test]
    fn official_url_patterns_select_the_right_product() {
        for (url, expected) in [
            (
                "https://bulkdata.csdi.gov.hk/cedd/lidar/2020dtm/11NE14D.zip",
                "DTM_2020",
            ),
            (
                "https://bulkdata.csdi.gov.hk/cedd/lidar/2020dsm/11NE14D.zip",
                "DSM_2020",
            ),
            (
                "https://bulkdata.csdi.gov.hk/cedd/lidar/2010dtm/e801n807_DTM.zip",
                "DTM_2010",
            ),
            (
                "https://bulkdata.csdi.gov.hk/cedd/lidar/2010dsm/e801n807_DSM.zip",
                "DSM_2010",
            ),
        ] {
            let item = net::Item {
                id: expected.into(),
                sheet: expected.into(),
                url: url.into(),
                cache: None,
            };
            assert_eq!(batch_product(&item).unwrap(), expected);
        }
    }
}
