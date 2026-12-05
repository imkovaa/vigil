'use strict';

// ------------------------------------------------------------------ outils

const $ = (sel, root = document) => root.querySelector(sel);
const el = (tag, attrs = {}, ...children) => {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === 'class') e.className = v;
    else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (v !== false && v != null) e.setAttribute(k, v === true ? '' : v);
  }
  for (const c of children.flat()) if (c != null) e.append(c);
  return e;
};
const icon = (id) => {
  const s = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  const u = document.createElementNS('http://www.w3.org/2000/svg', 'use');
  u.setAttribute('href', `#i-${id}`);
  s.append(u);
  return s;
};
const css = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

async function api(path, params = {}) {
  const qs = new URLSearchParams(params).toString();
  const res = await fetch(`/api/v1/${path}${qs ? `?${qs}` : ''}`);
  const body = await res.json();
  if (body.status !== 'success') throw new Error(body.error || `HTTP ${res.status}`);
  return body.data;
}

const fmtTime = (ms, withSeconds = false) =>
  new Date(ms).toLocaleTimeString('fr-FR', { hour: '2-digit', minute: '2-digit', second: withSeconds ? '2-digit' : undefined });
const fmtAgo = (ms) => {
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 60) return `il y a ${s} s`;
  if (s < 3600) return `il y a ${Math.round(s / 60)} min`;
  return `il y a ${Math.round(s / 3600)} h`;
};

function fmtNum(v, digits = 3) {
  if (!isFinite(v)) return Number.isNaN(v) ? 'NaN' : v > 0 ? '+∞' : '−∞';
  const a = Math.abs(v);
  if (a >= 1e9) return `${+(v / 1e9).toPrecision(digits)} G`;
  if (a >= 1e6) return `${+(v / 1e6).toPrecision(digits)} M`;
  if (a >= 1e4) return `${+(v / 1e3).toPrecision(digits)} k`;
  if (a === 0) return '0';
  return `${+v.toPrecision(digits)}`;
}

const UNITS = {
  '': fmtNum,
  reqps: (v) => `${fmtNum(v)} req/s`,
  persec: (v) => `${fmtNum(v)}/s`,
  percent: (v) => `${+(v * 100).toPrecision(3)} %`,
  s: (v) => (Math.abs(v) < 1 ? `${+(v * 1000).toPrecision(3)} ms` : `${+v.toPrecision(3)} s`),
  bytes: (v) => {
    const u = ['o', 'Kio', 'Mio', 'Gio', 'Tio'];
    let i = 0;
    while (Math.abs(v) >= 1024 && i < u.length - 1) { v /= 1024; i++; }
    return `${+v.toPrecision(3)} ${u[i]}`;
  },
};

/** Nom lisible d'une série : les étiquettes qui varient d'une série à l'autre. */
function seriesNames(results) {
  const keys = new Set();
  for (const r of results) for (const k of Object.keys(r.metric)) keys.add(k);
  const varying = [...keys].filter((k) => new Set(results.map((r) => r.metric[k])).size > 1 || results.length === 1);
  return results.map((r) => {
    const m = r.metric;
    const parts = (results.length === 1 ? Object.keys(m) : varying).filter((k) => k !== '__name__' && m[k] !== undefined).map((k) => `${k}="${m[k]}"`);
    const name = m.__name__ && (results.length === 1 || varying.includes('__name__')) ? m.__name__ : '';
    if (!parts.length) return name || (Object.keys(m).length ? fullName(m) : 'valeur');
    return name ? `${name}{${parts.join(', ')}}` : parts.length === 1 ? m[(results.length === 1 ? Object.keys(m) : varying).find((k) => k !== '__name__')] : `{${parts.join(', ')}}`;
  });
}
const fullName = (m) => {
  const parts = Object.entries(m).filter(([k]) => k !== '__name__').map(([k, v]) => `${k}="${v}"`);
  return `${m.__name__ || ''}{${parts.join(', ')}}`;
};

// ------------------------------------------------------------------ infobulle

