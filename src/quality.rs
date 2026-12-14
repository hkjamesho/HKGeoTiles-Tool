//! Single-tile quality test: one XYZ footprint across 6 resampling × 2 sharpen presets.
//! Read-only (local/cache inputs); never downloads or touches production tiles.

use crate::geo::{self, Bounds};
use crate::jobs::Ctx;
use crate::render::{self, Resampling};
use crate::sources::{self, Config};
use anyhow::{Result, bail};
use serde_json::json;
use std::path::PathBuf;

const SHARPEN: [&str; 2] = ["off", "light"];

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Pick the tile: explicit X/Y, or the centre of the first source (avoids gaps in a union centre).
pub fn pick_tile(z: u8, x: Option<u32>, y: Option<u32>, first: &Bounds) -> Result<(u32, u32)> {
    if z > 22 {
        bail!("測試 Zoom 必須為 0–22。");
    }
    let n = 1u64 << z;
    match (x, y) {
        (Some(x), Some(y)) if (x as u64) < n && (y as u64) < n => Ok((x, y)),
        (Some(_), Some(_)) => bail!("X／Y 超出此 Zoom 的圖磚範圍。"),
        (None, None) => {
            let span = 2.0 * geo::HALF / n as f64;
            let cx = ((first[0] + first[2]) / 2.0 + geo::HALF) / span;
            let cy = (geo::HALF - (first[1] + first[3]) / 2.0) / span;
            Ok((
                cx.floor().clamp(0.0, n as f64 - 1.0) as u32,
                cy.floor().clamp(0.0, n as f64 - 1.0) as u32,
            ))
        }
        _ => bail!("X、Y 必須同時填寫，或同時留空。"),
    }
}

