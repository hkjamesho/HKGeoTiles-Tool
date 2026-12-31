//! HKGeotiles Tool — standalone Rust rebuild of HK Geotiles Tool V4.7.
//! Converts Hong Kong Lands Department GeoTIFF maps (and local GeoTIFFs) into XYZ tiles / MBTiles.

pub const ATTRIBUTION: &str = "Lands Department, HKSAR Government";

mod blocker;
mod crop;
mod geo;
mod geotiff;
mod jobs;
mod lidar;
mod mbtiles;
mod net;
mod quality;
mod render;
mod sources;
mod web;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "hkgeotiles",
    version,
    about = "HKGeotiles Tool — Hong Kong GeoTIFF → XYZ / MBTiles (standalone)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the local web interface (default).
    Serve {
        #[arg(long, default_value_t = 8765)]
        port: u16,
        #[arg(long)]
        no_browser: bool,
    },
    /// Run a job headless from a JSON config (same keys as the UI's "Export settings").
    Run {
        #[arg(long)]
        config: PathBuf,
        /// run | pack | quality | refresh | preview
        #[arg(long, default_value = "run")]
        action: String,
        /// Override the config's tile worker count for this run.
        #[arg(long)]
        tile_workers: Option<usize>,
    },
    /// Pack an existing XYZ folder into MBTiles.
    Pack {
        xyz: PathBuf,
        out_dir: PathBuf,
        #[arg(long, default_value = "Map")]
        name: String,
    },
    /// Show size, CRS and bounds of a GeoTIFF.
    Inspect {
        tif: PathBuf,
        /// Treat a TIFF without CRS (e.g. .tfw only) as HK80 Grid (EPSG:2326).
        #[arg(long)]
        hk80: bool,
    },
    /// Serve one MBTiles file as XYZ tiles + TileJSON (for QGIS, mobile apps …).
    ServeMbtiles {
        file: PathBuf,
        #[arg(long, default_value_t = 8766)]
        port: u16,
        /// Listen on all interfaces (read-only tile routes only).
        #[arg(long)]
        lan: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd.unwrap_or(Cmd::Serve {
        port: 8765,
        no_browser: false,
    }) {
        Cmd::Serve { port, no_browser } => {
            let public = std::env::var_os("PORT").is_some();
            let port = std::env::var("PORT")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(port);
            web::serve(
                if public { "0.0.0.0" } else { "127.0.0.1" },
                port,
                !no_browser && !public,
                public,
            )
        }
        Cmd::Run {
            config,
            action,
            tile_workers,
        } => {
            let mut c: sources::Config = serde_json::from_slice(&std::fs::read(&config)?)?;
            if let Some(workers) = tile_workers {
                c.tile_workers = workers;
            }
            let ctx = jobs::Ctx::detached();
            let msg = match action.as_str() {
                "run" => sources::run(&c, &ctx)?,
                "pack" => sources::pack_existing(&c, &ctx)?,
                "quality" => quality::run(&c, &ctx)?,
                "refresh" => sources::refresh_index(&c, &ctx)?,
                "preview" => {
                    let mut p = sources::preview(&c)?;
                    p.as_object_mut().map(|o| o.remove("footprints"));
                    serde_json::to_string_pretty(&p)?
                }
                a => anyhow::bail!("unknown action {a}"),
            };
            println!("{msg}");
            Ok(())
        }
        Cmd::Pack { xyz, out_dir, name } => {
            let info = mbtiles::pack(&xyz, &out_dir, &name, &[], &jobs::Ctx::detached())?;
            println!("{} ({} tiles)", info.path.display(), info.tiles);
            Ok(())
        }
        Cmd::Inspect { tif, hk80 } => {
            let t = geotiff::GeoTiff::open(&tif, hk80)?;
            let b = t.bounds();
            println!(
                "{}\n  size     {} × {}\n  CRS      EPSG:{}\n  pixel    {:.4}\n  bounds   {:.3}, {:.3}, {:.3}, {:.3}",
                tif.display(),
                t.width,
                t.height,
                t.crs.epsg(),
                t.pixel_size(),
                b[0],
                b[1],
                b[2],
                b[3]
            );
            if let Ok(m) = t.merc_bounds() {
                let (w, s) = geo::merc_to_lonlat(m[0], m[1]);
                let (e, n) = geo::merc_to_lonlat(m[2], m[3]);
                println!("  lon/lat  {w:.6}, {s:.6}, {e:.6}, {n:.6}");
            }
            for (k, v) in &t.metadata {
                println!("  {k} = {v}");
            }
            Ok(())
        }
        Cmd::ServeMbtiles { file, port, lan } => web::serve_mbtiles(&file, port, lan),
    }
}
