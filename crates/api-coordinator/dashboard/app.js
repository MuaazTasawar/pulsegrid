'use strict';

// PulseGrid live dashboard.
//
// - Reads /dashboard/stream (Server-Sent Events) with fetch, because the
//   browser's EventSource cannot send the X-API-Key header.
// - Each event is one worker's report for one shard and one alert. The shard
//   is drawn as the rectangle its geohash prefix covers.
// - The operator key lives only in this page's memory. With sign-in (SSO)
//   the browser holds an HttpOnly session cookie instead, which this page
//   cannot read; requests that change something then carry
//   X-PulseGrid-CSRF, which the server requires for cookie sessions.
// - Everything from the server is shown with textContent, never as HTML.

const BASE32 = '0123456789bcdefghjkmnpqrstuvwxyz';
const MAX_ALERTS_SHOWN = 25;

const $ = (id) => document.getElementById(id);
const els = {
  sso: $('sso'),
  signIn: $('sign-in'),
  signOut: $('sign-out'),
  ssoOr: $('sso-or'),
  key: $('key'),
  connect: $('connect'),
  status: $('status'),
  identity: $('identity'),
  sendNote: $('send-note'),
  shape: $('shape'),
  circleControls: $('circle-controls'),
  polygonControls: $('polygon-controls'),
  corners: $('corners'),
  undoCorner: $('undo-corner'),
  clearCorners: $('clear-corners'),
  addShape: $('add-shape'),
  center: $('center'),
  radius: $('radius'),
  radiusLabel: $('radius-label'),
  severity: $('severity'),
  title: $('title'),
  message: $('message'),
  language: $('language'),
  orgControls: $('org-controls'),
  org: $('org'),
  orgNote: $('org-note'),
  translations: $('translations'),
  addTranslation: $('add-translation'),
  expires: $('expires'),
  when: $('when'),
  sendAtControls: $('send-at-controls'),
  sendAt: $('send-at'),
  send: $('send'),
  result: $('result'),
  showDevices: $('show-devices'),
  clearDevices: $('clear-devices'),
  devicesNote: $('devices-note'),
  log: $('log'),
  logNote: $('log-note'),
  keysSection: $('keys-section'),
  keyName: $('key-name'),
  keyMax: $('key-max'),
  keyExpires: $('key-expires'),
  keyOrgControls: $('key-org-controls'),
  keyOrg: $('key-org'),
  createKey: $('create-key'),
  keysNote: $('keys-note'),
  newKey: $('new-key'),
  newKeyValue: $('new-key-value'),
  copyKey: $('copy-key'),
  hideKey: $('hide-key'),
  keysEnded: $('keys-ended'),
  keys: $('keys'),
};

// ---------------------------------------------------------------- the map

const map = L.map('map').setView([24.8607, 67.0011], 11);
L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png', {
  maxZoom: 19,
  attribution: '&copy; OpenStreetMap contributors',
}).addTo(map);

let center = L.latLng(24.8607, 67.0011);
const selection = L.circle(center, {
  radius: Number(els.radius.value),
  color: '#c33',
  weight: 2,
  fillOpacity: 0.08,
  interactive: false,
}).addTo(map);

function formatRadius(meters) {
  return meters >= 1000 ? (meters / 1000).toFixed(1) + ' km' : meters + ' m';
}

function redrawSelection() {
  const radius = Number(els.radius.value);
  selection.setLatLng(center);
  selection.setRadius(radius);
  const at = center.wrap();
  els.center.textContent = at.lat.toFixed(5) + ', ' + at.lng.toFixed(5);
  els.radiusLabel.textContent = formatRadius(radius);
}

// A polygon's edges are straight on this map, and the server delivers to
// exactly what is drawn here (see docs/routing.md). An area may have several
// shapes; clicks add corners to the last. Longitudes are kept as clicked, past
// 180 when the map was moved there, so a shape across that line is drawn whole.
let shapes = [[]];
const outline = L.polygon([], {
  color: '#c33',
  weight: 2,
  fillOpacity: 0.08,
  interactive: false,
}).addTo(map);
// A dot on every corner, so the first one or two clicks show up before there
// is a shape to draw.
const cornerDots = L.layerGroup();
const MAX_CORNERS = 100;
const MAX_ALL_CORNERS = 500;
const MAX_SHAPES = 20;

function isPolygon() { return els.shape.value === 'polygon'; }

