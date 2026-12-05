//! Journaux : stockage circulaire en mémoire, index inversé des mots et des
//! étiquettes, persistance en logfmt.
//!
//! Requêtes : `{service="api", level=~"error|warn"} timeout "connection refused" -healthcheck`
//! - sélecteurs d'étiquettes comme en PromQL ;
//! - mots : tous doivent apparaître (via l'index) ;
//! - phrases entre guillemets : sous-chaîne exacte, sans casse ;
//! - `-mot` : exclusion.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::labels::{self, Labels, MatchOp, Matcher};

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub ts: i64,
    pub labels: Labels,
    pub msg: String,
}

impl LogEntry {
    pub fn level(&self) -> &str {
        labels::get(&self.labels, "level")
    }

    fn to_logfmt(&self) -> String {
        let mut out = format!("ts={}", self.ts);
        for (k, v) in &self.labels {
            out.push_str(&format!(" {k}={}", quote(v)));
        }
        out.push_str(&format!(" msg={}", quote(&self.msg)));
        out
    }
}

fn quote(v: &str) -> String {
    if !v.is_empty()
        && v.chars()
            .all(|c| c.is_alphanumeric() || "-_./:".contains(c))
    {
        v.to_string()
    } else {
        format!(
            "\"{}\"",
            v.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
        )
    }
}

/// `key=value key="quoted value" flag` -> paires (un mot seul vaut `true`).
pub fn parse_logfmt(line: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '=' {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let key: String = chars[start..i].iter().collect();
        if chars.get(i) != Some(&'=') {
            out.push((key, "true".into()));
            continue;
        }
        i += 1;
        let mut value = String::new();
        if chars.get(i) == Some(&'"') {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    value.push(if chars[i] == 'n' { '\n' } else { chars[i] });
                } else {
                    value.push(chars[i]);
                }
                i += 1;
            }
            i += 1;
        } else {
            while i < chars.len() && !chars[i].is_whitespace() {
                value.push(chars[i]);
                i += 1;
            }
        }
        out.push((key, value));
    }
    out
}

fn normalize_level(l: &str) -> String {
    match l.to_ascii_lowercase().as_str() {
        "warning" => "warn".into(),
        "err" | "fatal" | "critical" | "crit" => "error".into(),
        "information" => "info".into(),
        "trace" => "debug".into(),
        other => other.to_string(),
    }
}

/// Une ligne de journal : logfmt si possible, sinon texte brut.
pub fn entry_from_line(line: &str, defaults: &[(String, String)], now: i64) -> Option<LogEntry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let pairs = parse_logfmt(line);
    let structured = pairs.iter().any(|(k, _)| k == "msg" || k == "message");
    let mut ts = now;
    let mut msg = String::new();
    let mut l: Vec<(String, String)> = defaults.to_vec();
    if structured {
        for (k, v) in pairs {
            match k.as_str() {
                "ts" | "time" | "timestamp" => {
                    if let Ok(n) = v.parse::<f64>() {
                        // Secondes ou millisecondes depuis 1970.
                        ts = if n > 1e11 {
                            n as i64
                        } else {
                            (n * 1000.0) as i64
                        };
                    }
                }
                "msg" | "message" => msg = v,
                "level" | "lvl" | "severity" => l.push(("level".into(), normalize_level(&v))),
                _ => l.push((k, v)),
            }
        }
    } else {
        msg = line.to_string();
        // Niveau deviné dans un texte libre.
        let upper = line.to_ascii_uppercase();
        let level = ["ERROR", "WARN", "INFO", "DEBUG"]
            .iter()
            .find(|w| upper.contains(*w))
            .map(|w| w.to_ascii_lowercase());
        if let Some(level) = level {
            l.push(("level".into(), level));
        }
    }
    // Les dernières valeurs l'emportent sur les valeurs par défaut.
    l.reverse();
    let mut entry_labels = labels::labels(l);
    if labels::get(&entry_labels, "level").is_empty() {
        labels::set(&mut entry_labels, "level", "info");
    }
    Some(LogEntry {
        ts,
        labels: entry_labels,
        msg,
    })
}

fn tokens(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| w.len() >= 2)
        .map(|w| w.to_lowercase())
}

