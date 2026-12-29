'use strict';

document.addEventListener('DOMContentLoaded', () => {
  const map = new maplibregl.Map({
    container: 'home-map',
    center: [114.15, 22.35],
    zoom: 9,
    maxZoom: 20,
    attributionControl: { compact: true },
    style: {
      version: 8,
      sources: {
        landsd: {
          type: 'raster',
          tiles: ['https://mapapi.hkmapservice.gov.hk/gs/api/v1.0.0/xyz/basemap/WGS84/{z}/{x}/{y}.png'],
          tileSize: 256,
          maxzoom: 20,
          attribution: '© Lands Department, HKSAR Government',
        },
      },
      layers: [{ id: 'landsd', type: 'raster', source: 'landsd' }],
    },
  });
  map.addControl(new maplibregl.NavigationControl({ showCompass: false }), 'top-left');
  loadPublicServices();
});

async function loadPublicServices() {
  const status = document.querySelector('#home-status');
  const services = document.querySelector('#home-services');
  try {
    const response = await fetch('/public/services');
    if (!response.ok) throw new Error('Service status unavailable');
    const data = await response.json();
    status.dataset.state = data.status;
    document.querySelector('#home-status-text').textContent = data.status.toUpperCase();
    const wfsCollections = data.wfs_layers || [];
    document.querySelector('#home-status-detail').textContent = `v${data.version} · ${data.mbtiles} MBTiles · ${data.wfs_collections || wfsCollections.length} WFS collections · ${Number(data.total_tiles || 0).toLocaleString()} tiles`;

    services.replaceChildren();
    const summary = document.createElement('div');
    summary.className = 'geoserver-summary';
    summary.innerHTML = `<div><span>GeoServer</span><b>${data.status.toUpperCase()}</b></div><div><span>MBTiles</span><b>${data.mbtiles}</b></div><div><span>WFS collections</span><b>${data.wfs_collections || wfsCollections.length}</b></div><div><span>Total tiles</span><b>${Number(data.total_tiles || 0).toLocaleString()}</b></div><p>${data.suggestion}</p>`;
    services.append(summary);
    const global = document.createElement('div');
    global.className = 'home-service-global';
    addHomeEndpoint(global, 'XYZ', data.endpoints.xyz);
    addHomeEndpoint(global, 'WMS', data.endpoints.wms);
    addHomeEndpoint(global, 'WMTS', data.endpoints.wmts);
    addHomeEndpoint(global, 'WFS', data.endpoints.wfs);
    addHomeEndpoint(global, 'WFS data', data.endpoints.wfs_features);
    if (!data.layers.length && !wfsCollections.length) {
      const empty = document.createElement('p');
      empty.className = 'home-service-empty';
      empty.textContent = 'No raster or vector layers registered';
      global.prepend(empty);
    }
    services.append(global);
    for (const layer of data.layers) {
      const row = document.createElement('div');
      row.className = 'home-layer';
      const title = document.createElement('b');
      title.textContent = layer.name;
      row.append(title);
      for (const kind of ['XYZ', 'WMTS', 'WMS', 'WFS']) {
        addHomeEndpoint(row, kind, layer[kind.toLowerCase()]);
      }
      services.append(row);
    }
    for (const collection of wfsCollections) {
      const row = document.createElement('div');
      row.className = 'home-layer home-vector-layer';
      const title = document.createElement('b');
      title.textContent = collection.name;
      const meta = document.createElement('span');
      meta.className = 'home-layer-meta';
      meta.textContent = `${collection.filename || collection.name} · GeoJSON · ${Number(collection.features || 0).toLocaleString()} features`;
      row.append(title, meta);
      addHomeEndpoint(row, 'WFS', collection.wfs);
      services.append(row);
    }
  } catch {
    status.dataset.state = 'offline';
    document.querySelector('#home-status-text').textContent = 'UNAVAILABLE';
    document.querySelector('#home-status-detail').textContent = 'Service status unavailable';
    services.replaceChildren();
    const empty = document.createElement('p');
    empty.className = 'home-service-empty';
    empty.textContent = 'Service endpoints are temporarily unavailable.';
    services.append(empty);
  }
}

function addHomeEndpoint(parent, kind, url) {
  if (!url) return;
  const row = document.createElement('div');
  row.className = 'home-endpoint';
  const label = document.createElement('b');
  label.textContent = kind;
  const link = document.createElement('a');
  link.href = url;
  link.textContent = url;
  link.target = '_blank';
  link.rel = 'noopener';
  const copy = document.createElement('button');
  copy.type = 'button';
  copy.className = 'home-copy';
  copy.textContent = 'Copy';
  copy.setAttribute('aria-label', `Copy ${kind} endpoint`);
  copy.onclick = async () => {
    try {
      await navigator.clipboard.writeText(url);
      copy.textContent = 'Copied';
      setTimeout(() => { copy.textContent = 'Copy'; }, 1400);
    } catch {
      copy.textContent = 'Unavailable';
    }
  };
  row.append(label, link, copy);
  parent.append(row);
}