pub fn run(c: &Config, ctx: &Ctx) -> Result<String> {
    let work = c.work_dir();
    let _lock = sources::WorkLock::acquire(&work)?;
    let (srcs, label) = sources::quality_sources(c)?;
    let bounds: Vec<Bounds> = srcs
        .iter()
        .map(|s| s.merc_bounds())
        .collect::<Result<_>>()?;
    let z = c.test_z;
    let (x, y) = pick_tile(z, c.test_x, c.test_y, &bounds[0])?;
    let tb = geo::tile_bounds(z, x, y);
    let eps = (tb[2] - tb[0]) / 256.0 * 1e-7;
    let hits: Vec<_> = srcs
        .iter()
        .zip(&bounds)
        .filter(|(_, b)| {
            b[0] < tb[2] - eps && b[2] > tb[0] + eps && b[1] < tb[3] - eps && b[3] > tb[1] + eps
        })
        .map(|(s, _)| s.clone())
        .collect();
    if hits.is_empty() {
        bail!("指定圖磚不在所選圖源範圍內。請更換 X／Y，或將兩者留空自動選取首幅中心。");
    }
    let job = format!(
        "{}-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let parent = work.join("QualityTests");
    let stage = parent.join(format!(".{job}.partial"));
    let folder = parent.join(&job);
    std::fs::create_dir_all(&stage)?;
    ctx.log(&format!(
        "單磚測試 XYZ {z}/{x}/{y}：{}/{} 個圖源相交；生成 12 種品質，不下載、不修改正式輸出。",
        hits.len(),
        srcs.len()
    ));
    let res: Result<()> = (|| {
        let total = (Resampling::ALL.len() * SHARPEN.len()) as u64;
        let mut done = 0;
        for mode in Resampling::ALL {
            for sharp in SHARPEN {
                ctx.check()?;
                let img = render::render_tile(&hits, z, x, y, mode, sharp == "light")?
                    .unwrap_or_else(|| image::RgbaImage::new(256, 256));
                let name = format!("{}-{sharp}", mode.as_str());
                img.save(stage.join(format!("{name}.png")))?;
                done += 1;
                ctx.progress(done, total);
                ctx.log(&format!("品質樣本完成：{name}"));
            }
        }
        let manifest = json!({
            "app": format!("HK Geotiles Tool {}", env!("CARGO_PKG_VERSION")),
            "tile": [z, x, y], "scheme": "xyz", "crs": "EPSG:3857", "tileSize": 256,
            "sourceLabel": label, "sourceCount": srcs.len(), "intersectingCount": hits.len(),
            "sourceNames": srcs.iter().map(|s| s.tiff.path.file_name().unwrap().to_string_lossy().to_string()).collect::<Vec<_>>(),
            "presets": Resampling::ALL.iter().flat_map(|m| SHARPEN.iter().map(move |s| json!({"resampling": m.as_str(), "sharpen": s, "png": format!("{}-{s}.png", m.as_str())}))).collect::<Vec<_>>(),
            "productionUnchanged": true, "downloads": false, "hk80": c.hk80,
        });
        std::fs::write(
            stage.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        std::fs::write(
            stage.join("report.html"),
            report(z, x, y, &label, srcs.len(), hits.len()),
        )?;
        ctx.check()?;
        std::fs::rename(&stage, &folder)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    Ok(format!(
        "品質測試完成：{}",
        folder.join("report.html").display()
    ))
}

pub fn report_dir(c: &Config, job: &str) -> Option<PathBuf> {
    let ok = job.len() < 64
        && job
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');
    ok.then(|| c.work_dir().join("QualityTests").join(job))
        .filter(|p| p.is_dir())
}

fn report(z: u8, x: u32, y: u32, label: &str, count: usize, hits: usize) -> String {
    let mut groups = String::new();
    for m in Resampling::ALL {
        let mut cards = String::new();
        for s in SHARPEN {
            let lab = format!(
                "{} / {}",
                m.as_str(),
                if s == "light" {
                    "輕度銳化 Light sharpen"
                } else {
                    "不銳化 No sharpen"
                }
            );
            cards += &format!(
                r#"<article><h3>{l}</h3><img src="{m}-{s}.png" width="256" height="256" alt="{l}"><button data-mode="{m}" data-sharp="{s}">套用 Apply</button></article>"#,
                l = esc(&lab),
                m = m.as_str()
            );
        }
        groups += &format!(
            r#"<section><h2>{}</h2><div class="pair">{cards}</div></section>"#,
            m.as_str()
        );
    }
    format!(
        r#"<!doctype html><html lang="zh-Hant"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>HKGeotiles Tool · 品質測試</title><style>
:root{{color-scheme:light dark;--bg:#fff;--surface:#f6f7f9;--text:#1d2228;--muted:#5d6670;--border:#d5d9de;--accent:#0b6bcb}}*{{box-sizing:border-box}}body{{margin:0;background:var(--bg);color:var(--text);font:15px/1.6 system-ui,-apple-system,"Segoe UI",sans-serif}}main{{max-width:1240px;margin:auto;padding:32px 24px}}h1{{font-size:28px;margin:8px 0 16px}}h2{{font-size:20px;margin:0 0 12px;text-transform:capitalize}}h3{{font-size:14px;margin:0 0 8px}}.eyebrow{{color:var(--accent);font-size:13px;font-weight:650;letter-spacing:1px}}.help{{color:var(--muted);font-size:14px}}.grid{{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,560px),1fr));gap:20px;margin-top:20px}}section{{border:1px solid var(--border);border-radius:12px;padding:18px}}.pair{{display:flex;gap:16px;flex-wrap:wrap}}article{{width:256px}}img{{display:block;image-rendering:pixelated;background:repeating-conic-gradient(#fff 0% 25%,#ddd 0% 50%) 50%/16px 16px}}button{{font:inherit;min-height:40px;padding:6px 14px;border:1px solid var(--accent);border-radius:8px;background:var(--bg);color:var(--accent);margin-top:10px;cursor:pointer}}.notice{{padding:14px;background:var(--surface);border-radius:8px}}@media(prefers-color-scheme:dark){{:root{{--bg:#15181c;--surface:#1e2228;--text:#eef1f4;--muted:#a9b1ba;--border:#3a414a;--accent:#7db7f0}}}}
</style><main><div class="eyebrow">HKGEOTILES TOOL · QUALITY TEST</div><h1>同一圖磚，十二種品質設定 · One tile, twelve presets</h1><p>{label}</p><p class="notice">XYZ {z} / {x} / {y} · 256 × 256 PNG · EPSG:3857<br>6 種重採樣 × 2 種銳化；沒有下載、沒有重建正式圖層。</p><p class="help">已檢查 {count} 個圖源，{hits} 個與此圖磚相交。透明區以棋盤格顯示。「套用」只修改主畫面選項。</p><p id="applied" role="status"></p><div class="grid">{groups}</div></main><script>document.querySelectorAll('button[data-mode]').forEach(b=>b.addEventListener('click',()=>{{const t=document.getElementById('applied');try{{window.opener.applyQuality(b.dataset.mode,b.dataset.sharp);t.textContent='已套用 Applied: '+b.dataset.mode+' / '+b.dataset.sharp;window.opener.focus()}}catch(e){{t.textContent='請回主畫面選擇 Select in main window: '+b.dataset.mode+' / '+b.dataset.sharp}}}}));</script></html>"#,
        label = esc(label)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_centre_tile() {
        let (x0, y0) = geo::lonlat_to_merc(114.15, 22.28);
        assert_eq!(
            pick_tile(12, None, None, &[x0, y0, x0, y0]).unwrap(),
            (3346, 1787)
        );
        assert!(pick_tile(12, Some(1), None, &[0.0; 4]).is_err());
        assert!(pick_tile(2, Some(4), Some(0), &[0.0; 4]).is_err());
    }
}
