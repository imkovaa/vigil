//! Générateur de démonstration : trois services simulés produisent des métriques
//! (requêtes, latences en histogramme, mémoire, CPU, file d'attente) et des journaux.
//! Toutes les 3 à 5 minutes, un incident (erreurs, lenteur ou file bloquée) touche un
//! service pendant une à deux minutes : de quoi voir les alertes se déclencher.

use crate::labels::{labels, Labels};
use crate::logs::LogEntry;

const LE: [f64; 9] = [0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, f64::INFINITY];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Errors,
    Latency,
    Queue,
}

struct Incident {
    service: usize,
    kind: Kind,
    until: i64,
}

struct Service {
    name: &'static str,
    routes: &'static [(&'static str, f64)],
    base_rps: f64,
    median_latency: f64,
    requests: Vec<f64>,
    buckets: [f64; 9],
    latency_sum: f64,
    cpu: f64,
    memory: f64,
    leak: f64,
}

pub struct Demo {
    rng: u64,
    services: Vec<Service>,
    incident: Option<Incident>,
    next_incident: i64,
    queue: f64,
    started: i64,
}

const STATUSES: [&str; 4] = ["200", "404", "500", "503"];

impl Demo {
    pub fn new(start: i64) -> Demo {
        let svc = |name, routes, base_rps, median_latency, leak| Service {
            name,
            routes,
            base_rps,
            median_latency,
            requests: vec![0.0; 3 * STATUSES.len()],
            buckets: [0.0; 9],
            latency_sum: 0.0,
            cpu: 0.0,
            memory: 180e6,
            leak,
        };
        Demo {
            rng: 0x9E37_79B9_7F4A_7C15 ^ start as u64,
            services: vec![
                svc(
                    "api",
                    &[("/items", 0.6), ("/items/:id", 0.3), ("/login", 0.1)],
                    42.0,
                    0.03,
                    0.0,
                ),
                svc(
                    "checkout",
                    &[("/cart", 0.5), ("/pay", 0.3), ("/confirm", 0.2)],
                    9.0,
                    0.12,
                    40_000.0,
                ),
                svc(
                    "search",
                    &[("/search", 0.8), ("/suggest", 0.15), ("/reindex", 0.05)],
                    25.0,
                    0.06,
                    0.0,
                ),
            ],
            incident: None,
            next_incident: start + 90_000,
            queue: 20.0,
            started: start,
        }
    }

