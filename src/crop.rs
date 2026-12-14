//! Town-map outside-margin crop (V4.7 parity): a new GeoTIFF working copy, never edits the source.

use crate::geotiff::{self, GeoTiff};
use crate::jobs::Ctx;
use anyhow::{Result, bail};
use base64::Engine;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const THUMB: u32 = 1600;

fn inspect(path: &str, hk80: bool) -> Result<(PathBuf, GeoTiff)> {
    let p = crate::sources::expand(path);
    let ext = p
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !p.is_file() || !(ext == "tif" || ext == "tiff") {
        bail!("請選取現有 GeoTIFF。");
    }
    let p = p.canonicalize()?;
    let t = GeoTiff::open(&p, hk80)?;
    Ok((p, t))
}

/// Size + mtime of the TIFF and its sidecars, so edits between preview and crop are detected.
pub fn fingerprint(path: &Path) -> Result<String> {
    let mut parts = vec![];
    for ext in ["", "tfw", "wld", "prj", "aux.xml"] {
        let p = if ext.is_empty() {
            path.to_path_buf()
        } else if ext == "aux.xml" {
            PathBuf::from(format!("{}.aux.xml", path.display()))
        } else {
            path.with_extension(ext)
        };
        if let Ok(m) = std::fs::metadata(&p) {
            parts.push(format!(
                "{}|{}|{:?}",
                p.display(),
                m.len(),
                m.modified().ok()
            ));
        }
    }
    Ok(hex::encode(Sha256::digest(parts.join("\n").as_bytes())))
}

struct Thumb {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

fn thumb(t: &GeoTiff) -> Result<Thumb> {
    let step = (t.width.max(t.height) as f64 / THUMB as f64)
        .ceil()
        .max(1.0) as usize;
    let w = (t.width as usize).div_ceil(step);
    let h = (t.height as usize).div_ceil(step);
    let rgba = t.read_window(0, 0, w * step, h * step, step)?;
    Ok(Thumb { w, h, rgba })
}

/// Downsampled preview PNG (data URL) with the fingerprint used to guard the later crop.
pub fn preview(path: &str, hk80: bool) -> Result<Value> {
    let (p, t) = inspect(path, hk80)?;
    let before = fingerprint(&p)?;
    let th = thumb(&t)?;
    if fingerprint(&p)? != before {
        bail!("預覽期間原圖已變更，請重試。");
    }
    let img = image::RgbaImage::from_raw(th.w as u32, th.h as u32, th.rgba).unwrap();
    let mut png = vec![];
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    Ok(json!({
        "path": p.display().to_string(),
        "width": t.width, "height": t.height,
        "fingerprint": before,
        "crs": format!("EPSG:{}", t.crs.epsg()),
        "preview": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)),
    }))
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Suggestion {
    pub box_: Option<[u32; 4]>,
    pub reason: String,
}

/// Leading run index where a near-white edge (ink < 1%) gives way to ≥4 inked rows (> 10%).
fn white_edge(profile: &[f64]) -> Option<usize> {
    let limit = ((profile.len() as f64 * 0.05) as usize).min(80);
    if limit < 8 || profile[..4].iter().any(|&v| v >= 0.01) {
        return None;
    }
    (4..limit - 4).find(|&i| {
        profile[i..i + 4].iter().all(|&v| v > 0.10)
            && profile[..i].iter().filter(|&&v| v < 0.01).count() as f64 / i as f64 > 0.90
    })
}