function redrawOutline() {
  outline.setLatLngs(shapes.map((corners) => [corners]));
  cornerDots.clearLayers();
  for (const corner of shapes.flat()) {
    L.circleMarker(corner, {
      radius: 4,
      color: '#c33',
      weight: 2,
      fillColor: '#fff',
      fillOpacity: 1,
      interactive: false,
    }).addTo(cornerDots);
  }
  const count = shapes.at(-1).length;
  els.corners.textContent = (shapes.length > 1 ? 'Shape ' + shapes.length + ': ' : '') +
    (count === 0 ? 'no corners yet.' : count + (count === 1 ? ' corner.' : ' corners.'));
  els.addShape.disabled = count < 3 || shapes.length >= MAX_SHAPES;
}

function redrawShape() {
  const polygon = isPolygon();
  els.circleControls.hidden = polygon;
  els.polygonControls.hidden = !polygon;
  selection.setStyle({ opacity: polygon ? 0 : 1, fillOpacity: polygon ? 0 : 0.08 });
  outline.setStyle({ opacity: polygon ? 1 : 0, fillOpacity: polygon ? 0.08 : 0 });
  if (polygon) cornerDots.addTo(map); else cornerDots.remove();
}

map.on('click', (event) => {
  if (isPolygon()) {
    const corners = shapes.at(-1);
    if (corners.length < MAX_CORNERS && shapes.flat().length < MAX_ALL_CORNERS) {
      corners.push(event.latlng);
    }
    redrawOutline();
    return;
  }
  center = event.latlng;
  redrawSelection();
});
els.radius.addEventListener('input', redrawSelection);
els.shape.addEventListener('change', redrawShape);
els.undoCorner.addEventListener('click', () => {
  // With no corner left in the last shape, go back to the one before.
  if (shapes.at(-1).length === 0 && shapes.length > 1) shapes.pop();
  else shapes.at(-1).pop();
  redrawOutline();
});
els.addShape.addEventListener('click', () => { shapes.push([]); redrawOutline(); });
els.clearCorners.addEventListener('click', () => { shapes = [[]]; redrawOutline(); });
redrawSelection();
redrawOutline();
redrawShape();

const NO_AREA = 'Click at least 3 corners for each shape on the map first.';

// The area as the API takes it: a circle's centre and radius, or polygons.
// Also a centre and radius to draw the ripple from.
function selectedArea() {
  if (!isPolygon()) {
    const wrapped = center.wrap();
    return {
      fields: { lat: wrapped.lat, lon: wrapped.lng, radius_meters: Number(els.radius.value) },
      center,
      radius: Number(els.radius.value),
    };
  }
  // A shape started but still without corners does not count.
  const drawn = shapes.filter((corners) => corners.length > 0);
  if (drawn.length === 0 || drawn.some((corners) => corners.length < 3)) return null;
  const middle = L.latLngBounds(drawn.flat()).getCenter();
  return {
    fields: {
      polygons: drawn.map((corners) => corners.map((c) => [c.lat, c.wrap().lng])),
    },
    center: middle,
    radius: Math.max(...drawn.flat().map((c) => map.distance(middle, c))),
  };
}

// The longitude, moved by whole turns to the copy of the world on screen.
function nearView(lon) {
  return lon + 360 * Math.round((map.getCenter().lng - lon) / 360);
}

// ------------------------------------------------------------ shard cells

// The rectangle a geohash prefix covers, as [[south, west], [north, east]].
function geohashBounds(hash) {
  const lat = [-90, 90];
  const lon = [-180, 180];
  let evenBit = true; // geohash starts with a longitude bit
  for (const ch of hash) {
    const value = BASE32.indexOf(ch);
    if (value < 0) return null;
    for (let bit = 4; bit >= 0; bit--) {
      const range = evenBit ? lon : lat;
      const mid = (range[0] + range[1]) / 2;
      if ((value >> bit) & 1) range[0] = mid;
      else range[1] = mid;
      evenBit = !evenBit;
    }
  }
  return [[lat[0], lon[0]], [lat[1], lon[1]]];
}

const shardRects = new Map();

