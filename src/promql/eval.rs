//! Évaluation PromQL. Une requête sur une plage évalue l'expression à chaque pas ;
//! les données de chaque sélecteur sont lues une seule fois pour toute la plage.

use std::collections::HashMap;
use std::rc::Rc;

use super::parser::{max_lookback, AggOp, BinOp, Expr, Selector};
use crate::labels::{self, Labels, NAME};
use crate::tsdb::Db;

/// Fenêtre dans laquelle un sélecteur instantané cherche le dernier échantillon.
pub const LOOKBACK_MS: i64 = 5 * 60_000;
pub const MAX_POINTS: i64 = 11_000;

/// Séries avec leurs points (horodatage en ms, valeur).
pub type Matrix = Vec<(Labels, Vec<(i64, f64)>)>;
type WindowFn = fn(&[(i64, f64)]) -> f64;

#[derive(Debug, Clone)]
pub enum Value {
    Scalar(f64),
    Vector(Vec<(Labels, f64)>),
    Matrix(Matrix),
}

impl Value {
    fn kind(&self) -> &'static str {
        match self {
            Value::Scalar(_) => "scalar",
            Value::Vector(_) => "instant vector",
            Value::Matrix(_) => "range vector",
        }
    }
}

type Data = Rc<Matrix>;

pub struct Evaluator<'a> {
    db: &'a Db,
    start: i64,
    end: i64,
    cache: HashMap<String, Data>,
}

/// Requête instantanée à l'instant `t`.
pub fn instant(db: &Db, expr: &Expr, t: i64) -> Result<Value, String> {
    let mut ev = Evaluator {
        db,
        start: t,
        end: t,
        cache: HashMap::new(),
    };
    match ev.eval(expr, t)? {
        Value::Matrix(m) => Ok(Value::Matrix(m)),
        v => Ok(v),
    }
}

/// Requête sur une plage : une série par jeu d'étiquettes, dans l'ordre d'apparition.
pub fn range(db: &Db, expr: &Expr, start: i64, end: i64, step: i64) -> Result<Matrix, String> {
    if step <= 0 {
        return Err("step must be positive".into());
    }
    if end < start {
        return Err("end must not be before start".into());
    }
    if (end - start) / step > MAX_POINTS {
        return Err(format!(
            "too many points: more than {MAX_POINTS} per series, increase the step"
        ));
    }
    let mut ev = Evaluator {
        db,
        start,
        end,
        cache: HashMap::new(),
    };
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut out: Matrix = Vec::new();
    let mut t = start;
    while t <= end {
        let samples =
            match ev.eval(expr, t)? {
                Value::Scalar(v) => vec![(Labels::new(), v)],
                Value::Vector(v) => v,
                Value::Matrix(_) => return Err(
                    "a range query must return a scalar or an instant vector, not a range vector"
                        .into(),
                ),
            };
        for (l, v) in samples {
            let k = labels::key(&l);
            let i = *index.entry(k).or_insert_with(|| {
                out.push((l, Vec::new()));
                out.len() - 1
            });
            out[i].1.push((t, v));
        }
        t += step;
    }
    Ok(out)
}