/// Conservative proposal for the white border + bottom colour strip layout. Never writes.
pub fn suggest_rgba(rgba: &[u8], sw: usize, sh: usize, w: u32, h: u32) -> Suggestion {
    let none = |r: &str| Suggestion {
        box_: None,
        reason: r.into(),
    };
    if sw < 400 || sh < 300 {
        return none("圖片太小，不能可靠分析；請手動檢查。");
    }
    if rgba.chunks_exact(4).any(|p| p[3] != 255) {
        return none("含透明像素；未自動判斷邊界，請手動檢查。");
    }
    let px = |x: usize, y: usize| {
        let i = (y * sw + x) * 4;
        [rgba[i] as i32, rgba[i + 1] as i32, rgba[i + 2] as i32]
    };
    let ink = |p: [i32; 3]| p.iter().any(|&c| c < 240);
    let sat = |p: [i32; 3]| {
        let (mx, mn) = (*p.iter().max().unwrap(), *p.iter().min().unwrap());
        mx - mn > 90 && mn < 160
    };
    let (mut row_ink, mut row_sat, mut col_ink) = (vec![0f64; sh], vec![0f64; sh], vec![0f64; sw]);
    for y in 0..sh {
        for x in 0..sw {
            let p = px(x, y);
            if ink(p) {
                row_ink[y] += 1.0;
                col_ink[x] += 1.0;
            }
            if sat(p) {
                row_sat[y] += 1.0;
            }
        }
    }
    row_ink.iter_mut().for_each(|v| *v /= sw as f64);
    row_sat.iter_mut().for_each(|v| *v /= sw as f64);
    col_ink.iter_mut().for_each(|v| *v /= sh as f64);
    let top = white_edge(&row_ink);
    let left = white_edge(&col_ink);
    let right = white_edge(&col_ink.iter().rev().copied().collect::<Vec<_>>());
    let si: Vec<f64> = row_sat.iter().rev().copied().collect();
    let bi: Vec<f64> = row_ink.iter().rev().copied().collect();
    let lim = ((sh as f64 * 0.05) as usize).min(80);
    let mut stripe = None;
    if bi[..4].iter().all(|&v| v < 0.01) {
        for i in 4..lim.saturating_sub(4).max(4) {
            if si[i..i + 4].iter().all(|&v| v > 0.35)
                && bi[..i].iter().filter(|&&v| v < 0.01).count() as f64 / i as f64 > 0.90
            {
                let mut j = i;
                while j < lim && si[j] > 0.35 {
                    j += 1;
                }
                let y = sh - 1 - (i + j - 1) / 2;
                let transitions = (1..sw)
                    .filter(|&x| {
                        px(x, y)
                            .iter()
                            .zip(px(x - 1, y))
                            .map(|(a, b)| (a - b).abs())
                            .max()
                            .unwrap()
                            > 80
                    })
                    .count();
                if j - i >= 4 && transitions >= 20 && j < lim && si[j] < 0.20 {
                    stripe = Some(j);
                }
                break;
            }
        }
    }
    let (Some(top), Some(left), Some(right), Some(stripe)) = (top, left, right, stripe) else {
        return none("未辨識到相符的白邊及底部色條；可能已裁邊或版面不同。請手動檢查，範圍不變。");
    };
    let (fx, fy) = (w as f64 / sw as f64, h as f64 / sh as f64);
    let l = ((left as f64 - 1.0) * fx).floor().max(0.0) as u32;
    let t = ((top as f64 - 1.0) * fy).floor().max(0.0) as u32;
    let r = (((sw - right + 1) as f64 * fx).ceil() as u32).min(w);
    let b = (((sh - stripe) as f64 * fy).floor() as u32).max(t + 1);
    if parse_box(&[l, t, r, b], w, h).is_err() {
        return none("建議範圍無效；請手動檢查。");
    }
    Suggestion {
        box_: Some([l, t, r, b]),
        reason:
            "依縮圖偵測白邊及底部色條；不是官方圖框。請以原圖逐邊核對，確保圖例、備註及地圖均保留。"
                .into(),
    }
}

pub fn suggest(path: &str, expected: &str, hk80: bool) -> Result<Value> {
    let (p, t) = inspect(path, hk80)?;
    let before = fingerprint(&p)?;
    if expected.is_empty() || before != expected {
        bail!("原圖自預覽後已變更，請重新預覽。");
    }
    let th = thumb(&t)?;
    if fingerprint(&p)? != before {
        bail!("分析期間原圖已變更，請重新預覽。");
    }
    let s = suggest_rgba(&th.rgba, th.w, th.h, t.width, t.height);
    Ok(json!({"box": s.box_, "reason": s.reason}))
}

pub fn parse_box(b: &[u32], w: u32, h: u32) -> Result<(u32, u32, u32, u32)> {
    let [l, t, r, bt] = b else {
        bail!("裁切範圍須為四個整數像素：左、上、右、下。")
    };
    if !(*l < *r && *r <= w && *t < *bt && *bt <= h) {
        bail!("裁切範圍超出圖片或沒有面積；請重新預覽。");
    }
    Ok((*l, *t, *r, *bt))
}