function flashShard(t) {
  let rect = shardRects.get(t.shard_prefix);
  if (!rect) {
    const bounds = geohashBounds(t.shard_prefix);
    if (!bounds) return;
    const shift = nearView(bounds[0][1]) - bounds[0][1];
    for (const corner of bounds) corner[1] += shift;
    rect = L.rectangle(bounds, { color: '#3a6ea5', weight: 1, fillOpacity: 0.04 }).addTo(map);
    shardRects.set(t.shard_prefix, rect);
  }

  const tip = document.createElement('div');
  tip.textContent =
    t.shard_prefix + ': delivered ' + t.delivered + ', dropped ' + t.dropped +
    ', outside the area ' + t.filtered_out + ' (' + t.broadcast_duration_us +
    ' \u00b5s, worker ' + String(t.worker_id).slice(0, 8) + ')';
  if (rect.getTooltip()) rect.setTooltipContent(tip);
  else rect.bindTooltip(tip, { sticky: true });

  const hit = t.delivered > 0;
  rect.setStyle({
    color: hit ? '#1f8a3c' : '#888',
    fillColor: hit ? '#2a9d4a' : '#999',
    fillOpacity: hit ? 0.45 : 0.12,
  });
  clearTimeout(rect._fade);
  rect._fade = setTimeout(() => rect.setStyle({ fillOpacity: 0.05 }), 1500);
}

function ripple(alert) {
  const ring = L.circle(alert.center, {
    radius: 1, color: '#d33', weight: 2, fill: false, interactive: false,
  }).addTo(map);
  const start = performance.now();
  const duration = 1200;
  (function step(now) {
    const p = Math.min(1, (now - start) / duration);
    ring.setRadius(Math.max(1, alert.radius * p));
    ring.setStyle({ opacity: 1 - p });
    if (p < 1) requestAnimationFrame(step);
    else ring.remove();
  })(start);
}

// ----------------------------------------------------------------- alerts

const alerts = new Map(); // alert_id -> record, oldest first
let maySend = false; // whether this key or session may send and cancel
let wholeDeployment = false; // whether it is limited to no organisation

function alertRecord(id) {
  let record = alerts.get(id);
  if (!record) {
    record = {
      id, title: null, org: null, center: null, radius: 0, rippled: false,
      status: 'active', expiresAt: null, sendAt: null, cancelling: false,
      delivered: 0, dropped: 0, filteredOut: 0, shards: new Set(), maxUs: 0,
    };
    alerts.set(id, record);
    while (alerts.size > MAX_ALERTS_SHOWN) alerts.delete(alerts.keys().next().value);
  }
  return record;
}

function maybeRipple(record) {
  if (record.center && record.delivered > 0 && !record.rippled) {
    record.rippled = true;
    ripple(record);
  }
}

function onDelivery(t) {
  const record = alertRecord(t.alert_id);
  if (t.org) record.org = t.org;
  flashShard(t);
  if (t.kind === 'cancellation') record.status = 'cancelled';
  else if (record.status === 'scheduled') record.status = 'active'; // it went out
  if (t.kind && t.kind !== 'alert') {
    // Not a delivery of the alert itself: its numbers stay as they are.
    renderLog();
    return;
  }
  record.delivered += t.delivered;
  record.dropped += t.dropped;
  record.filteredOut += t.filtered_out;
  record.shards.add(t.shard_prefix);
  record.maxUs = Math.max(record.maxUs, t.broadcast_duration_us);
  maybeRipple(record);
  renderLog();
}

function statusOf(record) {
  if (record.status === 'scheduled') {
    return record.sendAt && record.sendAt <= Date.now()
      ? 'sending'
      : 'scheduled for ' + new Date(record.sendAt).toLocaleString();
  }
  if (record.status !== 'active') return record.status;
  if (!record.expiresAt) return 'active';
  return record.expiresAt <= Date.now()
    ? 'expired'
    : 'active until ' + new Date(record.expiresAt).toLocaleString();
}

// Fills in what the stream does not say: titles, and what became of alerts
// sent before this page was opened.
async function loadRecent() {
  const who = shownTo;
  try {
    const response = await fetch('/alerts?limit=' + MAX_ALERTS_SHOWN, { headers: authHeaders() });
    if (!response.ok) return;
    const recent = await response.json();
    if (who !== shownTo) return; // another operator connected meanwhile
    for (const alert of recent.reverse()) {
      const record = alertRecord(alert.id);
      record.title = alert.title;
      record.org = alert.org || null;
      if (record.status !== 'cancelled') record.status = alert.status;
      record.expiresAt = alert.expires_at ? Date.parse(alert.expires_at) : null;
      record.sendAt = alert.send_at ? Date.parse(alert.send_at) : null;
    }
    renderLog();
  } catch (_) {
    // Only a convenience; the stream still works.
  }
}