#[derive(Debug, Default)]
pub struct LogQuery {
    pub matchers: Vec<Matcher>,
    pub words: Vec<String>,
    pub phrases: Vec<String>,
    pub excluded: Vec<String>,
}

impl LogQuery {
    pub fn parse(q: &str) -> Result<LogQuery, String> {
        let mut out = LogQuery::default();
        let mut rest = q.trim();
        if rest.starts_with('{') {
            let end = rest.find('}').ok_or("missing '}' in label selector")?;
            for part in split_matchers(&rest[1..end]) {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let (pos, op, len) = ["=~", "!~", "!=", "="]
                    .iter()
                    .filter_map(|op| part.find(op).map(|p| (p, *op, op.len())))
                    .min_by_key(|(p, _, _)| *p)
                    .ok_or_else(|| format!("invalid matcher {part:?}"))?;
                let name = part[..pos].trim();
                let value = part[pos + len..].trim().trim_matches('"');
                let op = match op {
                    "=~" => MatchOp::Re,
                    "!~" => MatchOp::NotRe,
                    "!=" => MatchOp::Ne,
                    _ => MatchOp::Eq,
                };
                out.matchers.push(Matcher::new(name, op, value)?);
            }
            rest = &rest[end + 1..];
        }
        let chars: Vec<char> = rest.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i].is_whitespace() {
                i += 1;
                continue;
            }
            if chars[i] == '"' {
                let end = chars[i + 1..]
                    .iter()
                    .position(|c| *c == '"')
                    .ok_or("unterminated quoted phrase")?;
                let phrase: String = chars[i + 1..i + 1 + end].iter().collect();
                if !phrase.is_empty() {
                    out.phrases.push(phrase.to_lowercase());
                }
                i += end + 2;
                continue;
            }
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if let Some(ex) = word.strip_prefix('-') {
                out.excluded.extend(tokens(ex));
            } else {
                let toks: Vec<String> = tokens(&word).collect();
                // Un mot trop court pour l'index (« 5 ») est cherché comme sous-chaîne.
                if toks.is_empty() {
                    out.phrases.push(word.to_lowercase());
                }
                out.words.extend(toks);
            }
        }
        Ok(out)
    }

    fn matches(&self, e: &LogEntry) -> bool {
        if !self.matchers.iter().all(|m| m.matches_labels(&e.labels)) {
            return false;
        }
        if self.phrases.is_empty() && self.excluded.is_empty() {
            return true;
        }
        let lower = e.msg.to_lowercase();
        self.phrases.iter().all(|p| lower.contains(p.as_str()))
            && !tokens(&e.msg).any(|t| self.excluded.contains(&t))
    }
}

fn split_matchers(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in s.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            ',' if !in_quotes => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    parts.push(cur);
    parts
}

pub struct LogStore {
    entries: VecDeque<LogEntry>,
    first_seq: u64,
    capacity: usize,
    words: HashMap<String, Vec<u64>>,
    label_index: HashMap<(String, String), Vec<u64>>,
    evicted_since_prune: usize,
    /// Lignes reçues par (service, niveau) : exposées comme métrique.
    pub counters: HashMap<(String, String), u64>,
    file: Option<BufWriter<File>>,
    path: Option<PathBuf>,
    file_lines: usize,
}

impl LogStore {
    pub fn new(capacity: usize) -> Self {
        LogStore {
            entries: VecDeque::new(),
            first_seq: 0,
            capacity: capacity.max(1),
            words: HashMap::new(),
            label_index: HashMap::new(),
            evicted_since_prune: 0,
            counters: HashMap::new(),
            file: None,
            path: None,
            file_lines: 0,
        }
    }