const tooltip = $('#tooltip');
function showTooltip(x, y, title, rows) {
  tooltip.replaceChildren(el('div', { class: 't' }, title), ...rows.map((r) => el('div', { class: 'row' }, el('i', { style: `background:${r.color}` }), el('span', {}, r.name), el('b', {}, r.value))));
  tooltip.hidden = false;
  const w = tooltip.offsetWidth;
  const h = tooltip.offsetHeight;
  tooltip.style.left = `${x + 16 + w > innerWidth ? x - w - 16 : x + 16}px`;
  tooltip.style.top = `${Math.min(innerHeight - h - 8, Math.max(8, y - h / 2))}px`;
}
const hideTooltip = () => (tooltip.hidden = true);

// ------------------------------------------------------------------ graphiques

const SLOTS = 8;
const seriesColor = (slot) => css(`--series-${slot + 1}`);

function niceStep(span, target) {
  const raw = span / target;
  const pow = 10 ** Math.floor(Math.log10(raw));
  for (const m of [1, 2, 2.5, 5, 10]) if (m * pow >= raw) return m * pow;
  return 10 * pow;
}
const TIME_STEPS = [10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 10800, 21600, 43200].map((s) => s * 1000);

class Canvas {
  constructor(container) {
    this.container = container;
    this.canvas = el('canvas');
    this.empty = el('div', { class: 'empty' });
    container.replaceChildren(this.canvas, this.empty);
    this.legend = el('div', { class: 'legend' });
    container.after(this.legend);
    new ResizeObserver(() => this.draw()).observe(container);
    this.canvas.addEventListener('mousemove', (e) => this.hover(e));
    this.canvas.addEventListener('mouseleave', () => { this.hoverX = null; hideTooltip(); this.draw(); });
  }

  setup() {
    const dpr = devicePixelRatio || 1;
    const w = this.container.clientWidth;
    const h = this.container.clientHeight;
    if (this.canvas.width !== w * dpr || this.canvas.height !== h * dpr) {
      this.canvas.width = w * dpr;
      this.canvas.height = h * dpr;
    }
    const ctx = this.canvas.getContext('2d');
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, w, h);
    ctx.font = '11px system-ui, sans-serif';
    return { ctx, w, h };
  }

  /** Axes et grille ; renvoie les fonctions de projection. */
  axes(ctx, w, h, start, end, ymin, ymax, fmt) {
    const span = ymax - ymin || 1;
    const step = niceStep(span, Math.max(2, Math.floor(h / 45)));
    const lo = Math.floor(ymin / step) * step;
    const hi = Math.ceil(ymax / step) * step || step;
    const ticks = [];
    for (let i = 0, v = lo; v <= hi + step / 2 && i < 50; i++, v = lo + i * step) ticks.push(v);
    const left = Math.max(...ticks.map((t) => ctx.measureText(fmt(t)).width)) + 10;
    const pad = { l: left, r: 8, t: 6, b: 20 };
    const x = (t) => pad.l + ((t - start) / (end - start || 1)) * (w - pad.l - pad.r);
    const y = (v) => pad.t + (1 - (v - lo) / (hi - lo || 1)) * (h - pad.t - pad.b);
    ctx.strokeStyle = css('--grid');
    ctx.lineWidth = 1;
    ctx.fillStyle = css('--text-secondary');
    ctx.textAlign = 'right';
    ctx.textBaseline = 'middle';
    for (const t of ticks) {
      const yy = Math.round(y(t)) + 0.5;
      ctx.beginPath();
      ctx.moveTo(pad.l, yy);
      ctx.lineTo(w - pad.r, yy);
      ctx.stroke();
      ctx.fillText(fmt(t), pad.l - 6, yy);
    }
    const tstep = TIME_STEPS.find((s) => (end - start) / s <= Math.max(2, (w - pad.l) / 90)) || 86400000;
    ctx.textAlign = 'center';
    ctx.textBaseline = 'top';
    const offset = new Date().getTimezoneOffset() * 60000;
    for (let t = Math.ceil((start - offset) / tstep) * tstep + offset; t <= end; t += tstep) {
      ctx.fillText(fmtTime(t, tstep < 60000), x(t), h - pad.b + 5);
    }
    return { x, y, pad };
  }
}

