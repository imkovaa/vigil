//! L'application : état partagé, API HTTP et tâches de fond.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::alerts::{self, Alerting, Event, Rule};
use crate::demo::Demo;
use crate::exposition;
use crate::http::{self, Request, Response};
use crate::labels::{self, Labels};
use crate::logs::{self, LogEntry, LogQuery, LogStore};
use crate::promql::{self, Value};
use crate::tsdb::Db;
use crate::util::{format_value, json_num, json_str, now_ms, parse_duration};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const STYLE_CSS: &str = include_str!("../web/style.css");

pub struct Config {
    pub listen: String,
    pub data: Option<PathBuf>,
    pub retention_ms: i64,
    pub demo: bool,
    pub targets: Vec<String>,
    pub scrape_interval_ms: i64,
    pub rules: Vec<Rule>,
    pub webhook: Option<String>,
    pub log_capacity: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: "127.0.0.1:9900".into(),
            data: None,
            retention_ms: 24 * 3_600_000,
            demo: false,
            targets: Vec::new(),
            scrape_interval_ms: 5000,
            rules: alerts::parse_rules(alerts::DEFAULT_RULES).unwrap(),
            webhook: None,
            log_capacity: 200_000,
        }
    }
}

pub struct Target {
    pub url: String,
    pub job: String,
    pub instance: String,
    pub health: &'static str,
    pub last_scrape: i64,
    pub last_error: Option<String>,
    pub duration_ms: f64,
    pub samples: usize,
}

pub struct App {
    pub db: RwLock<Db>,
    pub logs: RwLock<LogStore>,
    pub alerts: Mutex<Alerting>,
    pub targets: Mutex<Vec<Target>>,
    pub config: Config,
    started: i64,
    requests: Mutex<HashMap<String, u64>>,
    query_time: Mutex<(f64, u64)>,
}

impl App {
    pub fn new(mut config: Config) -> std::io::Result<Arc<App>> {
        let (db, logs) = match &config.data {
            Some(dir) => (Db::open(dir)?, LogStore::open(dir, config.log_capacity)?),
            None => (Db::memory(), LogStore::new(config.log_capacity)),
        };
        let targets = config
            .targets
            .iter()
            .map(|spec| {
                // `job=http://host:port/metrics` ou simplement l'URL.
                let (job, url) = match spec.split_once('=') {
                    Some((job, url)) if !job.contains('/') => (job.to_string(), url.to_string()),
                    _ => ("scrape".to_string(), spec.clone()),
                };
                let instance = url
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .to_string();
                Target {
                    url,
                    job,
                    instance,
                    health: "unknown",
                    last_scrape: 0,
                    last_error: None,
                    duration_ms: 0.0,
                    samples: 0,
                }
            })
            .collect();
        let rules = std::mem::take(&mut config.rules);
        Ok(Arc::new(App {
            db: RwLock::new(db),
            logs: RwLock::new(logs),
            alerts: Mutex::new(Alerting::new(rules)),
            targets: Mutex::new(targets),
            config,
            started: now_ms(),
            requests: Mutex::new(HashMap::new()),
            query_time: Mutex::new((0.0, 0)),
        }))
    }

    /// Écrit un lot d'échantillons ; renvoie (acceptés, refusés).
    pub fn ingest(&self, samples: impl IntoIterator<Item = (Labels, f64, i64)>) -> (usize, usize) {
        let mut db = self.db.write().unwrap();
        let (mut ok, mut rejected) = (0, 0);
        for (l, v, t) in samples {
            if db.append(l, t, v) {
                ok += 1;
            } else {
                rejected += 1;
            }
        }
        db.commit();
        (ok, rejected)
    }

    pub fn ingest_logs(&self, entries: impl IntoIterator<Item = LogEntry>) -> usize {
        let mut store = self.logs.write().unwrap();
        let mut n = 0;
        for e in entries {
            store.push(e);
            n += 1;
        }
        store.flush();
        n
    }