async function cancelAlert(record) {
  const name = record.title || 'alert ' + record.id.slice(0, 8);
  const what = record.status === 'scheduled'
    ? 'It has not been sent yet, so no device will get it.'
    : 'Devices that received it are told.';
  if (!window.confirm('Cancel "' + name + '"? ' + what + ' This cannot be undone.')) return;
  record.cancelling = true;
  renderLog();
  try {
    const response = await fetch('/alerts/' + encodeURIComponent(record.id) + '/cancel', {
      method: 'POST',
      headers: authHeaders({ 'X-PulseGrid-CSRF': '1' }),
    });
    const data = await response.json().catch(() => ({}));
    if (response.ok) record.status = 'cancelled';
    if (response.status === 207) {
      record.status = 'active'; // keep the button: repeating it is safe
      els.logNote.textContent = 'Cancelled, but these shards were not told: ' +
        data.failed_shards.join(', ') + '. Cancel again to retry.';
    } else if (response.ok) {
      els.logNote.textContent = 'Cancelled "' + name + '".';
    } else {
      els.logNote.textContent = 'Refused (HTTP ' + response.status + '): ' + (data.error || 'no details');
    }
  } catch (error) {
    els.logNote.textContent = 'Could not cancel: ' + error.message;
  } finally {
    record.cancelling = false;
    renderLog();
  }
}

function renderLog() {
  els.log.replaceChildren();
  for (const record of [...alerts.values()].reverse()) {
    const row = document.createElement('div');
    row.className = 'row';

    const name = document.createElement('div');
    name.className = 'name';
    name.textContent = record.title || 'alert ' + record.id.slice(0, 8);

    const numbers = document.createElement('div');
    numbers.className = 'numbers';
    numbers.textContent = record.shards.size === 0
      ? 'no deliveries seen by this page'
      : 'delivered ' + record.delivered + ', dropped ' + record.dropped +
      ', shards ' + record.shards.size + ', slowest fan-out ' + record.maxUs + ' \u00b5s';

    // An operator of an organisation only ever sees their own.
    if (wholeDeployment && record.org) {
      const org = document.createElement('span');
      org.className = 'org';
      org.textContent = record.org;
      org.title = 'Only for the devices of ' + record.org;
      name.append(' ', org);
    }

    const status = statusOf(record);
    const state = document.createElement('div');
    state.className = 'state';
    const label = document.createElement('span');
    label.textContent = status;
    state.append(label);
    if (maySend && (status.startsWith('active') || status.startsWith('scheduled'))) {
      const button = document.createElement('button');
      button.type = 'button';
      button.textContent = record.cancelling ? 'Cancelling\u2026' : 'Cancel alert';
      button.disabled = record.cancelling;
      button.addEventListener('click', () => cancelAlert(record));
      state.append(button);
    }

    row.append(name, numbers, state);
    els.log.append(row);
  }
}

const MAX_TRANSLATIONS = 20;

function addTranslation() {
  const block = document.createElement('div');
  block.className = 'translation';
  // `dir` lets Urdu or Arabic run from right to left as it is typed.
  for (const [name, text, max] of [
    ['language', 'Language (such as ur)', 35], ['title', 'Title', 200], ['message', 'Message', 2000],
  ]) {
    const label = document.createElement('label');
    label.textContent = text;
    const input = document.createElement('input');
    input.type = 'text';
    input.name = name;
    input.maxLength = max;
    input.dir = 'auto';
    label.append(input);
    block.append(label);
  }
  const remove = document.createElement('button');
  remove.type = 'button';
  remove.className = 'quiet';
  remove.textContent = 'Remove translation';
  remove.addEventListener('click', () => { block.remove(); limitTranslations(); });
  block.append(remove);
  els.translations.append(block);
  limitTranslations();
  block.querySelector('input').focus();
}

function limitTranslations() {
  els.addTranslation.disabled = els.translations.children.length >= MAX_TRANSLATIONS;
}
els.addTranslation.addEventListener('click', addTranslation);

// The translations as the API takes them, or a string saying what is wrong.
function readTranslations() {
  const translations = {};
  for (const block of els.translations.children) {
    const value = (name) => block.querySelector('[name=' + name + ']').value.trim();
    const language = value('language').toLowerCase().replaceAll('_', '-');
    if (!language || !value('title') || !value('message')) {
      return 'Fill in the language, title and message of every translation, or remove it.';
    }
    if (Object.hasOwn(translations, language)) return 'There are two translations for ' + language + '.';
    translations[language] = { title: value('title'), message: value('message') };
  }
  return translations;
}

// The organisation typed in, by an operator who may name one.
function chosenOrg() {
  return wholeDeployment ? els.org.value.trim() : '';
}