class LineChart extends Canvas {
  constructor(container, { unit = '' } = {}) {
    super(container);
    this.fmt = UNITS[unit] || fmtNum;
    this.slots = new Map(); // la couleur suit la série, pas son rang
    this.hidden = new Set();
    this.series = [];
  }

  setData(results, start, end, step) {
    this.start = start;
    this.end = end;
    this.step = step;
    const names = seriesNames(results);
    this.series = results.map((r, i) => {
      const key = fullName(r.metric);
      if (!this.slots.has(key) && this.slots.size < SLOTS) {
        const used = new Set(this.slots.values());
        this.slots.set(key, [...Array(SLOTS).keys()].find((s) => !used.has(s)));
      }
      return { key, name: names[i], slot: this.slots.get(key), points: r.values.map(([t, v]) => [t * 1000, parseFloat(v)]) };
    });
    // Les séries disparues libèrent leur couleur.
    const present = new Set(this.series.map((s) => s.key));
    for (const k of [...this.slots.keys()]) if (!present.has(k)) this.slots.delete(k);
    this.renderLegend();
    this.draw();
  }

  error(msg) {
    this.series = [];
    this.renderLegend();
    this.draw(msg);
  }

  visible() {
    return this.series.filter((s) => s.slot !== undefined && !this.hidden.has(s.key));
  }

  renderLegend() {
    const shown = this.series.filter((s) => s.slot !== undefined);
    const extra = this.series.length - shown.length;
    // Une seule série : le titre la nomme, pas de légende.
    if (this.series.length <= 1) return this.legend.replaceChildren();
    this.legend.replaceChildren(
      ...shown.map((s) =>
        el('button', { class: this.hidden.has(s.key) ? 'off' : '', title: s.key, onclick: () => { this.hidden.has(s.key) ? this.hidden.delete(s.key) : this.hidden.add(s.key); this.renderLegend(); this.draw(); } },
          el('i', { style: `background:${seriesColor(s.slot)}` }), s.name)),
      ...(extra > 0 ? [el('span', { class: 'more' }, `+${extra} séries non tracées (voir le tableau)`)] : []),
    );
  }

  draw(message) {
    const { ctx, w, h } = this.setup();
    const vis = this.visible();
    const values = vis.flatMap((s) => s.points.map((p) => p[1])).filter(isFinite);
    this.empty.textContent = message || (this.series.length && !values.length ? 'Aucune valeur numérique' : this.series.length ? '' : 'Aucune donnée sur la période');
    if (!values.length || this.start == null) { this.proj = null; return; }
    let ymin = Math.min(0, ...values);
    let ymax = Math.max(...values);
    if (ymax === ymin) ymax = ymin + 1;
    const p = this.axes(ctx, w, h, this.start, this.end, ymin, ymax, this.fmt);
    this.proj = p;
    ctx.lineWidth = 2;
    ctx.lineJoin = 'round';
    for (const s of vis) {
      ctx.strokeStyle = seriesColor(s.slot);
      ctx.beginPath();
      let prev = null;
      for (const [t, v] of s.points) {
        if (!isFinite(v)) { prev = null; continue; }
        // Un trou de plus de deux pas coupe la ligne.
        if (prev === null || t - prev > this.step * 2.5) ctx.moveTo(p.x(t), p.y(v));
        else ctx.lineTo(p.x(t), p.y(v));
        prev = t;
      }
      ctx.stroke();
    }
    if (this.hoverX != null) this.drawHover(ctx, h, p, vis);
  }

  drawHover(ctx, h, p, vis) {
    const t = this.hoverT;
    const xx = Math.round(p.x(t)) + 0.5;
    ctx.strokeStyle = css('--text-secondary');
    ctx.lineWidth = 1;
    ctx.setLineDash([3, 3]);
    ctx.beginPath();
    ctx.moveTo(xx, p.pad.t);
    ctx.lineTo(xx, h - p.pad.b);
    ctx.stroke();
    ctx.setLineDash([]);
    for (const s of vis) {
      const pt = s.points.find((q) => q[0] === t);
      if (!pt || !isFinite(pt[1])) continue;
      ctx.beginPath();
      ctx.arc(p.x(t), p.y(pt[1]), 4, 0, Math.PI * 2);
      ctx.fillStyle = seriesColor(s.slot);
      ctx.fill();
      ctx.lineWidth = 2;
      ctx.strokeStyle = css('--surface-1');
      ctx.stroke();
    }
  }