    /// Métriques internes de vigil, au format des autres cibles.
    pub fn self_metrics(&self) -> Vec<(Labels, f64)> {
        let m = |name: &str, extra: &[(&str, &str)], v: f64| {
            let mut pairs: Vec<(&str, &str)> = vec![("__name__", name)];
            pairs.extend_from_slice(extra);
            (labels::labels(pairs), v)
        };
        let stats = self.db.read().unwrap().stats();
        let mut out = vec![
            m("vigil_series", &[], stats.series as f64),
            m("vigil_samples", &[], stats.samples as f64),
            m("vigil_storage_bytes", &[], stats.bytes as f64),
            m(
                "vigil_bytes_per_sample",
                &[],
                if stats.samples > 0 {
                    stats.bytes as f64 / stats.samples as f64
                } else {
                    0.0
                },
            ),
            m("vigil_samples_appended_total", &[], stats.appended as f64),
            m(
                "vigil_out_of_order_samples_total",
                &[],
                stats.out_of_order as f64,
            ),
            m("vigil_wal_bytes", &[], stats.wal_bytes as f64),
            m(
                "vigil_uptime_seconds",
                &[],
                (now_ms() - self.started) as f64 / 1000.0,
            ),
        ];
        {
            let logs = self.logs.read().unwrap();
            out.push(m("vigil_log_entries", &[], logs.len() as f64));
            for ((service, level), n) in &logs.counters {
                out.push(m(
                    "vigil_log_lines_total",
                    &[("service", service), ("level", level)],
                    *n as f64,
                ));
            }
        }
        for (handler, n) in self.requests.lock().unwrap().iter() {
            out.push(m(
                "vigil_http_requests_total",
                &[("handler", handler)],
                *n as f64,
            ));
        }
        let (sum, count) = *self.query_time.lock().unwrap();
        out.push(m("vigil_query_duration_seconds_sum", &[], sum));
        out.push(m("vigil_query_duration_seconds_count", &[], count as f64));
        out.push(m(
            "vigil_alerts_firing",
            &[],
            self.alerts.lock().unwrap().firing() as f64,
        ));
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    // ------------------------------------------------------------ tâches de fond

    pub fn start_background(self: &Arc<Self>) {
        // L'historique de démonstration est écrit avant toute collecte, pour que les
        // compteurs internes ne voient pas ce remplissage comme un pic.
        let demo = self.config.demo.then(|| self.demo_backfill());
        let interval = Duration::from_millis(self.config.scrape_interval_ms as u64);

        // Auto-collecte : vigil se surveille lui-même.
        let app = self.clone();
        std::thread::spawn(move || loop {
            let now = now_ms();
            let instance = app.config.listen.clone();
            let mut batch: Vec<(Labels, f64, i64)> = app
                .self_metrics()
                .into_iter()
                .map(|(mut l, v)| {
                    labels::set(&mut l, "job", "vigil");
                    labels::set(&mut l, "instance", &instance);
                    (l, v, now)
                })
                .collect();
            batch.push((
                labels::labels([
                    ("__name__", "up"),
                    ("job", "vigil"),
                    ("instance", instance.as_str()),
                ]),
                1.0,
                now,
            ));
            app.ingest(batch);
            std::thread::sleep(interval);
        });

        let count = self.targets.lock().unwrap().len();
        for i in 0..count {
            let app = self.clone();
            std::thread::spawn(move || loop {
                app.scrape(i);
                std::thread::sleep(interval);
            });
        }

        let app = self.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            app.evaluate_alerts();
        });

