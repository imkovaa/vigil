//! Étiquettes et sélecteurs d'étiquettes.

use crate::regex::Regex;

/// Étiquettes d'une série, triées par nom ; le nom de la métrique est `__name__`.
pub type Labels = Vec<(String, String)>;

pub const NAME: &str = "__name__";

pub fn labels<K: Into<String>, V: Into<String>>(pairs: impl IntoIterator<Item = (K, V)>) -> Labels {
    let mut l: Labels = pairs
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .filter(|(_, v)| !v.is_empty())
        .collect();
    // Tri stable par nom : pour un nom en double, la première valeur l'emporte.
    l.sort_by(|a, b| a.0.cmp(&b.0));
    l.dedup_by(|a, b| a.0 == b.0);
    l
}

pub fn get<'a>(labels: &'a Labels, name: &str) -> &'a str {
    labels
        .iter()
        .find(|(k, _)| k == name)
        .map_or("", |(_, v)| v.as_str())
}

pub fn set(labels: &mut Labels, name: &str, value: &str) {
    labels.retain(|(k, _)| k != name);
    if !value.is_empty() {
        labels.push((name.to_string(), value.to_string()));
        labels.sort();
    }
}

pub fn without_name(labels: &Labels) -> Labels {
    labels.iter().filter(|(k, _)| k != NAME).cloned().collect()
}

/// `{a="1", b="2"}`, avec le nom de la métrique devant s'il y en a un.
pub fn format(labels: &Labels) -> String {
    let name = get(labels, NAME);
    let rest: Vec<String> = labels
        .iter()
        .filter(|(k, _)| k != NAME)
        .map(|(k, v)| format!("{k}={v:?}"))
        .collect();
    if rest.is_empty() && !name.is_empty() {
        name.to_string()
    } else {
        format!("{name}{{{}}}", rest.join(", "))
    }
}

/// Clé compacte et non ambiguë, pour regrouper des séries.
pub fn key(labels: &Labels) -> String {
    let mut s = String::new();
    for (k, v) in labels {
        s.push_str(k);
        s.push('\u{1}');
        s.push_str(v);
        s.push('\u{2}');
    }
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOp {
    Eq,
    Ne,
    Re,
    NotRe,
}

#[derive(Debug, Clone)]
pub struct Matcher {
    pub name: String,
    pub op: MatchOp,
    pub value: String,
    re: Option<Regex>,
}

impl Matcher {
    pub fn new(name: &str, op: MatchOp, value: &str) -> Result<Matcher, String> {
        let re = match op {
            MatchOp::Re | MatchOp::NotRe => {
                Some(Regex::new(value).map_err(|e| format!("invalid regex {value:?}: {e}"))?)
            }
            _ => None,
        };
        Ok(Matcher {
            name: name.to_string(),
            op,
            value: value.to_string(),
            re,
        })
    }

    pub fn eq(name: &str, value: &str) -> Matcher {
        Matcher {
            name: name.to_string(),
            op: MatchOp::Eq,
            value: value.to_string(),
            re: None,
        }
    }

    pub fn matches(&self, value: &str) -> bool {
        match self.op {
            MatchOp::Eq => value == self.value,
            MatchOp::Ne => value != self.value,
            MatchOp::Re => self.re.as_ref().unwrap().is_match(value),
            MatchOp::NotRe => !self.re.as_ref().unwrap().is_match(value),
        }
    }

    pub fn matches_labels(&self, labels: &Labels) -> bool {
        self.matches(get(labels, &self.name))
    }
}

impl std::fmt::Display for Matcher {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let op = match self.op {
            MatchOp::Eq => "=",
            MatchOp::Ne => "!=",
            MatchOp::Re => "=~",
            MatchOp::NotRe => "!~",
        };
        write!(f, "{}{op}{:?}", self.name, self.value)
    }
}