  hover(e) {
    if (!this.proj) return;
    const rect = this.canvas.getBoundingClientRect();
    const mx = e.clientX - rect.left;
    const vis = this.visible();
    // Instant le plus proche parmi les points tracés.
    let best = null;
    for (const s of vis) for (const [t] of s.points) if (best === null || Math.abs(this.proj.x(t) - mx) < Math.abs(this.proj.x(best) - mx)) best = t;
    if (best === null) return;
    this.hoverX = mx;
    this.hoverT = best;
    this.draw();
    const rows = vis
      .map((s) => ({ s, pt: s.points.find((q) => q[0] === best) }))
      .filter((r) => r.pt)
      .sort((a, b) => b.pt[1] - a.pt[1])
      .slice(0, 12)
      .map(({ s, pt }) => ({ color: seriesColor(s.slot), name: s.name, value: this.fmt(pt[1]) }));
    showTooltip(e.clientX, e.clientY, fmtTime(best, true), rows);
  }
}

const LEVELS = [
  ['error', '--critical', 'erreur'],
  ['warn', '--warning', 'avertissement'],
  ['info', '--series-1', 'info'],
  ['debug', '--text-secondary', 'debug'],
];

class VolumeChart extends Canvas {
  constructor(container, onPick) {
    super(container);
    this.buckets = [];
    this.onPick = onPick;
    this.canvas.addEventListener('click', () => this.hoverIndex != null && this.onPick?.(this.buckets[this.hoverIndex]));
    this.legend.replaceChildren(...LEVELS.map(([, color, label]) => el('span', { class: 'legend-item' }, el('button', {}, el('i', { style: `background:${css(color)}` }), label))));
  }

  setData(buckets, start, end) {
    this.buckets = buckets;
    this.start = start;
    this.end = end;
    this.width = buckets.length > 1 ? buckets[1].ts - buckets[0].ts : end - start;
    this.draw();
  }

  total(b) {
    return Object.values(b.counts).reduce((a, c) => a + c, 0);
  }

  draw() {
    const { ctx, w, h } = this.setup();
    const max = Math.max(0, ...this.buckets.map((b) => this.total(b)));
    this.empty.textContent = this.buckets.length && max === 0 ? 'Aucune ligne' : this.buckets.length ? '' : '';
    if (!this.buckets.length || max === 0) { this.proj = null; return; }
    const p = this.axes(ctx, w, h, this.start, this.end, 0, max, (v) => fmtNum(v));
    this.proj = p;
    const bw = Math.max(1, p.x(this.start + this.width) - p.x(this.start) - 2); // 2 px d'espace entre barres
    this.buckets.forEach((b, i) => {
      let base = 0;
      const x0 = p.x(b.ts) + 1;
      // Pile de bas en haut : debug, info, avertissement, erreur.
      for (const [level, color] of [...LEVELS].reverse()) {
        const n = b.counts[level] || 0;
        if (!n) continue;
        const y1 = p.y(base);
        const y2 = p.y(base + n);
        ctx.fillStyle = css(color);
        ctx.globalAlpha = this.hoverIndex == null || this.hoverIndex === i ? 1 : 0.55;
        ctx.fillRect(x0, y2 + 1, bw, Math.max(1, y1 - y2 - 1)); // 1 px de surface entre segments
        base += n;
      }
    });
    ctx.globalAlpha = 1;
  }

  hover(e) {
    if (!this.proj) return;
    const rect = this.canvas.getBoundingClientRect();
    const mx = e.clientX - rect.left;
    const i = this.buckets.findIndex((b) => mx >= this.proj.x(b.ts) && mx < this.proj.x(b.ts + this.width));
    if (i < 0) { this.hoverIndex = null; hideTooltip(); this.draw(); return; }
    this.hoverIndex = i;
    this.draw();
    const b = this.buckets[i];
    showTooltip(e.clientX, e.clientY, `${fmtTime(b.ts, true)} – ${fmtTime(b.ts + this.width, true)}`, [
      ...LEVELS.filter(([l]) => b.counts[l]).map(([l, color, label]) => ({ color: css(color), name: label, value: fmtNum(b.counts[l]) })),
      { color: 'transparent', name: 'total', value: fmtNum(this.total(b)) },
    ]);
    this.canvas.style.cursor = 'pointer';
  }
}

