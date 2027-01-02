/* HKGeotiles Tool — web UI (no framework; MapLibre GL for the map). */
'use strict';

const $ = (s, el = document) => el.querySelector(s);
const $$ = (s, el = document) => [...el.querySelectorAll(s)];
const STORE = 'hkgeotiles.config.v5';
const compactWorkspace = matchMedia('(max-width: 1024px)');

const S = {
  token: '', defaults: {}, cfg: {}, deploymentMode: 'standalone', uploadRoot: '', lang: localStorage.getItem('hkgeotiles.lang') || 'zh',
  catalogs: null, map: null, map3d: null, mode: null, overlay: null, lastSeq: -1, lastState: '', crop: null, indexReq: 0,
  rotating3d: false, rotationFrame: 0, rotationTime: 0, viewMode: '2d', syncingMap: false, map3dReady: false,
  overlayRefreshPending: false, scannedMbtiles: [], wfsCollections: [], customGeojsonLayers: [],
  wfsPendingFile: null,
};

const CUSTOM_GEOJSON_DB = 'hkgeotiles.custom-layers';
const CUSTOM_GEOJSON_STORE = 'geojson';
let customGeojsonDb = null;

async function openCustomGeojsonDb() {
  if (customGeojsonDb) return customGeojsonDb;
  customGeojsonDb = new Promise((resolve, reject) => {
    const request = indexedDB.open(CUSTOM_GEOJSON_DB, 1);
    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains(CUSTOM_GEOJSON_STORE)) db.createObjectStore(CUSTOM_GEOJSON_STORE, { keyPath: 'id' });
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(new Error('IndexedDB is unavailable'));
  });
  return customGeojsonDb;
}

async function customGeojsonTransaction(mode, operation) {
  const db = await openCustomGeojsonDb();
  return new Promise((resolve, reject) => {
    const transaction = db.transaction(CUSTOM_GEOJSON_STORE, mode);
    const request = operation(transaction.objectStore(CUSTOM_GEOJSON_STORE));
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error || new Error('GeoJSON storage failed'));
  });
}

const readCustomGeojsonLayers = () => customGeojsonTransaction('readonly', store => store.getAll());
const putCustomGeojsonLayer = layer => customGeojsonTransaction('readwrite', store => store.put(layer));
const deleteCustomGeojsonLayer = id => customGeojsonTransaction('readwrite', store => store.delete(id));

// ---------------------------------------------------------------- i18n
const t = (zh, en) => (S.lang === 'en' ? en : zh);
function applyLang() {
  document.documentElement.lang = S.lang === 'en' ? 'en' : 'zh-Hant';
  const pick = v => { const [zh, en] = v.split('|'); return S.lang === 'en' ? (en ?? zh) : zh; };
  $$('[data-t]').forEach(el => { el.textContent = pick(el.dataset.t); });
  $$('[data-tl]').forEach(el => { el.label = pick(el.dataset.tl); });
  $$('[data-tp]').forEach(el => { el.placeholder = pick(el.dataset.tp); });
  $('#lang').textContent = S.lang === 'en' ? '中' : 'EN';
  if (S.catalogs) { renderHistorical(); renderSurveyYears(); renderTownEditions(); }
  if ($('#wfs-panel')) {
    renderWfsPanel(S.wfsCollections, S.scannedMbtiles, S.unpublishedAssets || []);
    renderCustomGeojsonLayers();
  }
  if ($('.pane[data-pane="security"]')?.classList.contains('active')) guard(loadSecurity)();
  updateZoomHint();
  if (S.map) setBasemap();
}

// ---------------------------------------------------------------- API
async function api(path, body) {
  const authHeaders = S.token
    ? { 'x-app-token': S.token, 'authorization': `Bearer ${S.token}` }
    : {};
  const opt = body === undefined
    ? { credentials: 'include', cache: 'no-store', headers: authHeaders }
    : { method: 'POST', credentials: 'include', cache: 'no-store', headers: { 'content-type': 'application/json', ...authHeaders }, body: JSON.stringify(body) };
  const r = await fetch(path, opt);
  const j = await r.json().catch(() => ({ error: r.statusText }));
  if (!r.ok || j.error) throw new Error(j.error || r.statusText);
  return j;
}

let toastTimer;
let settingsTimer;
function uiSettings() {
  return {
    lang: S.lang,
    theme: document.documentElement.dataset.theme || 'light',
    basemap: $('#basemap')?.value || 'landsd',
    workspace: $('.layout')?.dataset.workspace || 'split',
  };
}
function persistSettings(keepalive = false) {
  if (!Object.keys(S.cfg).length) return;
  const headers = { 'content-type': 'application/json' };
  if (S.token) headers['x-app-token'] = S.token;
  fetch('/api/settings', {
    method: 'POST', credentials: 'include', cache: 'no-store', keepalive,
    headers,
    body: JSON.stringify({ config: S.cfg, ui: uiSettings() }),
  }).then(response => {
    if (!response.ok) console.warn('Could not save shared settings', response.status);
  }).catch(error => console.warn('Could not save shared settings', error));
}
function scheduleSettingsSave() {
  clearTimeout(settingsTimer);
  settingsTimer = setTimeout(() => persistSettings(), 150);
}
function toast(msg, error = false) {
  const el = $('#toast');
  el.textContent = msg; el.className = 'toast' + (error ? ' error' : ''); el.hidden = false;
  clearTimeout(toastTimer); toastTimer = setTimeout(() => { el.hidden = true; }, error ? 7000 : 3500);
}
const guard = fn => async (...a) => { try { await fn(...a); } catch (e) { toast(e.message, true); } };

// ---------------------------------------------------------------- config <-> form
function save() {
  localStorage.setItem(STORE, JSON.stringify(S.cfg));
  scheduleSettingsSave();
}

function readField(el) {
  const k = el.dataset.k;
  if (el.type === 'checkbox' && el.hasAttribute('value')) return $$(`input[type=checkbox][data-k="${k}"]`).filter(x => x.checked).map(x => x.value);
  if (el.type === 'checkbox') return el.checked;
  if (el.hasAttribute('data-lines')) return el.value.split('\n').map(s => s.trim()).filter(Boolean);
  if (el.type === 'number') {
    if (el.value === '') return el.hasAttribute('data-null') ? null : S.defaults[k];
    return Number(el.value);
  }
  if (el.hasAttribute('data-num')) return Number(el.value);
  if (el.hasAttribute('data-bbox')) return el.value.trim() || null;
  return el.value;
}

function writeAll() {
  $$('[data-k]').forEach(el => {
    const v = S.cfg[el.dataset.k];
    if (el.type === 'checkbox' && el.hasAttribute('value')) el.checked = Array.isArray(v) && v.includes(el.value);
    else if (el.type === 'checkbox') el.checked = !!v;
    else if (el.hasAttribute('data-lines')) el.value = (v || []).join('\n');
    else if (Array.isArray(v)) el.value = v.join(',');
    else el.value = v ?? '';
  });
  renderSurveyYears(); renderHistorical(); updateVisibility(); updateZoomBar(); updateSelection();
}

function setCfg(k, v, opts = {}) {
  S.cfg[k] = v; save();
  if (opts.write) writeAll();
  onChange(k);
}

function onChange(k) {
  if (['source', 'ortho_products', 'lidar_products', 'survey_catalog', 'work'].includes(k)) { updateVisibility(); renderSurveyYears(); loadIndex(); }
  if (k === 'lidar_style' && S.cfg.lidar_style === 'terrain-rgb') {
    S.cfg.tile_format = 'png'; S.cfg.export_jpeg = false; S.cfg.export_webp = false; save(); writeAll();
  }
  if (k === 'years' && S.cfg.source === 'dop') loadIndex();
  if ((k === 'survey_years' && S.cfg.source === 'survey') || (k === 'old600_years' && S.cfg.source === 'old600')) loadIndex();
  if (k === 'work') scheduleOutputsScan();
  if (['zmin', 'zmax', 'zoom_batch_mode', 'zoom_batch_ranges'].includes(k)) { updateVisibility(); updateZoomBar(); }
  if (k === sheetsKey() || k === bboxKey()) updateSelection();
  if (k === 'source') { setPlan(null); setFootprints('local', []); }
}

function bindForm() {
  $$('[data-k]').forEach(el => el.addEventListener(el.matches('input[type=text],input:not([type]),textarea') ? 'change' : 'input', () => setCfg(el.dataset.k, readField(el))));
  $$('[data-k][data-sheets],[data-k][data-bbox]').forEach(el => el.addEventListener('input', () => { S.cfg[el.dataset.k] = readField(el); save(); updateSelection(); }));
}

function updateVisibility() {
  const src = S.cfg.source;
  $$('[data-show]').forEach(el => { el.hidden = !el.dataset.show.split(' ').includes(src); });
  $$('[data-show-catalog]').forEach(el => { el.hidden = el.dataset.showCatalog !== S.cfg.survey_catalog; });
  $$('[data-show-batch]').forEach(el => { el.hidden = el.dataset.showBatch !== S.cfg.zoom_batch_mode; });
}

const sheetsKey = () => ({ ortho37: 'ortho_sheets', dop: 'dop_sheets', survey: 'survey_sheets', old600: 'old600_sheets', lidar: 'lidar_sheets' })[S.cfg.source] || (S.cfg.source?.startsWith('ib') ? 'ib_sheets' : null);
const bboxKey = () => ({ ortho37: 'ortho_bbox', survey: 'survey_bbox', old600: 'old600_bbox', dop: 'bbox', lidar: 'lidar_bbox' })[S.cfg.source] || (S.cfg.source?.startsWith('ib') ? 'ib_bbox' : null);
const sheetList = () => (S.cfg[sheetsKey()] || '').split(/[\s,，]+/).map(s => s.trim().toUpperCase()).filter(Boolean);

// ---------------------------------------------------------------- catalog-driven controls
function surveyCatalogKeys() {
  const c = S.cfg.survey_catalog;
  return c === 'combined-v31' ? ['t600-supplied', 't1200'] : c === 'hp1c-v34' ? ['hp1c-60', 'hp1c-80', 'hp1c-2000'] : [c];
}

function renderSurveyYears() {
  const box = $('#survey-years .chip-box');
  if (!box || !S.catalogs) return;
  const years = new Map();
  for (const s of S.catalogs.survey.filter(s => surveyCatalogKeys().includes(s.key))) {
    for (const y of s.years) years.set(y.year, (years.get(y.year) || 0) + y.count);
  }
  const sel = new Set(S.cfg.survey_years || []);
  box.replaceChildren(...[...years.entries()].sort().map(([y, n]) => {
    const l = document.createElement('label');
    l.innerHTML = `<input type="checkbox" value="${y}"${sel.has(y) ? ' checked' : ''}>${y} <small>${n}</small>`;
    l.firstChild.addEventListener('change', () => setCfg('survey_years', $$('input', box).filter(i => i.checked).map(i => i.value)));
    return l;
  }));
  if (!years.size) box.textContent = '—';
}

function renderHistorical() {
  const list = $('#historical-list');
  if (!S.catalogs) return;
  const q = ($('#hist-filter').value || '').toLowerCase();
  const sel = new Set(S.cfg.historical_ids || []);
  list.replaceChildren(...S.catalogs.historical.filter(r => !q || (r.title + r.id + r.name).toLowerCase().includes(q)).map(r => {
    const d = document.createElement('label');
    d.className = 'item';
    d.innerHTML = `<input type="checkbox"${sel.has(r.id) ? ' checked' : ''}><div class="grow"><div></div><div class="meta"></div></div>`;
    d.querySelector('.grow div').textContent = r.title;
    d.querySelector('.meta').textContent = r.id;
    d.querySelector('input').addEventListener('change', e => {
      const ids = new Set(S.cfg.historical_ids || []);
      e.target.checked ? ids.add(r.id) : ids.delete(r.id);
      setCfg('historical_ids', [...ids]);
    });
    return d;
  }));
}

function renderTownEditions() {
  const sel = $('#town-edition');
  const cur = sel.value;
  [...sel.options].slice(1).forEach(o => o.remove());
  for (const r of S.catalogs.historical.filter(r => r.id.startsWith('UrbanTown-'))) sel.add(new Option(r.title, r.id));
  sel.value = cur;
}

// ---------------------------------------------------------------- zoom bar
const mpp = z => 156543.03392 * Math.cos(22.3 * Math.PI / 180) / 2 ** z;
function updateZoomBar() {
  const bar = $('#zoom-bar');
  const { zmin, zmax } = S.cfg;
  let edges = new Set();
  if (S.cfg.zoom_batch_mode === 'per-level') for (let z = zmin; z < zmax; z++) edges.add(z);
  if (S.cfg.zoom_batch_mode === 'custom') (S.cfg.zoom_batch_ranges || '').split(',').forEach(p => { const m = p.match(/(\d+)\s*$/); if (m) edges.add(+m[1]); });
  bar.replaceChildren(...Array.from({ length: 23 }, (_, z) => {
    const i = document.createElement('i');
    if (z >= zmin && z <= zmax) i.className = 'on';
    if (edges.has(z) && z < zmax) i.classList.add('batch-edge');
    if (z % 2 === 0) i.innerHTML = `<span>${z}</span>`;
    i.title = `Z${z} · ${mpp(z).toFixed(2)} m/px`;
    i.onclick = () => {
      if (z < zmin || (z <= zmax && z - zmin < zmax - z)) S.cfg.zmin = z; else S.cfg.zmax = z;
      if (S.cfg.zmin > S.cfg.zmax) [S.cfg.zmin, S.cfg.zmax] = [S.cfg.zmax, S.cfg.zmin];
      save(); writeAll();
    };
    return i;
  }));
  updateZoomHint();
}
function updateZoomHint() {
  const { zmin, zmax } = S.cfg;
  if (zmin === undefined) return;
  $('#zoom-hint').textContent = t(`Z${zmin}–Z${zmax}：最大 Zoom 約 ${mpp(zmax).toFixed(2)} 米／像素。DOP5000 0.2 m ≈ Z19，1:1,000 圖 ≈ Z18–19。`,
    `Z${zmin}–Z${zmax}: max zoom ≈ ${mpp(zmax).toFixed(2)} m/px. DOP5000 0.2 m ≈ Z19; 1:1,000 maps ≈ Z18–19.`);
}

// ---------------------------------------------------------------- map
const BASEMAPS = {
  landsd: () => [`https://mapapi.hkmapservice.gov.hk/gs/api/v1.0.0/xyz/basemap/WGS84/{z}/{x}/{y}.png`, `https://mapapi.hkmapservice.gov.hk/gs/api/v1.0.0/xyz/label/hk/${S.lang === 'en' ? 'en' : 'tc'}/WGS84/{z}/{x}/{y}.png`],
  'landsd-img': () => [`https://mapapi.hkmapservice.gov.hk/gs/api/v1.0.0/xyz/imagery/WGS84/{z}/{x}/{y}.png`, `https://mapapi.hkmapservice.gov.hk/gs/api/v1.0.0/xyz/label/hk/${S.lang === 'en' ? 'en' : 'tc'}/WGS84/{z}/{x}/{y}.png`],
  esri: () => ['https://server.arcgisonline.com/ArcGIS/rest/services/World_Topo_Map/MapServer/tile/{z}/{y}/{x}'],
  none: () => [],
};
const ATTR = {
  landsd: '© Map from Lands Department',
  'landsd-img': '© Map from Lands Department',
  esri: '© Esri, HERE, Garmin, OpenStreetMap contributors, and the GIS User Community',
  none: '',
};
const BASEMAP_MAXZOOM = { landsd: 20, 'landsd-img': 20, esri: 19, none: 20 };
const COLORS = { index: '#5c6770', sel: '#f08c00', selLine: '#d9480f', hover: '#1c7ed6', plan: '#e8590c', local: '#2f9e44', bbox: '#c2255c', tile: '#7048e8' };
const YEAR_COLORS = ['#1c7ed6', '#2f9e44', '#9c36b5', '#0ca678', '#c2255c', '#7048e8', '#1098ad', '#d6336c', '#1971c2', '#37b24d'];
const yearColor = fallback => ['match',
  ['%', ['to-number', ['slice', ['to-string', ['get', 'years']], 0, 4], -1], YEAR_COLORS.length],
  ...YEAR_COLORS.flatMap((c, i) => [i, c]),
  fallback,
];
const selectedFilter = () => ['any',
  ['in', ['upcase', ['to-string', ['get', 'sheet']]], ['literal', sheetList()]],
  ['in', ['upcase', ['to-string', ['get', 'gridAliases']]], ['literal', sheetList()]],
];

