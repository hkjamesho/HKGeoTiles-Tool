# HKGeotiles Tool
**[Open the live HKGeotiles server](https://hkgeotiles.app)**

**[Open the live HKGeotiles demo map](https://hkgeotiles.app/demo)**



Browse Hong Kong basemaps, historic survey maps, aerial photography, and urban town
plans in the browser. The demo uses the public HKGeotiles WMTS service.

HKGeotiles Tool turns Hong Kong Lands Department (LandsD) and local GeoTIFF map
sources into web map tiles and MBTiles. It is a standalone Rust application: the
local web interface, command-line tools, GeoTIFF reader, renderer, and MBTiles
support are packaged in one executable, with no GDAL installation required.

The web interface is served on loopback and opened in your browser. Internet
access is only needed for live map catalogs, source downloads, and online
basemaps; local GeoTIFF processing and the offline basemap work without it.

## V5.3.10 installers

V5.3.10 advertises every uploaded GeoJSON collection as an individual WFS
feature type, allowing GIS clients such as RustGIS and QGIS to discover and add
each collection as a separate layer. The combined uploaded-features type remains
available for compatibility.

V5.3.9 exposes uploaded GeoJSON collections in the public service catalogue and
adds copyable WFS capabilities, collection feed, and per-collection links to the
front page.

V5.3.8 adds authenticated GeoJSON publishing and management to WFS. Administrators
can stage a GeoJSON upload with a public collection name, validate and publish it,
rename it without changing its WFS URL, copy or download its GeoJSON endpoint,
and unpublish it to recoverable trash.

V5.3.7 stores processing settings and UI preferences in the persistent Railway
volume database. Refreshes and different browsers load the same source, zoom,
worker, MBTiles, language, theme, basemap, and workspace settings.

V5.3.6 adds authenticated large-file uploads from the web UI. Uploaded MBTiles
are verified and published atomically to `publish`. GZIP and TAR.GZ files are
streamed to `/private/local`, safely decompressed into a same-named folder, and
subject to upload and extraction size limits.

V5.3.5 keeps MBTiles and XYZ in their native PNG, JPEG, or WebP format, but
serves WMTS as PNG for QGIS and RusuGIS compatibility. WebP and JPEG layers are
transcoded on request, with the converted response cached separately.

V5.3.4 fixed the WMTS GoogleMaps tile-row direction. GoogleMaps-compatible tile
rows now preserve the standard XYZ direction, each WMTS layer advertises one
native image format, and capabilities include per-layer bounds and valid tile
matrix limits.

V5.3.3 starts rendering each completed GeoTIFF while the remaining downloads
continue, so tile generation no longer waits for the entire download batch. The
completed high-zoom tiles are staged and resumed by the final build instead of
being rendered twice.

V5.3.2 made XYZ, WMS, and WMTS tile formats explicit for GIS clients. Each
layer advertises and serves its native PNG, JPEG, or WebP format, while requested
formats are transcoded with a format-specific cache entry. Service discovery
rescans the `publish` folder, so deleted MBTiles disappear from capabilities and
stop serving, while newly published files become available without a restart.
This retains V5.3.1's verified publish workflow and MBTiles-bounds preview.

Download the installer for your platform from the [V5.3.10 GitHub release](https://github.com/hkjamesho/HKGeoTiles-Tool/releases/tag/v5.3.10):

- **macOS:** open `HKGeotiles-Tool-v5.3.10-macos-arm64.zip` on Apple Silicon or
  `HKGeotiles-Tool-v5.3.10-macos-x86_64.zip` on Intel, then open the included app.
  If Gatekeeper warns about an unidentified developer, Control-click the app and
  choose **Open**. The app is ad-hoc signed, not Apple-notarized.
- **Windows:** run `HKGeotiles-Tool-v5.3.10-windows-x86_64.msi`. It installs for
  the current user and adds a Start-menu shortcut. Confirm the unsigned-app
  SmartScreen warning only when you trust this release.
- **Linux:** run `HKGeotiles-Tool-v5.3.10-linux-x86_64.AppImage` directly, or
  extract the `HKGeotiles-Tool-v5.3.10-linux-x86_64.tar.gz` archive and run its `hkgeotiles` executable.
  Make the AppImage executable with `chmod +x` if required. No installation is
  needed for either Linux package.

Each application starts the local web interface. Command-line options are also
available by running the executable with `--help`.

V5.1.1 updates the macOS app launcher to explicitly open
`http://127.0.0.1:8765/`. It writes startup output to
`~/Library/Logs/HKGeotiles Tool/launch.log` and displays an error dialog if the
server cannot start. There is no separate desktop window; the interface opens
in your browser.

Local GeoTIFF mode accepts up to **10,000 files** for discovery, map previews,
quality tests, and processing. Files are inspected sequentially without keeping
all TIFF handles open. Merged rendering processes one GeoTIFF at a time while
using tile workers within the current source. Large HTML lists are shortened for
responsiveness, but no files are removed from the job.

The release workflow `.github/workflows/release.yml` builds the macOS, Windows,
and Linux packages natively on their respective GitHub-hosted platforms. Create
and push a version tag such as `v5.3.10` to produce the release artifacts. The
workflow also supports manual dispatch for artifact validation without creating
a release.

## Build and run

Install a current stable Rust toolchain, then build and start the interface:

```sh
cargo build --release
cargo run --release -- serve
```

By default, the server listens on `127.0.0.1:8765` and opens the browser. Use
`--no-browser` to keep it headless, or `--port 9000` to choose another port.
The map's basemap selector includes an offline option. Job settings are stored
in the browser and can be exported to or imported from JSON.

On phones and tablets, use **Form**, **Both**, or **Map** to switch views.
**Both** stacks the form above the map on narrow screens and shows them side
by side on wider screens. The form scrolls independently. Tap **Job status**
to expand the plan and log without leaving the workspace.

The home page is public. In standalone mode, a loopback-only launch without
`HKGEOTILES_ADMIN_PASSWORD` signs the local browser in automatically, so the
packaged desktop application does not require a terminal-only password. Setting
`HKGEOTILES_ADMIN_PASSWORD` enables password login even for a standalone
instance. Public deployments using `PORT` always require the variable; use a
long, unique password and configure it as a secret. Password-based admin
sessions use an HttpOnly, SameSite cookie and expire after 12 hours.

In the **Source** tab, Local GeoTIFF mode accepts an uploaded ZIP as an
alternative to selecting existing paths. The server extracts it into its
managed local-source storage, adds the resulting folder to the source list, and
scans its GeoTIFF files automatically. The uploaded ZIP is removed as soon as
extraction succeeds. After the Local GeoTIFF job successfully completes an
MBTiles output, its temporary extracted source folder is also removed. ZIP paths
are validated and uploads are subject to compressed and extracted size limits.

Registered MBTiles outputs are served through XYZ/TileJSON and a GeoServer-style
WMTS endpoint at `/geoserver/gwc/service/wmts`. The WFS endpoint at
`/geoserver/ows` (or `/wfs`) publishes a `hkgeotiles:tile_layers` feature type
containing the geographic footprints and service metadata for registered tile
outputs. Uploaded GeoJSON collections are served as
`hkgeotiles:uploaded_features`. WMTS and WFS are read-only and public; scan or
upload outputs from the admin tool to register raster and vector services. WFS
`GetFeature` supports GeoJSON.

### Command line

```sh
# Inspect a GeoTIFF (use --hk80 if its HK80 CRS is supplied externally)
hkgeotiles inspect map.tif --hk80

# Preview a job from settings exported by the web UI
hkgeotiles run --config job.json --action preview

# Run the job or create a quality report
hkgeotiles run --config job.json
hkgeotiles run --config job.json --action quality

# Pack an existing z/x/y tile directory into MBTiles
hkgeotiles pack ./tiles ./output --name "Hong Kong maps"

# Serve an MBTiles file as XYZ tiles and TileJSON
hkgeotiles serve-mbtiles ./output/Hong-Kong-maps.mbtiles --port 8766
```

The CLI also supports `--action pack` and `--action refresh`. Use
`hkgeotiles --help` and `hkgeotiles <command> --help` for the installed binary's
complete options.

### CEDD LiDAR DSM / DTM

Choose **Airborne LiDAR · DSM / DTM** in the source selector. The WFS index provides
sheet footprints and official bulk-download URLs; it does not stream raw LiDAR points.
The downloaded ZIP files contain floating-point elevation GeoTIFFs. DSM represents
the surface including buildings and vegetation, while DTM represents the ground.
Elevations use HK80 horizontal coordinates and metres above Hong Kong Principal Datum.
V5.1.2 accepts both iB1000 sheet names and official 1 km grid aliases such as
`E855N831`. Grid selections expand to every matching 2020 sheet rather than
assuming a one-to-one mapping. V5.1.3 also supports planar-separate single-band
Float32 elevation TIFFs, including the 2010 CEDD DTM files.

**Hillshade** produces ordinary raster XYZ/MBTiles. **Terrain-RGB** produces lossless
PNG tiles using Mapbox encoding (`height = -10000 + (R×65536 + G×256 + B) / 10`) for
`raster-dem` clients such as MapLibre. V5.1.4 displays Terrain-RGB output as a
normal 2D raster layer by default, with the same opacity control as other map
layers. V5.1.5 adds **2D / Split / 3D** viewing: a synchronized side-by-side 2D
map and 3D terrain view, with independent pitch, rotation, and height controls.
V5.1.6 preserves the 3D pitch and camera during movement and output refreshes.
JPEG and lossy elevation transcoding are intentionally rejected. Z16–Z19 is a useful
starting range; large areas and high zooms can require substantial download and render
time.

## Features

| Area | HK Geotiles Tool V4.7 capability | Rust implementation |
| --- | --- | --- |
| Sources | DOP1000 imagery and DOP5000 / TDOP orthophotos | Catalog and index driven source plans, years/products, sheet selection, area filters, and per-source limits. DOP1000 click-to-select uses the bundled official CSDI sheet grid; download links stay live |
| Historical maps | OLD600, survey series, and historical GeoTIFF packages | Survey catalogs and editions, historical package selection, cache-aware downloads, and per-series clipping options |
| iB maps | iB1000, iB5000, iB10000, and iB20000 | Index-driven selection and source download/conversion |
| Airborne LiDAR | CEDD DSM/DTM 2010 and 2020 | CSDI WFS footprint selection, bulk ZIP/Float32 GeoTIFF downloads, hillshade tiles, and Mapbox Terrain-RGB PNG tiles with 3D MapLibre preview |
| Local data | Local GeoTIFF files and folders | Recursive local scans, optional HK80 interpretation, naming/layout settings, and map footprints |
| Tile generation | XYZ output, resampling, zoom selection, and MBTiles | Web Mercator rendering, PNG/WebP/JPEG, resampling and sharpening controls, zoom batches, progress/cancellation, MBTiles output, and quality comparisons |
| Spatial controls | Sheet filtering and map-area selection | Click-to-select sheets, drawn WGS84 bounds, test-tile picking, and master cutline GeoJSON |
| Crop and inspect | GeoTIFF inspection and town-map crop workflow | Metadata/footprint inspection, crop-boundary suggestions, editable crop boxes, and tagged cropped GeoTIFF copies |
| Interface | Desktop workflow and output review | Bilingual web UI, interactive MapLibre map, local job browser, settings import/export, output overlays, and MBTiles preview |
| Automation and sharing | GUI processing | Headless JSON-config CLI, MBTiles XYZ/TileJSON server, and quality-report HTML |

### Known differences from V4.7

These features are not included yet or use a simpler equivalent:

- iC1000/iG1000 File Geodatabase vector export.
- The V3.9 sheet-label workflow (`label_source`, year, and font options).
- The per-sheet crop-review editor; use a master cutlines GeoJSON file instead.
- Survey filename identity checks.
- Composite maps use priority-ordered pixel ownership rather than every V4.7
  compositing mode.
- Lower zoom levels in a zoom batch are generated by 2×2 downsampling.
- Each zoom batch is written to its own MBTiles file.
- Crop accepts readable TIFF inputs and converts them to RGBA rather than
  requiring only the original uint8 RGB/RGBA inputs.

## Architecture

- `src/sources.rs` defines the job configuration, source catalogs, plans,
  previews, downloads, and processing orchestration.
- `src/geotiff.rs`, `src/geo.rs`, and `src/render.rs` read TIFF windows, handle
  HK80 / Web Mercator coordinates, and render XYZ tiles.
- `src/mbtiles.rs` creates and reads SQLite MBTiles; `src/net.rs` handles
  catalog and file downloads.
- `src/crop.rs` and `src/quality.rs` implement the crop and comparison tools.
- `src/web.rs` serves the Axum API, embedded UI, and registered output tiles;
  `src/main.rs` provides the CLI.
- `ui/` contains the bilingual HTML/CSS/JavaScript client and vendored MapLibre
  assets. The executable embeds these files at build time.

The web server binds to loopback by default. POST requests require a
per-launch token, and host validation helps prevent DNS-rebinding access. The
separate MBTiles server is read-only; `--lan` opts into listening for LAN
clients.

## Ideas for future development

These are possible extensions, not current dependencies or promises:

- **Martin** ([maplibre/martin](https://github.com/maplibre/martin)) is a useful
  reference for serving tile datasets to mapping clients. The current tool
  already exposes MBTiles through XYZ and TileJSON; vector-tile and richer
  serving options could build on that workflow.
- **PMTiles** ([pmtiles crate](https://crates.io/crates/pmtiles)) could add a
  single-file, range-readable archive alongside MBTiles.
- Coordinate transformation is currently handled with
  [proj4rs](https://github.com/georust/proj4rs). The
  [GeoRust `proj` crate](https://github.com/georust/proj) is another option to
  evaluate when native PROJ availability is acceptable or needed.
- **Cloud Optimized GeoTIFF (COG)** output could provide an interoperable
  raster product in addition to the current tile formats.
- Native mapping interfaces such as
  [galileo](https://crates.io/crates/galileo) or
  [walkers](https://crates.io/crates/walkers) could be evaluated if a browser UI
  is no longer the preferred desktop experience.
- A dedicated tile-grid/addressing crate could replace duplicated XYZ math if
  it proves useful for this project's coordinate and tile conventions.
- **Tauri** could package the existing web UI as a desktop app while retaining
  the Rust processing core.

## Attribution

Map and source data attribution: **Lands Department, HKSAR Government**.
Basemap attribution is shown in the interface when the corresponding basemap
is selected. The Esri topographic option uses Esri World Topo Map.