    fn rand(&mut self) -> f64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 11) as f64 / (1u64 << 53) as f64
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.rand() * items.len() as f64) as usize % items.len()]
    }

    fn hex(&mut self) -> String {
        self.rand();
        format!("{:016x}", self.rng)
    }

    /// Avance de `dt` millisecondes jusqu'à `t` ; renvoie métriques et journaux.
    pub fn step(&mut self, t: i64, dt: i64) -> (Vec<(Labels, f64)>, Vec<LogEntry>) {
        let dt_s = dt as f64 / 1000.0;
        let mut samples = Vec::new();
        let mut logs = Vec::new();

        // Début et fin d'incident.
        if self.incident.as_ref().is_some_and(|i| t >= i.until) {
            let i = self.incident.take().unwrap();
            let name = self.services[i.service].name;
            logs.push(LogEntry {
                ts: t,
                labels: labels([("service", name), ("level", "info")]),
                msg: "circuit breaker closed, traffic back to normal".into(),
            });
        }
        if self.incident.is_none() && t >= self.next_incident {
            let service = (self.rand() * 3.0) as usize % 3;
            let kind = *self.pick(&[Kind::Errors, Kind::Latency, Kind::Queue]);
            let until = t + 60_000 + (self.rand() * 60_000.0) as i64;
            self.next_incident = until + 180_000 + (self.rand() * 120_000.0) as i64;
            let name = self.services[service].name;
            let msg = match kind {
                Kind::Errors => "circuit breaker opened: dependency failing",
                Kind::Latency => "database connection pool exhausted, requests queuing",
                Kind::Queue => "email worker stalled: SMTP relay not responding",
            };
            logs.push(LogEntry {
                ts: t,
                labels: labels([("service", name), ("level", "warn")]),
                msg: msg.into(),
            });
            self.incident = Some(Incident {
                service,
                kind,
                until,
            });
        }
        let incident = self.incident.as_ref().map(|i| (i.service, i.kind));

        // Cycle de charge de 20 minutes.
        let phase = ((t - self.started) as f64 / 1_200_000.0) * std::f64::consts::TAU;
        for s in 0..self.services.len() {
            let hit = |k: Kind| incident == Some((s, k));
            let noise = 0.85 + 0.3 * self.rand();
            let r1 = self.rand();
            let r2 = self.rand();
            let svc = &self.services[s];
            let rps = svc.base_rps * (1.0 + 0.35 * (phase + s as f64).sin()) * noise;
            let total = rps * dt_s;
            let error_share = if hit(Kind::Errors) {
                0.18 + 0.1 * r1
            } else {
                0.004
            };
            let median =
                svc.median_latency * if hit(Kind::Latency) { 9.0 } else { 1.0 } * (0.9 + 0.2 * r2);
            let routes = svc.routes;
            let name = svc.name;

            let shares = [
                1.0 - error_share - 0.02,
                0.02,
                error_share * 0.6,
                error_share * 0.4,
            ];
            let svc = &mut self.services[s];
            for (r, (_, w)) in routes.iter().enumerate() {
                for (k, share) in shares.iter().enumerate() {
                    svc.requests[r * STATUSES.len() + k] += total * w * share;
                }
            }
            // Latence log-normale : part des requêtes sous chaque seuil.
            let sigma = 0.6;
            for (i, le) in LE.iter().enumerate() {
                let below = if le.is_infinite() {
                    1.0
                } else {
                    normal_cdf((le.ln() - median.ln()) / sigma)
                };
                svc.buckets[i] += total * below;
            }
            svc.latency_sum += total * median * (sigma * sigma / 2.0).exp();
            svc.cpu += dt_s * (0.15 + rps / svc.base_rps * 0.35);
            svc.memory += svc.leak * dt_s + (rps - svc.base_rps) * 2_000.0 * dt_s;
            let mut restarted = false;
            if svc.memory > 900e6 {
                svc.memory = 180e6;
                restarted = true;
            }

            for (r, (route, _)) in routes.iter().enumerate() {
                for (k, status) in STATUSES.iter().enumerate() {
                    samples.push((
                        labels([
                            ("__name__", "http_requests_total"),
                            ("service", name),
                            ("route", route),
                            ("status", status),
                        ]),
                        svc.requests[r * STATUSES.len() + k].floor(),
                    ));
                }
            }
            for (i, le) in LE.iter().enumerate() {
                let le = if le.is_infinite() {
                    "+Inf".to_string()
                } else {
                    le.to_string()
                };
                samples.push((
                    labels([
                        ("__name__", "http_request_duration_seconds_bucket"),
                        ("service", name),
                        ("le", &le),
                    ]),
                    svc.buckets[i].floor(),
                ));
            }
            samples.push((
                labels([
                    ("__name__", "http_request_duration_seconds_sum"),
                    ("service", name),
                ]),
                svc.latency_sum,
            ));
            samples.push((
                labels([
                    ("__name__", "http_request_duration_seconds_count"),
                    ("service", name),
                ]),
                svc.buckets[8].floor(),
            ));
            samples.push((
                labels([("__name__", "process_cpu_seconds_total"), ("service", name)]),
                svc.cpu,
            ));
            samples.push((
                labels([
                    ("__name__", "process_resident_memory_bytes"),
                    ("service", name),
                ]),
                svc.memory.max(50e6),
            ));
            samples.push((
                labels([
                    ("__name__", "up"),
                    ("job", name),
                    ("instance", &format!("{name}:8080")),
                ]),
                1.0,
            ));

            // Journaux : un échantillon des requêtes, toutes les erreurs (plafonnées).
            // Arrondi aléatoire : les taux faibles produisent quand même des lignes, en moyenne.
            let errors = (total * error_share + self.rand()).floor() as usize;
            let infos = (total * 0.03 * self.rand() * 2.0 + self.rand()).floor() as usize;
            if restarted {
                logs.push(LogEntry {
                    ts: t,
                    labels: labels([("service", name), ("level", "error")]),
                    msg: "out of memory: process killed and restarted".into(),
                });
            }
            for i in 0..infos.min(30) {
                let (route, _) = *self.pick(routes);
                let ms = (median * 1000.0 * (0.5 + self.rand())).round();
                let ts = t - dt + (i as i64 * dt) / (infos as i64 + 1);
                let trace = self.hex();
                if ms > 400.0 {
                    logs.push(LogEntry {
                        ts,
                        labels: labels([
                            ("service", name),
                            ("level", "warn"),
                            ("route", route),
                            ("trace_id", &trace),
                        ]),
                        msg: format!("slow request GET {route} took {ms}ms"),
                    });
                } else {
                    logs.push(LogEntry {
                        ts,
                        labels: labels([
                            ("service", name),
                            ("level", "info"),
                            ("route", route),
                            ("trace_id", &trace),
                        ]),
                        msg: format!("GET {route} 200 {ms}ms"),
                    });
                }
            }
            for i in 0..errors.min(25) {
                let (route, _) = *self.pick(routes);
                let msg = *self.pick(&[
                    "upstream timeout after 5000ms calling inventory",
                    "connection refused: orders-db:5432",
                    "payment provider returned 502 Bad Gateway",
                    "panic recovered: index out of range in cart handler",
                    "TLS handshake timeout with auth service",
                ]);
                let ts = t - dt + (i as i64 * dt) / (errors as i64 + 1);
                let trace = self.hex();
                logs.push(LogEntry {
                    ts,
                    labels: labels([
                        ("service", name),
                        ("level", "error"),
                        ("route", route),
                        ("trace_id", &trace),
                    ]),
                    msg: format!("POST {route} 503: {msg}"),
                });
            }
        }

        // File d'attente partagée : marche aléatoire, qui déborde pendant un incident.
        if incident.is_some_and(|(_, k)| k == Kind::Queue) {
            self.queue += 30.0 * dt_s * (0.5 + self.rand());
        } else {
            self.queue =
                (self.queue * 0.9f64.powf(dt_s) + (self.rand() - 0.4) * 10.0 * dt_s).max(0.0);
        }
        samples.push((
            labels([("__name__", "queue_depth"), ("queue", "emails")]),
            self.queue.round(),
        ));
        samples.push((
            labels([("__name__", "queue_depth"), ("queue", "webhooks")]),
            (8.0 + 6.0 * (phase * 3.0).sin()).round().max(0.0),
        ));
        (samples, logs)
    }
}

