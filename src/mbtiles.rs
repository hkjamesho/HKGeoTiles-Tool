//! MBTiles 1.3/1.4 packaging, validation and read access.
use crate::geo;
use crate::jobs::Ctx;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate a user-supplied layer / file name.
pub fn validate_output_name(name: &str) -> Result<String> {
    let n = name.trim();
    if n.is_empty() {
        bail!("輸出名稱不可為空");
    }
    if n.chars()
        .any(|c| "/\\:*?\"<>|".contains(c) || c.is_control())
    {
        bail!("輸出名稱不可包含 / \\ : * ? \" < > | 或控制字元");
    }
    if n.len() > 180 {
        bail!("輸出名稱過長（最多 180 bytes）");
    }
    if n.starts_with('.') || n.ends_with('.') || n.ends_with(' ') {
        bail!("輸出名稱不可以「.」開頭或以「.」/空格結尾");
    }
    let stem = n.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        bail!("輸出名稱是 Windows 保留名稱");
    }
    Ok(n.to_string())
}

/// Strip any trailing `-Z<a>-Z<b>` so the zoom suffix is never doubled.
pub fn base_name(name: &str) -> String {
    let re = regex::Regex::new(r"(-Z\d+-Z\d+)+$").unwrap();
    re.replace(name, "").into_owned()
}

pub fn file_name(name: &str, zmin: u8, zmax: u8) -> String {
    format!("{}-Z{zmin}-Z{zmax}.mbtiles", base_name(name))
}

fn tile_index(name: &str, fmt: &str) -> Option<u32> {
    let (stem, ext) = name.rsplit_once('.')?;
    let jpeg = fmt.eq_ignore_ascii_case("jpg") || fmt.eq_ignore_ascii_case("jpeg");
    let ok = if jpeg {
        ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")
    } else {
        ext.eq_ignore_ascii_case(fmt)
    };
    ok.then(|| stem.parse().ok()).flatten()
}

pub struct PackInfo {
    pub path: PathBuf,
    pub name: String,
    pub tiles: u64,
}

fn replace_file(partial: &Path, final_path: &Path) -> Result<()> {
    let backup = final_path.with_extension("mbtiles.backup");
    let _ = std::fs::remove_file(&backup);
    if final_path.exists() {
        std::fs::rename(final_path, &backup)
            .with_context(|| format!("備份舊 MBTiles：{}", final_path.display()))?;
    }
    if let Err(error) = std::fs::rename(partial, final_path) {
        if backup.exists() {
            let _ = std::fs::rename(&backup, final_path);
        }
        return Err(error).with_context(|| format!("發佈 MBTiles：{}", final_path.display()));
    }
    let _ = std::fs::remove_file(backup);
    Ok(())
}