// ------------------------------------------------------------------ état global

const state = { range: 3600, live: true, view: 'dashboard', tick: 0 };

function window_() {
  const end = Date.now();
  const start = end - state.range * 1000;
  const step = Math.max(2, Math.ceil(state.range / 240));
  return { start, end, step };
}

async function rangeQuery(query) {
  const { start, end, step } = window_();
  const data = await api('query_range', { query, start: start / 1000, end: end / 1000, step });
  return { data, start, end, step: step * 1000 };
}

// ------------------------------------------------------------------ tableau de bord

const PANELS = [
  { title: 'Requêtes par service', unit: 'reqps', expr: 'sum by (service) (rate(http_requests_total[1m]))' },
  { title: 'Taux d’erreur (5xx)', unit: 'percent', expr: 'sum by (service) (rate(http_requests_total{status=~"5.."}[1m])) / sum by (service) (rate(http_requests_total[1m]))' },
  { title: 'Latence p95', unit: 's', expr: 'histogram_quantile(0.95, sum by (service, le) (rate(http_request_duration_seconds_bucket[1m])))' },
  { title: 'Mémoire résidente', unit: 'bytes', expr: 'sum by (service) (process_resident_memory_bytes)' },
  { title: 'Profondeur des files', unit: '', expr: 'sum by (queue) (queue_depth)' },
  { title: 'Erreurs journalisées', unit: 'persec', expr: 'sum by (service) (rate(vigil_log_lines_total{level="error"}[1m]))' },
  { title: 'Échantillons ingérés par vigil', unit: 'persec', expr: 'rate(vigil_samples_appended_total[1m])' },
  { title: 'Octets par échantillon stocké', unit: '', expr: 'vigil_bytes_per_sample' },
];

const panels = PANELS.map((p) => {
  const box = el('div', { class: 'chart' });
  const card = el('div', { class: 'card panel' }, el('h2', {}, p.title), el('a', { class: 'expr', href: `#explore?q=${encodeURIComponent(p.expr)}`, title: 'Ouvrir dans l’explorateur' }, p.expr), box);
  $('#panels').append(card);
  return { ...p, chart: new LineChart(box, { unit: p.unit }) };
});

function tile(label, value, sub = '', iconId = 'chart', cls = '') {
  return el('div', { class: `tile ${cls}` }, el('div', { class: 'label' }, icon(iconId), label), el('div', { class: 'value' }, value), el('div', { class: 'sub' }, sub));
}

async function refreshDashboard() {
  const [status, alerts] = await Promise.all([api('status'), api('alerts')]);
  const firing = alerts.rules.flatMap((r) => r.alerts).filter((a) => a.state === 'firing').length;
  const pending = alerts.rules.flatMap((r) => r.alerts).filter((a) => a.state === 'pending').length;
  $('#tiles').replaceChildren(
    tile('Alertes déclenchées', firing, pending ? `${pending} en attente` : 'aucune en attente', firing ? 'alert' : 'check', firing ? 'critical' : 'good'),
    tile('Séries', fmtNum(status.series), `${fmtNum(status.appended)} échantillons reçus`, 'chart'),
    tile('Échantillons stockés', fmtNum(status.samples), UNITS.bytes(status.bytes), 'table'),
    tile('Compression', `${status.bytesPerSample.toFixed(2)} o`, `par échantillon, ×${(16 / (status.bytesPerSample || 16)).toFixed(1)} vs brut`, 'chart'),
    tile('Lignes de journal', fmtNum(status.logEntries), `sur ${fmtNum(status.logCapacity)} gardées`, 'logs'),
  );
  updateFiring(firing);
  let anyData = false;
  await Promise.all(panels.map(async (p) => {
    try {
      const { data, start, end, step } = await rangeQuery(p.expr);
      anyData ||= data.result.length > 0 && !p.expr.includes('vigil_');
      p.chart.setData(data.result, start, end, step);
    } catch (err) {
      p.chart.error(err.message);
    }
  }));
  $('#dash-hint').hidden = anyData;
}

