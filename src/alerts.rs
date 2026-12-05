//! Règles d'alerte évaluées périodiquement.
//!
//! ```text
//! alert HighErrorRate
//!   expr: sum by (service) (rate(http_requests_total{status=~"5.."}[1m])) > 0.5
//!   for: 30s
//!   severity: critical
//!   summary: Error rate is {value} req/s on {service}
//! ```
//!
//! Chaque série renvoyée par `expr` est une alerte : en attente (`pending`) tant que
//! la condition dure moins que `for`, puis déclenchée (`firing`). Elle est résolue
//! dès que la série disparaît du résultat.

use std::collections::{BTreeMap, VecDeque};

use crate::labels::{self, Labels, NAME};
use crate::promql::{self, Expr, Value};
use crate::tsdb::Db;
use crate::util::{format_duration, parse_duration};

#[derive(Debug, Clone)]
pub struct Rule {
    pub name: String,
    pub expr: String,
    parsed: Expr,
    pub for_ms: i64,
    /// Étiquettes ajoutées à chaque alerte (severity…).
    pub labels: Labels,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Pending,
    Firing,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Firing => "firing",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Alert {
    pub labels: Labels,
    pub state: State,
    pub active_since: i64,
    pub value: f64,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub ts: i64,
    pub rule: String,
    pub labels: Labels,
    /// pending, firing ou resolved.
    pub kind: &'static str,
    pub value: f64,
    pub summary: String,
}

pub struct RuleState {
    pub rule: Rule,
    pub alerts: BTreeMap<String, Alert>,
    pub last_eval: i64,
    pub last_error: Option<String>,
    pub eval_ms: f64,
}

pub struct Alerting {
    pub rules: Vec<RuleState>,
    pub history: VecDeque<Event>,
}

/// Bloc en cours de lecture : ligne, nom, champs.
type Block = (usize, String, Vec<(String, String)>);

pub fn parse_rules(text: &str) -> Result<Vec<Rule>, String> {
    let mut rules = Vec::new();
    let mut current: Option<Block> = None;
    let finish = |cur: Option<Block>, rules: &mut Vec<Rule>| -> Result<(), String> {
        let Some((line, name, fields)) = cur else {
            return Ok(());
        };
        let mut expr = None;
        let mut for_ms = 0;
        let mut summary = String::new();
        let mut extra = vec![("alertname".to_string(), name.clone())];
        for (k, v) in fields {
            match k.as_str() {
                "expr" => expr = Some(v),
                "for" => for_ms = parse_duration(&v).map_err(|e| format!("alert {name}: {e}"))?,
                "summary" => summary = v,
                _ => extra.push((k, v)),
            }
        }
        let expr = expr.ok_or_else(|| format!("alert {name} (line {line}): missing 'expr:'"))?;
        let parsed = promql::parse(&expr).map_err(|e| format!("alert {name}: {e}"))?;
        rules.push(Rule {
            name,
            expr,
            parsed,
            for_ms,
            labels: labels::labels(extra),
            summary,
        });
        Ok(())
    };
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix("alert ") {
            finish(current.take(), &mut rules)?;
            let name = name.trim();
            if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return Err(format!("line {}: invalid alert name {name:?}", n + 1));
            }
            current = Some((n + 1, name.to_string(), Vec::new()));
        } else if let Some((k, v)) = line.split_once(':') {
            let Some(cur) = current.as_mut() else {
                return Err(format!(
                    "line {}: field outside of an 'alert NAME' block",
                    n + 1
                ));
            };
            cur.2.push((k.trim().to_string(), v.trim().to_string()));
        } else {
            return Err(format!(
                "line {}: expected 'alert NAME' or 'key: value'",
                n + 1
            ));
        }
    }
    finish(current, &mut rules)?;
    Ok(rules)
}