async function sendAlert() {
  if (!haveCredentials()) { els.result.textContent = 'Sign in or enter the operator key first.'; return; }

  const area = selectedArea();
  if (!area) { els.result.textContent = NO_AREA; return; }
  const body = {
    ...area.fields,
    severity: els.severity.value,
    title: els.title.value.trim() || 'Dashboard test',
    message: els.message.value.trim() || 'Sent from the dashboard',
  };
  if (els.language.value.trim()) body.language = els.language.value.trim();
  if (chosenOrg()) body.org = chosenOrg();
  const translations = readTranslations();
  if (typeof translations === 'string') { els.result.textContent = translations; return; }
  if (Object.keys(translations).length > 0) {
    // Without its own title and message the main text would be the English
    // placeholder, sent to everyone no translation suits.
    if (!els.title.value.trim() || !els.message.value.trim()) {
      els.result.textContent = 'Give the title and message that go with the translations.';
      return;
    }
    body.translations = translations;
  }
  if (els.expires.value) body.expires_in_seconds = Number(els.expires.value);
  let sendAt = null;
  if (els.when.value === 'later') {
    // datetime-local is read in the browser's own time zone.
    sendAt = els.sendAt.value ? new Date(els.sendAt.value) : null;
    if (!sendAt || Number.isNaN(sendAt.getTime())) {
      els.result.textContent = 'Choose when to send it.';
      return;
    }
    if (sendAt.getTime() <= Date.now()) {
      els.result.textContent = 'That time has passed; choose a later one, or send now.';
      return;
    }
    body.send_at = sendAt.toISOString();
  }

  els.send.disabled = true;
  els.result.textContent = 'Sending\u2026';
  try {
    const response = await fetch('/alerts', {
      method: 'POST',
      headers: authHeaders({ 'Content-Type': 'application/json', 'X-PulseGrid-CSRF': '1' }),
      body: JSON.stringify(body),
    });
    const data = await response.json().catch(() => ({}));
    if (!response.ok && response.status !== 207) {
      els.result.textContent = 'Refused (HTTP ' + response.status + '): ' + (data.error || 'no details');
      return;
    }
    const record = alertRecord(data.alert_id);
    record.title = body.title;
    record.org = body.org || null;
    record.center = area.center;
    record.radius = area.radius;
    const sentAt = sendAt ? sendAt.getTime() : Date.now();
    if (body.expires_in_seconds) record.expiresAt = sentAt + body.expires_in_seconds * 1000;
    if (sendAt) {
      record.status = 'scheduled';
      record.sendAt = sentAt;
      // Look again once it is due, in case it reaches no live device and so
      // no delivery report says that it went out.
      const due = sentAt - Date.now() + 3000;
      if (due < 24 * 3600 * 1000) setTimeout(loadRecent, due);
    }
    maybeRipple(record);
    renderLog();
    els.result.textContent = sendAt
      ? 'Scheduled for ' + sendAt.toLocaleString() + '.'
      : response.status === 207
        ? 'Sent, but some shards failed (HTTP 207).'
        : 'Sent.';
  } catch (error) {
    els.result.textContent = 'Could not send: ' + error.message;
  } finally {
    els.send.disabled = !els.sendNote.hidden;
  }
}
els.send.addEventListener('click', sendAlert);
els.when.addEventListener('change', () => {
  els.sendAtControls.hidden = els.when.value !== 'later';
});

// ---------------------------------------------------------------- devices

const deviceLayer = L.layerGroup().addTo(map);

async function showDevices() {
  if (!haveCredentials()) { els.devicesNote.textContent = 'Sign in or enter the operator key first.'; return; }

  const area = selectedArea();
  if (!area) { els.devicesNote.textContent = NO_AREA; return; }
  const query = new URLSearchParams(area.fields.polygons
    ? { polygon: area.fields.polygons.map((p) => p.map((c) => c.join(',')).join(';')).join('|') }
    : {
      lat: String(area.fields.lat),
      lon: String(area.fields.lon),
      radius_meters: String(area.fields.radius_meters),
    });

  // The devices that an alert sent now would be for.
  const org = chosenOrg();
  if (org) query.set('org', org);

  els.showDevices.disabled = true;
  els.devicesNote.textContent = 'Loading\u2026';
  try {
    const response = await fetch('/dashboard/devices?' + query, { headers: authHeaders() });
    if (!response.ok) {
      const data = await response.json().catch(() => ({}));
      els.devicesNote.textContent = 'Refused (HTTP ' + response.status + '): ' + (data.error || 'no details');
      return;
    }
    const data = await response.json();
    deviceLayer.clearLayers();
    for (const device of data.devices) {
      L.circleMarker([device.lat, nearView(device.lon)], {
        radius: 3, color: '#1f6feb', weight: 1, fillOpacity: 0.8, interactive: false,
      }).addTo(deviceLayer);
    }
    els.devicesNote.textContent = data.devices.length + ' devices ' + (org ? 'of ' + org + ' ' : '') + 'shown' +
      (data.truncated ? ' (capped at ' + data.limit + '; more exist in this area)' : '') + '.';
  } catch (error) {
    els.devicesNote.textContent = 'Could not load devices: ' + error.message;
  } finally {
    els.showDevices.disabled = false;
  }
}