/// Crop `box_` (left, top, right-exclusive, bottom-exclusive) into `{work}/TownCropV47/`.
pub fn run(
    source: &str,
    box_: &[u32],
    expected: &str,
    urban_id: &str,
    hk80: bool,
    work: &Path,
    ctx: &Ctx,
) -> Result<String> {
    let (p, t) = inspect(source, hk80)?;
    let (l, tp, r, b) = parse_box(box_, t.width, t.height)?;
    if expected.is_empty() || fingerprint(&p)? != expected {
        bail!("原圖自預覽後已變更，請重新預覽。");
    }
    if !urban_id.is_empty() {
        crate::sources::urban_town_prefix(urban_id)?;
    }
    let folder = work.join("TownCropV47");
    std::fs::create_dir_all(&folder)?;
    let stem = p.file_stem().unwrap().to_string_lossy();
    let dest = folder.join(format!(
        "{stem}-cropped-{}.tif",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    ctx.log("只裁外圍矩形，保留框內所有地圖、圖例與備註；原圖不改寫。");
    ctx.check()?;
    let rgba = t.read_window(l as i64, tp as i64, (r - l) as usize, (b - tp) as usize, 1)?;
    ctx.check()?;
    let (x0, y0) = t.pixel_to_world(l as f64, tp as f64);
    let mut gt = t.gt;
    gt[0] = x0;
    gt[3] = y0;
    let mut meta: Vec<(String, String)> = t
        .metadata
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    meta.retain(|(k, _)| !k.starts_with("HKGEOTILES_"));
    meta.push((
        "HKGEOTILES_CROP".into(),
        "manual outside-margin crop; verify visually".into(),
    ));
    meta.push(("HKGEOTILES_CROP_PIXELS".into(), format!("{l},{tp},{r},{b}")));
    if !urban_id.is_empty() {
        meta.push(("HKGEOTILES_URBANTOWN_ID".into(), urban_id.into()));
        meta.push((
            "HKGEOTILES_ORIGINAL_NAME".into(),
            p.file_name().unwrap().to_string_lossy().into(),
        ));
    }
    geotiff::write_rgba(
        &dest,
        r - l,
        b - tp,
        &rgba,
        &gt,
        &t.raw_geo_tags().unwrap_or_default(),
        t.crs,
        &meta,
    )?;
    if fingerprint(&p)? != expected {
        let _ = std::fs::remove_file(&dest);
        bail!("來源圖或 sidecar 已變更；不發佈裁切副本。");
    }
    Ok(format!(
        "裁邊工作副本完成：{}。請切換本機 GeoTIFF 圖源，選取此副本轉磚，並檢查位置及接縫。",
        dest.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_hk80_fallback_for_world_file_rasters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unreferenced.tif");
        let mut encoder =
            tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap()).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::RGB8>(8, 8)
            .unwrap()
            .write_data(&vec![128; 8 * 8 * 3])
            .unwrap();
        std::fs::write(
            path.with_extension("tfw"),
            "1\n0\n0\n-1\n830000.5\n820000.5\n",
        )
        .unwrap();

        assert!(preview(path.to_str().unwrap(), false).is_err());
        let result = preview(path.to_str().unwrap(), true).unwrap();
        assert_eq!(result["crs"], "EPSG:2326");
    }

    #[test]
    fn suggests_border_and_strip() {
        let (sw, sh) = (800usize, 600usize);
        let mut img = vec![255u8; sw * sh * 4];
        let colors = [[255u8, 0, 0], [0, 160, 0], [0, 0, 255], [255, 200, 0]];
        for y in 0..sh {
            for x in 0..sw {
                let i = (y * sw + x) * 4;
                // Map body with grey ink between a 10px white margin and a 10px coloured strip at the bottom.
                if (10..sw - 10).contains(&x) && (10..sh - 25).contains(&y) {
                    img[i..i + 3].copy_from_slice(&[120, 120, 120]);
                } else if (sh - 18..sh - 10).contains(&y) && (10..sw - 10).contains(&x) {
                    img[i..i + 3].copy_from_slice(&colors[(x / 10) % 4]);
                }
            }
        }
        let s = suggest_rgba(&img, sw, sh, 8000, 6000);
        let b = s.box_.expect(&s.reason);
        assert_eq!(b, [90, 90, 7910, 5820]);
        img[3] = 0;
        assert!(suggest_rgba(&img, sw, sh, 8000, 6000).box_.is_none());
    }
}