/// Remplace `{label}` et `{value}` dans le résumé.
fn render_summary(template: &str, l: &Labels, value: f64) -> String {
    let mut out = template.replace(
        "{value}",
        format!("{:.3}", value)
            .trim_end_matches('0')
            .trim_end_matches('.'),
    );
    for (k, v) in l {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

impl Alerting {
    pub fn new(rules: Vec<Rule>) -> Self {
        Alerting {
            rules: rules
                .into_iter()
                .map(|rule| RuleState {
                    rule,
                    alerts: BTreeMap::new(),
                    last_eval: 0,
                    last_error: None,
                    eval_ms: 0.0,
                })
                .collect(),
            history: VecDeque::new(),
        }
    }

    /// Évalue toutes les règles ; renvoie les transitions et les séries `ALERTS` à écrire.
    pub fn evaluate(&mut self, db: &Db, now: i64) -> (Vec<Event>, Vec<(Labels, f64)>) {
        let mut events = Vec::new();
        let mut series = Vec::new();
        for rs in &mut self.rules {
            let started = std::time::Instant::now();
            let result = promql::instant(db, &rs.rule.parsed, now);
            rs.eval_ms = started.elapsed().as_secs_f64() * 1000.0;
            rs.last_eval = now;
            let samples = match result {
                Ok(Value::Vector(v)) => v,
                Ok(Value::Scalar(x)) => vec![(Labels::new(), x)],
                Ok(Value::Matrix(_)) => {
                    rs.last_error = Some("the expression returns a range vector".into());
                    continue;
                }
                Err(e) => {
                    rs.last_error = Some(e);
                    continue;
                }
            };
            rs.last_error = None;
            let mut active = BTreeMap::new();
            for (l, value) in samples {
                let mut al: Labels = l.into_iter().filter(|(k, _)| k != NAME).collect();
                for (k, v) in &rs.rule.labels {
                    labels::set(&mut al, k, v);
                }
                let key = labels::key(&al);
                let summary = render_summary(&rs.rule.summary, &al, value);
                let alert = match rs.alerts.remove(&key) {
                    Some(mut a) => {
                        a.value = value;
                        a.summary = summary;
                        if a.state == State::Pending && now - a.active_since >= rs.rule.for_ms {
                            a.state = State::Firing;
                            events.push(Event {
                                ts: now,
                                rule: rs.rule.name.clone(),
                                labels: a.labels.clone(),
                                kind: "firing",
                                value,
                                summary: a.summary.clone(),
                            });
                        }
                        a
                    }
                    None => {
                        let state = if rs.rule.for_ms == 0 {
                            State::Firing
                        } else {
                            State::Pending
                        };
                        events.push(Event {
                            ts: now,
                            rule: rs.rule.name.clone(),
                            labels: al.clone(),
                            kind: state.as_str(),
                            value,
                            summary: summary.clone(),
                        });
                        Alert {
                            labels: al,
                            state,
                            active_since: now,
                            value,
                            summary,
                        }
                    }
                };
                active.insert(key, alert);
            }
            // Ce qui n'est plus dans le résultat est résolu.
            for (_, a) in std::mem::replace(&mut rs.alerts, active) {
                if a.state == State::Firing {
                    events.push(Event {
                        ts: now,
                        rule: rs.rule.name.clone(),
                        labels: a.labels,
                        kind: "resolved",
                        value: a.value,
                        summary: a.summary,
                    });
                }
            }
            for a in rs.alerts.values() {
                let mut l = a.labels.clone();
                labels::set(&mut l, NAME, "ALERTS");
                labels::set(&mut l, "alertstate", a.state.as_str());
                series.push((l, 1.0));
            }
        }
        for e in &events {
            self.history.push_front(e.clone());
        }
        self.history.truncate(500);
        (events, series)
    }

    pub fn firing(&self) -> usize {
        self.rules
            .iter()
            .flat_map(|r| r.alerts.values())
            .filter(|a| a.state == State::Firing)
            .count()
    }
}

pub fn describe_for(ms: i64) -> String {
    if ms == 0 {
        "immediately".into()
    } else {
        format_duration(ms)
    }
}

/// Règles par défaut, adaptées aux métriques de la démonstration et à `up`.
pub const DEFAULT_RULES: &str = r#"
alert TargetDown
  expr: up == 0
  for: 15s
  severity: critical
  summary: Scrape target {instance} ({job}) is unreachable

alert HighErrorRate
  expr: sum by (service) (rate(http_requests_total{status=~"5.."}[1m])) / sum by (service) (rate(http_requests_total[1m])) > 0.05
  for: 20s
  severity: critical
  summary: {service} is failing {value} of its requests

alert SlowRequests
  expr: histogram_quantile(0.95, sum by (service, le) (rate(http_request_duration_seconds_bucket[1m]))) > 0.5
  for: 30s
  severity: warning
  summary: p95 latency of {service} is {value}s

alert ErrorLogBurst
  expr: sum by (service) (rate(vigil_log_lines_total{level="error"}[1m])) > 0.5
  for: 10s
  severity: warning
  summary: {service} logs {value} errors per second

alert QueueBacklog
  expr: queue_depth > 400
  for: 30s
  severity: warning
  summary: Queue {queue} holds {value} jobs
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::labels;

    #[test]
    fn parses_rule_files() {
        let rules = parse_rules(DEFAULT_RULES).unwrap();
        assert_eq!(rules.len(), 5);
        assert_eq!(rules[0].for_ms, 15_000);
        assert_eq!(labels::get(&rules[0].labels, "severity"), "critical");
        assert!(parse_rules("alert X\n  for: 5m")
            .unwrap_err()
            .contains("missing 'expr:'"));
        assert!(parse_rules("alert X\n  expr: rate(").is_err());
        assert!(parse_rules("expr: up").unwrap_err().contains("outside"));
    }

    #[test]
    fn pending_firing_resolved() {
        let rules = parse_rules("alert Hot\n  expr: temp > 50\n  for: 20s\n  severity: page\n  summary: {room} at {value}").unwrap();
        let mut a = Alerting::new(rules);
        let mut db = Db::memory();
        let l = labels([("__name__", "temp"), ("room", "lab")]);
        let mut kinds = Vec::new();
        for (i, temp) in [40.0, 60.0, 61.0, 62.0, 63.0, 30.0].iter().enumerate() {
            let t = i as i64 * 10_000;
            db.append(l.clone(), t, *temp);
            let (events, series) = a.evaluate(&db, t);
            kinds.extend(events.iter().map(|e| e.kind));
            if i == 3 {
                assert_eq!(events[0].summary, "lab at 62");
                assert_eq!(labels::get(&series[0].0, "alertstate"), "firing");
            }
        }
        assert_eq!(kinds, ["pending", "firing", "resolved"]);
        assert_eq!(a.history.len(), 3);
        assert_eq!(a.firing(), 0);
    }
}