els.showDevices.addEventListener('click', showDevices);
els.clearDevices.addEventListener('click', () => {
  deviceLayer.clearLayers();
  els.devicesNote.textContent = '';
});

// --------------------------------------------------------- enrolment keys

let enrolmentKeys = [];

const KEY_STATUS = {
  active: 'works', expired: 'expired', used_up: 'all places used', revoked: 'revoked',
};

function hideNewKey() {
  els.newKeyValue.value = '';
  els.newKey.hidden = true;
}

function clearKeys() {
  enrolmentKeys = [];
  els.keys.replaceChildren();
  els.keysNote.textContent = '';
  els.keyName.value = '';
  els.keyMax.value = '';
  els.keyOrg.value = '';
  hideNewKey();
}

async function loadKeys() {
  const who = shownTo;
  try {
    const response = await fetch('/admin/enrolment-keys', { headers: authHeaders() });
    if (!response.ok) throw new Error('HTTP ' + response.status);
    const keys = await response.json();
    if (who !== shownTo) return; // another operator connected meanwhile
    enrolmentKeys = keys;
    renderKeys();
  } catch (error) {
    if (who === shownTo) els.keysNote.textContent = 'Could not load the keys: ' + error.message;
  }
}

function renderKeys() {
  els.keys.replaceChildren();
  const shown = enrolmentKeys.filter((key) => els.keysEnded.checked || key.status === 'active');
  if (shown.length === 0) {
    const none = document.createElement('p');
    none.className = 'muted';
    none.textContent = enrolmentKeys.length === 0 ? 'No keys yet.' : 'No key works at the moment.';
    els.keys.append(none);
  }
  for (const key of shown) {
    const row = document.createElement('div');
    row.className = 'row';

    const name = document.createElement('div');
    name.className = 'name';
    name.textContent = key.name;
    if (wholeDeployment && key.org) {
      const org = document.createElement('span');
      org.className = 'org';
      org.textContent = key.org;
      org.title = 'Its devices belong to ' + key.org;
      name.append(' ', org);
    }

    const numbers = document.createElement('div');
    numbers.className = 'numbers';
    numbers.textContent = key.key_prefix + '\u2026, ' + key.devices_enrolled +
      (key.max_devices ? ' of ' + key.max_devices : '') + ' devices, made by ' + key.created_by +
      ' on ' + new Date(key.created_at).toLocaleDateString();

    const state = document.createElement('div');
    state.className = 'state';
    const label = document.createElement('span');
    label.textContent = KEY_STATUS[key.status] || key.status;
    if (key.status === 'active' && key.expires_at) {
      label.textContent += ' until ' + new Date(key.expires_at).toLocaleString();
    }
    state.append(label);

    const actions = document.createElement('div');
    if (key.status !== 'revoked') actions.append(revokeButton(key, false));
    // Also for a key that already stopped: a leak can be found out later.
    if (key.devices_enrolled > 0) actions.append(revokeButton(key, true));
    row.append(name, numbers, state, actions);
    els.keys.append(row);
  }
}

function revokeButton(key, withDevices) {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = 'quiet';
  button.textContent = withDevices ? 'Revoke with its devices' : 'Revoke';
  button.addEventListener('click', () => revokeKey(key, withDevices, button));
  return button;
}

async function revokeKey(key, withDevices, button) {
  const what = withDevices
    ? 'Every device that registered with it is cut off and has to register again with another key.'
    : 'No more devices can register with it. Those that already did keep working.';
  if (!window.confirm('Revoke "' + key.name + '"? ' + what + ' This cannot be undone.')) return;
  button.disabled = true;
  try {
    const response = await fetch('/admin/enrolment-keys/' + encodeURIComponent(key.id) + '/revoke', {
      method: 'POST',
      headers: authHeaders({ 'Content-Type': 'application/json', 'X-PulseGrid-CSRF': '1' }),
      body: JSON.stringify({ revoke_devices: withDevices }),
    });
    const data = await response.json().catch(() => ({}));
    if (!response.ok) {
      els.keysNote.textContent = 'Refused (HTTP ' + response.status + '): ' + (data.error || 'no details');
      return;
    }
    els.keysNote.textContent = 'Revoked "' + key.name + '"' +
      (withDevices ? ' and ' + data.devices_revoked + ' devices' : '') + '.';
    await loadKeys();
  } catch (error) {
    els.keysNote.textContent = 'Could not revoke: ' + error.message;
  } finally {
    button.disabled = false;
  }
}