function updateFiring(n) {
  const c = $('#firing-count');
  c.hidden = !n;
  c.textContent = n;
}

// ------------------------------------------------------------------ explorateur

const EXAMPLES = [
  'up',
  'sum by (service) (rate(http_requests_total[1m]))',
  'topk(3, sum by (service, route) (rate(http_requests_total[5m])))',
  'histogram_quantile(0.99, sum by (le) (rate(http_request_duration_seconds_bucket[5m])))',
  'rate(process_cpu_seconds_total[1m])',
  'ALERTS',
  'vigil_bytes_per_sample',
];
$('#examples').append(...EXAMPLES.map((q) => el('button', { type: 'button', onclick: () => { $('#query').value = q; runExplore(); } }, q)));
const exploreChart = new LineChart($('#explore-chart'));
let exploreMode = 'graph';
let lastResult = [];

$('#explore-mode').addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (!b) return;
  exploreMode = b.dataset.mode;
  for (const x of $('#explore-mode').children) x.classList.toggle('on', x === b);
  $('#explore-chart').hidden = exploreMode !== 'graph';
  exploreChart.legend.hidden = exploreMode !== 'graph';
  $('#explore-table').hidden = exploreMode !== 'table';
  if (exploreMode === 'graph') exploreChart.draw();
});

$('#query-form').addEventListener('submit', (e) => { e.preventDefault(); runExplore(true); });
$('#query').addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && (e.ctrlKey || e.metaKey || !e.shiftKey)) { e.preventDefault(); runExplore(true); }
});

async function runExplore(push = false) {
  const q = $('#query').value.trim();
  if (!q) return;
  if (push) history.replaceState(null, '', `#explore?q=${encodeURIComponent(q)}`);
  const t0 = performance.now();
  try {
    const { data, start, end, step } = await rangeQuery(q);
    $('#query-error').hidden = true;
    lastResult = data.result;
    exploreChart.setData(data.result, start, end, step);
    $('#query-meta').textContent = `${data.result.length} série${data.result.length > 1 ? 's' : ''} · pas de ${step / 1000} s · ${Math.round(performance.now() - t0)} ms`;
    $('#query-title').textContent = data.result.length === 1 ? seriesNames(data.result)[0] : 'Résultat';
    renderTable();
  } catch (err) {
    $('#query-error').hidden = false;
    $('#query-error').textContent = err.message;
    exploreChart.error('Requête invalide');
    $('#query-meta').textContent = '';
  }
}

function renderTable() {
  const rows = lastResult.map((r) => {
    const v = r.values.map(([, x]) => parseFloat(x)).filter(isFinite);
    const last = r.values.length ? parseFloat(r.values[r.values.length - 1][1]) : NaN;
    return { name: fullName(r.metric), last, min: Math.min(...v), max: Math.max(...v), avg: v.reduce((a, b) => a + b, 0) / v.length };
  });
  rows.sort((a, b) => b.last - a.last);
  $('#explore-table').replaceChildren(el('table', {},
    el('thead', {}, el('tr', {}, el('th', {}, 'Série'), el('th', {}, 'Dernière'), el('th', {}, 'Min'), el('th', {}, 'Moyenne'), el('th', {}, 'Max'))),
    el('tbody', {}, rows.map((r) => el('tr', {}, el('td', {}, el('code', {}, r.name)), ...[r.last, r.min, r.avg, r.max].map((x) => el('td', { class: 'num' }, fmtNum(x, 4))))))));
}

// ------------------------------------------------------------------ journaux

const volumeChart = new VolumeChart($('#logs-volume'));
$('#logs-form').addEventListener('submit', (e) => { e.preventDefault(); refreshLogs(); });

function escapeRe(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function highlight(text, terms) {
  if (!terms.length) return [text];
  const re = new RegExp(`(${terms.map(escapeRe).join('|')})`, 'gi');
  return text.split(re).map((part, i) => (i % 2 ? el('mark', {}, part) : part));
}

function addLogFilter(name, value) {
  const input = $('#logs-query');
  const q = input.value.trim();
  const m = q.match(/^\{([^}]*)\}(.*)$/);
  const matcher = `${name}="${value}"`;
  if (m) {
    const parts = m[1].split(',').map((s) => s.trim()).filter((s) => s && !s.startsWith(`${name}=`));
    input.value = `{${[...parts, matcher].join(', ')}}${m[2]}`;
  } else {
    input.value = `{${matcher}} ${q}`.trim();
  }
  refreshLogs();
}