function setBasemap() {
  const m = S.map, key = $('#basemap').value;
  localStorage.setItem('hkgeotiles.basemap', key);
  scheduleSettingsSave();
  for (const id of ['bm0', 'bm1']) { if (m.getLayer(id)) m.removeLayer(id); if (m.getSource(id)) m.removeSource(id); }
  const before = m.getLayer('overlay') ? 'overlay' : (m.getLayer('index-fill') ? 'index-fill' : undefined);
  BASEMAPS[key]().forEach((url, i) => {
    m.addSource('bm' + i, { type: 'raster', tiles: [url], tileSize: 256, maxzoom: BASEMAP_MAXZOOM[key] || 20, attribution: i ? undefined : ATTR[key] });
    m.addLayer({ id: 'bm' + i, type: 'raster', source: 'bm' + i }, i ? before : (m.getLayer('bm1') ? 'bm1' : before));
  });
}

const fc = (features = []) => ({ type: 'FeatureCollection', features });
function setFootprints(id, features) { S.map?.getSource(id)?.setData(fc(features)); updateLegend(); }

function initMap() {
  const dark = document.documentElement.dataset.theme === 'dark';
  const m = S.map = new maplibregl.Map({
    container: 'map', center: [114.15, 22.35], zoom: 10, maxZoom: 22, attributionControl: { compact: true },
    style: { version: 8, sources: {}, layers: [{ id: 'bg', type: 'background', paint: { 'background-color': dark ? '#11161c' : '#eef1f4' } }] },
  });
  m.addControl(new maplibregl.NavigationControl({ visualizePitch: true }), 'top-right');
  m.addControl(new maplibregl.ScaleControl({ unit: 'metric' }), 'bottom-left');
  if (window.ResizeObserver) {
    const ro = new ResizeObserver(([entry]) => {
      if (entry.contentRect.width && entry.contentRect.height) {
        m.resize();
        S.map3d?.resize();
      }
    });
    ro.observe($('#map-views'));
  }
  m.on('load', () => {
    for (const id of ['index', 'plan', 'local', 'bbox', 'tile']) m.addSource(id, { type: 'geojson', data: fc() });
    m.addLayer({ id: 'index-fill', type: 'fill', source: 'index', paint: { 'fill-color': yearColor(COLORS.index), 'fill-opacity': 0.16 } });
    m.addLayer({ id: 'index-line', type: 'line', source: 'index', paint: { 'line-color': yearColor(COLORS.index), 'line-width': ['interpolate', ['linear'], ['zoom'], 9, 0.7, 13, 1.4, 16, 2], 'line-opacity': 0.9 } });
    m.addLayer({ id: 'index-hover', type: 'fill', source: 'index', filter: ['==', ['get', 'sheet'], ''], paint: { 'fill-color': COLORS.hover, 'fill-opacity': 0.28 } });
    m.addLayer({ id: 'index-hover-line', type: 'line', source: 'index', filter: ['==', ['get', 'sheet'], ''], paint: { 'line-color': COLORS.hover, 'line-width': 2.5 } });
    m.addLayer({ id: 'index-sel', type: 'fill', source: 'index', filter: ['in', ['get', 'sheet'], ['literal', []]], paint: { 'fill-color': COLORS.sel, 'fill-opacity': 0.5 } });
    m.addLayer({ id: 'index-sel-casing', type: 'line', source: 'index', filter: ['in', ['get', 'sheet'], ['literal', []]], paint: { 'line-color': '#ffffff', 'line-width': ['interpolate', ['linear'], ['zoom'], 9, 3.5, 13, 5, 16, 7], 'line-opacity': 0.95 } });
    m.addLayer({ id: 'index-sel-line', type: 'line', source: 'index', filter: ['in', ['get', 'sheet'], ['literal', []]], paint: { 'line-color': COLORS.selLine, 'line-width': ['interpolate', ['linear'], ['zoom'], 9, 1.8, 13, 2.8, 16, 4] } });
    m.addLayer({ id: 'plan-fill', type: 'fill', source: 'plan', paint: { 'fill-color': COLORS.plan, 'fill-opacity': 0.18 } });
    m.addLayer({ id: 'plan-line', type: 'line', source: 'plan', paint: { 'line-color': COLORS.plan, 'line-width': 1.4 } });
    m.addLayer({ id: 'local-fill', type: 'fill', source: 'local', paint: { 'fill-color': COLORS.local, 'fill-opacity': 0.15 } });
    m.addLayer({ id: 'local-line', type: 'line', source: 'local', paint: { 'line-color': COLORS.local, 'line-width': 1.5 } });
    m.addLayer({ id: 'bbox-line', type: 'line', source: 'bbox', paint: { 'line-color': COLORS.bbox, 'line-width': 2, 'line-dasharray': [3, 2] } });
    m.addLayer({ id: 'tile-line', type: 'line', source: 'tile', paint: { 'line-color': COLORS.tile, 'line-width': 2.5 } });
    setBasemap();
    loadIndex(); updateSelection();
    guard(loadCustomGeojsonLayers)();
  });

  const popup = new maplibregl.Popup({ closeButton: false, closeOnClick: false, offset: 8 });
  for (const layer of ['index-fill', 'plan-fill', 'local-fill']) {
    m.on('mousemove', layer, e => {
      if (S.mode) return;
      const p = e.features[0].properties;
      m.getCanvas().style.cursor = 'pointer';
      if (layer === 'index-fill') {
        const hover = ['==', ['get', 'sheet'], p.sheet];
        m.setFilter('index-hover', hover);
        m.setFilter('index-hover-line', hover);
      }
      const lines = layer === 'local-fill' ? [p.name, p.crs] : [p.sheet, p.group, p.years || p.date || p.year, p.gridAliases];
      popup.setLngLat(e.lngLat).setText(lines.filter(Boolean).join(' · ')).addTo(m);
    });
    m.on('mouseleave', layer, () => {
      m.getCanvas().style.cursor = ''; popup.remove();
      const none = ['==', ['get', 'sheet'], ''];
      m.setFilter('index-hover', none);
      if (m.getLayer('index-hover-line')) m.setFilter('index-hover-line', none);
    });
  }
  m.on('click', 'index-fill', e => {
    if (S.mode || !sheetsKey()) return;
    const sheet = String(e.features[0].properties.sheet).toUpperCase();
    const list = sheetList();
    const i = list.indexOf(sheet);
    const adding = i < 0;
    adding ? list.push(sheet) : list.splice(i, 1);
    const src = S.cfg.source;
    const yearKey = src === 'survey' ? 'survey_years' : src === 'old600' ? 'old600_years' : null;
    if (adding && yearKey) {
      const picked = String(e.features[0].properties.years || '').split(',').map(s => s.trim()).filter(Boolean);
      const cur = new Set(S.cfg[yearKey] || []);
      let changed = false;
      for (const y of picked) if (!cur.has(y)) { cur.add(y); changed = true; }
      if (changed) setCfg(yearKey, [...cur].sort());
    }
    setCfg(sheetsKey(), list.join(', '), { write: true });
  });

  // Rectangle drawing (bbox) and tile picking.
  let start = null;
  m.on('mousedown', e => {
    if (S.mode !== 'bbox') return;
    e.preventDefault(); start = e.lngLat; m.dragPan.disable();
  });
  m.on('mousemove', e => {
    if (S.mode === 'bbox' && start) setFootprints('bbox', [rectFeature(start, e.lngLat)]);
  });
  m.on('mouseup', e => {
    if (S.mode !== 'bbox' || !start) return;
    const b = [Math.min(start.lng, e.lngLat.lng), Math.min(start.lat, e.lngLat.lat), Math.max(start.lng, e.lngLat.lng), Math.max(start.lat, e.lngLat.lat)].map(v => +v.toFixed(6));
    start = null; m.dragPan.enable(); setMode(null);
    if (b[2] - b[0] < 1e-5 || b[3] - b[1] < 1e-5) return;
    setCfg(bboxKey(), b.join(','), { write: true });
  });
  m.on('click', e => {
    if (S.mode !== 'tile') return;
    const z = S.cfg.test_z ?? 12, n = 2 ** z;
    const x = Math.floor((e.lngLat.lng + 180) / 360 * n);
    const lat = e.lngLat.lat * Math.PI / 180;
    const y = Math.floor((1 - Math.asinh(Math.tan(lat)) / Math.PI) / 2 * n);
    S.cfg.test_x = x; S.cfg.test_y = y; save(); writeAll(); setMode(null); showTile();
  });
}

function rectFeature(a, b) {
  const [w, s, e, n] = [Math.min(a.lng, b.lng), Math.min(a.lat, b.lat), Math.max(a.lng, b.lng), Math.max(a.lat, b.lat)];
  return { type: 'Feature', properties: {}, geometry: { type: 'Polygon', coordinates: [[[w, s], [e, s], [e, n], [w, n], [w, s]]] } };
}

function tileFeature(z, x, y) {
  const n = 2 ** z, lon = v => v / n * 360 - 180, lat = v => Math.atan(Math.sinh(Math.PI * (1 - 2 * v / n))) * 180 / Math.PI;
  return rectFeature({ lng: lon(x), lat: lat(y + 1) }, { lng: lon(x + 1), lat: lat(y) });
}
function showTile() {
  const { test_z: z, test_x: x, test_y: y } = S.cfg;
  setFootprints('tile', x == null || y == null ? [] : [tileFeature(z, x, y)]);
}

function setMode(mode) {
  if (mode) revealMap();
  S.mode = mode;
  const b = $('#mode-banner');
  b.hidden = !mode;
  b.textContent = mode === 'bbox' ? t('拖曳畫出範圍（Esc 取消）', 'Drag to draw a bbox (Esc to cancel)') : mode === 'tile' ? t(`點選地圖以選取 Z${S.cfg.test_z} 圖磚（Esc 取消）`, `Click the map to pick a Z${S.cfg.test_z} tile (Esc to cancel)`) : '';
  $$('.draw').forEach(x => x.classList.toggle('on', mode === 'bbox'));
  $('#pick-tile').classList.toggle('on', mode === 'tile');
  if (S.map) { S.map.getCanvas().style.cursor = mode ? 'crosshair' : ''; mode === 'bbox' ? S.map.dragPan.disable() : S.map.dragPan.enable(); }
}

function updateSelection() {
  if (!S.map?.getLayer('index-sel')) return;
  const filter = selectedFilter();
  for (const id of ['index-sel', 'index-sel-casing', 'index-sel-line']) S.map.setFilter(id, filter);
  const k = bboxKey(), v = k && S.cfg[k];
  const p = typeof v === 'string' ? v.split(/[\s,，]+/).map(Number) : Array.isArray(v) ? v : [];
  setFootprints('bbox', p.length === 4 && p.every(Number.isFinite) ? [rectFeature({ lng: p[0], lat: p[1] }, { lng: p[2], lat: p[3] })] : []);
  showTile();
}

function updateLegend() {
  const m = S.map; if (!m?.getSource('index')) return;
  const items = [];
  const has = id => (m.getSource(id)._data?.features?.length ?? 0) > 0;
  if (has('index')) items.push([COLORS.index, t('索引圖幅（按年份變色，點選加入）', 'Index sheets (colour by year, click to select)')]);
  if (sheetList().length) items.push([COLORS.sel, t(`已選 ${sheetList().length} 幅`, `${sheetList().length} selected`)]);
  if (has('plan')) items.push([COLORS.plan, t('預覽計劃', 'Planned')]);
  if (has('local')) items.push([COLORS.local, t('本機圖源', 'Local files')]);
  $('#legend').innerHTML = items.map(([c, l]) => `<span><i style="border-color:${c};background:${c}33"></i>${l}</span>`).join('');
}

async function loadIndex() {
  if (!S.map?.getSource('index')) return;
  const req = ++S.indexReq;
  const src = S.cfg.source;
  if (!['ortho37', 'dop', 'survey', 'old600', 'lidar'].includes(src) && !src.startsWith('ib')) { setFootprints('index', []); return; }
  try {
    const gj = await api('/api/index', { config: S.cfg });
    if (req === S.indexReq) { S.map.getSource('index').setData(gj); updateSelection(); updateLegend(); }
  } catch (e) { if (req === S.indexReq) { setFootprints('index', []); toast(e.message, true); } }
}

function fitFeatures(features) {
  if (!features.length) return;
  revealMap();
  const b = new maplibregl.LngLatBounds();
  features.forEach(f => f.geometry.coordinates[0].forEach(c => b.extend(c)));
  S.map.fitBounds(b, { padding: 60, maxZoom: 16, duration: 600 });
}