        if self.config.data.is_some() {
            let app = self.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs(60));
                if let Err(e) = app.persist() {
                    eprintln!("vigil: snapshot failed: {e}");
                }
            });
        }

        if let Some((demo, t)) = demo {
            let app = self.clone();
            std::thread::spawn(move || app.run_demo(demo, t));
        }
    }

    /// Instantané de la base et compaction du fichier de journaux.
    pub fn persist(&self) -> std::io::Result<()> {
        let mut db = self.db.write().unwrap();
        db.apply_retention(now_ms() - self.config.retention_ms);
        db.snapshot()?;
        drop(db);
        self.logs.write().unwrap().compact_file()
    }

    fn scrape(&self, i: usize) {
        let (url, job, instance) = {
            let t = &self.targets.lock().unwrap()[i];
            (t.url.clone(), t.job.clone(), t.instance.clone())
        };
        let started = Instant::now();
        let now = now_ms();
        let result = http::get(&url, Duration::from_secs(10)).and_then(|(status, body)| {
            if status != 200 {
                return Err(format!("HTTP status {status}"));
            }
            exposition::parse(&String::from_utf8_lossy(&body))
        });
        let duration = started.elapsed().as_secs_f64();
        let base = |name: &str| {
            labels::labels([
                ("__name__", name),
                ("job", job.as_str()),
                ("instance", instance.as_str()),
            ])
        };
        let mut batch = Vec::new();
        let (health, error, n) = match result {
            Ok(samples) => {
                let n = samples.len();
                for s in samples {
                    let mut l = s.labels;
                    labels::set(&mut l, "job", &job);
                    labels::set(&mut l, "instance", &instance);
                    batch.push((l, s.value, s.timestamp.unwrap_or(now)));
                }
                ("up", None, n)
            }
            Err(e) => ("down", Some(e), 0),
        };
        batch.push((base("up"), if health == "up" { 1.0 } else { 0.0 }, now));
        batch.push((base("scrape_duration_seconds"), duration, now));
        batch.push((base("scrape_samples_scraped"), n as f64, now));
        self.ingest(batch);
        let mut targets = self.targets.lock().unwrap();
        let t = &mut targets[i];
        t.health = health;
        t.last_error = error;
        t.last_scrape = now;
        t.duration_ms = duration * 1000.0;
        t.samples = n;
    }

    pub fn evaluate_alerts(&self) {
        let now = now_ms();
        let (events, series) = {
            let db = self.db.read().unwrap();
            self.alerts.lock().unwrap().evaluate(&db, now)
        };
        if !series.is_empty() {
            self.ingest(series.into_iter().map(|(l, v)| (l, v, now)));
        }
        for e in &events {
            eprintln!(
                "vigil: alert {} {} {}",
                e.rule,
                e.kind,
                labels::format(&e.labels)
            );
        }
        if let Some(url) = self.config.webhook.clone() {
            let notify: Vec<&Event> = events.iter().filter(|e| e.kind != "pending").collect();
            if !notify.is_empty() {
                let body = format!(
                    "{{\"alerts\":[{}]}}",
                    notify
                        .iter()
                        .map(|e| event_json(e))
                        .collect::<Vec<_>>()
                        .join(",")
                );
                std::thread::spawn(move || {
                    if let Err(e) = http::post(
                        &url,
                        "application/json",
                        body.as_bytes(),
                        Duration::from_secs(10),
                    ) {
                        eprintln!("vigil: webhook failed: {e}");
                    }
                });
            }
        }
    }

    /// Une heure d'historique au pas de 15 s, sauf si la base contient déjà des données
    /// de démonstration (redémarrage) : on repart alors de maintenant.
    fn demo_backfill(&self) -> (Demo, i64) {
        let now = now_ms();
        let existing = !self
            .db
            .read()
            .unwrap()
            .select(
                &[labels::Matcher::eq(labels::NAME, "http_requests_total")],
                now - 3_600_000,
                now,
            )
            .is_empty();
        if existing {
            return (Demo::new(now), now);
        }
        let mut demo = Demo::new(now - 3_600_000);
        let mut t = now - 3_600_000;
        while t < now - 15_000 {
            t += 15_000;
            let (samples, logs) = demo.step(t, 15_000);
            self.ingest(samples.into_iter().map(|(l, v)| (l, v, t)));
            self.ingest_logs(logs);
        }
        (demo, t)
    }

    fn run_demo(&self, mut demo: Demo, mut t: i64) {
        let step = 2000;
        loop {
            let next = t + step;
            let wait = next - now_ms();
            if wait > 0 {
                std::thread::sleep(Duration::from_millis(wait as u64));
            }
            t = next;
            let (samples, logs) = demo.step(t, step);
            self.ingest(samples.into_iter().map(|(l, v)| (l, v, t)));
            self.ingest_logs(logs);
        }
    }

    // ------------------------------------------------------------ API HTTP

    pub fn handle(&self, req: Request) -> Response {
        let handler = match req.path.as_str() {
            p if p.starts_with("/api/v1/label/") => "/api/v1/label/:name/values",
            p if p.starts_with("/api/") || p == "/metrics" => p,
            _ => "/ui",
        };
        *self
            .requests
            .lock()
            .unwrap()
            .entry(handler.to_string())
            .or_default() += 1;
        let result = self.route(&req);
        result.unwrap_or_else(|e| {
            Response::json(
                400,
                format!(
                    "{{\"status\":\"error\",\"errorType\":\"bad_data\",\"error\":{}}}",
                    json_str(&e)
                ),
            )
        })
    }

    fn route(&self, req: &Request) -> Result<Response, String> {
        let get = req.method == "GET" || req.method == "HEAD";
        let post = req.method == "POST";
        Ok(match req.path.as_str() {
            "/" | "/index.html" if get => {
                Response::new(200, "text/html; charset=utf-8", INDEX_HTML)
            }
            "/app.js" if get => Response::new(200, "text/javascript; charset=utf-8", APP_JS),
            "/style.css" if get => Response::new(200, "text/css; charset=utf-8", STYLE_CSS),
            "/-/healthy" => Response::text(200, "ok\n"),
            "/metrics" if get => Response::new(
                200,
                "text/plain; version=0.0.4",
                exposition::render(&self.self_metrics()),
            ),
            "/api/v1/query" if get || post => self.query(req)?,
            "/api/v1/query_range" if get || post => self.query_range(req)?,
            "/api/v1/labels" => success(json_list(&self.db.read().unwrap().label_names())),
            p if p.starts_with("/api/v1/label/") && p.ends_with("/values") => {
                let name = &p["/api/v1/label/".len()..p.len() - "/values".len()];
                success(json_list(&self.db.read().unwrap().label_values(name)))
            }
            "/api/v1/series" => {
                let mut matchers = Vec::new();
                for m in req.params("match[]") {
                    match promql::parse(m)? {
                        promql::Expr::Selector(s) => matchers.extend(s.matchers),
                        _ => return Err(format!("match[] must be a series selector: {m}")),
                    }
                }
                let series = self.db.read().unwrap().series_labels(&matchers);
                success(format!(
                    "[{}]",
                    series
                        .iter()
                        .take(10_000)
                        .map(labels_json)
                        .collect::<Vec<_>>()
                        .join(",")
                ))
            }
            "/api/v1/push" if post => {
                let text = String::from_utf8_lossy(&req.body);
                let samples = exposition::parse(&text)?;
                let now = now_ms();
                let job = req.param("job").map(str::to_string);
                let (ok, rejected) = self.ingest(samples.into_iter().map(|s| {
                    let mut l = s.labels;
                    if let Some(job) = &job {
                        labels::set(&mut l, "job", job);
                    }
                    (l, s.value, s.timestamp.unwrap_or(now))
                }));
                success(format!("{{\"accepted\":{ok},\"rejected\":{rejected}}}"))
            }
            "/api/v1/logs" if post => {
                let defaults: Vec<(String, String)> = req.query.clone();
                let now = now_ms();
                let text = String::from_utf8_lossy(&req.body);
                let n = self.ingest_logs(
                    text.lines()
                        .filter_map(|l| logs::entry_from_line(l, &defaults, now)),
                );
                success(format!("{{\"accepted\":{n}}}"))
            }
            "/api/v1/logs" if get => self.log_search(req)?,
            "/api/v1/logs/volume" => self.log_volume(req)?,
            "/api/v1/logs/labels" => {
                let name = req.param("name").unwrap_or("service");
                success(json_list(&self.logs.read().unwrap().label_values(name)))
            }
            "/api/v1/alerts" => success(self.alerts_json()),
            "/api/v1/targets" => success(self.targets_json()),
            "/api/v1/status" => success(self.status_json()),
            "/api/v1/query" | "/api/v1/query_range" | "/api/v1/push" => {
                Response::text(405, "method not allowed\n")
            }
            _ => Response::text(404, "not found\n"),
        })
    }

    fn timed<T>(&self, f: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let r = f();
        let mut q = self.query_time.lock().unwrap();
        q.0 += started.elapsed().as_secs_f64();
        q.1 += 1;
        r
    }

    fn query(&self, req: &Request) -> Result<Response, String> {
        let expr = promql::parse(req.param("query").ok_or("missing 'query' parameter")?)?;
        let t = match req.param("time") {
            Some(s) => parse_time(s)?,
            None => now_ms(),
        };
        let db = self.db.read().unwrap();
        let value = self.timed(|| promql::instant(&db, &expr, t))?;
        let ts = format_ts(t);
        Ok(success(match value {
            Value::Scalar(v) => format!(
                "{{\"resultType\":\"scalar\",\"result\":[{ts},{}]}}",
                json_str(&format_value(v))
            ),
            Value::Vector(v) => format!(
                "{{\"resultType\":\"vector\",\"result\":[{}]}}",
                v.iter()
                    .map(|(l, x)| format!(
                        "{{\"metric\":{},\"value\":[{ts},{}]}}",
                        labels_json(l),
                        json_str(&format_value(*x))
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Value::Matrix(m) => format!(
                "{{\"resultType\":\"matrix\",\"result\":[{}]}}",
                m.iter()
                    .map(|(l, p)| series_json(l, p))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        }))
    }

    fn query_range(&self, req: &Request) -> Result<Response, String> {
        let expr = promql::parse(req.param("query").ok_or("missing 'query' parameter")?)?;
        let end = match req.param("end") {
            Some(s) => parse_time(s)?,
            None => now_ms(),
        };
        let start = match req.param("start") {
            Some(s) => parse_time(s)?,
            None => end - 3_600_000,
        };
        let step = match req.param("step") {
            Some(s) => parse_step(s)?,
            None => ((end - start) / 250).max(1000),
        };
        let db = self.db.read().unwrap();
        let result = self.timed(|| promql::range(&db, &expr, start, end, step))?;
        Ok(success(format!(
            "{{\"resultType\":\"matrix\",\"result\":[{}]}}",
            result
                .iter()
                .map(|(l, p)| series_json(l, p))
                .collect::<Vec<_>>()
                .join(",")
        )))
    }

    fn log_window(req: &Request) -> Result<(LogQuery, i64, i64), String> {
        let q = LogQuery::parse(req.param("query").unwrap_or(""))?;
        let end = match req.param("end") {
            Some(s) => parse_time(s)?,
            None => now_ms(),
        };
        let start = match req.param("start") {
            Some(s) => parse_time(s)?,
            None => end - 3_600_000,
        };
        Ok((q, start, end))
    }

    fn log_search(&self, req: &Request) -> Result<Response, String> {
        let (q, start, end) = Self::log_window(req)?;
        let limit = req
            .param("limit")
            .and_then(|s| s.parse().ok())
            .unwrap_or(200usize)
            .min(5000);
        let entries = self.timed(|| self.logs.read().unwrap().search(&q, start, end, limit));
        let items: Vec<String> = entries
            .iter()
            .map(|e| {
                format!(
                    "{{\"ts\":{},\"labels\":{},\"msg\":{}}}",
                    e.ts,
                    labels_json(&e.labels),
                    json_str(&e.msg)
                )
            })
            .collect();
        let terms: Vec<String> = q
            .words
            .iter()
            .chain(q.phrases.iter())
            .map(|w| json_str(w))
            .collect();
        Ok(success(format!(
            "{{\"entries\":[{}],\"terms\":[{}]}}",
            items.join(","),
            terms.join(",")
        )))
    }

    fn log_volume(&self, req: &Request) -> Result<Response, String> {
        let (q, start, end) = Self::log_window(req)?;
        let buckets = req
            .param("buckets")
            .and_then(|s| s.parse().ok())
            .unwrap_or(60usize);
        let v = self.logs.read().unwrap().volume(&q, start, end, buckets);
        let items: Vec<String> = v
            .iter()
            .map(|(t, counts)| {
                let mut c: Vec<(&String, &u64)> = counts.iter().collect();
                c.sort();
                format!(
                    "{{\"ts\":{t},\"counts\":{{{}}}}}",
                    c.iter()
                        .map(|(k, n)| format!("{}:{n}", json_str(k)))
                        .collect::<Vec<_>>()
                        .join(",")
                )
            })
            .collect();
        Ok(success(format!("[{}]", items.join(","))))
    }

    fn alerts_json(&self) -> String {
        let a = self.alerts.lock().unwrap();
        let rules: Vec<String> = a
            .rules
            .iter()
            .map(|r| {
                let state = if r.alerts.values().any(|x| x.state == alerts::State::Firing) {
                    "firing"
                } else if r.alerts.is_empty() {
                    "inactive"
                } else {
                    "pending"
                };
                let instances: Vec<String> = r
                    .alerts
                    .values()
                    .map(|x| format!("{{\"labels\":{},\"state\":\"{}\",\"activeSince\":{},\"value\":{},\"summary\":{}}}", labels_json(&x.labels), x.state.as_str(), x.active_since, json_num(x.value), json_str(&x.summary)))
                    .collect();
                format!(
                    "{{\"name\":{},\"expr\":{},\"for\":{},\"labels\":{},\"state\":\"{state}\",\"lastEval\":{},\"evalMs\":{},\"error\":{},\"alerts\":[{}]}}",
                    json_str(&r.rule.name),
                    json_str(&r.rule.expr),
                    json_str(&alerts::describe_for(r.rule.for_ms)),
                    labels_json(&r.rule.labels),
                    r.last_eval,
                    json_num(r.eval_ms),
                    r.last_error.as_deref().map_or("null".into(), json_str),
                    instances.join(",")
                )
            })
            .collect();
        let history: Vec<String> = a.history.iter().take(200).map(event_json).collect();
        format!(
            "{{\"rules\":[{}],\"history\":[{}]}}",
            rules.join(","),
            history.join(",")
        )
    }

    fn targets_json(&self) -> String {
        let mut items = vec![format!(
            "{{\"job\":\"vigil\",\"instance\":{},\"url\":\"(internal)\",\"health\":\"up\",\"lastScrape\":{},\"durationMs\":0,\"samples\":{},\"error\":null}}",
            json_str(&self.config.listen),
            now_ms(),
            self.self_metrics().len()
        )];
        for t in self.targets.lock().unwrap().iter() {
            items.push(format!(
                "{{\"job\":{},\"instance\":{},\"url\":{},\"health\":\"{}\",\"lastScrape\":{},\"durationMs\":{},\"samples\":{},\"error\":{}}}",
                json_str(&t.job),
                json_str(&t.instance),
                json_str(&t.url),
                t.health,
                t.last_scrape,
                json_num(t.duration_ms),
                t.samples,
                t.last_error.as_deref().map_or("null".into(), json_str)
            ));
        }
        format!("[{}]", items.join(","))
    }

    fn status_json(&self) -> String {
        let s = self.db.read().unwrap().stats();
        let logs = self.logs.read().unwrap().len();
        let raw = s.samples * 16;
        format!(
            "{{\"series\":{},\"samples\":{},\"bytes\":{},\"rawBytes\":{raw},\"bytesPerSample\":{},\"appended\":{},\"outOfOrder\":{},\"walBytes\":{},\"logEntries\":{logs},\"logCapacity\":{},\"uptimeSeconds\":{},\"retention\":{},\"dataDir\":{},\"demo\":{},\"version\":\"{}\"}}",
            s.series,
            s.samples,
            s.bytes,
            json_num(if s.samples > 0 { s.bytes as f64 / s.samples as f64 } else { 0.0 }),
            s.appended,
            s.out_of_order,
            s.wal_bytes,
            self.config.log_capacity,
            (now_ms() - self.started) / 1000,
            json_str(&crate::util::format_duration(self.config.retention_ms)),
            self.config.data.as_ref().map_or("null".into(), |d| json_str(&d.display().to_string())),
            self.config.demo,
            env!("CARGO_PKG_VERSION")
        )
    }
}

fn success(data: String) -> Response {
    Response::json(200, format!("{{\"status\":\"success\",\"data\":{data}}}"))
}

fn json_list(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| json_str(s))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn labels_json(l: &Labels) -> String {
    format!(
        "{{{}}}",
        l.iter()
            .map(|(k, v)| format!("{}:{}", json_str(k), json_str(v)))
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn format_ts(t: i64) -> String {
    format!("{}", t as f64 / 1000.0)
}

fn series_json(l: &Labels, points: &[(i64, f64)]) -> String {
    let values: Vec<String> = points
        .iter()
        .map(|(t, v)| format!("[{},{}]", format_ts(*t), json_str(&format_value(*v))))
        .collect();
    format!(
        "{{\"metric\":{},\"values\":[{}]}}",
        labels_json(l),
        values.join(",")
    )
}

fn event_json(e: &Event) -> String {
    format!(
        "{{\"ts\":{},\"rule\":{},\"status\":\"{}\",\"labels\":{},\"value\":{},\"summary\":{}}}",
        e.ts,
        json_str(&e.rule),
        e.kind,
        labels_json(&e.labels),
        json_num(e.value),
        json_str(&e.summary)
    )
}

/// Secondes depuis 1970 (décimales permises), comme l'API de Prometheus.
fn parse_time(s: &str) -> Result<i64, String> {
    s.parse::<f64>()
        .map(|x| (x * 1000.0).round() as i64)
        .map_err(|_| format!("invalid time {s:?}: expected seconds since 1970"))
}

fn parse_step(s: &str) -> Result<i64, String> {
    let ms = match s.parse::<f64>() {
        Ok(x) => (x * 1000.0) as i64,
        Err(_) => parse_duration(s)?,
    };
    if ms <= 0 {
        return Err("step must be positive".into());
    }
    Ok(ms)
}