async function refreshLogs() {
  const query = $('#logs-query').value;
  const { start, end } = window_();
  try {
    const [found, volume, services] = await Promise.all([
      api('logs', { query, start: start / 1000, end: end / 1000, limit: 300 }),
      api('logs/volume', { query, start: start / 1000, end: end / 1000, buckets: 60 }),
      api('logs/labels', { name: 'service' }),
    ]);
    $('#logs-error').hidden = true;
    volumeChart.setData(volume, start, end);
    const total = volume.reduce((a, b) => a + Object.values(b.counts).reduce((x, y) => x + y, 0), 0);
    $('#logs-meta').textContent = `${fmtNum(total)} lignes · ${found.entries.length === 300 ? '300 plus récentes affichées' : `${found.entries.length} affichées`}`;
    $('#log-services').replaceChildren(...services.map((s) => el('button', { type: 'button', onclick: () => addLogFilter('service', s) }, `service="${s}"`)),
      ...['error', 'warn'].map((l) => el('button', { type: 'button', onclick: () => addLogFilter('level', l) }, `level="${l}"`)));
    $('#log-list').replaceChildren(...found.entries.map((e) => {
      const lvl = e.labels.level || 'info';
      const svc = e.labels.service || '';
      const extra = Object.entries(e.labels).filter(([k]) => k !== 'level' && k !== 'service').map(([k, v]) => `${k}=${v}`).join(' ');
      return el('li', {},
        el('span', { class: 'ts', title: new Date(e.ts).toLocaleString('fr-FR') }, fmtTime(e.ts, true)),
        el('span', { class: `lvl ${lvl}` }, lvl.toUpperCase()),
        el('span', { class: 'svc', title: `Filtrer sur service="${svc}"`, onclick: () => svc && addLogFilter('service', svc) }, svc),
        el('span', {}, ...highlight(e.msg, found.terms), extra ? el('span', { class: 'extra' }, extra) : null));
    }));
    if (!found.entries.length) $('#log-list').append(el('li', { class: 'muted' }, el('span'), el('span'), el('span'), 'Aucune ligne ne correspond.'));
  } catch (err) {
    $('#logs-error').hidden = false;
    $('#logs-error').textContent = err.message;
  }
}

// ------------------------------------------------------------------ alertes

const STATE_LABEL = { firing: ['déclenchée', 'alert'], pending: ['en attente', 'clock'], inactive: ['normale', 'check'], resolved: ['résolue', 'check'] };
const badge = (stateName) => {
  const [label, ic] = STATE_LABEL[stateName] || [stateName, 'clock'];
  return el('span', { class: `badge ${stateName}` }, icon(ic), label);
};

async function refreshAlerts() {
  const data = await api('alerts');
  updateFiring(data.rules.flatMap((r) => r.alerts).filter((a) => a.state === 'firing').length);
  const order = { firing: 0, pending: 1, inactive: 2 };
  const rules = [...data.rules].sort((a, b) => order[a.state] - order[b.state]);
  $('#rules').replaceChildren(...rules.map((r) => el('div', { class: `rule ${r.state}` },
    el('div', { class: 'rule-head' }, badge(r.state), el('h3', {}, r.name), r.labels.severity ? el('span', { class: 'muted' }, r.labels.severity) : null,
      el('span', { class: 'meta' }, `pendant ${r.for} · évaluée ${r.lastEval ? fmtAgo(r.lastEval) : 'jamais'} en ${r.evalMs.toFixed(1)} ms`)),
    el('code', {}, el('a', { href: `#explore?q=${encodeURIComponent(r.expr)}`, style: 'color:inherit' }, r.expr)),
    r.error ? el('div', { class: 'error' }, r.error) : null,
    r.alerts.length ? el('ul', { class: 'instances' }, r.alerts.map((a) => el('li', {}, badge(a.state), el('span', {}, a.summary || fullName(a.labels)), el('span', { class: 'muted' }, `depuis ${fmtAgo(a.activeSince).replace('il y a ', '')}`)))) : null)));
  $('#history').replaceChildren(...(data.history.length ? data.history.map((e) => el('li', {},
    el('span', { class: 'muted' }, fmtTime(e.ts, true)), badge(e.status), el('span', {}, el('b', {}, e.rule), ' ', e.summary))) : [el('li', { class: 'muted' }, 'Aucune transition depuis le démarrage.')]));
}