/// Pack an XYZ directory into `out_dir/{name}-Z{min}-Z{max}.mbtiles` (atomic, integrity-checked).
pub fn pack(
    xyz: &Path,
    out_dir: &Path,
    name: &str,
    extra: &[(String, String)],
    ctx: &Ctx,
) -> Result<PackInfo> {
    let meta: serde_json::Value = serde_json::from_slice(
        &std::fs::read(xyz.join("metadata.json"))
            .context("缺少 XYZ metadata.json，請先完成轉磚")?,
    )?;
    let fmt = meta["format"].as_str().unwrap_or("png").to_string();
    let mut levels: BTreeMap<u8, Vec<(u32, u32, PathBuf)>> = BTreeMap::new();
    for z in std::fs::read_dir(xyz)?.flatten() {
        let Some(zv) = z.file_name().to_str().and_then(|s| s.parse::<u8>().ok()) else {
            continue;
        };
        for c in std::fs::read_dir(z.path())?.flatten() {
            let Some(x) = c.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            for f in std::fs::read_dir(c.path())?.flatten() {
                let fname = f.file_name().to_string_lossy().into_owned();
                if let Some(y) = tile_index(&fname, &fmt) {
                    levels.entry(zv).or_default().push((x, y, f.path()));
                }
            }
        }
    }
    if levels.is_empty() {
        bail!("XYZ 資料夾沒有圖磚：{}", xyz.display());
    }
    let (zmin, zmax) = (
        *levels.keys().next().unwrap(),
        *levels.keys().last().unwrap(),
    );
    let stem = base_name(&validate_output_name(name)?);
    let final_name = format!("{stem}-Z{zmin}-Z{zmax}");
    std::fs::create_dir_all(out_dir)?;
    let out = out_dir.join(format!("{final_name}.mbtiles"));
    let partial = out_dir.join(format!("{final_name}.mbtiles.partial"));
    let _ = std::fs::remove_file(&partial);

    // MBTiles bounds must enclose every available tile. Intersecting per-level
    // extents can clip valid coverage when levels differ or files are sparse.
    let mut bounds: Option<[f64; 4]> = None;
    for (z, tiles) in &levels {
        for (x, y, _) in tiles {
            bounds = Some(geo::union(bounds, &geo::tile_bounds(*z, *x, *y)));
        }
    }
    let b = bounds.unwrap();
    let (w, s) = geo::merc_to_lonlat(b[0], b[1]);
    let (e, n) = geo::merc_to_lonlat(b[2], b[3]);
    let total: usize = levels.values().map(Vec::len).sum();
    ctx.log(&format!("打包 MBTiles：{total} 個圖磚 → {}", out.display()));
    {
        let mut db = Connection::open(&partial)?;
        db.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA page_size=4096;
             CREATE TABLE metadata (name TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB, PRIMARY KEY (zoom_level, tile_column, tile_row));",
        )?;
        let tx = db.transaction()?;
        {
            let mut st = tx.prepare("INSERT INTO tiles VALUES (?1, ?2, ?3, ?4)")?;
            let mut i = 0u64;
            for (z, tiles) in &levels {
                for (x, y, p) in tiles {
                    if i % 1024 == 0 {
                        ctx.check()?;
                        ctx.progress(i, total as u64);
                    }
                    let tms = (1u32 << z) - 1 - y;
                    st.execute(params![z, x, tms, std::fs::read(p)?])?;
                    i += 1;
                }
            }
        }
        let center_z = zmin + (zmax - zmin) / 2;
        let id = hex::encode(&Sha256::digest(final_name.as_bytes())[..8]);
        let mut md: Vec<(String, String)> = vec![
            ("name".into(), final_name.clone()),
            ("hk_geotiles_id".into(), id),
            ("format".into(), fmt.clone()),
            ("type".into(), "baselayer".into()),
            ("version".into(), "1.4".into()),
            (
                "description".into(),
                format!("{final_name} — HK Geotiles Tool"),
            ),
            ("attribution".into(), crate::ATTRIBUTION.into()),
            ("minzoom".into(), zmin.to_string()),
            ("maxzoom".into(), zmax.to_string()),
            ("bounds".into(), format!("{w:.10},{s:.10},{e:.10},{n:.10}")),
            (
                "center".into(),
                format!("{:.10},{:.10},{center_z}", (w + e) / 2.0, (s + n) / 2.0),
            ),
        ];
        for k in ["resampling", "sharpen"] {
            if let Some(v) = meta[k].as_str() {
                md.push((format!("hk_geotiles_{k}"), v.into()));
            }
        }
        md.extend(extra.iter().cloned());
        for (k, v) in md {
            tx.execute(
                "INSERT OR REPLACE INTO metadata VALUES (?1, ?2)",
                params![k, v],
            )?;
        }
        tx.commit()?;
        let ok: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if ok != "ok" {
            bail!("MBTiles 完整性檢查失敗：{ok}");
        }
        db.close().map_err(|(_, e)| e)?;
    }
    replace_file(&partial, &out)?;
    ctx.progress(total as u64, total as u64);
    ctx.log(&format!("MBTiles 完成：{}", out.display()));
    Ok(PackInfo {
        path: out,
        name: final_name,
        tiles: total as u64,
    })
}