impl Evaluator<'_> {
    fn load(&mut self, sel: &Selector) -> Data {
        let key = sel.key();
        if let Some(d) = self.cache.get(&key) {
            return d.clone();
        }
        let window = sel.range.unwrap_or(LOOKBACK_MS);
        let data = Rc::new(self.db.select(
            &sel.matchers,
            self.start - window - sel.offset,
            self.end - sel.offset,
        ));
        self.cache.insert(key, data.clone());
        data
    }

    pub fn eval(&mut self, e: &Expr, t: i64) -> Result<Value, String> {
        Ok(match e {
            Expr::Number(n) => Value::Scalar(*n),
            Expr::Selector(sel) => {
                let data = self.load(sel);
                let at = t - sel.offset;
                match sel.range {
                    None => Value::Vector(
                        data.iter()
                            .filter_map(|(l, pts)| {
                                // Dernier échantillon dans (at - 5 min, at].
                                let i = pts.partition_point(|(ts, _)| *ts <= at);
                                (i > 0 && pts[i - 1].0 > at - LOOKBACK_MS)
                                    .then(|| (l.clone(), pts[i - 1].1))
                            })
                            .collect(),
                    ),
                    Some(r) => Value::Matrix(
                        data.iter()
                            .filter_map(|(l, pts)| {
                                let a = pts.partition_point(|(ts, _)| *ts <= at - r);
                                let b = pts.partition_point(|(ts, _)| *ts <= at);
                                (b > a).then(|| (l.clone(), pts[a..b].to_vec()))
                            })
                            .collect(),
                    ),
                }
            }
            Expr::Neg(inner) => match self.eval(inner, t)? {
                Value::Scalar(v) => Value::Scalar(-v),
                Value::Vector(v) => Value::Vector(
                    v.into_iter()
                        .map(|(l, x)| (labels::without_name(&l), -x))
                        .collect(),
                ),
                m => return Err(format!("cannot negate a {}", m.kind())),
            },
            Expr::Call { func, args } => self.call(func, args, t)?,
            Expr::Aggregate {
                op,
                by,
                labels: names,
                param,
                expr,
            } => {
                let param = match param {
                    Some(p) => Some(self.scalar(p, t, op_name(*op))?),
                    None => None,
                };
                let v = self.vector(expr, t, op_name(*op))?;
                Value::Vector(aggregate(*op, *by, names, param, v)?)
            }
            Expr::Binary {
                op,
                lhs,
                rhs,
                return_bool,
                matching,
            } => {
                let l = self.eval(lhs, t)?;
                let r = self.eval(rhs, t)?;
                binary(*op, l, r, *return_bool, matching.as_ref())?
            }
        })
    }

    fn vector(&mut self, e: &Expr, t: i64, ctx: &str) -> Result<Vec<(Labels, f64)>, String> {
        match self.eval(e, t)? {
            Value::Vector(v) => Ok(v),
            other => Err(format!(
                "{ctx}() expects an instant vector, got a {}",
                other.kind()
            )),
        }
    }

    fn matrix(&mut self, e: &Expr, t: i64, ctx: &str) -> Result<Matrix, String> {
        match self.eval(e, t)? {
            Value::Matrix(m) => Ok(m),
            other => Err(format!(
                "{ctx}() expects a range vector like metric[5m], got a {}",
                other.kind()
            )),
        }
    }

    fn scalar(&mut self, e: &Expr, t: i64, ctx: &str) -> Result<f64, String> {
        match self.eval(e, t)? {
            Value::Scalar(v) => Ok(v),
            other => Err(format!(
                "{ctx}() expects a scalar parameter, got a {}",
                other.kind()
            )),
        }
    }

    fn call(&mut self, func: &str, args: &[Expr], t: i64) -> Result<Value, String> {
        let arity = |n: usize| -> Result<(), String> {
            if args.len() == n {
                Ok(())
            } else {
                Err(format!(
                    "{func}() expects {n} argument{}, got {}",
                    if n == 1 { "" } else { "s" },
                    args.len()
                ))
            }
        };
        // Fonctions sur une fenêtre : rate(x[5m]), avg_over_time(x[5m])…
        let over_time: Option<WindowFn> = match func {
            "avg_over_time" => Some(|p| p.iter().map(|x| x.1).sum::<f64>() / p.len() as f64),
            "sum_over_time" => Some(|p| p.iter().map(|x| x.1).sum()),
            "min_over_time" => Some(|p| p.iter().map(|x| x.1).fold(f64::INFINITY, f64::min)),
            "max_over_time" => Some(|p| p.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max)),
            "count_over_time" => Some(|p| p.len() as f64),
            "last_over_time" => Some(|p| p.last().unwrap().1),
            "stddev_over_time" => Some(|p| stddev(&p.iter().map(|x| x.1).collect::<Vec<_>>())),
            _ => None,
        };
        if let Some(f) = over_time {
            arity(1)?;
            let m = self.matrix(&args[0], t, func)?;
            let keep_name = func == "last_over_time";
            return Ok(Value::Vector(
                m.into_iter()
                    .map(|(l, p)| {
                        (
                            if keep_name {
                                l
                            } else {
                                labels::without_name(&l)
                            },
                            f(&p),
                        )
                    })
                    .collect(),
            ));
        }
        // Fonctions élément par élément : abs(x), round(x)…
        let simple: Option<fn(f64) -> f64> = match func {
            "abs" => Some(f64::abs),
            "ceil" => Some(f64::ceil),
            "floor" => Some(f64::floor),
            "round" => Some(f64::round),
            "sqrt" => Some(f64::sqrt),
            "exp" => Some(f64::exp),
            "ln" => Some(f64::ln),
            "log2" => Some(f64::log2),
            "log10" => Some(f64::log10),
            _ => None,
        };
        if let Some(f) = simple {
            arity(1)?;
            let v = self.vector(&args[0], t, func)?;
            return Ok(Value::Vector(
                v.into_iter()
                    .map(|(l, x)| (labels::without_name(&l), f(x)))
                    .collect(),
            ));
        }
        Ok(match func {
            "rate" | "increase" | "delta" => {
                arity(1)?;
                let Expr::Selector(Selector {
                    range: Some(window),
                    ..
                }) = &args[0]
                else {
                    return Err(format!("{func}() expects a range vector like metric[5m]"));
                };
                let window = *window;
                let m = self.matrix(&args[0], t, func)?;
                Value::Vector(
                    m.into_iter()
                        .filter_map(|(l, p)| {
                            extrapolated(&p, t, window, func).map(|v| (labels::without_name(&l), v))
                        })
                        .collect(),
                )
            }
            "irate" | "idelta" => {
                arity(1)?;
                let m = self.matrix(&args[0], t, func)?;
                Value::Vector(
                    m.into_iter()
                        .filter(|(_, p)| p.len() >= 2)
                        .map(|(l, p)| {
                            let (t1, v1) = p[p.len() - 2];
                            let (t2, v2) = p[p.len() - 1];
                            let diff = if func == "irate" && v2 < v1 {
                                v2
                            } else {
                                v2 - v1
                            };
                            let v = if func == "irate" {
                                diff / ((t2 - t1) as f64 / 1000.0)
                            } else {
                                diff
                            };
                            (labels::without_name(&l), v)
                        })
                        .collect(),
                )
            }
            "histogram_quantile" => {
                arity(2)?;
                let q = self.scalar(&args[0], t, func)?;
                let v = self.vector(&args[1], t, func)?;
                Value::Vector(histogram_quantile(q, v))
            }
            "clamp_min" | "clamp_max" => {
                arity(2)?;
                let v = self.vector(&args[0], t, func)?;
                let s = self.scalar(&args[1], t, func)?;
                let max = func == "clamp_max";
                Value::Vector(
                    v.into_iter()
                        .map(|(l, x)| {
                            (
                                labels::without_name(&l),
                                if max { x.min(s) } else { x.max(s) },
                            )
                        })
                        .collect(),
                )
            }
            "clamp" => {
                arity(3)?;
                let v = self.vector(&args[0], t, func)?;
                let lo = self.scalar(&args[1], t, func)?;
                let hi = self.scalar(&args[2], t, func)?;
                Value::Vector(
                    v.into_iter()
                        .map(|(l, x)| (labels::without_name(&l), x.max(lo).min(hi)))
                        .collect(),
                )
            }
            "time" => {
                arity(0)?;
                Value::Scalar(t as f64 / 1000.0)
            }
            "vector" => {
                arity(1)?;
                Value::Vector(vec![(Labels::new(), self.scalar(&args[0], t, func)?)])
            }
            "scalar" => {
                arity(1)?;
                let v = self.vector(&args[0], t, func)?;
                Value::Scalar(if v.len() == 1 { v[0].1 } else { f64::NAN })
            }
            "absent" => {
                arity(1)?;
                let v = self.vector(&args[0], t, func)?;
                if !v.is_empty() {
                    Value::Vector(vec![])
                } else {
                    // Les égalités du sélecteur donnent les étiquettes du résultat.
                    let l = match &args[0] {
                        Expr::Selector(s) => labels::labels(
                            s.matchers
                                .iter()
                                .filter(|m| m.op == crate::labels::MatchOp::Eq && m.name != NAME)
                                .map(|m| (m.name.clone(), m.value.clone())),
                        ),
                        _ => Labels::new(),
                    };
                    Value::Vector(vec![(l, 1.0)])
                }
            }
            "sort" | "sort_desc" => {
                arity(1)?;
                let mut v = self.vector(&args[0], t, func)?;
                v.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                if func == "sort_desc" {
                    v.reverse();
                }
                Value::Vector(v)
            }
            _ => return Err(format!("unknown function {func}()")),
        })
    }
}