// ------------------------------------------------------------------ état

async function refreshStatus() {
  const [s, targets] = await Promise.all([api('status'), api('targets')]);
  $('#storage-tiles').replaceChildren(
    tile('Stockage', UNITS.bytes(s.bytes), `${UNITS.bytes(s.rawBytes)} sans compression`, 'table'),
    tile('Octets par échantillon', s.bytesPerSample.toFixed(2), 'Gorilla : 16 octets bruts', 'chart'),
    tile('Rejetés (désordre)', fmtNum(s.outOfOrder), `${fmtNum(s.appended)} acceptés`, 'alert'),
    tile('Journal d’écriture', UNITS.bytes(s.walBytes), s.dataDir ? s.dataDir : 'mémoire seule', 'logs'),
    tile('Rétention', s.retention, `actif depuis ${Math.round(s.uptimeSeconds / 60)} min`, 'clock'),
  );
  $('#targets').replaceChildren(el('table', {},
    el('thead', {}, el('tr', {}, ['État', 'Job', 'Instance', 'URL', 'Échantillons', 'Durée', 'Dernière collecte', 'Erreur'].map((h) => el('th', {}, h)))),
    el('tbody', {}, targets.map((t) => el('tr', {},
      el('td', {}, el('span', { class: `badge ${t.health}` }, icon(t.health === 'up' ? 'check' : t.health === 'down' ? 'alert' : 'clock'), t.health)),
      el('td', {}, t.job), el('td', {}, el('code', {}, t.instance)), el('td', {}, el('code', {}, t.url)),
      el('td', { class: 'num' }, t.samples), el('td', { class: 'num' }, `${(t.durationMs || 0).toFixed(1)} ms`),
      el('td', {}, t.lastScrape ? fmtAgo(t.lastScrape) : '—'), el('td', {}, t.error || ''))))));
  $('.snippet').textContent = $('.snippet').textContent.replaceAll('HOST', location.host);
}

// ------------------------------------------------------------------ navigation et rafraîchissement

const REFRESH = { dashboard: refreshDashboard, explore: () => runExplore(), logs: refreshLogs, alerts: refreshAlerts, status: refreshStatus };

function route() {
  const [view, qs] = (location.hash.slice(1) || 'dashboard').split('?');
  state.view = REFRESH[view] ? view : 'dashboard';
  for (const s of document.querySelectorAll('.view')) s.hidden = s.id !== `view-${state.view}`;
  for (const a of document.querySelectorAll('nav a')) a.classList.toggle('on', a.dataset.view === state.view);
  const q = new URLSearchParams(qs || '').get('q');
  if (state.view === 'explore' && q) $('#query').value = q;
  if (state.view === 'explore' && !$('#query').value) $('#query').value = EXAMPLES[1];
  hideTooltip();
  refresh();
}

let busy = false;
async function refresh() {
  if (busy) return;
  busy = true;
  try {
    await REFRESH[state.view]();
  } catch (err) {
    console.error(err);
  } finally {
    busy = false;
  }
}

$('#range').addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (!b) return;
  state.range = Number(b.dataset.range);
  for (const x of $('#range').children) x.classList.toggle('on', x === b);
  refresh();
});

$('#live').addEventListener('click', () => {
  state.live = !state.live;
  $('#live').classList.toggle('on', state.live);
  $('#live use').setAttribute('href', state.live ? '#i-pause' : '#i-play');
  $('#live span').textContent = state.live ? 'Direct' : 'En pause';
});

setInterval(() => {
  if (state.live && !document.hidden && tooltip.hidden) refresh();
}, 5000);

addEventListener('hashchange', route);
route();