/// Read-only MBTiles handle for the preview server.
pub struct Reader {
    conn: parking_lot::Mutex<Connection>,
    path: PathBuf,
    pub metadata: BTreeMap<String, String>,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Reader> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let metadata = {
            let mut st = conn.prepare("SELECT name, value FROM metadata")?;
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<BTreeMap<_, _>, _>>()?
        };
        Ok(Reader {
            conn: parking_lot::Mutex::new(conn),
            path: path.to_path_buf(),
            metadata,
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn tile(&self, z: u8, x: u32, y: u32) -> Result<Option<Vec<u8>>> {
        if z > 30 || y >= (1u32 << z.min(31)) {
            return Ok(None);
        }
        let tms = (1u32 << z) - 1 - y;
        let c = self.conn.lock();
        let mut st = c.prepare_cached(
            "SELECT tile_data FROM tiles WHERE zoom_level=?1 AND tile_column=?2 AND tile_row=?3",
        )?;
        let mut rows = st.query(params![z, x, tms])?;
        Ok(match rows.next()? {
            Some(r) => Some(r.get(0)?),
            None => None,
        })
    }
    pub fn count(&self) -> Result<u64> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM tiles", [], |r| r.get(0))?)
    }
    pub fn format(&self) -> &str {
        self.metadata
            .get("format")
            .map(String::as_str)
            .unwrap_or("png")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(validate_output_name("a/b").is_err());
        assert!(validate_output_name("COM1").is_err());
        assert!(validate_output_name(&"x".repeat(181)).is_err());
        assert_eq!(validate_output_name(" 香港 Map ").unwrap(), "香港 Map");
        assert_eq!(file_name("Map-Z1-Z2", 10, 18), "Map-Z10-Z18.mbtiles");
    }

    #[test]
    fn pack_bounds_cover_sparse_levels() {
        let dir = tempfile::tempdir().unwrap();
        let xyz = dir.path().join("xyz");
        std::fs::create_dir_all(xyz.join("1/0")).unwrap();
        std::fs::create_dir_all(xyz.join("2/3")).unwrap();
        std::fs::write(xyz.join("1/0/0.png"), b"west").unwrap();
        std::fs::write(xyz.join("2/3/0.png"), b"east").unwrap();
        std::fs::write(xyz.join("metadata.json"), br#"{"format":"png"}"#).unwrap();
        let info = pack(&xyz, dir.path(), "Sparse", &[], &Ctx::detached()).unwrap();
        let reader = Reader::open(&info.path).unwrap();
        let bounds: Vec<f64> = reader.metadata["bounds"]
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect();
        let expected = geo::union(Some(geo::tile_bounds(1, 0, 0)), &geo::tile_bounds(2, 3, 0));
        let (west, south) = geo::merc_to_lonlat(expected[0], expected[1]);
        let (east, north) = geo::merc_to_lonlat(expected[2], expected[3]);
        assert!((bounds[0] - west).abs() < 1e-8);
        assert!((bounds[1] - south).abs() < 1e-8);
        assert!((bounds[2] - east).abs() < 1e-8);
        assert!((bounds[3] - north).abs() < 1e-8);
    }

    #[test]
    fn pack_names_have_distinct_ids() {
        let dir = tempfile::tempdir().unwrap();
        let xyz = dir.path().join("xyz");
        std::fs::create_dir_all(xyz.join("10/0")).unwrap();
        std::fs::write(xyz.join("10/0/0.webp"), b"tile").unwrap();
        std::fs::write(xyz.join("metadata.json"), br#"{"format":"webp"}"#).unwrap();

        let mut ids = Vec::new();
        for name in [
            "WebP-dsm2020-cedd",
            "WebP-dtm2020-cedd",
            "WebP-vom2020-cedd",
        ] {
            let info = pack(&xyz, dir.path(), name, &[], &Ctx::detached()).unwrap();
            let reader = Reader::open(&info.path).unwrap();
            ids.push(reader.metadata["hk_geotiles_id"].clone());
        }

        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[0], ids[2]);
        assert_ne!(ids[1], ids[2]);
        assert!(ids.iter().all(|id| id.len() == 16));
    }

    #[test]
    fn pack_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let xyz = dir.path().join("xyz");
        std::fs::create_dir_all(xyz.join("3/6")).unwrap();
        std::fs::write(xyz.join("3/6/3.png"), b"tile").unwrap();
        std::fs::write(xyz.join("metadata.json"), br#"{"format":"png"}"#).unwrap();
        let info = pack(&xyz, dir.path(), "Map-Z0-Z1", &[], &Ctx::detached()).unwrap();
        assert_eq!(info.name, "Map-Z3-Z3");
        let r = Reader::open(&info.path).unwrap();
        assert_eq!(r.tile(3, 6, 3).unwrap().as_deref(), Some(&b"tile"[..]));
        assert_eq!(r.metadata["minzoom"], "3");
        assert_eq!(r.count().unwrap(), 1);
        drop(r);

        std::fs::write(xyz.join("3/6/3.png"), b"updated").unwrap();
        let repacked = pack(&xyz, dir.path(), "Map", &[], &Ctx::detached()).unwrap();
        let r = Reader::open(&repacked.path).unwrap();
        assert_eq!(r.tile(3, 6, 3).unwrap().as_deref(), Some(&b"updated"[..]));
    }
}