// ---------------------------------------------------------------- preview / plan
const fmtBytes = n => n > 1e9 ? (n / 1e9).toFixed(2) + ' GB' : n > 1e6 ? (n / 1e6).toFixed(1) + ' MB' : (n / 1e3).toFixed(0) + ' KB';
const esc = s => String(s ?? '').replace(/[&<>"]/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);

function setPlan(p) {
  if (!p) { $('#plan').innerHTML = ''; setFootprints('plan', []); $('#plan-summary').textContent = t('按「預覽」核對圖幅與圖磚數量。', 'Press Preview to check sheets and tile counts.'); return; }
  const est = p.sizeEstimate;
  $('#plan-summary').innerHTML = t(`<b>${p.count}</b> 幅 · <b>${p.groupCount}</b> 個圖層`, `<b>${p.count}</b> sheets · <b>${p.groupCount}</b> layers`) +
    (est ? t(` · 約 <b>${est.tiles.toLocaleString()}</b> 磚 ≤ ${fmtBytes(est.bytes)}`, ` · ≈ <b>${est.tiles.toLocaleString()}</b> tiles ≤ ${fmtBytes(est.bytes)}`) : '') +
    (p.downloadOnly ? t(' · 只下載', ' · download only') : '');
  const shownGroups = p.groups.slice(0, 100);
  $('#plan').innerHTML = (p.groups.length > shownGroups.length ? `<p class="hint">${t(`全部 ${p.groups.length} 個圖層均會處理；此表只顯示首 100 個。`, `All ${p.groups.length} layers will be processed; this table shows the first 100.`)}</p>` : '') +
    `<table><tr><th>${t('圖層', 'Layer')}</th><th>${t('幅', 'Sheets')}</th><th>${t('輸出', 'Output')}</th></tr>` +
    shownGroups.map(g => `<tr><td><b>${esc(g.layer)}</b>${g.clip ? `<span class="badge">${t('裁框', 'clip')}</span>` : ''}${g.superseded ? `<div class="muted">${t('略過舊修訂', 'superseded')} ${g.superseded}</div>` : ''}${g.note ? `<div class="muted">${esc(g.note)}</div>` : ''}</td>
      <td>${g.count}<div class="muted">${g.sheets.slice(0, 6).map(s => esc(s.sheet)).join(', ')}${g.sheets.length > 6 ? ' …' : ''}</div></td>
      <td>${g.mbtiles.map(esc).join('<br>') || '—'}${g.tiles != null ? `<div class="muted">${g.tiles.toLocaleString()} ${t('磚', 'tiles')}</div>` : ''}</td></tr>`).join('') + '</table>';
  const feats = p.footprints?.features || [];
  setFootprints('plan', feats);
  fitFeatures(feats);
  expandDock(true);
}

// ---------------------------------------------------------------- jobs
async function runAction(action, extra = {}) {
  await api('/api/run', { action, config: S.cfg, ...extra });
  S.lastSeq = -1; expandDock(true); poll();
}

const STATE_TXT = { idle: ['待命', 'Idle'], running: ['執行中', 'Running'], done: ['完成', 'Done'], error: ['錯誤', 'Error'], stopped: ['已停止', 'Stopped'] };
let pollTimer;
async function poll() {
  clearTimeout(pollTimer);
  try {
    const j = await api('/api/job');
    const state = j.running ? 'running' : (j.state || 'idle');
    $('#job-pill').dataset.state = state;
    $('#job-pill-text').textContent = t(...(STATE_TXT[state] || STATE_TXT.idle)) + (j.kind ? ` · ${j.kind}` : '');
    $('#stop').disabled = !j.running;
    ['#start', '#pack', '#quality-run', '#refresh-index'].forEach(s => { $(s).disabled = j.running; });
    $('#crop-run').disabled = j.running || !S.crop;
    const pct = j.total ? Math.min(100, j.done / j.total * 100) : (j.running ? 0 : (state === 'done' ? 100 : 0));
    $('#progress-bar').style.width = pct + '%';
    $('#progress-text').textContent = j.total ? `${j.done.toLocaleString()} / ${j.total.toLocaleString()}` : '';
    if (j.seq !== S.lastSeq) {
      const log = $('#log'), atEnd = log.scrollTop + log.clientHeight >= log.scrollHeight - 20;
      log.textContent = j.log.join('\n');
      if (atEnd) log.scrollTop = log.scrollHeight;
      S.lastSeq = j.seq;
    }
    if (S.lastState === 'running' && !j.running) finished(j);
    S.lastState = state;
    pollTimer = setTimeout(poll, j.running ? 700 : 3000);
  } catch { pollTimer = setTimeout(poll, 3000); }
}

function finished(j) {
  if (j.cleaned_sources?.length) {
    const removed = j.cleaned_sources;
    const normalized = path => path.replace(/\\/g, '/').replace(/\/+$/, '');
    S.cfg.local_paths = (S.cfg.local_paths || []).filter(path => {
      const candidate = normalized(path);
      return !removed.some(folder => {
        const root = normalized(folder);
        return candidate === root || candidate.startsWith(root + '/');
      });
    });
    save(); writeAll();
    $('#local-list').replaceChildren();
    $('#local-upload-status').textContent = t(`MBTiles 完成後已刪除 ${removed.length} 個上傳圖源資料夾。`, `Deleted ${removed.length} uploaded source folder(s) after the MBTiles job.`);
  }
  if (j.state === 'error') { toast(j.error, true); return; }
  if (j.state !== 'done') return;
  toast(t('工作完成', 'Job finished'));
  if (j.kind === 'quality' && j.result) {
    const m = j.result.match(/QualityTests[\\/]([A-Za-z0-9-]+)[\\/]report\.html/);
    if (m) window.open(`/quality/${m[1]}/report.html?work=${encodeURIComponent(S.cfg.work)}`, '_blank');
  }
  if (j.kind === 'crop' && j.result) {
    const m = j.result.match(/(\/[^：:]*?\.tif|[A-Za-z]:\\[^：]*?\.tif)/);
    if (m) toast(t('已建立副本：', 'Created: ') + m[1]);
  }
  if (['run', 'pack'].includes(j.kind)) loadOutputs();
  if (j.kind === 'refresh') { loadCatalogs(); loadIndex(); }
}

// Called by the quality report window.
window.applyQuality = (mode, sharp) => { S.cfg.resampling = mode; S.cfg.sharpen = sharp === 'light' ? 'light' : 'off'; save(); writeAll(); toast(t(`已套用 ${mode} / ${sharp}`, `Applied ${mode} / ${sharp}`)); };

function expandDock(open) {
  $('#dock').classList.toggle('collapsed', !open);
  $('#dock-toggle').setAttribute('aria-expanded', open);
}

function applyWorkspaceLayout(mode = sessionStorage.getItem('hkgeotiles.workspace')) {
  const next = compactWorkspace.matches && ['panel', 'map'].includes(mode) ? mode : 'split';
  $('.layout').dataset.workspace = next;
  $$('.view-switch button').forEach(b => {
    const on = b.dataset.workspace === next;
    b.classList.toggle('on', on);
    b.setAttribute('aria-pressed', String(on));
  });
}

function revealMap() {
  if ($('.layout').dataset.workspace !== 'panel') return;
  applyWorkspaceLayout('split');
  S.map?.resize();
}

// ---------------------------------------------------------------- outputs / overlay
let outputsTimer = null;
let outputsScanning = false;
const manageSelection = new Set();
async function loadManagedFiles(path = $('#manage-dir').value || S.cfg.work) {
  const result = await api('/api/manage/list', { path });
  $('#manage-dir').value = result.path;
  manageSelection.clear();
  const items = $('#manage-items');
  if (!result.items.length) {
    items.innerHTML = `<div class="manage-empty">${t('沒有 MBTiles、GeoTIFF 或子資料夾', 'No MBTiles, GeoTIFFs, or subfolders')}</div>`;
  } else {
    items.replaceChildren(...result.items.map(item => manageRow(item, false)));
  }
  const trash = $('#manage-trash');
  $('#manage-empty-trash').disabled = !result.trash.length;
  if (!result.trash.length) {
    trash.innerHTML = `<div class="manage-empty">${t('垃圾箱是空的', 'Trash is empty')}</div>`;
  } else {
    trash.replaceChildren(...result.trash.map(item => manageRow(item, true)));
  }
  updateManageSelection();
}

function updateManageSelection() {
  const boxes = $$('#manage-items .manage-select');
  const checked = boxes.filter(box => box.checked).length;
  const selectAll = $('#manage-select-all');
  selectAll.disabled = !boxes.length;
  selectAll.checked = !!boxes.length && checked === boxes.length;
  selectAll.indeterminate = checked > 0 && checked < boxes.length;
  $('#manage-delete-selected').disabled = checked === 0;
  $('#manage-selected-count').textContent = checked ? t(`已選 ${checked} 項`, `${checked} selected`) : '';
}

function manageRow(item, trashed) {
  const row = document.createElement('div');
  row.className = 'manage-row';
  if (!trashed) {
    const select = document.createElement('input');
    select.type = 'checkbox';
    select.className = 'manage-select';
    select.setAttribute('aria-label', t(`選取 ${item.name}`, `Select ${item.name}`));
    select.onchange = () => {
      if (select.checked) manageSelection.add(item.path);
      else manageSelection.delete(item.path);
      row.classList.toggle('selected', select.checked);
      updateManageSelection();
    };
    row.append(select);
  } else {
    row.append(document.createElement('span'));
  }
  row.dataset.path = item.path;
  const label = document.createElement('span');
  label.className = 'manage-name';
  label.textContent = `${item.directory ? '▰ ' : '▧ '}${item.name}`;
  const size = document.createElement('span');
  size.className = 'manage-size';
  size.textContent = item.size == null ? '' : fmtBytes(item.size);
  row.append(label, size);
  const actions = document.createElement('span');
  actions.className = 'manage-actions';
  if (trashed) {
    const restore = document.createElement('button');
    restore.type = 'button';
    restore.className = 'ghost';
    restore.textContent = /\.(?:mbtiles|geojson|json)$/i.test(item.name)
      ? t('還原並發布', 'Restore & publish')
      : t('還原', 'Restore');
    restore.onclick = guard(async () => {
      await api('/api/manage/restore', { path: item.path });
      await Promise.all([loadManagedFiles(), loadOutputs(), loadWfsPanel()]);
      toast(t('已還原', 'Restored'));
    });
    const purge = document.createElement('button');
    purge.type = 'button';
    purge.className = 'danger';
    purge.textContent = t('永久刪除', 'Delete forever');
    purge.onclick = guard(async () => {
      if (!confirm(t(`永久刪除「${item.name}」？此操作無法還原。`, `Permanently delete “${item.name}”? This cannot be undone.`))) return;
      await api('/api/manage/purge', { path: item.path });
      await loadManagedFiles();
      toast(t('已永久刪除', 'Permanently deleted'));
    });
    actions.append(restore, purge);
  } else {
    if (item.directory) {
      const open = document.createElement('button');
      open.type = 'button';
      open.className = 'ghost';
      open.textContent = t('開啟', 'Open');
      open.onclick = guard(() => loadManagedFiles(item.path));
      actions.append(open);
    } else if (/\.mbtiles$/i.test(item.name)) {
      const publish = document.createElement('button');
      publish.type = 'button';
      publish.className = 'ghost';
      publish.textContent = t('預覽／發布', 'Preview / publish');
      publish.onclick = guard(() => openMbtiles(item.path));
      actions.append(publish);
    }
    if (!item.directory) {
      const rename = document.createElement('button');
      rename.type = 'button';
      rename.className = 'ghost';
      rename.textContent = t('重新命名', 'Rename');
      rename.onclick = guard(async () => {
        const name = prompt(t('輸入新檔名（保留副檔名）', 'Enter a new file name (keep the extension)'), item.name);
        if (!name || name === item.name) return;
        await api('/api/manage/rename', { path: item.path, name: name.trim() });
        await Promise.all([loadManagedFiles(), loadOutputs(), loadWfsPanel()]);
        toast(t('檔案已重新命名', 'File renamed'));
      });
      actions.append(rename);
    }
    const remove = document.createElement('button');
    remove.type = 'button';
    remove.className = 'danger';
    remove.textContent = t('刪除', 'Delete');
    remove.onclick = guard(async () => {
      const message = item.directory
        ? t(`將整個資料夾「${item.name}」移至可還原垃圾箱？`, `Move the entire folder “${item.name}” to recoverable trash?`)
        : t(`將「${item.name}」移至可還原垃圾箱？`, `Move “${item.name}” to recoverable trash?`);
      if (!confirm(message)) return;
      await api('/api/manage/delete', { path: item.path });
      await loadManagedFiles();
      await loadOutputs();
      toast(t('已移至垃圾箱', 'Moved to trash'));
    });
    actions.append(remove);
  }
  row.append(actions);
  return row;
}

function scheduleOutputsScan(delay = 250) {
  clearTimeout(outputsTimer);
  outputsTimer = setTimeout(() => guard(loadOutputs)(), delay);
}

async function loadOutputs() {
  if (outputsScanning) return;
  outputsScanning = true;
  const list = $('#outputs');
  if (!list.children.length) list.innerHTML = `<div class="item muted">${t('正在掃描 MBTiles…', 'Scanning MBTiles…')}</div>`;
  let j;
  try {
    j = await api('/api/outputs', { config: S.cfg });
  } finally {
    outputsScanning = false;
  }
  S.scannedMbtiles = j.outputs;
  renderWfsPanel(S.wfsCollections, S.scannedMbtiles, S.unpublishedAssets || []);
  const outputs = mergeOpened(j.outputs);
  if (!outputs.length) {
    if (S.overlay) removeOverlay();
    renderServiceLayers([]);
    guard(loadServerStatus)();
    renderServiceLayers([]);
    const message = !j.exists
      ? t(`資料夾尚未建立：${j.folder}`, `Folder does not exist yet: ${j.folder}`)
      : t(`已掃描 ${j.folder}，未找到 MBTiles。可按「選擇 MBTiles…」直接開啟檔案。`, `Scanned ${j.folder}; no MBTiles found. Use “Choose MBTiles…” to open a file directly.`);
    list.innerHTML = '';
    const empty = document.createElement('div');
    empty.className = 'item muted';
    empty.textContent = message;
    list.append(empty);
    return;
  }
  const refreshedOverlay = S.overlay && outputs.find(o => o.path === S.overlay.path);
  if (refreshedOverlay) showOverlay(refreshedOverlay, false);
  else if (S.overlay) removeOverlay();
  const notices = [];
  if (j.errors.length || j.limited) {
    const notice = document.createElement('div');
    notice.className = 'item muted';
    notice.textContent = j.limited
      ? t(`找到超過 300 個檔案，現顯示最新 300 個。`, 'More than 300 files found; showing the newest 300.')
      : t(`${j.errors.length} 個無效 MBTiles 已略過。`, `${j.errors.length} invalid MBTiles files were skipped.`);
    notices.push(notice);
  }
  renderServiceLayers(outputs);
  guard(loadServerStatus)();
  list.replaceChildren(...notices, ...outputs.map(outputItem));
}

function serviceEndpoint(parent, label, path) {
  if (!path) return;
  const row = document.createElement('div');
  row.className = 'service-endpoint';
  const kind = document.createElement('b');
  kind.textContent = label;
  const url = location.origin + path;
  const link = document.createElement('a');
  link.href = url;
  link.target = '_blank';
  link.rel = 'noopener';
  link.textContent = url;
  const copy = document.createElement('button');
  copy.type = 'button';
  copy.className = 'ghost copy-endpoint';
  copy.textContent = t('複製', 'Copy');
  copy.title = t('複製服務端點', 'Copy service endpoint');
  copy.onclick = async event => {
    event.stopPropagation();
    try {
      await navigator.clipboard.writeText(url);
      toast(t(`已複製 ${label}`, `Copied ${label}`));
    } catch {
      toast(t('無法存取剪貼簿', 'Clipboard access failed'), true);
    }
  };
  row.append(kind, link, copy);
  parent.append(row);
}

function formatBytes(bytes) {
  if (!Number.isFinite(bytes) || bytes < 0) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit += 1; }
  return `${value.toFixed(unit ? 1 : 0)} ${units[unit]}`;
}

async function uploadFile(endpoint, file, publishName = '', onProgress = null, progressId = '') {
  const query = new URLSearchParams({ name: file.name });
  if (publishName.trim()) query.set('publish', publishName.trim());
  if (progressId) query.set('progress', progressId);
  if (!onProgress) {
    const authHeaders = S.token ? { 'x-app-token': S.token } : {};
    const response = await fetch(`${endpoint}?${query}`, {
      method: 'POST',
      credentials: 'include',
      headers: { 'content-type': 'application/octet-stream', ...authHeaders },
      body: file,
    });
    const result = await response.json().catch(() => ({ error: response.statusText }));
    if (!response.ok || result.error) throw new Error(result.error || response.statusText);
    return result;
  }
  return new Promise((resolve, reject) => {
    const request = new XMLHttpRequest();
    request.open('POST', `${endpoint}?${query}`);
    request.withCredentials = true;
    request.setRequestHeader('content-type', 'application/octet-stream');
    if (S.token) request.setRequestHeader('x-app-token', S.token);
    request.upload.onprogress = event => onProgress(event.loaded, event.total || file.size);
    request.upload.onload = () => onProgress(file.size, file.size);
    request.onload = () => {
      let result;
      try { result = JSON.parse(request.responseText || '{}'); } catch { result = {}; }
      if (request.status >= 200 && request.status < 300 && !result.error) resolve(result);
      else reject(new Error(result.error || request.statusText || `HTTP ${request.status}`));
    };
    request.onerror = () => reject(new Error(t('上傳連線失敗。', 'Upload connection failed.')));
    request.onabort = () => reject(new Error(t('已取消上傳。', 'Upload cancelled.')));
    request.send(file);
  });
}

async function pollArchiveProgress(id, onProgress) {
  let failures = 0;
  while (true) {
    let progress;
    try {
      progress = await api(`/api/upload/progress/${encodeURIComponent(id)}`);
      failures = 0;
    } catch (error) {
      failures += 1;
      if (failures >= 5) throw error;
      await new Promise(resolve => setTimeout(resolve, 1000));
      continue;
    }
    if (progress.phase === 'waiting') throw new Error(t('找不到解壓工作。', 'Extraction job not found.'));
    onProgress(progress);
    if (progress.done) {
      if (progress.error) {
        const error = new Error(progress.error);
        error.retryable = progress.retryable === true;
        throw error;
      }
      if (!progress.result) throw new Error(t('解壓結果不可用。', 'Extraction result unavailable.'));
      return progress.result;
    }
    await new Promise(resolve => setTimeout(resolve, 400));
  }
}

async function uploadLocalZip(file, retryId = '') {
  if (!file) return;
  if (!file.name.toLowerCase().endsWith('.zip')) throw new Error(t('只接受 ZIP 圖源檔案。', 'Only ZIP source files are accepted.'));
  const drop = $('#local-source-upload');
  const status = $('#local-upload-status');
  const progress = $('#local-upload-progress');
  const retry = $('#local-upload-retry');
  retry.hidden = true;
  drop.setAttribute('aria-busy', 'true');
  $('#local-upload-zip').disabled = true;
  progress.hidden = false;
  progress.value = 0;
  const progressId = retryId || crypto.randomUUID().replaceAll('-', '');
  status.textContent = retryId ? t('正在重試解壓…', 'Retrying extraction…') : t(`正在上傳 ${file.name}… 0%`, `Uploading ${file.name}… 0%`);
  try {
    if (retryId) await api(`/api/upload/retry/${encodeURIComponent(progressId)}`, {});
    else await uploadFile('/api/upload/zip', file, '', (loaded, total) => {
      const percent = Math.min(100, Math.round(loaded / Math.max(1, total) * 100));
      if (loaded >= total) {
        progress.removeAttribute('value');
        status.textContent = t(`上傳完成：${file.name}。正在解壓 ZIP…`, `Upload complete: ${file.name}. Extracting ZIP…`);
        return;
      }
      progress.value = percent;
      const uploaded = formatBytes(loaded);
      const size = formatBytes(total);
      status.textContent = t(`正在上傳 ${file.name}… ${percent}%（${uploaded} / ${size}）`, `Uploading ${file.name}… ${percent}% (${uploaded} / ${size})`);
    }, progressId);
    const result = await pollArchiveProgress(progressId, extraction => {
      if (extraction.phase !== 'extracting') return;
      const percent = Number(extraction.percent) || 0;
      progress.value = percent;
      const current = extraction.current || t('ZIP 內容', 'ZIP contents');
      const extracted = formatBytes(Number(extraction.extracted_bytes) || 0);
      const expected = formatBytes(Number(extraction.expected_bytes) || 0);
      status.textContent = t(`解壓 ZIP… ${percent}%（${extracted} / ${expected}）· ${current}`, `Extracting ZIP… ${percent}% (${extracted} / ${expected}) · ${current}`);
    });
    progress.value = 100;
    const paths = Array.isArray(S.cfg.local_paths) ? S.cfg.local_paths : [];
    if (!paths.includes(result.folder)) setCfg('local_paths', [...paths, result.folder], { write: true });
    status.textContent = t(`ZIP 已解壓至 ${result.folder}。正在掃描 GeoTIFF…`, `ZIP extracted to ${result.folder}. Scanning GeoTIFFs…`);
    await localScan();
    progress.value = 100;
    status.textContent = t(`完成：已解壓並掃描 ${result.folder}`, `Complete: extracted and scanned ${result.folder}`);
  } catch (error) {
    progress.hidden = true;
    status.textContent = error.message;
    if (error.retryable) {
      retry.hidden = false;
      retry.onclick = guard(() => uploadLocalZip(file, progressId));
    }
    throw error;
  } finally {
    drop.removeAttribute('aria-busy');
    $('#local-upload-zip').disabled = false;
  }
}

async function pickAndUpload(endpoint, inputSelector, retryFile = null, retryId = '') {
  const input = $(inputSelector);
  const file = retryFile || await new Promise(resolve => {
    input.value = '';
    input.onchange = () => resolve(input.files?.[0] || null);
    input.click();
  });
  if (!file) return;
  const panel = input.closest('.file-upload');
  const status = $('#upload-status');
  const retry = $('#upload-retry');
  retry.hidden = true;
  panel.setAttribute('aria-busy', 'true');
  $$('#upload-mbtiles, #upload-gzip, #upload-zip').forEach(button => { button.disabled = true; });
  status.textContent = t(`正在上傳 ${file.name}…`, `Uploading ${file.name}…`);
  try {
    const archive = endpoint === '/api/upload/zip' || endpoint === '/api/upload/gzip';
    const progressId = archive ? (retryId || crypto.randomUUID().replaceAll('-', '')) : '';
    let result;
    if (retryId) await api(`/api/upload/retry/${encodeURIComponent(progressId)}`, {});
    else result = await uploadFile(endpoint, file, '', null, progressId);
    if (archive) {
      status.textContent = t(`正在解壓 ${file.name}…`, `Extracting ${file.name}…`);
      try {
        result = await pollArchiveProgress(progressId, extraction => {
          if (extraction.phase === 'extracting' && extraction.expected_bytes) {
            status.textContent = t(`正在解壓 ${file.name}… ${extraction.percent}%`, `Extracting ${file.name}… ${extraction.percent}%`);
          }
        });
      } catch (error) {
        if (error.retryable) {
          retry.hidden = false;
          retry.onclick = guard(() => pickAndUpload(endpoint, inputSelector, file, progressId));
        }
        throw error;
      }
    }
    status.textContent = result.folder
      ? t(`已解壓至 ${result.folder}`, `Extracted to ${result.folder}`)
      : t(`已發布 ${result.output.name}`, `Published ${result.output.name}`);
    await loadOutputs();
    await loadManagedFiles(result.folder || S.cfg.work);
    toast(t('上傳完成', 'Upload complete'));
  } catch (error) {
    status.textContent = error.message;
    throw error;
  } finally {
    panel.removeAttribute('aria-busy');
    $$('#upload-mbtiles, #upload-gzip, #upload-zip').forEach(button => { button.disabled = false; });
  }
}

function setWfsFlow(active) {
  const order = ['upload', 'verify', 'publish'];
  const activeIndex = order.indexOf(active);
  $$('.wfs-flow li').forEach(item => {
    const index = order.indexOf(item.dataset.step);
    item.classList.toggle('active', index === activeIndex);
    item.classList.toggle('complete', index < activeIndex);
  });
}

async function copyWfsValue(value, label) {
  try {
    await navigator.clipboard.writeText(value);
    toast(t(`已複製 ${label}`, `Copied ${label}`));
  } catch {
    toast(t('無法存取剪貼簿', 'Clipboard access failed'), true);
  }
}

function wfsEndpointRow(parent, label, path) {
  const row = document.createElement('div');
  row.className = 'wfs-endpoint';
  const name = document.createElement('b');
  name.textContent = label;
  const code = document.createElement('code');
  const url = new URL(path, location.origin).href;
  code.textContent = url;
  code.title = url;
  const copy = document.createElement('button');
  copy.type = 'button';
  copy.className = 'ghost';
  copy.textContent = t('複製', 'Copy');
  copy.onclick = () => copyWfsValue(url, label);
  row.append(name, code, copy);
  parent.append(row);
}

function renderWfsPanel(collections = [], mbtiles = [], unpublished = []) {
  const endpoints = $('#wfs-endpoints');
  const layers = $('#wfs-layers');
  if (!endpoints || !layers) return;
  endpoints.replaceChildren();
  wfsEndpointRow(endpoints, 'WFS', '/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetCapabilities');
  wfsEndpointRow(endpoints, 'Vector', '/wfs?SERVICE=WFS&VERSION=2.0.0&REQUEST=GetFeature&TYPENAMES=hkgeotiles%3Auploaded_features&OUTPUTFORMAT=application%2Fgeo%2Bjson');
  const publishedCount = collections.length + mbtiles.length;
  $('#wfs-count').textContent = t(`${mbtiles.length} 個 MBTiles · ${collections.length} 個 GeoJSON/WFS`, `${mbtiles.length} MBTiles · ${collections.length} GeoJSON/WFS`);
  const rows = [];
  if (!publishedCount) {
    const empty = document.createElement('div');
    empty.className = 'wfs-empty';
    empty.textContent = t('尚未發布 MBTiles 或 GeoJSON。', 'No MBTiles or GeoJSON published yet.');
    rows.push(empty);
  }
  for (const output of mbtiles) {
    const row = document.createElement('div');
    row.className = 'wfs-layer mbtiles-layer';
    const title = document.createElement('div');
    title.className = 'wfs-layer-title';
    const name = document.createElement('b');
    name.textContent = output.name;
    const meta = document.createElement('span');
    meta.textContent = `${output.path} · MBTiles · Z${output.metadata.minzoom}–Z${output.metadata.maxzoom} · ${fmtBytes(output.size)}`;
    title.append(name, meta);
    const state = document.createElement('span');
    state.className = 'wfs-layer-state';
    state.textContent = 'XYZ / WMS / WMTS';
    const actions = document.createElement('div');
    actions.className = 'wfs-layer-actions';
    const preview = document.createElement('button');
    preview.type = 'button';
    preview.textContent = t('預覽', 'Preview');
    preview.onclick = guard(() => openMbtiles(output.path));
    const download = document.createElement('a');
    download.href = output.download;
    download.textContent = t('下載', 'Download');
    const rename = document.createElement('button');
    rename.type = 'button';
    rename.textContent = t('重新命名', 'Rename');
    rename.onclick = guard(async () => {
      const current = output.path.split(/[\\/]/).pop() || output.name + '.mbtiles';
      const proposed = prompt(t('輸入新 MBTiles 檔名（保留 .mbtiles）', 'Enter a new MBTiles filename (keep .mbtiles)'), current);
      if (!proposed || proposed === current) return;
      await api('/api/manage/rename', { path: output.path, name: proposed.trim() });
      await Promise.all([loadOutputs(), loadManagedFiles()]);
      toast(t('MBTiles 已重新命名', 'MBTiles renamed'));
    });
    const unpublish = document.createElement('button');
    unpublish.type = 'button';
    unpublish.className = 'danger';
    unpublish.textContent = t('取消發布', 'Unpublish');
    unpublish.onclick = guard(async () => {
      if (!confirm(t(`取消發布「${output.name}」？檔案會移至可還原垃圾箱。`, `Unpublish “${output.name}”? The file will move to recoverable trash.`))) return;
      await api('/api/manage/delete', { path: output.path });
      await Promise.all([loadOutputs(), loadManagedFiles()]);
      toast(t('已取消發布', 'Unpublished'));
    });
    actions.append(preview, download, rename, unpublish);
    row.append(title, state, actions);
    rows.push(row);
  }
  for (const collection of collections) {
    const row = document.createElement('div');
    row.className = 'wfs-layer';
    const title = document.createElement('div');
    title.className = 'wfs-layer-title';
    const name = document.createElement('b');
    name.textContent = collection.name;
    const meta = document.createElement('span');
    meta.textContent = `${collection.filename || collection.name} · GeoJSON · ${Number(collection.features || 0).toLocaleString()} ${t('features', 'features')} · ${fmtBytes(collection.size)}`;
    title.append(name, meta);
    const state = document.createElement('span');
    state.className = 'wfs-layer-state';
    state.textContent = t('向量 WFS', 'Vector WFS');
    const actions = document.createElement('div');
    actions.className = 'wfs-layer-actions';
    const collectionLink = document.createElement('a');
    collectionLink.href = collection.wfs;
    collectionLink.target = '_blank';
    collectionLink.rel = 'noopener';
    collectionLink.textContent = t('開啟 GeoJSON', 'Open GeoJSON');
    const download = document.createElement('a');
    download.href = collection.download;
    download.textContent = t('下載', 'Download');
    const renamePanel = document.createElement('div');
    renamePanel.className = 'wfs-rename-form';
    renamePanel.hidden = true;
    const renameInput = document.createElement('input');
    renameInput.value = collection.name;
    renameInput.maxLength = 120;
    renameInput.setAttribute('aria-label', t('發布名稱', 'Publish name'));
    const saveName = document.createElement('button');
    saveName.type = 'button';
    saveName.textContent = t('儲存名稱', 'Save name');
    saveName.onclick = guard(async () => {
      const proposed = renameInput.value.trim();
      if (!proposed) throw new Error(t('發布名稱不可空白', 'Publish name cannot be blank'));
      saveName.disabled = true;
      try {
        await api('/api/wfs/collections/rename', { id: collection.id, name: proposed });
        await loadWfsPanel();
        toast(t('發布名稱已更新', 'Publish name updated'));
      } finally {
        saveName.disabled = false;
      }
    });
    const cancelRename = document.createElement('button');
    cancelRename.type = 'button';
    cancelRename.className = 'ghost';
    cancelRename.textContent = t('取消', 'Cancel');
    cancelRename.onclick = () => { renamePanel.hidden = true; renameInput.value = collection.name; };
    renamePanel.append(renameInput, saveName, cancelRename);
    const rename = document.createElement('button');
    rename.type = 'button';
    rename.textContent = t('重新命名', 'Rename');
    rename.onclick = () => {
      renamePanel.hidden = false;
      renameInput.focus();
      renameInput.select();
    };
    const copy = document.createElement('button');
    copy.type = 'button';
    copy.textContent = t('複製 WFS', 'Copy WFS');
    copy.onclick = () => copyWfsValue(new URL(collection.wfs, location.origin).href, t('WFS 網址', 'WFS URL'));
    const unpublish = document.createElement('button');
    unpublish.type = 'button';
    unpublish.className = 'danger';
    unpublish.textContent = t('取消發布', 'Unpublish');
    unpublish.onclick = guard(async () => {
      if (!confirm(t(`取消發布「${collection.name}」？檔案會移至可還原垃圾箱。`, `Unpublish “${collection.name}”? The file will move to recoverable trash.`))) return;
      await api('/api/manage/delete', { path: collection.path });
      await loadWfsPanel();
      toast(t('已取消發布', 'Unpublished'));
    });
    actions.append(collectionLink, download, rename, copy, unpublish);
    row.append(title, state, renamePanel, actions);
    rows.push(row);
  }
  for (const asset of unpublished) {
    const row = document.createElement('div');
    row.className = 'wfs-layer unpublished-layer';
    const title = document.createElement('div');
    title.className = 'wfs-layer-title';
    const name = document.createElement('b');
    name.textContent = asset.name;
    const meta = document.createElement('span');
    meta.textContent = `${t('未發布', 'Unpublished')} · ${fmtBytes(asset.size)}`;
    title.append(name, meta);
    const state = document.createElement('span');
    state.className = 'wfs-layer-state';
    state.textContent = t('可重新發布', 'Ready to publish');
    const actions = document.createElement('div');
    actions.className = 'wfs-layer-actions';
    const publish = document.createElement('button');
    publish.type = 'button';
    publish.className = 'primary';
    publish.textContent = t('發布', 'Publish');
    publish.onclick = guard(async () => {
      publish.disabled = true;
      try {
        await api('/api/manage/restore', { path: asset.path });
        await Promise.all([loadOutputs(), loadWfsPanel(), loadManagedFiles()]);
        toast(t(`已重新發布 ${asset.name}`, `Republished ${asset.name}`));
      } finally {
        publish.disabled = false;
      }
    });
    const purge = document.createElement('button');
    purge.type = 'button';
    purge.className = 'danger';
    purge.textContent = t('永久刪除', 'Delete forever');
    purge.onclick = guard(async () => {
      if (!confirm(t(`永久刪除「${asset.name}」？此操作無法還原。`, `Permanently delete “${asset.name}”? This cannot be undone.`))) return;
      await api('/api/manage/purge', { path: asset.path });
      await Promise.all([loadWfsPanel(), loadManagedFiles()]);
      toast(t('已永久刪除', 'Permanently deleted'));
    });
    actions.append(publish, purge);
    row.append(title, state, actions);
    rows.push(row);
  }
  layers.replaceChildren(...rows);
}

async function loadWfsPanel() {
  const live = $('#wfs-live');
  live.dataset.state = '';
  live.lastElementChild.textContent = t('檢查中', 'Checking');
  try {
    const listOrEmpty = async path => {
      try { return await api('/api/manage/list', { path }); }
      catch { return { trash: [] }; }
    };
    const [collectionResult, publishFiles, wfsFiles] = await Promise.all([
      api('/api/wfs/collections'),
      listOrEmpty(`${S.cfg.work}/publish`),
      listOrEmpty(`${S.cfg.work}/wfs`),
    ]);
    S.wfsCollections = Array.isArray(collectionResult.collections) ? collectionResult.collections : [];
    const unpublished = [...publishFiles.trash, ...wfsFiles.trash]
      .filter(item => !item.directory && /\.(?:mbtiles|geojson|json)$/i.test(item.name))
      .sort((left, right) => left.name.localeCompare(right.name));
    S.unpublishedAssets = unpublished;
    live.dataset.state = 'online';
    live.lastElementChild.textContent = t('服務在線', 'Online');
    renderWfsPanel(S.wfsCollections, S.scannedMbtiles, unpublished);
  } catch (error) {
    live.dataset.state = 'error';
    live.lastElementChild.textContent = t('無法連線', 'Unavailable');
    $('#wfs-upload-status').textContent = error.message;
    $('#wfs-upload-status').classList.add('error');
  }
}

const CUSTOM_GEOJSON_COLORS = ['#e8590c', '#1971c2', '#2f9e44', '#c2255c', '#0ca678', '#7048e8', '#d9480f'];
const customGeojsonSource = id => `custom-geojson-${id}`;
const customGeojsonLayerIds = id => ['fill', 'line', 'point'].map(kind => `${customGeojsonSource(id)}-${kind}`);

function normalizeCustomGeojson(value) {
  if (!value || typeof value !== 'object') throw new Error(t('GeoJSON 格式無效', 'Invalid GeoJSON'));
  if (value.type === 'FeatureCollection') {
    if (!Array.isArray(value.features)) throw new Error(t('GeoJSON 缺少 features', 'GeoJSON is missing features'));
    const features = value.features.filter(feature => feature?.type === 'Feature' && feature.geometry);
    if (!features.length) throw new Error(t('GeoJSON 沒有有效 features', 'GeoJSON contains no valid features'));
    return { type: 'FeatureCollection', features };
  }
  if (value.type === 'Feature' && value.geometry) return { type: 'FeatureCollection', features: [value] };
  if (typeof value.type === 'string' && value.type !== 'Feature') return { type: 'FeatureCollection', features: [{ type: 'Feature', properties: {}, geometry: value }] };
  throw new Error(t('只支援 GeoJSON FeatureCollection、Feature 或 Geometry', 'Expected a GeoJSON FeatureCollection, Feature, or geometry'));
}

function customGeojsonBounds(data) {
  const bounds = new maplibregl.LngLatBounds();
  const addCoordinates = coordinates => {
    if (Array.isArray(coordinates) && coordinates.length >= 2 && coordinates.every(Number.isFinite)) {
      bounds.extend([coordinates[0], coordinates[1]]);
      return;
    }
    if (Array.isArray(coordinates)) coordinates.forEach(addCoordinates);
  };
  data.features.forEach(feature => {
    const geometry = feature?.geometry;
    if (!geometry) return;
    if (geometry.type === 'GeometryCollection') geometry.geometries?.forEach(item => addCoordinates(item.coordinates));
    else addCoordinates(geometry.coordinates);
  });
  return bounds.isEmpty() ? null : bounds;
}

function showCustomGeojsonPopup(event, layer) {
  const properties = event.features?.[0]?.properties || {};
  const lines = Object.entries(properties)
    .filter(([key]) => !key.startsWith('_'))
    .slice(0, 6)
    .map(([key, value]) => `${key}: ${String(value)}`);
  new maplibregl.Popup({ closeButton: true, maxWidth: '280px' })
    .setLngLat(event.lngLat)
    .setHTML(`<b>${esc(layer.name)}</b>${lines.length ? `<div>${lines.map(esc).join('<br>')}</div>` : ''}`)
    .addTo(S.map);
}

function addCustomGeojsonMapLayer(layer) {
  const map = S.map;
  if (!map?.isStyleLoaded()) return;
  const sourceId = customGeojsonSource(layer.id);
  const [fillId, lineId, pointId] = customGeojsonLayerIds(layer.id);
  if (map.getSource(sourceId)) return;
  map.addSource(sourceId, { type: 'geojson', data: layer.data });
  map.addLayer({
    id: fillId, type: 'fill', source: sourceId,
    filter: ['==', ['geometry-type'], 'Polygon'],
    paint: { 'fill-color': layer.color, 'fill-opacity': 0.2 },
    layout: { visibility: layer.visible ? 'visible' : 'none' },
  });
  map.addLayer({
    id: lineId, type: 'line', source: sourceId,
    filter: ['in', ['geometry-type'], ['literal', ['Polygon', 'LineString']]],
    paint: { 'line-color': layer.color, 'line-width': 2, 'line-opacity': 0.95 },
    layout: { visibility: layer.visible ? 'visible' : 'none' },
  });
  map.addLayer({
    id: pointId, type: 'circle', source: sourceId,
    filter: ['==', ['geometry-type'], 'Point'],
    paint: { 'circle-color': layer.color, 'circle-radius': 5, 'circle-stroke-color': '#ffffff', 'circle-stroke-width': 1.5 },
    layout: { visibility: layer.visible ? 'visible' : 'none' },
  });
  for (const layerId of [fillId, lineId, pointId]) {
    map.on('click', layerId, event => showCustomGeojsonPopup(event, layer));
    map.on('mouseenter', layerId, () => { map.getCanvas().style.cursor = 'pointer'; });
    map.on('mouseleave', layerId, () => { map.getCanvas().style.cursor = ''; });
  }
}

function removeCustomGeojsonMapLayer(id) {
  const map = S.map;
  if (!map) return;
  customGeojsonLayerIds(id).forEach(layerId => { if (map.getLayer(layerId)) map.removeLayer(layerId); });
  const sourceId = customGeojsonSource(id);
  if (map.getSource(sourceId)) map.removeSource(sourceId);
}

async function setCustomGeojsonVisibility(layer, visible) {
  layer.visible = visible;
  const visibility = visible ? 'visible' : 'none';
  customGeojsonLayerIds(layer.id).forEach(layerId => {
    if (S.map?.getLayer(layerId)) S.map.setLayoutProperty(layerId, 'visibility', visibility);
  });
  await putCustomGeojsonLayer(layer);
  renderCustomGeojsonLayers();
}

function renderCustomGeojsonLayers() {
  const list = $('#custom-geojson-layers');
  if (!list) return;
  if (!S.customGeojsonLayers.length) {
    list.innerHTML = `<div class="wfs-empty">${t('此裝置尚未載入 GeoJSON。', 'No GeoJSON files loaded on this device.')}</div>`;
    return;
  }
  const rows = S.customGeojsonLayers.map(layer => {
    const row = document.createElement('div');
    row.className = 'custom-geojson-row';
    const swatch = document.createElement('span');
    swatch.className = 'custom-geojson-swatch';
    swatch.style.background = layer.color;
    const title = document.createElement('div');
    title.className = 'custom-geojson-title';
    const name = document.createElement('b');
    name.textContent = layer.name;
    const meta = document.createElement('span');
    meta.textContent = `${layer.filename} · ${Number(layer.features || layer.data.features.length).toLocaleString()} ${t('features', 'features')} · ${fmtBytes(layer.size)}`;
    title.append(name, meta);
    const toggle = document.createElement('input');
    toggle.type = 'checkbox';
    toggle.checked = layer.visible;
    toggle.setAttribute('aria-label', t(`顯示 ${layer.name}`, `Show ${layer.name}`));
    toggle.onchange = guard(() => setCustomGeojsonVisibility(layer, toggle.checked));
    const actions = document.createElement('div');
    actions.className = 'custom-geojson-actions';
    const zoom = document.createElement('button');
    zoom.type = 'button';
    zoom.textContent = t('縮放', 'Zoom');
    zoom.onclick = () => {
      const bounds = customGeojsonBounds(layer.data);
      if (!bounds) return toast(t('此圖層沒有可縮放的座標', 'This layer has no coordinates to zoom to'), true);
      revealMap();
      S.map.fitBounds(bounds, { padding: 48, maxZoom: 18, duration: 500 });
    };
    const download = document.createElement('button');
    download.type = 'button';
    download.textContent = t('下載', 'Download');
    download.onclick = () => {
      const url = URL.createObjectURL(new Blob([JSON.stringify(layer.data)], { type: 'application/geo+json' }));
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = layer.filename;
      anchor.click();
      URL.revokeObjectURL(url);
    };
    const remove = document.createElement('button');
    remove.type = 'button';
    remove.className = 'danger';
    remove.textContent = t('移除', 'Remove');
    remove.onclick = guard(async () => {
      if (!confirm(t(`從此裝置移除「${layer.name}」？`, `Remove “${layer.name}” from this device?`))) return;
      await deleteCustomGeojsonLayer(layer.id);
      removeCustomGeojsonMapLayer(layer.id);
      S.customGeojsonLayers = S.customGeojsonLayers.filter(item => item.id !== layer.id);
      renderCustomGeojsonLayers();
    });
    actions.append(zoom, download, remove);
    row.append(swatch, title, toggle, actions);
    return row;
  });
  list.replaceChildren(...rows);
}

async function loadCustomGeojsonLayers() {
  const stored = await readCustomGeojsonLayers();
  S.customGeojsonLayers = stored.sort((a, b) => (a.createdAt || 0) - (b.createdAt || 0));
  S.customGeojsonLayers.forEach(addCustomGeojsonMapLayer);
  renderCustomGeojsonLayers();
}

async function importCustomGeojsonFiles(fileList) {
  const files = [...fileList].filter(file => /\.(?:geojson|json)$/i.test(file.name));
  if (!files.length) throw new Error(t('請選取 .geojson 或 .json 檔案', 'Choose .geojson or .json files'));
  const status = $('#custom-geojson-status');
  const drop = $('#custom-geojson-drop');
  drop.setAttribute('aria-busy', 'true');
  status.classList.remove('error');
  const imported = [];
  try {
    for (const file of files) {
      status.textContent = t(`正在載入 ${file.name}…`, `Loading ${file.name}…`);
      const data = normalizeCustomGeojson(JSON.parse(await file.text()));
      const layer = {
        id: crypto.randomUUID ? crypto.randomUUID() : `${Date.now()}-${Math.random().toString(16).slice(2)}`,
        name: file.name.replace(/\.(?:geojson|json)$/i, ''),
        filename: file.name,
        data,
        features: data.features.length,
        size: file.size,
        visible: true,
        color: CUSTOM_GEOJSON_COLORS[S.customGeojsonLayers.length % CUSTOM_GEOJSON_COLORS.length],
        createdAt: Date.now(),
      };
      await putCustomGeojsonLayer(layer);
      S.customGeojsonLayers.push(layer);
      addCustomGeojsonMapLayer(layer);
      imported.push(layer);
    }
    renderCustomGeojsonLayers();
    if (imported.length === 1) {
      const bounds = customGeojsonBounds(imported[0].data);
      if (bounds) {
        revealMap();
        S.map.fitBounds(bounds, { padding: 48, maxZoom: 18, duration: 500 });
      }
    }
    status.textContent = t(`已在此裝置載入 ${imported.length} 個圖層`, `Loaded ${imported.length} layer(s) on this device`);
  } catch (error) {
    status.classList.add('error');
    status.textContent = error instanceof SyntaxError
      ? t('GeoJSON 不是有效 JSON', 'GeoJSON is not valid JSON')
      : error.message;
    throw error;
  } finally {
    drop.removeAttribute('aria-busy');
  }
}

function stageWfsDataset(file) {
  if (!file) return;
  const isMbtiles = /\.mbtiles$/i.test(file.name);
  const isGeojson = /\.(?:geojson|json)$/i.test(file.name);
  if (!isMbtiles && !isGeojson) throw new Error(t('請選取 .mbtiles、.geojson 或 .json 檔案', 'Choose a .mbtiles, .geojson, or .json file'));
  S.wfsPendingFile = file;
  $('#wfs-selected-name').textContent = file.name;
  $('#wfs-selected-kind').textContent = isGeojson
    ? t('向量 GeoJSON', 'Vector GeoJSON')
    : t('影像 MBTiles', 'Raster MBTiles');
  $('#wfs-publish-name-field').hidden = !isGeojson;
  $('#wfs-add-local').hidden = !isGeojson;
  $('#wfs-publish-name').value = file.name.replace(/\.(?:geojson|json)$/i, '');
  $('#wfs-staged').hidden = false;
  $('#wfs-upload-status').textContent = isGeojson
    ? t('請確認發布名稱，然後核對並發布。', 'Confirm the publish name, then validate and publish.')
    : t('檔案已選取，按下方按鈕核對並發布。', 'File selected. Use the button below to validate and publish.');
  $('#wfs-upload-status').classList.remove('error');
}

function clearWfsDataset() {
  S.wfsPendingFile = null;
  $('#wfs-staged').hidden = true;
  $('#wfs-add-local').hidden = true;
  $('#wfs-upload-file').value = '';
}

async function uploadWfsDataset(file = S.wfsPendingFile) {
  if (!file) return;
  const isMbtiles = /\.mbtiles$/i.test(file.name);
  const isGeojson = /\.(?:geojson|json)$/i.test(file.name);
  if (!isMbtiles && !isGeojson) throw new Error(t('請選取 .mbtiles、.geojson 或 .json 檔案', 'Choose a .mbtiles, .geojson, or .json file'));
  const endpoint = isMbtiles ? '/api/upload/mbtiles' : '/api/upload/geojson';
  const drop = $('#wfs-drop');
  const status = $('#wfs-upload-status');
  drop.setAttribute('aria-busy', 'true');
  $('#wfs-upload').disabled = true;
  status.classList.remove('error');
  setWfsFlow('upload');
  status.textContent = t(`正在上傳 ${file.name}…`, `Uploading ${file.name}…`);
  try {
    const publishName = isGeojson ? $('#wfs-publish-name').value.trim() : '';
    if (isGeojson && !publishName) throw new Error(t('請輸入發布名稱', 'Enter a publish name'));
    const result = await uploadFile(endpoint, file, publishName);
    setWfsFlow('verify');
    status.textContent = t('已上傳，正在核對並註冊服務…', 'Uploaded; verifying and registering the service…');
    await Promise.all([isMbtiles ? loadOutputs() : Promise.resolve(), loadWfsPanel()]);
    setWfsFlow('publish');
    $$('.wfs-flow li').forEach(item => item.classList.add('complete'));
    status.textContent = isMbtiles
      ? t(`已發布 ${result.output.name}；XYZ、WMS、WMTS 已更新。`, `Published ${result.output.name}; XYZ, WMS, and WMTS are updated.`)
      : t(`已發布 ${result.collection.name}；WFS 向量集合已更新。`, `Published ${result.collection.name}; the WFS vector collection is updated.`);
    clearWfsDataset();
    toast(t('資料已發布', 'Data published'));
  } catch (error) {
    status.classList.add('error');
    status.textContent = error.message;
    throw error;
  } finally {
    drop.removeAttribute('aria-busy');
    $('#wfs-upload').disabled = false;
  }
}

async function loadServerStatus() {
  const status = await api('/api/server/status');
  const box = $('#server-status');
  box.dataset.state = status.status;
  const state = document.createElement('b');
  state.textContent = status.status === 'online' ? t('在線', 'Online') : t('離線', 'Offline');
  const detail = document.createElement('span');
  const mode = S.deploymentMode === 'server' ? t('伺服器模式', 'Server mode') : t('獨立版本', 'Standalone mode');
  detail.textContent = `${mode} · v${status.version} · ${status.mbtiles} MBTiles · ${Number(status.total_tiles || 0).toLocaleString()} ${t('圖磚', 'tiles')}`;
  const suggestion = document.createElement('span');
  suggestion.textContent = status.suggestion || '';
  box.replaceChildren(state, detail, suggestion);
}

function renderSecurity(status) {
  const summary = $('#security-summary');
  summary.textContent = status.client_ip
    ? t(`目前連線 IP：${status.client_ip}`, `Current connection IP: ${status.client_ip}`)
    : t('目前連線 IP 無法辨識', 'Current connection IP unavailable');
  const blocks = $('#ip-block-list');
  blocks.replaceChildren();
  if (!status.blocks.length) {
    blocks.textContent = t('沒有手動封鎖的 IP。', 'No manually blocked IPs.');
  } else {
    for (const block of status.blocks) {
      const row = document.createElement('article');
      row.className = 'security-row';
      const details = document.createElement('div');
      const address = document.createElement('b');
      address.textContent = block.ip;
      const meta = document.createElement('span');
      meta.textContent = block.expires_at
        ? t(`到期：${new Date(block.expires_at * 1000).toLocaleString()}`, `Expires: ${new Date(block.expires_at * 1000).toLocaleString()}`)
        : t('永久封鎖', 'Permanent');
      details.append(address, meta);
      if (block.reason) {
        const reason = document.createElement('small');
        reason.textContent = block.reason;
        details.append(reason);
      }
      const remove = document.createElement('button');
      remove.type = 'button';
      remove.className = 'ghost';
      remove.textContent = t('解除', 'Unblock');
      remove.onclick = guard(async () => {
        await api('/api/security/blocks', { action: 'remove', ip: block.ip });
        await loadSecurity();
        toast(t('已解除封鎖', 'IP block removed'));
      });
      row.append(details, remove);
      blocks.append(row);
    }
  }

  const attempts = $('#login-attempt-list');
  attempts.replaceChildren();
  if (!status.attempts.length) {
    attempts.textContent = t('沒有登入失敗記錄。', 'No failed sign-ins recorded.');
  } else {
    for (const attempt of status.attempts) {
      const row = document.createElement('article');
      row.className = 'security-row';
      const details = document.createElement('div');
      const address = document.createElement('b');
      address.textContent = attempt.ip;
      const meta = document.createElement('span');
      const lastFailed = new Date(attempt.last_failed_at * 1000).toLocaleString();
      meta.textContent = attempt.blocked_seconds
        ? t(`${attempt.failures} 次失敗 · 暫停 ${attempt.blocked_seconds} 秒`, `${attempt.failures} failures · cooldown ${attempt.blocked_seconds}s`)
        : t(`${attempt.failures} 次失敗 · 最近 ${lastFailed}`, `${attempt.failures} failures · last ${lastFailed}`);
      details.append(address, meta);
      row.append(details);
      attempts.append(row);
    }
  }

  const scannerBlocks = $('#scanner-block-list');
  scannerBlocks.replaceChildren();
  if (!status.scanner_blocks.length) {
    scannerBlocks.textContent = t('沒有自動掃描封鎖。', 'No automatic scanner blocks.');
  } else {
    for (const block of status.scanner_blocks) {
      const row = document.createElement('article');
      row.className = 'security-row';
      const details = document.createElement('div');
      const address = document.createElement('b');
      address.textContent = block.ip;
      const meta = document.createElement('span');
      meta.textContent = t(`到期：${new Date(block.expires_at * 1000).toLocaleString()} · 自動偵測`, `Expires: ${new Date(block.expires_at * 1000).toLocaleString()} · automatic`);
      details.append(address, meta);
      const remove = document.createElement('button');
      remove.type = 'button';
      remove.className = 'ghost';
      remove.textContent = t('解除', 'Unblock');
      remove.onclick = guard(async () => {
        await api('/api/security/scanner-blocks', { ip: block.ip });
        await loadSecurity();
        toast(t('已解除自動封鎖', 'Automatic block removed'));
      });
      row.append(details, remove);
      scannerBlocks.append(row);
    }
  }

  const scannerEvents = $('#scanner-event-list');
  scannerEvents.replaceChildren();
  if (!status.scanner_events.length) {
    scannerEvents.textContent = t('沒有掃描探測記錄。', 'No scanner probes recorded.');
  } else {
    for (const event of status.scanner_events) {
      const row = document.createElement('article');
      row.className = 'security-row';
      const details = document.createElement('div');
      const address = document.createElement('b');
      address.textContent = event.ip;
      const meta = document.createElement('span');
      const occurredAt = new Date(event.timestamp * 1000).toLocaleString();
      meta.textContent = event.blocked
        ? t(`已封鎖 · ${occurredAt} · HTTP ${event.status}`, `Blocked · ${occurredAt} · HTTP ${event.status}`)
        : t(`記錄 · ${occurredAt} · HTTP ${event.status}`, `Recorded · ${occurredAt} · HTTP ${event.status}`);
      const path = document.createElement('code');
      path.textContent = event.path;
      details.append(address, meta, path);
      row.append(details);
      scannerEvents.append(row);
    }
  }
}

async function loadSecurity() {
  renderSecurity(await api('/api/security'));
}

function renderServiceLayers(outputs) {
  const list = $('#service-layers');
  const global = $('#service-global');
  global.replaceChildren();
  serviceEndpoint(global, 'XYZ', '/xyz/{layer_id}/{z}/{x}/{y}.{png|jpg|webp}');
  const formatNote = document.createElement('p');
  formatNote.className = 'hint';
  formatNote.textContent = t(
    '請複製圖層的 XYZ 網址。結尾 .png、.jpg 或 .webp 就是圖檔格式；GIS 若無法辨識，可改用另一個結尾，伺服器會轉換。',
    'Copy the layer XYZ URL. The .png, .jpg, or .webp ending is the image format. If a GIS client cannot read it, change the ending and the server will convert the tile.'
  );
  global.append(formatNote);
  serviceEndpoint(global, 'WMTS', '/geoserver/gwc/service/wmts?SERVICE=WMTS&REQUEST=GetCapabilities');
  serviceEndpoint(global, 'WMS', '/geoserver/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetCapabilities');
  list.replaceChildren(...outputs.map(output => {
    const row = document.createElement('div');
    row.className = 'service-layer';
    const title = document.createElement('b');
    title.textContent = output.name;
    row.append(title);
    serviceEndpoint(row, 'XYZ', output.xyz);
    serviceEndpoint(row, 'WMTS', output.wmts);
    const crs = document.createElement('div');
    crs.className = 'service-endpoint';
    const crsLabel = document.createElement('b');
    crsLabel.textContent = 'CRS';
    const crsValue = document.createElement('span');
    crsValue.textContent = 'Web Mercator · EPSG:3857';
    crs.append(crsLabel, crsValue);
    row.append(crs);
    const imageFormat = String(output.metadata?.format || 'png').toLowerCase();
    const wmsFormat = imageFormat === 'jpg' || imageFormat === 'jpeg' ? 'image/jpeg' : 'image/png';
    const wms = output.wms ? output.wms + `&LAYERS=${encodeURIComponent(output.id)}&CRS=EPSG:3857&BBOX=-20037508,-20037508,20037508,20037508&WIDTH=512&HEIGHT=512&FORMAT=${encodeURIComponent(wmsFormat)}` : null;
    serviceEndpoint(row, 'WMS', wms);
    return row;
  }));
  if (!outputs.length) {
    const empty = document.createElement('p');
    empty.className = 'hint';
    empty.textContent = t('尚未載入圖磚。請重新整理輸出清單。', 'No tile layers are registered yet. Refresh outputs to load them.');
    list.append(empty);
  }
}

function mergeOpened(scanned) {
  const extra = (S.openedMbtiles || []).filter(o => !scanned.some(s => s.path === o.path));
  return [...extra, ...scanned];
}
async function openMbtiles(path) {
  const o = await api('/api/outputs/open', { path });
  S.openedMbtiles = [o, ...(S.openedMbtiles || []).filter(x => x.path !== o.path)];
  $('#browser').close();
  renderServiceLayers(mergeOpened(S.scannedMbtiles || []));
  guard(loadServerStatus)();
  const list = $('#outputs');
  const item = outputItem(o);
  item.classList.add('active');
  const empty = list.querySelector('.item.muted');
  if (empty && list.children.length === 1) list.replaceChildren(item);
  else {
    list.querySelector(`[data-path="${CSS.escape(o.path)}"]`)?.remove();
    list.prepend(item);
  }
  $$('#outputs .item').forEach(x => x.classList.toggle('active', x === item));
  showOverlay(o);
  toast(t(`正在預覽 ${o.name}`, `Previewing ${o.name}`));
}
function outputItem(o) {
  const d = document.createElement('div');
  d.className = 'item' + (S.overlay?.path === o.path ? ' active' : '');
  d.dataset.path = o.path;
  const m = o.metadata;
  d.innerHTML = `<div class="grow"><div><b></b></div><div class="meta"></div></div><span class="download-actions"><a class="download geojson" target="_blank" rel="noopener"></a><a class="download raw" download></a><a class="download gzip" download></a></span>`;
  d.querySelector('b').textContent = o.name;
  d.querySelector('.meta').textContent = `Z${m.minzoom}–Z${m.maxzoom} · ${(m.format || 'png').toUpperCase()} · ${fmtBytes(o.size)} · ${m.hk_geotiles_resampling || ''}/${m.hk_geotiles_sharpen || ''} · ${o.path}`;
  d.querySelector('.download.geojson').remove();
  const raw = d.querySelector('.download.raw');
  raw.href = o.download;
  raw.textContent = t('原始', 'Raw');
  raw.title = t('下載未壓縮 MBTiles', 'Download uncompressed MBTiles');
  raw.onclick = e => e.stopPropagation();
  const gzip = d.querySelector('.download.gzip');
  gzip.href = o.download_gzip;
  gzip.textContent = 'GZIP';
  gzip.title = t('下載 gzip 壓縮 MBTiles（.gz）', 'Download gzip-compressed MBTiles (.gz)');
  gzip.onclick = e => e.stopPropagation();
  d.onclick = () => { showOverlay(o); $$('#outputs .item').forEach(x => x.classList.remove('active')); d.classList.add('active'); };
  return d;
}
function syncMapCamera(from, to, pitch) {
  if (!from || !to || S.syncingMap) return;
  S.syncingMap = true;
  const camera = { center: from.getCenter(), zoom: from.getZoom(), bearing: from.getBearing() };
  // 2D movement must not flatten the independent 3D terrain camera.
  if (typeof pitch === 'number') camera.pitch = pitch;
  to.jumpTo(camera);
  S.syncingMap = false;
}

function ensureMap3d() {
  if (S.map3dReady) return S.map3dReady;
  if (!S.overlay || S.overlay.metadata.hk_geotiles_elevation !== 'terrain-rgb') return false;
  const main = S.map;
  const m = S.map3d = new maplibregl.Map({
    container: 'map3d', style: { version: 8, sources: {}, layers: [] },
    center: main.getCenter(), zoom: main.getZoom(), bearing: main.getBearing(), pitch: 60,
    maxZoom: 22, minZoom: 0, attributionControl: { compact: true },
  });
  m.addControl(new maplibregl.NavigationControl({ visualizePitch: true }), 'top-right');
  m.addControl(new maplibregl.ScaleControl({ unit: 'metric' }), 'bottom-left');
  m.on('move', () => { if (S.map3dReady && S.viewMode === 'split') syncMapCamera(S.map3d, S.map); });
  m.on('dragstart', () => setTerrainRotation(false));
  m.on('rotatestart', () => setTerrainRotation(false));
  m.on('load', () => {
    const o = S.overlay;
    if (!o) return;
    const md = o.metadata;
    const b = (md.bounds || '').split(',').map(Number);
    const bounds = b.length === 4 && b.every(Number.isFinite) && b[0] <= b[2] && b[1] <= b[3] ? b : undefined;
    const minzoom = Number(md.minzoom) || 0;
    const maxzoom = Number(md.maxzoom) || 22;
    const opts = { tiles: [location.origin + o.tiles], tileSize: 256, minzoom, maxzoom, bounds, attribution: md.attribution };
    m.addSource('overlay-dem', { ...opts, type: 'raster-dem', encoding: 'mapbox' });
    m.addSource('overlay-image', { ...opts, type: 'raster' });
    m.addLayer({ id: 'terrain-shade', type: 'hillshade', source: 'overlay-dem', paint: { 'hillshade-exaggeration': 0.45 } });
    m.setTerrain({ source: 'overlay-dem', exaggeration: +$('#terrain-exaggeration').value });
    m.setPaintProperty('terrain-shade', 'hillshade-exaggeration', 0.45);
    S.map3dReady = true;
    syncMapCamera(main, m, false);
    if (S.rotating3d) setTerrainRotation(true);
  });
  m.on('error', e => console.warn('3D map:', e.error?.message || e));
  return true;
}

function setViewMode(mode, fit = false) {
  if (!S.overlay || S.overlay.metadata.hk_geotiles_elevation !== 'terrain-rgb') mode = '2d';
  if (!['2d', 'split', '3d'].includes(mode)) mode = '2d';
  if (mode !== '2d' && !ensureMap3d()) return;
  const previous = S.viewMode;
  S.viewMode = mode;
  $('#map-views').dataset.mode = mode;
  $('#map3d').hidden = mode === '2d';
  $('#terrain-3d').checked = mode !== '2d';
  $('#terrain-scale').hidden = mode === '2d';
  $('#terrain-view').hidden = mode === '2d';
  $$('[data-view-mode]').forEach(b => b.classList.toggle('on', b.dataset.viewMode === mode));
  if (mode === '2d') setTerrainRotation(false);
  S.map?.setTerrain(null);
  if (mode !== '2d') {
    if (previous === '2d') S.map.easeTo({ pitch: 0, duration: 0 });
    if (S.map3dReady) syncMapCamera(S.map, S.map3d);
  }
  requestAnimationFrame(() => { S.map?.resize(); S.map3d?.resize(); });
  if (fit && S.map3dReady) syncMapCamera(S.map, S.map3d);
}

function mbtilesBounds(md) {
  const b = String(md?.bounds || '').split(',').map(Number);
  return b.length === 4 && b.every(Number.isFinite) && b[0] < b[2] && b[1] < b[3] ? b : null;
}

function fitMbtilesBounds(map, md, duration = 0) {
  const b = mbtilesBounds(md);
  if (!map || !b) return false;
  const parsedMax = Number(md.maxzoom);
  const maxZoom = Number.isFinite(parsedMax) ? Math.max(0, parsedMax) : 22;
  map.fitBounds([[b[0], b[1]], [b[2], b[3]]], { padding: 40, maxZoom, duration });
  return true;
}

function showOverlay(o, fit = true) {
  const m = S.map;
  if (!m) return;
  if (fit) revealMap();
  // An output scan refreshes metadata and URLs, not the user's terrain camera.
  // Updating in place avoids initial-pitch flashes and initial-view resets.
  if (S.overlay?.path === o.path) {
    const tiles = [location.origin + o.tiles];
    const apply = target => {
      if (!target) return;
      for (const id of ['overlay', 'overlay-dem', 'overlay-image']) {
        const source = target.getSource(id);
        if (source) source.tiles = tiles;
      }
    };
    apply(m);
    apply(S.map3d);
    S.overlay = o;
    $('#overlay-name').textContent = o.name;
    $('#xyz-url').textContent = location.origin + o.tiles;
    if (fit) {
      fitMbtilesBounds(m, o.metadata);
      fitMbtilesBounds(S.map3d, o.metadata);
    }
    return;
  }
  // Rebuilding a DEM while its style/tiles are settling can reset the camera.
  // Keep the latest request and apply it once the terrain is stable.
  if (!fit && S.overlay?.path === o.path && (!m.isStyleLoaded() || !m.areTilesLoaded())) {
    if (S.overlayRefreshPending) return;
    S.overlayRefreshPending = true;
    m.once('idle', () => {
      S.overlayRefreshPending = false;
      if (S.overlay?.path === o.path) showOverlay(o, false);
    });
    return;
  }
  m.stop();
  const restore = !fit && S.overlay?.path === o.path ? {
    camera: { center: m.getCenter(), zoom: m.getZoom(), bearing: m.getBearing(), pitch: m.getPitch() },
    terrain3d: $('#terrain-3d').checked,
    exaggeration: +$('#terrain-exaggeration').value,
    rotating: S.rotating3d,
  } : null;
  const previousMode = restore?.terrain3d ? S.viewMode : '2d';
  removeOverlay(!!restore);
  const md = o.metadata, b = (md.bounds || '').split(',').map(Number);
  const validBounds = b.length === 4 && b.every(Number.isFinite) && b[0] <= b[2] && b[1] <= b[3];
  const parsedMin = Number(md.minzoom), parsedMax = Number(md.maxzoom);
  const minzoom = Number.isFinite(parsedMin) ? Math.max(0, parsedMin) : 0;
  const maxzoom = Number.isFinite(parsedMax) ? Math.max(minzoom, parsedMax) : 22;
  const terrain = md.hk_geotiles_elevation === 'terrain-rgb';
  m.addSource('overlay', { type: 'raster', tiles: [location.origin + o.tiles], tileSize: 256, minzoom, maxzoom, bounds: validBounds ? b : undefined, attribution: md.attribution });
  m.addLayer({ id: 'overlay', type: 'raster', source: 'overlay', paint: { 'raster-opacity': +$('#overlay-opacity').value, 'raster-resampling': 'linear' } }, 'index-fill');
  if (terrain) {
    // Elevation bytes remain available for opt-in 3D, but the default map is a
    // normal 2D raster layer just like imagery and historical maps.
    m.addSource('overlay-dem', { type: 'raster-dem', tiles: [location.origin + o.tiles], tileSize: 256, encoding: 'mapbox', minzoom, maxzoom, bounds: validBounds ? b : undefined, attribution: md.attribution });
  }
  S.overlay = o;
  $('#overlay-ctl').hidden = false;
  $('#overlay-opacity').hidden = false;
  const terrain3d = terrain && restore?.terrain3d !== false;
  $('#terrain-toggle').hidden = !terrain;
  $('#overlay-name').textContent = o.name;
  $('#xyz-url').textContent = location.origin + o.tiles;
  if (restore) {
    m.jumpTo(restore.camera);
  } else if (fit) {
    fitMbtilesBounds(m, md);
  }
  setViewMode(previousMode, true);
  if (restore?.rotating) setTerrainRotation(true);
}
function removeOverlay(preserveCamera = false) {
  const m = S.map;
  if (!m) return;
  setTerrainRotation(false);
  m.setTerrain(null);
  if (m.getLayer('overlay')) m.removeLayer('overlay');
  if (m.getSource('overlay-dem')) m.removeSource('overlay-dem');
  if (m.getSource('overlay')) m.removeSource('overlay');
  S.overlay = null; $('#overlay-ctl').hidden = true;
  if (!preserveCamera) {
    $('#terrain-3d').checked = false;
    $('#terrain-toggle').hidden = true; $('#terrain-scale').hidden = true;
    $('#overlay-opacity').hidden = false;
  }
  $('#terrain-view').hidden = true;
  $('#map-views').dataset.mode = '2d';
  $('#map3d').hidden = true;
  S.viewMode = '2d';
  if (S.map3d) { S.map3d.remove(); S.map3d = null; S.map3dReady = false; }
}

function setTerrainRotation(on) {
  cancelAnimationFrame(S.rotationFrame);
  S.rotating3d = on && S.overlay?.metadata.hk_geotiles_elevation === 'terrain-rgb';
  S.rotationTime = 0;
  const button = $('#terrain-rotate');
  button.classList.toggle('on', S.rotating3d);
  button.setAttribute('aria-pressed', String(S.rotating3d));
  if (!S.rotating3d) return;
  const rotate = time => {
    if (!S.rotating3d) return;
    if (S.rotationTime && S.map3dReady) {
      const dt = Math.min(time - S.rotationTime, 100);
      // Rotate only the terrain camera; do not refit or alter zoom/centre/pitch.
      S.map3d.jumpTo({ bearing: S.map3d.getBearing() + dt * 0.006 });
    }
    S.rotationTime = time;
    S.rotationFrame = requestAnimationFrame(rotate);
  };
  S.rotationFrame = requestAnimationFrame(rotate);
}

// ---------------------------------------------------------------- local scan
async function localScan() {
  const j = await api('/api/local/scan', { config: S.cfg });
  const feats = j.files.filter(f => f.ring).map(f => ({ type: 'Feature', properties: { name: f.name, crs: f.crs }, geometry: { type: 'Polygon', coordinates: [f.ring] } }));
  setFootprints('local', feats); fitFeatures(feats);
  const shown = j.files.slice(0, 200);
  const items = shown.map(f => {
    const d = document.createElement('div');
    d.className = 'item';
    d.innerHTML = '<div class="grow"><div></div><div class="meta"></div></div>';
    d.querySelector('.grow div').textContent = f.name;
    const meta = d.querySelector('.meta');
    if (f.error) { meta.className = 'err'; meta.textContent = f.error; }
    else meta.textContent = `${f.width}×${f.height} · ${f.crs} · ${f.pixel.toPrecision(3)} ${f.crs === 'EPSG:4326' ? '°' : 'm'}/px${f.urban ? ' · ' + f.urban : ''}`;
    d.onclick = () => f.ring && fitFeatures([{ geometry: { coordinates: [f.ring] } }]);
    return d;
  });
  if (j.files.length > shown.length) {
    const note = document.createElement('div');
    note.className = 'item muted';
    note.textContent = t(`全部 ${j.files.length} 個 GeoTIFF 均已掃描並顯示於地圖；此清單只顯示首 200 個。`, `All ${j.files.length} GeoTIFFs were scanned and shown on the map; this list shows the first 200.`);
    items.unshift(note);
  }
  $('#local-list').replaceChildren(...items);
  toast(t(`找到 ${j.files.length} 個 GeoTIFF`, `Found ${j.files.length} GeoTIFFs`));
}

// ---------------------------------------------------------------- file browser
const Browser = { target: null, mode: 'dir', sel: null };
async function browse(target, mode) {
  Browser.target = target; Browser.mode = mode; Browser.sel = null;
  const cur = mode === 'mbtiles'
    ? S.cfg.work
    : target.startsWith('#') ? $(target).value : (Array.isArray(S.cfg[target]) ? S.cfg[target].at(-1) : S.cfg[target]);
  $('#browser').showModal();
  await browserGo(cur || '');
}
async function browserGo(path) {
  let j;
  try { j = await api('/api/fs/list', { path }); } catch (e) { if (path) { const parent = path.replace(/[\\/][^\\/]*$/, ''); return browserGo(parent === path ? '' : parent); } throw e; }
  $('#browser-path').value = j.path;
  Browser.parent = j.parent; Browser.sel = null;
  $('#browser-hint').textContent = Browser.mode === 'mbtiles'
    ? t('選取 .mbtiles，雙擊或按「預覽」', 'Select a .mbtiles file, then double-click or Preview')
    : Browser.mode === 'file' ? t('選取檔案後按「選擇」', 'Select a file, then Choose') : t('可選取檔案，或使用目前資料夾', 'Select a file, or use the current folder');
  $('#browser-pick').textContent = Browser.mode === 'mbtiles' ? t('預覽', 'Preview') : Browser.mode === 'file' ? t('選擇', 'Choose') : t('選擇所選／此資料夾', 'Use selection / this folder');
  $('#browser-list').replaceChildren(...j.entries.filter(e => e.dir || (Browser.mode === 'mbtiles' ? e.name.toLowerCase().endsWith('.mbtiles') : Browser.mode !== 'dir')).map(e => {
    const li = document.createElement('li');
    li.innerHTML = `<span>${e.dir ? '📁' : '🗺'}</span><span class="n"></span><span class="size">${e.dir ? '' : fmtBytes(e.size || 0)}</span>`;
    li.querySelector('.n').textContent = e.name;
    li.onclick = () => { $$('#browser-list li').forEach(x => x.classList.remove('sel')); li.classList.add('sel'); Browser.sel = e.path; };
    li.ondblclick = () => e.dir ? guard(browserGo)(e.path) : pickPath(e.path);
    return li;
  }));
}
function pickPath(p) {
  if (Browser.mode === 'mbtiles') {
    if (!p || !p.toLowerCase().endsWith('.mbtiles')) return toast(t('請選擇 .mbtiles 檔案', 'Choose a .mbtiles file'), true);
    return guard(openMbtiles)(p);
  }
  const tg = Browser.target;
  if (tg.startsWith('#')) {
    $(tg).value = p;
    if (tg === '#manage-dir') guard(() => loadManagedFiles(p))();
  }
  else if (Browser.mode === 'append') { const v = [...(S.cfg[tg] || [])]; if (!v.includes(p)) v.push(p); setCfg(tg, v, { write: true }); }
  else setCfg(tg, p, { write: true });
  $('#browser').close();
}

// ---------------------------------------------------------------- town crop
function cropBox() { return ['l', 't', 'r', 'b'].map(k => parseInt($('#crop-' + k).value, 10)); }
function setCropBox(b) { ['l', 't', 'r', 'b'].forEach((k, i) => { $('#crop-' + k).value = b[i]; }); drawCrop(); }
function drawCrop() {
  const c = S.crop; if (!c) return;
  const cv = $('#crop-canvas'), ctx = cv.getContext('2d');
  ctx.drawImage(c.img, 0, 0);
  const [l, tp, r, b] = cropBox(), s = c.img.width / c.width;
  if ([l, tp, r, b].every(Number.isFinite)) {
    ctx.fillStyle = 'rgba(200,0,60,.35)';
    ctx.fillRect(0, 0, cv.width, tp * s); ctx.fillRect(0, b * s, cv.width, cv.height - b * s);
    ctx.fillRect(0, tp * s, l * s, (b - tp) * s); ctx.fillRect(r * s, tp * s, cv.width - r * s, (b - tp) * s);
    ctx.strokeStyle = '#c2255c'; ctx.lineWidth = Math.max(1, cv.width / 600); ctx.strokeRect(l * s, tp * s, (r - l) * s, (b - tp) * s);
  }
  const ok = [l, tp, r, b].every(Number.isFinite) && l >= 0 && tp >= 0 && l < r && tp < b && r <= c.width && b <= c.height;
  $('#crop-run').disabled = !ok;
  $('#crop-info').textContent = `${c.width} × ${c.height} px · ${c.crs}` + (ok ? t(` · 裁後 ${r - l} × ${b - tp}`, ` · result ${r - l} × ${b - tp}`) : '');
}
async function cropLoad() {
  const p = $('#crop-src').value.trim();
  if (!p) throw new Error(t('請選取 GeoTIFF', 'Choose a GeoTIFF'));
  const j = await api('/api/crop/preview', { path: p, hk80: S.cfg.hk80 });
  const img = new Image();
  await new Promise((ok, err) => { img.onload = ok; img.onerror = err; img.src = j.preview; });
  S.crop = { ...j, img };
  const cv = $('#crop-canvas'); cv.width = img.width; cv.height = img.height;
  $('#crop-wrap').hidden = false; $('#crop-suggest').disabled = false;
  setCropBox([0, 0, j.width, j.height]);
}
function bindCropCanvas() {
  const cv = $('#crop-canvas'); let a = null;
  const pt = e => { const r = cv.getBoundingClientRect(), c = S.crop; return [Math.round((e.clientX - r.left) / r.width * c.width), Math.round((e.clientY - r.top) / r.height * c.height)].map((v, i) => Math.max(0, Math.min(v, i ? c.height : c.width))); };
  cv.addEventListener('pointerdown', e => { if (!S.crop) return; a = pt(e); cv.setPointerCapture(e.pointerId); });
  cv.addEventListener('pointermove', e => { if (!a) return; const b = pt(e); setCropBox([Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[0], b[0]), Math.max(a[1], b[1])]); });
  cv.addEventListener('pointerup', () => { a = null; });
  ['l', 't', 'r', 'b'].forEach(k => $('#crop-' + k).addEventListener('input', drawCrop));
}

