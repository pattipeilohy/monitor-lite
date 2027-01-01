'use strict';

const REFRESH_MS = 10000;
const $ = (id) => document.getElementById(id);
const rows = new Map();
let timer = 0;
let pendingAdd = null;
let detailServer = null;
let detailRequest = 0;

async function api(path, body) {
  const init = body === undefined ? {} : {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-MonitorLite': '1' },
    body: JSON.stringify(body),
  };
  let res;
  try {
    res = await fetch(path, init);
  } catch {
    throw new Error('Hub tidak bisa dihubungi.');
  }
  const data = await res.json().catch(() => ({}));
  if (res.status === 401 && path !== '/api/login') showLogin();
  if (!res.ok) throw new Error(data.error || `Gagal (HTTP ${res.status}).`);
  return data;
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function duration(secs) {
  const d = Math.floor(secs / 86400), h = Math.floor(secs / 3600) % 24, m = Math.floor(secs / 60) % 60;
  if (d) return `${d} hari ${h} jam`;
  if (h) return `${h} jam ${m} menit`;
  return m ? `${m} menit` : `${Math.floor(secs)} detik`;
}

function bytes(n) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${units[i]}`;
}

function createMetric() {
  const node = el('div', 'metric');
  const head = el('div', 'metric-head');
  const label = el('span'), value = el('b');
  const track = el('div', 'track'), fill = el('div');
  track.setAttribute('role', 'meter');
  track.setAttribute('aria-valuemin', '0');
  track.setAttribute('aria-valuemax', '100');
  head.append(label, value);
  track.append(fill);
  node.append(head, track);
  return (name, percent, limit, title) => {
    const over = percent >= limit;
    label.textContent = name;
    value.textContent = `${over ? '⚠ ' : ''}${Math.round(percent)}%`;
    fill.style.width = `${percent}%`;
    track.setAttribute('aria-label', name);
    track.setAttribute('aria-valuenow', Math.round(percent));
    node.title = title;
    node.classList.toggle('over', over);
    return node;
  };
}

function createRow(name) {
  const li = el('li');
  const who = el('div', 'who');
  const state = el('div', 'state');
  who.append(el('div', 'name', name), state);
  const cpu = createMetric(), mem = createMetric(), disk = createMetric();
  const button = el('button', '', 'Detail');
  button.setAttribute('aria-label', `Detail ${name}`);
  button.addEventListener('click', () => openDetail(name));
  li.append(who, cpu('CPU', 0, 101, ''), mem('RAM', 0, 101, ''), disk('Disk', 0, 101, ''), button);
  return { li, state, cpu, mem, disk };
}

function updateRow(row, s) {
  const m = s.metrics;
  row.li.classList.toggle('off', !m);
  row.state.classList.toggle('bad', !s.online || !m || m.alerts.length > 0);
  if (!s.online) {
    row.state.textContent = s.last_seen_secs === null
      ? '○ Belum terhubung'
      : `✕ Offline, terlihat ${duration(s.last_seen_secs)} lalu`;
  } else if (!m) {
    row.state.textContent = '⚠ Tidak merespons';
  } else {
    const role = s.hub ? ' (hub)' : '';
    row.state.textContent = m.alerts.length
      ? `⚠ Alert: ${m.alerts.join(', ')}`
      : `● Online${role}, aktif ${duration(m.uptime_secs)}`;
  }
  if (!m) return;
  row.cpu('CPU', m.cpu_percent, m.cpu_limit, `Load ${m.load.map((x) => x.toFixed(2)).join(', ')}`);
  row.mem('RAM', m.memory_percent, m.memory_limit, `${bytes(m.memory_used)} dari ${bytes(m.memory_total)}`);
  const d = m.disk;
  if (d) row.disk(`Disk ${d.mount}`, d.percent, m.disk_limit, `${d.mount}: ${bytes(d.used)} dari ${bytes(d.total)}`);
}

async function refresh() {
  clearTimeout(timer);
  if ($('panel').hidden) return;
  try {
    const { servers } = await api('/api/servers');
    $('panel-error').textContent = '';
    const names = new Set(servers.map((s) => s.name));
    for (const [name, row] of rows) {
      if (!names.has(name)) { row.li.remove(); rows.delete(name); }
    }
    servers.forEach((s, i) => {
      let row = rows.get(s.name);
      if (!row) { row = createRow(s.name); rows.set(s.name, row); }
      updateRow(row, s);
      const at = $('servers').children[i];
      if (at !== row.li) $('servers').insertBefore(row.li, at || null);
      row.hub = s.hub;
      if (s.name === pendingAdd && s.online) {
        $('add-status').textContent = `● ${s.name} sudah tersambung.`;
        pendingAdd = null;
      }
    });
    $('summary').textContent = `${servers.filter((s) => s.online).length} dari ${servers.length} server online`;
  } catch (err) {
    $('panel-error').textContent = err.message;
  }
  schedule();
}

function schedule() {
  clearTimeout(timer);
  if (!document.hidden && !$('panel').hidden) timer = setTimeout(refresh, pendingAdd ? 3000 : REFRESH_MS);
}

function showLogin() {
  clearTimeout(timer);
  document.querySelectorAll('dialog[open]').forEach((d) => d.close());
  $('panel').hidden = true;
  $('login').hidden = false;
  $('password').focus();
}

function showPanel() {
  $('login').hidden = true;
  $('panel').hidden = false;
}

async function loadView(view) {
  const request = ++detailRequest;
  for (const b of $('detail-views').children) b.setAttribute('aria-pressed', b.dataset.view === view);
  $('detail-error').textContent = '';
  $('detail-output').textContent = 'Memuat…';
  let text = '';
  try {
    const { html } = await api('/api/view', { server: detailServer, view });
    // Hanya teksnya yang dipakai: server yang dibobol tidak bisa menyisipkan HTML.
    text = new DOMParser().parseFromString(html.replaceAll('\n', '&#10;'), 'text/html').body.textContent;
  } catch (err) {
    if (request === detailRequest) $('detail-error').textContent = err.message;
  }
  if (request === detailRequest) $('detail-output').textContent = text;
}

function openDetail(name) {
  detailServer = name;
  $('detail-name').textContent = name;
  $('detail-remove').hidden = rows.get(name).hub;
  $('detail').showModal();
  loadView('services');
}

$('detail-views').addEventListener('click', (e) => {
  if (e.target.dataset.view) loadView(e.target.dataset.view);
});

$('detail-remove').addEventListener('click', async () => {
  if (!confirm(`Hapus ${detailServer} dari daftar? Tokennya langsung tidak berlaku. Program di server itu tidak ikut terhapus.`)) return;
  try {
    await api('/api/agents/remove', { name: detailServer });
    $('detail').close();
    refresh();
  } catch (err) {
    $('detail-error').textContent = err.message;
  }
});

$('add-open').addEventListener('click', () => {
  pendingAdd = null;
  $('add-form').reset();
  $('add-form').hidden = false;
  $('add-result').hidden = true;
  $('add-error').textContent = '';
  $('add').showModal();
});

$('add-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const name = $('add-name').value.trim();
  const button = e.submitter;
  if (button) button.disabled = true;
  $('add-error').textContent = '';
  try {
    const { command } = await api('/api/agents', { name, origin: location.origin });
    $('add-target').textContent = name;
    $('add-command').value = command;
    $('add-copy').textContent = 'Salin';
    $('add-status').textContent = `○ Menunggu ${name} tersambung…`;
    $('add-form').hidden = true;
    $('add-result').hidden = false;
    $('add-copy').focus();
    pendingAdd = name;
    refresh();
  } catch (err) {
    $('add-error').textContent = err.message;
  } finally {
    if (button) button.disabled = false;
  }
});

$('add-copy').addEventListener('click', () => {
  // navigator.clipboard tidak tersedia di http://, jadi pakai cara lama.
  $('add-command').select();
  $('add-copy').textContent = document.execCommand('copy') ? 'Tersalin' : 'Tekan Ctrl+C';
});

$('add').addEventListener('close', () => {
  pendingAdd = null;
  $('add-command').value = '';
});

document.querySelectorAll('[data-close]').forEach((b) => {
  b.addEventListener('click', () => b.closest('dialog').close());
});

$('login-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const button = e.submitter;
  if (button) button.disabled = true;
  $('login-error').textContent = '';
  try {
    await api('/api/login', { password: $('password').value });
    $('password').value = '';
    showPanel();
    refresh();
  } catch (err) {
    $('login-error').textContent = err.message;
  } finally {
    if (button) button.disabled = false;
  }
});

$('logout').addEventListener('click', async () => {
  await api('/api/logout', {}).catch(() => {});
  showLogin();
});

document.addEventListener('visibilitychange', () => {
  if (document.hidden) clearTimeout(timer); else refresh();
});

showPanel();
refresh();