async function createKey() {
  const name = els.keyName.value.trim();
  if (!name) { els.keysNote.textContent = 'Say what the key is for.'; return; }
  // A browser gives '' for a number it cannot read: that is not "no limit".
  if (!els.keyMax.validity.valid) {
    els.keysNote.textContent = 'The number of devices must be a whole number, at least 1.';
    return;
  }
  const body = { name };
  if (els.keyMax.value) body.max_devices = Number(els.keyMax.value);
  if (els.keyExpires.value) body.expires_in_seconds = Number(els.keyExpires.value);
  if (wholeDeployment && els.keyOrg.value.trim()) body.org = els.keyOrg.value.trim();

  const who = shownTo;
  els.createKey.disabled = true;
  hideNewKey();
  els.keysNote.textContent = 'Making the key\u2026';
  try {
    const response = await fetch('/admin/enrolment-keys', {
      method: 'POST',
      headers: authHeaders({ 'Content-Type': 'application/json', 'X-PulseGrid-CSRF': '1' }),
      body: JSON.stringify(body),
    });
    const data = await response.json().catch(() => ({}));
    if (who !== shownTo) return;
    if (!response.ok) {
      els.keysNote.textContent = 'Refused (HTTP ' + response.status + '): ' + (data.error || 'no details');
      return;
    }
    els.newKeyValue.value = data.key;
    els.newKey.hidden = false;
    els.keyName.value = '';
    els.keysNote.textContent = 'Made "' + data.name + '".';
    await loadKeys();
  } catch (error) {
    els.keysNote.textContent = 'Could not make the key: ' + error.message;
  } finally {
    els.createKey.disabled = false;
  }
}

els.createKey.addEventListener('click', createKey);
els.keysEnded.addEventListener('change', renderKeys);
els.hideKey.addEventListener('click', hideNewKey);
els.copyKey.addEventListener('click', async () => {
  try {
    await navigator.clipboard.writeText(els.newKeyValue.value);
    els.keysNote.textContent = 'Copied.';
  } catch (_) {
    // Without https a page has no clipboard; the text can still be copied.
    els.newKeyValue.select();
    els.keysNote.textContent = 'Press Ctrl+C (or Cmd+C) to copy the selected key.';
  }
});

// ----------------------------------------------------------------- stream

let streamAbort = null;
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function handleBlock(block) {
  let event = 'message';
  const data = [];
  for (const line of block.split('\n')) {
    if (line.startsWith('event:')) event = line.slice(6).trim();
    else if (line.startsWith('data:')) data.push(line.slice(5).trimStart());
  }
  if (data.length === 0) return; // keep-alive comment
  if (event === 'delivery') {
    try { onDelivery(JSON.parse(data.join('\n'))); } catch (e) { /* ignore a bad event */ }
  } else if (event === 'lagged') {
    setStatus('connected, but this page fell behind and missed ' + data.join('') + ' events');
  }
}

async function readEvents(body, signal) {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  while (!signal.aborted) {
    const { value, done } = await reader.read();
    if (done) return;
    buffer += decoder.decode(value, { stream: true });
    let end;
    while ((end = buffer.indexOf('\n\n')) >= 0) {
      handleBlock(buffer.slice(0, end));
      buffer = buffer.slice(end + 2);
    }
  }
}

function setStatus(text) { els.status.textContent = text; }

// Who the alerts and devices on the page were loaded for.
let shownTo = null;

// What one operator loaded must not stay on the screen for the next, who may
// belong to another organisation.
function forgetOthers(who) {
  if (shownTo !== null && shownTo !== who) {
    alerts.clear();
    renderLog();
    deviceLayer.clearLayers();
    els.devicesNote.textContent = '';
    els.result.textContent = '';
    els.logNote.textContent = '';
    els.org.value = '';
    clearKeys();
  }
  shownTo = who;
}