/// Fonction de répartition de la loi normale (approximation d'Abramowitz et Stegun).
fn normal_cdf(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.231_641_9 * x.abs());
    let d = 0.398_942_3 * (-x * x / 2.0).exp();
    let p = d
        * t
        * (0.319_381_5 + t * (-0.356_563_8 + t * (1.781_478 + t * (-1.821_256 + t * 1.330_274))));
    if x >= 0.0 {
        1.0 - p
    } else {
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_only_go_up_and_incidents_happen() {
        let mut d = Demo::new(0);
        let mut last: std::collections::HashMap<String, f64> = Default::default();
        let mut warned = false;
        for i in 1..=300 {
            let (samples, logs) = d.step(i * 2000, 2000);
            for (l, v) in samples {
                let key = crate::labels::format(&l);
                if key.contains("_total") || key.contains("_bucket") {
                    if let Some(prev) = last.get(&key) {
                        assert!(v >= *prev, "{key} went down");
                    }
                }
                last.insert(key, v);
            }
            warned |= logs.iter().any(|e| {
                e.msg.contains("opened") || e.msg.contains("exhausted") || e.msg.contains("stalled")
            });
        }
        assert!(warned, "an incident starts within 10 minutes");
        assert!((normal_cdf(0.0) - 0.5).abs() < 1e-6 && normal_cdf(3.0) > 0.998);
    }
}
