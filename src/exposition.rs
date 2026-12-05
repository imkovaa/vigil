//! Format texte d'exposition de Prometheus :
//!
//! ```text
//! # HELP http_requests_total Requests served.
//! # TYPE http_requests_total counter
//! http_requests_total{method="get",code="200"} 1027 1395066363000
//! ```

use crate::labels::{self, Labels, NAME};
use crate::util::format_value;

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub labels: Labels,
    pub value: f64,
    pub timestamp: Option<i64>,
}

pub fn parse(text: &str) -> Result<Vec<Sample>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        out.push(parse_line(line).map_err(|e| format!("line {}: {e}", n + 1))?);
    }
    Ok(out)
}

fn parse_line(line: &str) -> Result<Sample, String> {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == ':') {
        i += 1;
    }
    let name: String = chars[..i].iter().collect();
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return Err("expected a metric name".into());
    }
    let mut pairs = vec![(NAME.to_string(), name)];
    if chars.get(i) == Some(&'{') {
        i += 1;
        loop {
            while chars.get(i) == Some(&' ') {
                i += 1;
            }
            if chars.get(i) == Some(&'}') {
                i += 1;
                break;
            }
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let key: String = chars[start..i].iter().collect();
            if key.is_empty() {
                return Err("expected a label name".into());
            }
            if chars.get(i) != Some(&'=') || chars.get(i + 1) != Some(&'"') {
                return Err(format!("expected =\"…\" after label {key}"));
            }
            i += 2;
            let mut value = String::new();
            loop {
                match chars.get(i) {
                    None => return Err("unterminated label value".into()),
                    Some('"') => {
                        i += 1;
                        break;
                    }
                    Some('\\') => {
                        value.push(match chars.get(i + 1) {
                            Some('n') => '\n',
                            Some(&c) => c,
                            None => return Err("unterminated label value".into()),
                        });
                        i += 2;
                    }
                    Some(&c) => {
                        value.push(c);
                        i += 1;
                    }
                }
            }
            pairs.push((key, value));
            match chars.get(i) {
                Some(',') => i += 1,
                Some('}') => {}
                _ => return Err("expected ',' or '}' in labels".into()),
            }
        }
    }
    let rest: String = chars[i..].iter().collect();
    let mut parts = rest.split_whitespace();
    let value = parse_value(parts.next().ok_or("missing value")?)?;
    let timestamp = match parts.next() {
        Some(ts) => Some(
            ts.parse::<i64>()
                .map_err(|_| format!("invalid timestamp {ts:?}"))?,
        ),
        None => None,
    };
    if parts.next().is_some() {
        return Err("unexpected text after the timestamp".into());
    }
    Ok(Sample {
        labels: labels::labels(pairs),
        value,
        timestamp,
    })
}

pub fn parse_value(s: &str) -> Result<f64, String> {
    match s {
        "+Inf" | "Inf" | "inf" => Ok(f64::INFINITY),
        "-Inf" | "-inf" => Ok(f64::NEG_INFINITY),
        "NaN" | "nan" => Ok(f64::NAN),
        _ => s.parse().map_err(|_| format!("invalid value {s:?}")),
    }
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Écrit des échantillons au format texte (utilisé par `/metrics`).
pub fn render(samples: &[(Labels, f64)]) -> String {
    let mut out = String::new();
    for (l, v) in samples {
        out.push_str(labels::get(l, NAME));
        let rest: Vec<String> = l
            .iter()
            .filter(|(k, _)| k != NAME)
            .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
            .collect();
        if !rest.is_empty() {
            out.push('{');
            out.push_str(&rest.join(","));
            out.push('}');
        }
        out.push(' ');
        out.push_str(&format_value(*v));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_reference_example() {
        let text = r#"
# HELP http_requests_total The total number of HTTP requests.
# TYPE http_requests_total counter
http_requests_total{method="post",code="200"} 1027 1395066363000
http_requests_total{method="post",code="400",} 3 1395066363000
msdos_file_access_time_seconds{path="C:\\DIR\\FILE.TXT",error="Cannot find file:\n\"FILE.TXT\""} 1.458255915e9
metric_without_timestamp_and_labels 12.47
something_weird{problem="division by zero"} +Inf -3982045
http_request_duration_seconds_bucket{le="0.05"} 24054
"#;
        let s = parse(text).unwrap();
        assert_eq!(s.len(), 6);
        assert_eq!(labels::get(&s[0].labels, "code"), "200");
        assert_eq!(s[0].timestamp, Some(1395066363000));
        assert_eq!(labels::get(&s[2].labels, "path"), r"C:\DIR\FILE.TXT");
        assert_eq!(
            labels::get(&s[2].labels, "error"),
            "Cannot find file:\n\"FILE.TXT\""
        );
        assert_eq!(s[3].value, 12.47);
        assert_eq!(s[4].value, f64::INFINITY);
        // Le rendu se relit à l'identique.
        let rendered = render(
            &s.iter()
                .map(|x| (x.labels.clone(), x.value))
                .collect::<Vec<_>>(),
        );
        let again = parse(&rendered).unwrap();
        assert_eq!(
            again.iter().map(|x| &x.labels).collect::<Vec<_>>(),
            s.iter().map(|x| &x.labels).collect::<Vec<_>>()
        );
    }

    #[test]
    fn reports_errors_with_line_numbers() {
        assert_eq!(
            parse("ok 1\nbad{x=1} 2").unwrap_err(),
            "line 2: expected =\"…\" after label x"
        );
        assert!(parse("x abc").unwrap_err().contains("invalid value"));
    }
}