// Shows who the key belongs to and its role, and turns off sending for a
// viewer key. The server checks the role on every request anyway; this only
// saves the operator a refused click.
async function showIdentity() {
  els.identity.textContent = '';
  els.sendNote.hidden = true;
  els.send.disabled = false;
  els.orgControls.hidden = true;
  els.orgNote.hidden = true;
  els.keysSection.hidden = true;
  maySend = false;
  wholeDeployment = false;
  try {
    const response = await fetch('/dashboard/whoami', { headers: authHeaders() });
    if (!response.ok) return false;
    const me = await response.json();
    forgetOthers(JSON.stringify([me.operator, me.org]));
    let text = 'Signed in as ' + me.operator + ' (' + me.role + (me.org ? ', ' + me.org : '') + ')';
    if (me.expires_at) {
      text += (signedIn ? '; session ends ' : '; key expires ') + new Date(me.expires_at).toLocaleString();
    }
    els.identity.textContent = text + '.';
    maySend = me.role !== 'viewer';
    wholeDeployment = !me.org;
    els.orgControls.hidden = !wholeDeployment;
    els.orgNote.hidden = wholeDeployment;
    els.orgNote.textContent = wholeDeployment ? '' :
      'Only the devices of ' + me.org + ' get your alerts.';
    if (!maySend) {
      els.sendNote.hidden = false;
      els.send.disabled = true;
    }
    loadRecent();
    if (me.role === 'admin') {
      els.keysSection.hidden = false;
      els.keyOrgControls.hidden = !wholeDeployment;
      loadKeys();
    }
    return true;
  } catch (_) {
    // The stream reports connection problems; nothing to add here.
    return false;
  }
}

async function connectStream() {
  if (els.key.value.trim()) signedIn = false;
  if (!haveCredentials()) { setStatus('Sign in or enter the operator key first.'); return; }

  showIdentity();
  if (streamAbort) streamAbort.abort();
  streamAbort = new AbortController();
  const signal = streamAbort.signal;
  let attempt = 0;

  while (!signal.aborted) {
    try {
      const response = await fetch('/dashboard/stream', {
        headers: authHeaders(),
        signal,
      });
      if (response.status === 401 || response.status === 403) {
        setStatus(signedIn
          ? 'Your session has ended. Sign in again.'
          : 'The operator key was rejected (unknown or expired).');
        return;
      }
      if (!response.ok || !response.body) throw new Error('HTTP ' + response.status);
      setStatus('connected, waiting for deliveries\u2026');
      attempt = 0;
      await readEvents(response.body, signal);
      if (!signal.aborted) setStatus('stream ended, reconnecting\u2026');
    } catch (error) {
      if (signal.aborted) return;
      setStatus('disconnected (' + error.message + '), retrying\u2026');
    }
    attempt += 1;
    await sleep(Math.min(1000 * 2 ** attempt, 15000));
  }
}
els.connect.addEventListener('click', connectStream);

// ---------------------------------------------------------------- sign-in

// True while the page is using a sign-in session (cookie) rather than a key.
let signedIn = false;

function haveCredentials() { return signedIn || els.key.value.trim() !== ''; }

// Headers for a request: the key when one is typed in; otherwise the
// browser sends the session cookie by itself.
function authHeaders(extra) {
  const headers = Object.assign({}, extra || {});
  const key = els.key.value.trim();
  if (key) headers['X-API-Key'] = key;
  return headers;
}

async function signOut() {
  if (streamAbort) streamAbort.abort();
  try {
    const response = await fetch('/dashboard/logout', {
      method: 'POST',
      headers: { 'X-PulseGrid-CSRF': '1' },
    });
    const data = await response.json().catch(() => ({}));
    signedIn = false;
    if (data.logout_url && /^https?:\/\//.test(data.logout_url)) {
      window.location.assign(data.logout_url);
      return;
    }
  } catch (_) { /* the session expires on its own */ }
  signedIn = false;
  els.signOut.hidden = true;
  els.signIn.hidden = false;
  els.identity.textContent = '';
  els.orgControls.hidden = true;
  els.orgNote.hidden = true;
  els.keysSection.hidden = true;
  forgetOthers(null);
  maySend = false;
  wholeDeployment = false;
  renderLog();
  setStatus('signed out');
}
els.signOut.addEventListener('click', signOut);

// On load: offer sign-in when the server has it, and if this browser is
// already signed in, connect straight away.
(async function startUp() {
  try {
    const response = await fetch('/dashboard/sso');
    const info = await response.json();
    if (!info.sso) return;
    els.sso.hidden = false;
    signedIn = true;
    if (await showIdentity()) {
      els.signIn.hidden = true;
      els.signOut.hidden = false;
      connectStream();
    } else {
      signedIn = false;
    }
  } catch (_) {
    // Sign-in is optional; the key still works.
  }
})();