fn op_name(op: AggOp) -> &'static str {
    match op {
        AggOp::Sum => "sum",
        AggOp::Avg => "avg",
        AggOp::Min => "min",
        AggOp::Max => "max",
        AggOp::Count => "count",
        AggOp::Stddev => "stddev",
        AggOp::Topk => "topk",
        AggOp::Bottomk => "bottomk",
        AggOp::Quantile => "quantile",
    }
}

fn stddev(v: &[f64]) -> f64 {
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
}

fn quantile(q: f64, values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    if q < 0.0 {
        return f64::NEG_INFINITY;
    }
    if q > 1.0 {
        return f64::INFINITY;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = q * (values.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    values[lo] + (values[hi] - values[lo]) * (rank - lo as f64)
}

/// rate / increase / delta avec l'extrapolation aux bords de la fenêtre de Prometheus.
fn extrapolated(points: &[(i64, f64)], t: i64, window: i64, func: &str) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let counter = func != "delta";
    let (first_t, first_v) = points[0];
    let (last_t, last_v) = points[points.len() - 1];
    let mut result = last_v - first_v;
    if counter {
        // Une baisse signifie que le compteur a redémarré à zéro.
        result = 0.0;
        for w in points.windows(2) {
            result += if w[1].1 < w[0].1 {
                w[1].1
            } else {
                w[1].1 - w[0].1
            };
        }
    }
    let sampled = (last_t - first_t) as f64 / 1000.0;
    let avg_interval = sampled / (points.len() - 1) as f64;
    let mut to_start = (first_t - (t - window)) as f64 / 1000.0;
    let to_end = (t - last_t) as f64 / 1000.0;
    // Un compteur ne descend pas sous zéro : on n'extrapole pas au-delà.
    if counter && result > 0.0 && first_v >= 0.0 {
        let to_zero = sampled * (first_v / result);
        if to_zero < to_start {
            to_start = to_zero;
        }
    }
    let threshold = avg_interval * 1.1;
    let mut extended = sampled;
    extended += if to_start < threshold {
        to_start
    } else {
        avg_interval / 2.0
    };
    extended += if to_end < threshold {
        to_end
    } else {
        avg_interval / 2.0
    };
    result *= extended / sampled;
    Some(if func == "rate" {
        result / (window as f64 / 1000.0)
    } else {
        result
    })
}

fn histogram_quantile(q: f64, v: Vec<(Labels, f64)>) -> Vec<(Labels, f64)> {
    // Regroupe les compartiments par série (toutes les étiquettes sauf `le`).
    let mut groups: Vec<(Labels, Vec<(f64, f64)>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (l, count) in v {
        let Ok(le) = labels::get(&l, "le").replace("+Inf", "inf").parse::<f64>() else {
            continue;
        };
        let key_labels: Labels = l
            .into_iter()
            .filter(|(k, _)| k != "le" && k != NAME)
            .collect();
        let i = *index.entry(labels::key(&key_labels)).or_insert_with(|| {
            groups.push((key_labels, Vec::new()));
            groups.len() - 1
        });
        groups[i].1.push((le, count));
    }
    let mut out = Vec::new();
    for (l, mut buckets) in groups {
        buckets.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        if buckets.len() < 2 || buckets.last().unwrap().0 != f64::INFINITY {
            continue;
        }
        // Les compteurs cumulés doivent croître ; on corrige les écarts dus au calcul de rate.
        for i in 1..buckets.len() {
            buckets[i].1 = buckets[i].1.max(buckets[i - 1].1);
        }
        let total = buckets.last().unwrap().1;
        let value = if q < 0.0 {
            f64::NEG_INFINITY
        } else if q > 1.0 {
            f64::INFINITY
        } else if total == 0.0 {
            f64::NAN
        } else {
            let rank = q * total;
            let b = buckets.iter().position(|(_, c)| *c >= rank).unwrap();
            if b == buckets.len() - 1 {
                buckets[buckets.len() - 2].0
            } else {
                let (upper, count) = buckets[b];
                let (lower, prev) = if b == 0 {
                    (0.0f64.min(upper), 0.0)
                } else {
                    buckets[b - 1]
                };
                if count == prev {
                    upper
                } else {
                    lower + (upper - lower) * (rank - prev) / (count - prev)
                }
            }
        };
        out.push((l, value));
    }
    out
}

fn aggregate(
    op: AggOp,
    by: bool,
    names: &[String],
    param: Option<f64>,
    v: Vec<(Labels, f64)>,
) -> Result<Vec<(Labels, f64)>, String> {
    let group_labels = |l: &Labels| -> Labels {
        if by {
            l.iter()
                .filter(|(k, _)| names.contains(k))
                .cloned()
                .collect()
        } else {
            l.iter()
                .filter(|(k, _)| k != NAME && !names.contains(k))
                .cloned()
                .collect()
        }
    };
    let mut groups: Vec<(Labels, Vec<(Labels, f64)>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (l, x) in v {
        let g = group_labels(&l);
        let i = *index.entry(labels::key(&g)).or_insert_with(|| {
            groups.push((g, Vec::new()));
            groups.len() - 1
        });
        groups[i].1.push((l, x));
    }
    let mut out = Vec::new();
    for (g, members) in groups {
        let mut values: Vec<f64> = members.iter().map(|m| m.1).collect();
        let n = values.len() as f64;
        let value = match op {
            AggOp::Sum => values.iter().sum(),
            AggOp::Avg => values.iter().sum::<f64>() / n,
            AggOp::Min => values.iter().copied().fold(f64::INFINITY, f64::min),
            AggOp::Max => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            AggOp::Count => n,
            AggOp::Stddev => stddev(&values),
            AggOp::Quantile => quantile(param.unwrap(), &mut values),
            AggOp::Topk | AggOp::Bottomk => {
                let k = param.unwrap();
                if k < 1.0 {
                    continue;
                }
                let mut members = members;
                members.sort_by(|a, b| {
                    let o = a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal);
                    if op == AggOp::Topk {
                        o.reverse()
                    } else {
                        o
                    }
                });
                out.extend(members.into_iter().take(k as usize));
                continue;
            }
        };
        out.push((g, value));
    }
    Ok(out)
}

fn arith(op: BinOp, a: f64, b: f64) -> f64 {
    match op {
        BinOp::Add => a + b,
        BinOp::Sub => a - b,
        BinOp::Mul => a * b,
        BinOp::Div => a / b,
        BinOp::Mod => a % b,
        BinOp::Pow => a.powf(b),
        BinOp::Eq => (a == b) as u8 as f64,
        BinOp::Ne => (a != b) as u8 as f64,
        BinOp::Gt => (a > b) as u8 as f64,
        BinOp::Lt => (a < b) as u8 as f64,
        BinOp::Ge => (a >= b) as u8 as f64,
        BinOp::Le => (a <= b) as u8 as f64,
        BinOp::And | BinOp::Or | BinOp::Unless => unreachable!(),
    }
}

/// Signature servant à apparier deux échantillons.
fn signature(l: &Labels, matching: Option<&(bool, Vec<String>)>) -> String {
    let kept: Labels = match matching {
        Some((true, on)) => l.iter().filter(|(k, _)| on.contains(k)).cloned().collect(),
        Some((false, ignoring)) => l
            .iter()
            .filter(|(k, _)| k != NAME && !ignoring.contains(k))
            .cloned()
            .collect(),
        None => labels::without_name(l),
    };
    labels::key(&kept)
}

fn binary(
    op: BinOp,
    l: Value,
    r: Value,
    return_bool: bool,
    matching: Option<&(bool, Vec<String>)>,
) -> Result<Value, String> {
    let cmp = op.is_comparison();
    if op.is_set() {
        let (Value::Vector(lv), Value::Vector(rv)) = (l, r) else {
            return Err("and / or / unless only apply between instant vectors".into());
        };
        let rsigs: std::collections::HashSet<String> =
            rv.iter().map(|(l, _)| signature(l, matching)).collect();
        return Ok(Value::Vector(match op {
            BinOp::And => lv
                .into_iter()
                .filter(|(l, _)| rsigs.contains(&signature(l, matching)))
                .collect(),
            BinOp::Unless => lv
                .into_iter()
                .filter(|(l, _)| !rsigs.contains(&signature(l, matching)))
                .collect(),
            _ => {
                let lsigs: std::collections::HashSet<String> =
                    lv.iter().map(|(l, _)| signature(l, matching)).collect();
                let mut out = lv;
                out.extend(
                    rv.into_iter()
                        .filter(|(l, _)| !lsigs.contains(&signature(l, matching))),
                );
                out
            }
        }));
    }
    // Résultat d'un échantillon : `None` s'il est filtré par une comparaison.
    let apply = |a: f64, b: f64, keep: f64| -> Option<f64> {
        let x = arith(op, a, b);
        if !cmp || return_bool {
            Some(x)
        } else if x == 1.0 {
            Some(keep)
        } else {
            None
        }
    };
    // Les comparaisons sans `bool` gardent le nom de la métrique (elles filtrent).
    let out_labels = |l: Labels| {
        if cmp && !return_bool {
            l
        } else {
            labels::without_name(&l)
        }
    };
    Ok(match (l, r) {
        (Value::Scalar(a), Value::Scalar(b)) => {
            if cmp && !return_bool {
                return Err("comparisons between scalars must use the bool modifier".into());
            }
            Value::Scalar(arith(op, a, b))
        }
        (Value::Vector(v), Value::Scalar(b)) => Value::Vector(
            v.into_iter()
                .filter_map(|(l, a)| apply(a, b, a).map(|x| (out_labels(l), x)))
                .collect(),
        ),
        (Value::Scalar(a), Value::Vector(v)) => Value::Vector(
            v.into_iter()
                .filter_map(|(l, b)| apply(a, b, b).map(|x| (out_labels(l), x)))
                .collect(),
        ),
        (Value::Vector(lv), Value::Vector(rv)) => {
            let mut right: HashMap<String, f64> = HashMap::new();
            for (l, x) in &rv {
                if right.insert(signature(l, matching), *x).is_some() {
                    return Err(format!("many-to-many matching: several series on the right side share the labels {}", labels::format(&labels::without_name(l))));
                }
            }
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for (l, a) in lv {
                let sig = signature(&l, matching);
                let Some(&b) = right.get(&sig) else { continue };
                if !seen.insert(sig) {
                    return Err(format!("many-to-one matching: several series on the left side share the labels {} (group_left is not supported)", labels::format(&labels::without_name(&l))));
                }
                let Some(x) = apply(a, b, a) else { continue };
                let result_labels = match matching {
                    Some((true, on)) if !cmp || return_bool => {
                        l.into_iter().filter(|(k, _)| on.contains(k)).collect()
                    }
                    Some((false, ignoring)) if !cmp || return_bool => l
                        .into_iter()
                        .filter(|(k, _)| k != NAME && !ignoring.contains(k))
                        .collect(),
                    _ => out_labels(l),
                };
                out.push((result_labels, x));
            }
            Value::Vector(out)
        }
        (a, b) => {
            return Err(format!(
                "operator not supported between a {} and a {}",
                a.kind(),
                b.kind()
            ))
        }
    })
}

/// Fenêtre de données nécessaire autour d'une requête (pour information).
pub fn window(e: &Expr) -> i64 {
    max_lookback(e).max(LOOKBACK_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::labels;
    use crate::promql::parser::parse;

    fn db() -> Db {
        let mut db = Db::memory();
        // Compteurs : api +2/s, web +1/s, collectés toutes les 10 s pendant 20 min.
        for i in 0..=120 {
            let t = i * 10_000;
            for (svc, rate, status) in [
                ("api", 2.0, "200"),
                ("web", 1.0, "200"),
                ("api", 0.5, "500"),
            ] {
                db.append(
                    labels([("__name__", "reqs_total"), ("svc", svc), ("status", status)]),
                    t,
                    rate * (t / 1000) as f64,
                );
            }
            db.append(
                labels([("__name__", "mem"), ("svc", "api")]),
                t,
                100.0 + (i % 10) as f64,
            );
            db.append(labels([("__name__", "mem"), ("svc", "web")]), t, 50.0);
            // Histogramme : 50 % des requêtes < 0,1 s, 90 % < 0,5 s, toutes < 1 s.
            for (le, share) in [("0.1", 0.5), ("0.5", 0.9), ("1", 1.0), ("+Inf", 1.0)] {
                db.append(
                    labels([("__name__", "lat_bucket"), ("le", le)]),
                    t,
                    share * 10.0 * (t / 1000) as f64,
                );
            }
        }
        db
    }

    fn q(db: &Db, query: &str) -> Vec<(String, f64)> {
        let e = parse(query).unwrap();
        let mut out: Vec<(String, f64)> = match instant(db, &e, 1_200_000).unwrap() {
            Value::Vector(v) => v
                .into_iter()
                .map(|(l, x)| (labels::format(&l), x))
                .collect(),
            Value::Scalar(x) => vec![(String::new(), x)],
            Value::Matrix(_) => panic!("matrix"),
        };
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6 * b.abs().max(1.0)
    }

    #[test]
    fn rate_and_aggregation() {
        let d = db();
        let r = q(&d, r#"rate(reqs_total{status="200"}[1m])"#);
        assert_eq!(r.len(), 2);
        assert!(close(r[0].1, 2.0) && close(r[1].1, 1.0), "{r:?}");
        let s = q(&d, "sum by (svc) (rate(reqs_total[5m]))");
        assert_eq!(s.len(), 2);
        assert!(close(s[0].1, 2.5), "{s:?}");
        assert!(close(q(&d, "sum(rate(reqs_total[5m]))")[0].1, 3.5));
        assert!(close(
            q(&d, "increase(reqs_total{svc=\"web\"}[1m])")[0].1,
            60.0
        ));
        assert_eq!(q(&d, "count(mem)")[0].1, 2.0);
        assert_eq!(q(&d, "topk(1, mem)")[0].0, "mem{svc=\"api\"}");
    }

    #[test]
    fn counter_reset_is_handled() {
        let mut d = Db::memory();
        for (i, v) in [10.0, 20.0, 30.0, 5.0, 15.0].iter().enumerate() {
            d.append(labels([("__name__", "c")]), i as i64 * 10_000, *v);
        }
        let e = parse("increase(c[40s])").unwrap();
        let Value::Vector(v) = instant(&d, &e, 40_000).unwrap() else {
            panic!()
        };
        // Fenêtre (0 s, 40 s] : 20, 30, 5, 15 -> +10, +5 (redémarrage), +10 = 25 sur 30 s,
        // extrapolé à toute la fenêtre de 40 s.
        assert!(close(v[0].1, 25.0 * 40.0 / 30.0), "{v:?}");
    }

    #[test]
    fn binary_operators_and_matching() {
        let d = db();
        let ratio = q(
            &d,
            r#"sum by (svc) (rate(reqs_total{status="500"}[5m])) / sum by (svc) (rate(reqs_total[5m]))"#,
        );
        assert_eq!(ratio.len(), 1);
        assert!(close(ratio[0].1, 0.2), "{ratio:?}");
        assert_eq!(q(&d, "mem > 60").len(), 1, "comparison filters");
        assert_eq!(q(&d, "mem > bool 60").len(), 2, "bool keeps every series");
        assert_eq!(q(&d, "mem > bool 60")[0].0, "{svc=\"api\"}");
        assert_eq!(q(&d, "mem * 2 + 1")[1].1, 101.0);
        assert_eq!(q(&d, "2 ^ 3 ^ 2")[0].1, 512.0);
        assert_eq!(q(&d, "-mem")[1].1, -50.0);
        assert_eq!(q(&d, r#"mem and mem{svc="web"}"#).len(), 1);
        assert_eq!(
            q(&d, r#"mem unless mem{svc="web"}"#)[0].0,
            "mem{svc=\"api\"}"
        );
        assert_eq!(q(&d, r#"mem{svc="api"} or mem"#).len(), 2);
        let on = q(&d, r#"rate(reqs_total{status="500"}[5m]) / on(svc) mem"#);
        assert_eq!(on[0].0, "{svc=\"api\"}");
    }

    #[test]
    fn histogram_quantiles() {
        let d = db();
        let p50 = q(&d, "histogram_quantile(0.5, rate(lat_bucket[5m]))")[0].1;
        assert!(close(p50, 0.1), "{p50}");
        let p70 = q(&d, "histogram_quantile(0.7, rate(lat_bucket[5m]))")[0].1;
        assert!(close(p70, 0.3), "{p70}"); // milieu du compartiment 0,1–0,5
        let p99 = q(&d, "histogram_quantile(0.99, rate(lat_bucket[5m]))")[0].1;
        assert!(close(p99, 0.95), "{p99}");
    }

    #[test]
    fn functions_and_errors() {
        let d = db();
        assert!(close(
            q(&d, r#"avg_over_time(mem{svc="api"}[100s])"#)[0].1,
            104.5
        ));
        assert_eq!(q(&d, r#"max_over_time(mem{svc="api"}[10m])"#)[0].1, 109.0);
        assert_eq!(q(&d, "absent(nothing{job=\"x\"})")[0].0, "{job=\"x\"}");
        assert!(q(&d, "absent(mem)").is_empty());
        assert_eq!(q(&d, "clamp_max(mem, 60)")[0].1, 60.0);
        assert_eq!(q(&d, "time()")[0].1, 1200.0);
        let err = |s: &str| instant(&d, &parse(s).unwrap(), 1_200_000).unwrap_err();
        assert!(err("rate(mem)").contains("range vector"));
        assert!(err("sum(mem[5m])").contains("instant vector"));
        assert!(err("nope(mem)").contains("unknown function"));
        assert!(err("1 > 2").contains("bool"));
        assert!(err("mem / on() mem").contains("many-to-many"));
    }

    #[test]
    fn range_query_has_one_point_per_step() {
        let d = db();
        let e = parse("sum by (svc) (rate(reqs_total[1m]))").unwrap();
        let r = range(&d, &e, 600_000, 1_200_000, 60_000).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].1.len(), 11);
        assert!(range(&d, &e, 0, 1_200_000_000, 1).is_err());
    }
}