// ---------------------------------------------------------------- boot
async function loadCatalogs() {
  S.catalogs = await api('/api/catalogs', { config: S.cfg });
  renderHistorical(); renderSurveyYears(); renderTownEditions();
}

async function bootWorkspace() {
  const st = await api('/api/state');
  const localTheme = localStorage.getItem('hkgeotiles.theme');
  const localBase = localStorage.getItem('hkgeotiles.basemap');
  const localWorkspace = sessionStorage.getItem('hkgeotiles.workspace');
  const sharedUi = st.ui && typeof st.ui === 'object' ? st.ui : {};
  const theme = ['dark', 'light'].includes(sharedUi.theme)
    ? sharedUi.theme
    : (localTheme || (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'));
  S.lang = ['zh', 'en'].includes(sharedUi.lang)
    ? sharedUi.lang
    : (localStorage.getItem('hkgeotiles.lang') || 'zh');
  document.documentElement.dataset.theme = theme;
  localStorage.setItem('hkgeotiles.theme', theme);
  localStorage.setItem('hkgeotiles.lang', S.lang);
  const savedBase = sharedUi.basemap || localBase;
  $('#basemap').value = BASEMAPS[savedBase] ? savedBase : 'landsd';
  S.sharedWorkspace = ['split', 'panel', 'map'].includes(sharedUi.workspace)
    ? sharedUi.workspace
    : localWorkspace;
  S.defaults = st.defaults;
  S.deploymentMode = st.mode || (st.public ? 'server' : 'standalone');
  S.uploadRoot = st.upload_root || '';
  if (S.uploadRoot) $('#local-upload-status').textContent = t(`ZIP 圖源將儲存於：${S.uploadRoot}`, `ZIP sources will be stored in: ${S.uploadRoot}`);
  S.catalogs = { survey: [], historical: st.historical || [] };
  $('#version').textContent = 'v' + st.version;
  let saved = st.settings;
  if (!saved || typeof saved !== 'object') {
    saved = {};
    try { saved = JSON.parse(localStorage.getItem(STORE) || '{}'); } catch { /* ignore */ }
  }
  if (st.public && !String(saved.work || '').startsWith('/private/')) saved.work = st.defaults.work;
  S.cfg = { ...st.defaults, ...saved };
  localStorage.setItem(STORE, JSON.stringify(S.cfg));
  bindForm(); writeAll(); applyLang(); renderTownEditions();
  if (!st.settings) scheduleSettingsSave();
  window.addEventListener('pagehide', () => persistSettings(true));
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden') persistSettings(true);
  });

  $$('.tabs button').forEach(b => b.onclick = () => {
    $$('.tabs button').forEach(x => x.classList.toggle('active', x === b));
    $$('.pane').forEach(p => p.classList.toggle('active', p.dataset.pane === b.dataset.tab));
    $('.side').classList.toggle('tools-active', b.dataset.tab === 'tools');
    if (b.dataset.tab === 'output') guard(loadOutputs)();
    if (b.dataset.tab === 'tools') guard(loadWfsPanel)();
    if (b.dataset.tab === 'security') guard(loadSecurity)();
  });
  $('#security-refresh').onclick = guard(loadSecurity);
  $('#ip-block-form').onsubmit = guard(async event => {
    event.preventDefault();
    const ip = $('#block-ip').value.trim();
    const status = await api('/api/security');
    if (ip === status.client_ip && !confirm(t('這是目前管理員連線 IP。封鎖後目前連線將失去存取。繼續？', 'This is your current admin IP. Blocking it will cut off this session. Continue?'))) return;
    await api('/api/security/blocks', {
      ip,
      duration_seconds: Number($('#block-duration').value),
      reason: $('#block-reason').value.trim(),
    });
    $('#ip-block-form').reset();
    await loadSecurity();
    toast(t('IP 已封鎖', 'IP blocked'));
  });
  $('#lang').onclick = () => { S.lang = S.lang === 'en' ? 'zh' : 'en'; localStorage.setItem('hkgeotiles.lang', S.lang); applyLang(); scheduleSettingsSave(); };
  $('#theme').onclick = () => { const d = document.documentElement; d.dataset.theme = d.dataset.theme === 'dark' ? 'light' : 'dark'; localStorage.setItem('hkgeotiles.theme', d.dataset.theme); S.map?.setPaintProperty('bg', 'background-color', d.dataset.theme === 'dark' ? '#11161c' : '#eef1f4'); scheduleSettingsSave(); };
  $('#logout').onclick = guard(async () => { await api('/api/auth/logout', {}); localStorage.removeItem('hkgeotiles.app-token'); S.token = ''; location.href = '/'; });
  $('#basemap').onchange = () => setBasemap();
  $('#hist-filter').oninput = renderHistorical;
  $$('.draw').forEach(b => b.onclick = () => setMode(S.mode === 'bbox' ? null : 'bbox'));
  $('#pick-tile').onclick = () => setMode(S.mode === 'tile' ? null : 'tile');
  document.addEventListener('keydown', e => { if (e.key === 'Escape' && S.mode) setMode(null); });
  $$('[data-browse]').forEach(b => b.onclick = guard(() => browse(b.dataset.browse, b.dataset.browseMode)));
  $('#browser-up').onclick = guard(() => Browser.parent && browserGo(Browser.parent));
  $('#browser-go').onclick = guard(() => browserGo($('#browser-path').value));
  $('#browser-path').onkeydown = e => { if (e.key === 'Enter') { e.preventDefault(); guard(browserGo)($('#browser-path').value); } };
  $('#browser-pick').onclick = () => { if ((Browser.mode === 'file' || Browser.mode === 'mbtiles') && !Browser.sel) return toast(t('請先選取檔案', 'Select a file first'), true); pickPath(Browser.sel || $('#browser-path').value); };

  $('#preview').onclick = guard(async () => {
    $('#preview').disabled = true;
    try { setPlan(await api('/api/preview', { config: S.cfg })); } finally { $('#preview').disabled = false; }
  });
  $('#start').onclick = guard(() => runAction('run'));
  $('#pack').onclick = guard(() => runAction('pack'));
  $('#stop').onclick = guard(() => api('/api/stop', {}));
  $('#quality-run').onclick = guard(() => runAction('quality'));
  $('#refresh-index').onclick = guard(() => runAction('refresh'));
  $('#local-scan').onclick = guard(localScan);
  const localUploadInput = $('#local-upload-zip-file');
  $('#local-upload-zip').onclick = () => {
    localUploadInput.value = '';
    localUploadInput.click();
  };
  localUploadInput.onchange = guard(() => uploadLocalZip(localUploadInput.files?.[0]));
  const localUploadDrop = $('#local-source-upload');
  for (const eventName of ['dragenter', 'dragover']) {
    localUploadDrop.addEventListener(eventName, event => {
      event.preventDefault();
      localUploadDrop.classList.add('dragging');
    });
  }
  for (const eventName of ['dragleave', 'drop']) {
    localUploadDrop.addEventListener(eventName, event => {
      event.preventDefault();
      localUploadDrop.classList.remove('dragging');
    });
  }
  localUploadDrop.addEventListener('drop', guard(event => uploadLocalZip(event.dataTransfer?.files?.[0])));
  $('#outputs-refresh').onclick = guard(loadOutputs);
  $('#wfs-refresh').onclick = guard(loadWfsPanel);
  $('#wfs-upload').onclick = () => {
    const input = $('#wfs-upload-file');
    input.value = '';
    input.onchange = guard(() => stageWfsDataset(input.files?.[0]));
    input.click();
  };
  $('#wfs-publish').onclick = guard(() => uploadWfsDataset());
  $('#wfs-add-local').onclick = guard(async () => {
    if (!S.wfsPendingFile) return;
    await importCustomGeojsonFiles([S.wfsPendingFile]);
    clearWfsDataset();
    $('.file-manager').open = true;
    $('#custom-geojson-title').scrollIntoView({ behavior: 'smooth', block: 'nearest' });
  });
  $('#wfs-cancel').onclick = () => {
    clearWfsDataset();
    $('#wfs-upload-status').textContent = '';
  };
  const customChoose = $('#custom-geojson-choose');
  const customInput = $('#custom-geojson-file');
  customChoose.onclick = () => {
    customInput.value = '';
    customInput.click();
  };
  customInput.onchange = guard(() => importCustomGeojsonFiles(customInput.files));
  const customDrop = $('#custom-geojson-drop');
  for (const eventName of ['dragenter', 'dragover']) {
    customDrop.addEventListener(eventName, event => {
      event.preventDefault();
      customDrop.classList.add('dragging');
    });
  }
  for (const eventName of ['dragleave', 'drop']) {
    customDrop.addEventListener(eventName, event => {
      event.preventDefault();
      customDrop.classList.remove('dragging');
    });
  }
  customDrop.addEventListener('drop', guard(event => importCustomGeojsonFiles(event.dataTransfer.files)));
  const wfsDrop = $('#wfs-drop');
  for (const eventName of ['dragenter', 'dragover']) {
    wfsDrop.addEventListener(eventName, event => {
      event.preventDefault();
      wfsDrop.classList.add('dragging');
    });
  }
  for (const eventName of ['dragleave', 'drop']) {
    wfsDrop.addEventListener(eventName, event => {
      event.preventDefault();
      wfsDrop.classList.remove('dragging');
    });
  }
  wfsDrop.addEventListener('drop', guard(event => stageWfsDataset(event.dataTransfer?.files?.[0])));
  $('#upload-mbtiles').onclick = guard(() => pickAndUpload('/api/upload/mbtiles', '#upload-mbtiles-file'));
  $('#upload-gzip').onclick = guard(() => pickAndUpload('/api/upload/gzip', '#upload-gzip-file'));
  $('#upload-zip').onclick = guard(() => pickAndUpload('/api/upload/zip', '#upload-zip-file'));
  $('#manage-dir').value = S.cfg.work;
  $('#manage-dir').addEventListener('change', guard(() => loadManagedFiles()));
  $('#manage-refresh').onclick = guard(() => loadManagedFiles());
  $('#manage-select-all').onchange = event => {
    manageSelection.clear();
    $$('#manage-items .manage-select').forEach(box => {
      box.checked = event.target.checked;
      if (box.checked) {
        const row = box.closest('.manage-row');
        manageSelection.add(row.dataset.path);
      }
      box.closest('.manage-row').classList.toggle('selected', box.checked);
    });
    updateManageSelection();
  };
  $('#manage-delete-selected').onclick = guard(async () => {
    const paths = [...manageSelection];
    if (!paths.length) return;
    if (!confirm(t(`將所選 ${paths.length} 個檔案／資料夾移至可還原垃圾箱？`, `Move ${paths.length} selected file(s)/folder(s) to recoverable trash?`))) return;
    const result = await api('/api/manage/delete-batch', { paths });
    await loadManagedFiles();
    await loadOutputs();
    toast(t(`已移至垃圾箱 ${result.deleted} 項`, `Moved ${result.deleted} item(s) to trash`));
  });
  $('#manage-empty-trash').onclick = guard(async () => {
    if (!confirm(t('永久清空此資料夾的垃圾箱？此操作無法還原。', 'Permanently empty this folder’s trash? This cannot be undone.'))) return;
    const result = await api('/api/manage/empty-trash', { path: $('#manage-dir').value });
    await loadManagedFiles();
    toast(t(`已永久刪除 ${result.removed} 個項目`, `Permanently deleted ${result.removed} item(s)`));
  });
  $('#manage-up').onclick = guard(() => {
    const parent = $('#manage-dir').value.replace(/[\\/][^\\/]+$/, '');
    if (parent) return loadManagedFiles(parent);
  });
  $('#open-mbtiles').onclick = guard(() => browse('preview-mbtiles', 'mbtiles'));
  $('#open-work').onclick = guard(async () => {
    const opened = await api('/api/open', { path: S.cfg.work });
    toast(t(`已開啟：${opened.path}`, `Opened: ${opened.path}`));
    scheduleOutputsScan();
  });
  $('#overlay-opacity').oninput = e => S.map.getLayer('overlay') && S.map.setPaintProperty('overlay', 'raster-opacity', +e.target.value);
  $$('[data-view-mode]').forEach(b => b.onclick = () => setViewMode(b.dataset.viewMode));
  $('#terrain-exaggeration').oninput = e => {
    if (S.map3dReady && S.viewMode !== '2d') S.map3d.setTerrain({ source: 'overlay-dem', exaggeration: +e.target.value });
  };
  $('#terrain-top').onclick = () => {
    setTerrainRotation(false);
    S.map3d?.stop();
    // Top view only changes pitch: never reset zoom or centre.
    S.map3d?.jumpTo({ pitch: 0 });
  };
  $('#terrain-rotate').onclick = () => setTerrainRotation(!S.rotating3d);
  S.map?.on('move', () => { if (S.map3dReady && S.viewMode !== '2d') syncMapCamera(S.map, S.map3d); });
  S.map?.on('dragstart', () => setTerrainRotation(false));
  S.map?.on('rotatestart', () => setTerrainRotation(false));
  $('#overlay-off').onclick = () => { removeOverlay(); $$('#outputs .item').forEach(x => x.classList.remove('active')); };
  $('#overlay-zoom').onclick = () => S.overlay && showOverlay(S.overlay);
  $('#dock-toggle').onclick = () => expandDock($('#dock').classList.contains('collapsed'));
  $$('.view-switch button').forEach(b => b.onclick = () => {
    sessionStorage.setItem('hkgeotiles.workspace', b.dataset.workspace);
    applyWorkspaceLayout();
    scheduleSettingsSave();
  });
  applyWorkspaceLayout(S.sharedWorkspace);
  compactWorkspace.addEventListener('change', () => applyWorkspaceLayout());
  expandDock(!compactWorkspace.matches);

  $('#export-cfg').onclick = () => {
    const a = document.createElement('a');
    a.href = URL.createObjectURL(new Blob([JSON.stringify(S.cfg, null, 2)], { type: 'application/json' }));
    a.download = 'hkgeotiles-job.json'; a.click();
  };
  $('#import-cfg').onclick = () => $('#import-file').click();
  $('#import-file').onchange = guard(async e => { const f = e.target.files[0]; if (!f) return; S.cfg = { ...S.defaults, ...JSON.parse(await f.text()) }; save(); writeAll(); loadIndex(); toast(t('已匯入設定', 'Settings imported')); });
  $('#reset-cfg').onclick = () => { if (confirm(t('重設全部設定？', 'Reset all settings?'))) { S.cfg = { ...S.defaults }; save(); writeAll(); loadIndex(); } };

  $('#crop-load').onclick = guard(cropLoad);
  $('#crop-suggest').onclick = guard(async () => {
    const j = await api('/api/crop/suggest', { path: S.crop.path, fingerprint: S.crop.fingerprint, hk80: S.cfg.hk80 });
    if (j.box) setCropBox(j.box);
    toast(j.reason, !j.box);
  });
  $('#crop-run').onclick = guard(() => runAction('crop', { source: S.crop.path, box: cropBox(), fingerprint: S.crop.fingerprint, urban_id: $('#town-edition').value }));
  bindCropCanvas();

  initMap();
  guard(loadCatalogs)();
  guard(loadOutputs)();
  guard(loadManagedFiles)();
  guard(loadServerStatus)();
  setInterval(() => {
    if ($('.tabs button[data-tab="output"]')?.classList.contains('active')) guard(loadOutputs)();
  }, 5000);
  setInterval(() => {
    guard(loadServerStatus)();
    if ($('.tabs button[data-tab="security"]')?.classList.contains('active')) guard(loadSecurity)();
  }, 15000);
  poll();
}