    pub fn open(dir: &Path, capacity: usize) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("logs.logfmt");
        let mut store = LogStore::new(capacity);
        if path.exists() {
            let text = fs::read_to_string(&path)?;
            let lines: Vec<&str> = text.lines().collect();
            store.file_lines = lines.len();
            for line in &lines[lines.len().saturating_sub(capacity)..] {
                if let Some(e) = entry_from_line(line, &[], 0) {
                    store.index(e);
                }
            }
        }
        store.file = Some(BufWriter::new(
            OpenOptions::new().create(true).append(true).open(&path)?,
        ));
        store.path = Some(path);
        Ok(store)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn push(&mut self, e: LogEntry) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{}", e.to_logfmt());
            self.file_lines += 1;
        }
        *self
            .counters
            .entry((
                labels::get(&e.labels, "service").to_string(),
                e.level().to_string(),
            ))
            .or_default() += 1;
        self.index(e);
    }

    fn index(&mut self, e: LogEntry) {
        let seq = self.first_seq + self.entries.len() as u64;
        let mut seen: Vec<String> = tokens(&e.msg).collect();
        seen.sort();
        seen.dedup();
        for w in seen {
            self.words.entry(w).or_default().push(seq);
        }
        for (k, v) in &e.labels {
            self.label_index
                .entry((k.clone(), v.clone()))
                .or_default()
                .push(seq);
        }
        self.entries.push_back(e);
        if self.entries.len() > self.capacity {
            self.entries.pop_front();
            self.first_seq += 1;
            self.evicted_since_prune += 1;
            if self.evicted_since_prune > self.capacity / 2 {
                self.prune();
            }
        }
    }

    /// Retire des index les entrées sorties du tampon circulaire.
    fn prune(&mut self) {
        let first = self.first_seq;
        for list in self.words.values_mut().chain(self.label_index.values_mut()) {
            let cut = list.partition_point(|s| *s < first);
            list.drain(..cut);
        }
        self.words.retain(|_, l| !l.is_empty());
        self.label_index.retain(|_, l| !l.is_empty());
        self.evicted_since_prune = 0;
    }

    pub fn flush(&mut self) {
        if let Some(f) = &mut self.file {
            let _ = f.flush();
        }
    }

    /// Réécrit le fichier quand il dépasse deux fois la capacité.
    pub fn compact_file(&mut self) -> io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        if self.file_lines <= self.capacity * 2 {
            return Ok(());
        }
        let tmp = path.with_extension("tmp");
        {
            let mut w = BufWriter::new(File::create(&tmp)?);
            for e in &self.entries {
                writeln!(w, "{}", e.to_logfmt())?;
            }
            w.flush()?;
        }
        self.file = None;
        fs::rename(&tmp, &path)?;
        self.file = Some(BufWriter::new(OpenOptions::new().append(true).open(&path)?));
        self.file_lines = self.entries.len();
        Ok(())
    }

    fn get(&self, seq: u64) -> Option<&LogEntry> {
        seq.checked_sub(self.first_seq)
            .and_then(|i| self.entries.get(i as usize))
    }

    /// Numéros des entrées candidates, du plus ancien au plus récent.
    fn candidates(&self, q: &LogQuery) -> Box<dyn DoubleEndedIterator<Item = u64> + '_> {
        let mut lists: Vec<&Vec<u64>> = Vec::new();
        for w in &q.words {
            match self.words.get(w) {
                Some(l) => lists.push(l),
                None => return Box::new(std::iter::empty()),
            }
        }
        for m in &q.matchers {
            if m.op == MatchOp::Eq {
                match self.label_index.get(&(m.name.clone(), m.value.clone())) {
                    Some(l) => lists.push(l),
                    None => return Box::new(std::iter::empty()),
                }
            }
        }
        if lists.is_empty() {
            return Box::new(self.first_seq..self.first_seq + self.entries.len() as u64);
        }
        lists.sort_by_key(|l| l.len());
        let (first, rest) = lists.split_first().unwrap();
        let rest: Vec<&Vec<u64>> = rest.to_vec();
        let min = self.first_seq;
        Box::new(
            first
                .iter()
                .copied()
                .filter(move |s| *s >= min && rest.iter().all(|l| l.binary_search(s).is_ok())),
        )
    }

    /// Les entrées les plus récentes d'abord, au plus `limit`.
    pub fn search(&self, q: &LogQuery, start: i64, end: i64, limit: usize) -> Vec<LogEntry> {
        let mut out = Vec::new();
        for seq in self.candidates(q).rev() {
            let Some(e) = self.get(seq) else { continue };
            if e.ts >= start && e.ts <= end && q.matches(e) {
                out.push(e.clone());
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    /// Histogramme du nombre de lignes par niveau, en `buckets` intervalles.
    pub fn volume(
        &self,
        q: &LogQuery,
        start: i64,
        end: i64,
        buckets: usize,
    ) -> Vec<(i64, HashMap<String, u64>)> {
        let buckets = buckets.clamp(1, 500);
        let width = ((end - start) / buckets as i64).max(1);
        let mut out: Vec<(i64, HashMap<String, u64>)> = (0..buckets)
            .map(|i| (start + i as i64 * width, HashMap::new()))
            .collect();
        for seq in self.candidates(q) {
            let Some(e) = self.get(seq) else { continue };
            if e.ts >= start && e.ts <= end && q.matches(e) {
                let b = (((e.ts - start) / width) as usize).min(buckets - 1);
                *out[b].1.entry(e.level().to_string()).or_default() += 1;
            }
        }
        out
    }

    pub fn label_values(&self, name: &str) -> Vec<String> {
        let mut v: Vec<String> = self
            .label_index
            .keys()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .collect();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> LogStore {
        let mut s = LogStore::new(1000);
        let lines = [
            r#"ts=1 level=info service=api msg="GET /items 200 12ms""#,
            r#"ts=2 level=error service=api msg="upstream timeout after 5s" route=/checkout"#,
            r#"ts=3 level=warning service=web msg="slow query: 1200ms""#,
            r#"ts=4 level=error service=web msg="connection refused by orders-db""#,
            r#"ts=5 level=info service=api msg="healthcheck ok""#,
            "2024-01-01 ERROR something broke in plain text",
        ];
        for l in lines {
            s.push(entry_from_line(l, &[("service".into(), "legacy".into())], 6000).unwrap());
        }
        s
    }

    fn find(s: &LogStore, q: &str) -> Vec<String> {
        s.search(&LogQuery::parse(q).unwrap(), 0, i64::MAX, 100)
            .into_iter()
            .map(|e| e.msg)
            .collect()
    }

    #[test]
    fn logfmt_and_levels() {
        let e = entry_from_line(
            r#"ts=1700000000 lvl=WARNING msg="disk \"almost\" full" host=a"#,
            &[],
            0,
        )
        .unwrap();
        assert_eq!(e.ts, 1_700_000_000_000);
        assert_eq!(e.level(), "warn");
        assert_eq!(e.msg, "disk \"almost\" full");
        assert_eq!(labels::get(&e.labels, "host"), "a");
        let again = entry_from_line(&e.to_logfmt(), &[], 0).unwrap();
        assert_eq!(again.msg, e.msg);
        assert_eq!(again.labels, e.labels);
    }

    #[test]
    fn search_by_words_labels_and_phrases() {
        let s = store();
        assert_eq!(find(&s, "timeout"), ["upstream timeout after 5s"]);
        assert_eq!(find(&s, r#"{level="error"}"#).len(), 3);
        assert_eq!(
            find(&s, r#"{level="error", service="web"}"#),
            ["connection refused by orders-db"]
        );
        assert_eq!(find(&s, r#"{service=~"api|web"} "refused by""#).len(), 1);
        assert_eq!(find(&s, r#"{service="api"} -healthcheck"#).len(), 2);
        assert_eq!(
            find(&s, "{service=\"legacy\"}"),
            ["2024-01-01 ERROR something broke in plain text"]
        );
        assert!(find(&s, "nothingmatches").is_empty());
        // Le plus récent d'abord.
        assert_eq!(find(&s, "{service=\"api\"}")[0], "healthcheck ok");
    }

    #[test]
    fn ring_buffer_evicts_and_prunes() {
        let mut s = LogStore::new(10);
        for i in 0..100 {
            s.push(
                entry_from_line(
                    &format!("ts={} level=info msg=\"event number{i} common\"", i + 1),
                    &[],
                    0,
                )
                .unwrap(),
            );
        }
        assert_eq!(s.len(), 10);
        assert!(find(&s, "number5").is_empty());
        assert_eq!(find(&s, "number95"), ["event number95 common"]);
        assert_eq!(find(&s, "common").len(), 10);
        assert!(
            s.words.get("common").unwrap().len() <= 16,
            "postings were pruned"
        );
        assert_eq!(s.counters[&(String::new(), "info".into())], 100);
    }

    #[test]
    fn volume_histogram() {
        let s = store();
        let v = s.volume(&LogQuery::parse("").unwrap(), 0, 6000, 3);
        assert_eq!(v.len(), 3);
        assert_eq!(v[1].1.get("error"), Some(&1));
        let total: u64 = v.iter().flat_map(|b| b.1.values()).sum();
        assert_eq!(total, 6);
    }
}
