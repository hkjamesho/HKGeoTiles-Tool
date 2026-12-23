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

  const form = document.querySelector('#home-login');
  const storedToken = localStorage.getItem('hkgeotiles.app-token') || '';
  document.querySelector('#home-reveal').onclick = () => {
    const input = document.querySelector('#home-password');
    const reveal = input.type === 'password';
    input.type = reveal ? 'text' : 'password';
    document.querySelector('#home-reveal').textContent = reveal ? 'Hide' : 'Show';
  };
  fetch('/api/auth/session', {
    cache: 'no-store',
    credentials: 'include',
    headers: storedToken ? { authorization: `Bearer ${storedToken}` } : {},
  })
    .then(response => response.json())
    .then(session => {
      if (!session.authenticated) return;
      form.querySelector('label').textContent = '已登入 / Signed in';
      const password = form.querySelector('input');
      password.disabled = true;
      password.hidden = true;
      const button = form.querySelector('button');
      button.type = 'button';
      button.textContent = 'Open tools ↗';
      button.setAttribute('aria-label', 'Open tools');
      button.onclick = () => { location.href = '/tool'; };
    })
    .catch(() => {});
  form.addEventListener('submit', async event => {
    event.preventDefault();
    const error = document.querySelector('#home-error');
    error.hidden = true;
    const button = form.querySelector('button');
    button.disabled = true;
    try {
      const response = await fetch('/api/auth/login', {
        method: 'POST',
        credentials: 'include',
        cache: 'no-store',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ password: document.querySelector('#home-password').value.trim() }),
      });
      const result = await response.json().catch(() => ({}));
      if (!response.ok) throw new Error(result.error || 'Sign-in failed');
      localStorage.setItem('hkgeotiles.app-token', result.token);
      const sessionResponse = await fetch('/api/auth/session', { cache: 'no-store', credentials: 'include', headers: { authorization: `Bearer ${result.token}` } });
      const session = await sessionResponse.json().catch(() => ({ authenticated: false }));
      if (!session.authenticated) throw new Error('login session could not be established');
      location.assign('/tool');
    } catch (e) {
      const invalid = /password/i.test(e.message);
      error.textContent = invalid
        ? '密碼不正確，請使用最新 Railway 管理員密碼。 / Incorrect password. Use the latest Railway admin password.'
        : '登入失敗，請稍後重試。 / Sign-in failed. Please try again.';
      error.hidden = false;
    } finally {
      button.disabled = false;
    }
  });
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
    document.querySelector('#home-status-detail').textContent = `v${data.version} · ${data.mbtiles} MBTiles · WFS ${data.wfs ? 'ON' : 'OFF'} · ${Number(data.total_tiles || 0).toLocaleString()} tiles`;

    services.replaceChildren();
    const summary = document.createElement('div');
    summary.className = 'geoserver-summary';
    summary.innerHTML = `<div><span>GeoServer</span><b>${data.status.toUpperCase()}</b></div><div><span>MBTiles</span><b>${data.mbtiles}</b></div><div><span>WFS</span><b>${data.wfs ? 'ON' : 'OFF'}</b></div><div><span>Total tiles</span><b>${Number(data.total_tiles || 0).toLocaleString()}</b></div><p>${data.suggestion}</p>`;
    services.append(summary);
    const global = document.createElement('div');
    global.className = 'home-service-global';
    addHomeEndpoint(global, 'XYZ', data.endpoints.xyz);
    addHomeEndpoint(global, 'WMS', data.endpoints.wms);
    addHomeEndpoint(global, 'WMTS', data.endpoints.wmts);
    addHomeEndpoint(global, 'WFS', data.endpoints.wfs);
    if (!data.layers.length) {
      const empty = document.createElement('p');
      empty.className = 'home-service-empty';
      empty.textContent = 'XYZ: no tile layers registered';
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