async function boot() {
  S.token = localStorage.getItem('hkgeotiles.app-token') || '';
  const session = await api('/api/auth/session');
  if (!session.authenticated) {
    applyLang();
    $('#login-mode-hint').textContent = session.mode === 'server'
      ? t('此伺服器要求管理員密碼。登入以管理圖磚、WFS 服務及轉磚工作。', 'This server requires an administrator password. Sign in to manage tile services, WFS, and processing jobs.')
      : t('此獨立版本已設定管理員密碼。登入以管理圖磚、服務及轉磚工作。', 'This standalone instance has an administrator password configured. Sign in to manage tiles, services, and processing jobs.');
    const dialog = $('#admin-login');
    dialog.showModal();
    $('#admin-reveal').onclick = () => {
      const input = $('#admin-password');
      input.type = input.type === 'password' ? 'text' : 'password';
    };
    $('#login-form').onsubmit = async event => {
      event.preventDefault();
      const error = $('#login-error');
      error.hidden = true;
      try {
        const result = await api('/api/auth/login', { password: $('#admin-password').value.trim() });
        S.token = result.token;
        localStorage.setItem('hkgeotiles.app-token', S.token);
        const session = await api('/api/auth/session');
        if (!session.authenticated) throw new Error('login session could not be established');
        location.assign('/tool');
      } catch (e) {
        const invalid = /password/i.test(e.message);
        error.textContent = invalid
          ? t('密碼不正確，請向此伺服器管理員取得最新密碼。', 'Incorrect password. Ask the server administrator for the current password.')
          : t('登入失敗，請稍後重試。', 'Sign-in failed. Please try again.');
        error.hidden = false;
      }
    };
    return;
  }
  S.token = session.token || '';
  await bootWorkspace();
}

document.addEventListener('DOMContentLoaded', () => guard(boot)());
