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
  map.addControl(new maplibregl.NavigationControl({ showCompass: false }), 'top-right');

  const form = document.querySelector('#home-login');
  fetch('/api/auth/session')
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
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ password: document.querySelector('#home-password').value }),
      });
      if (!response.ok) throw new Error('Sign-in failed');
      location.href = '/tool';
    } catch {
      error.textContent = '登入失敗，請檢查密碼。 / Sign-in failed. Check the password.';
      error.hidden = false;
    } finally {
      button.disabled = false;
    }
  });
});