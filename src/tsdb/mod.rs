//! Base de séries temporelles en mémoire, compressée, persistée sur disque.
//!
//! - Chaque série est une suite de blocs Gorilla de 120 échantillons ; le dernier
//!   (« tête ») est encore ouvert.
//! - Un index inversé (étiquette -> valeur -> séries) résout les sélecteurs.
//! - Durabilité : journal d'écriture anticipée (WAL) à chaque lot, plus un instantané
//!   périodique écrit de façon atomique, après quoi le journal est vidé. Au démarrage :
//!   instantané, puis rejeu du journal jusqu'au premier enregistrement abîmé.

pub mod gorilla;

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::labels::{Labels, MatchOp, Matcher};
use gorilla::{Decoder, Encoder};

pub const CHUNK_SAMPLES: u32 = 120;
const SNAPSHOT_MAGIC: &[u8; 4] = b"VGL1";

struct Chunk {
    bytes: Vec<u8>,
    count: u32,
    min_t: i64,
    max_t: i64,
}

pub struct Series {
    pub labels: Labels,
    chunks: Vec<Chunk>,
    head: Encoder,
    head_min: i64,
    last_t: i64,
}

impl Series {
    fn new(labels: Labels) -> Self {
        Series {
            labels,
            chunks: Vec::new(),
            head: Encoder::default(),
            head_min: 0,
            last_t: i64::MIN,
        }
    }

    /// Refuse les échantillons qui ne sont pas strictement plus récents.
    fn append(&mut self, t: i64, v: f64) -> bool {
        if t <= self.last_t {
            return false;
        }
        if self.head.count() == 0 {
            self.head_min = t;
        }
        self.head.append(t, v);
        self.last_t = t;
        if self.head.count() >= CHUNK_SAMPLES {
            self.seal();
        }
        true
    }

    fn seal(&mut self) {
        let head = std::mem::take(&mut self.head);
        self.chunks.push(Chunk {
            bytes: head.bytes().to_vec(),
            count: head.count(),
            min_t: self.head_min,
            max_t: self.last_t,
        });
    }

    pub fn samples(&self, start: i64, end: i64) -> Vec<(i64, f64)> {
        let mut out = Vec::new();
        for c in &self.chunks {
            if c.max_t >= start && c.min_t <= end {
                out.extend(
                    Decoder::new(&c.bytes, c.count).filter(|(t, _)| *t >= start && *t <= end),
                );
            }
        }
        if self.head.count() > 0 && self.last_t >= start && self.head_min <= end {
            out.extend(
                Decoder::new(self.head.bytes(), self.head.count())
                    .filter(|(t, _)| *t >= start && *t <= end),
            );
        }
        out
    }

    fn sample_count(&self) -> u64 {
        self.chunks.iter().map(|c| c.count as u64).sum::<u64>() + self.head.count() as u64
    }

    fn byte_size(&self) -> u64 {
        self.chunks
            .iter()
            .map(|c| c.bytes.len() as u64)
            .sum::<u64>()
            + self.head.bytes().len() as u64
    }
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub series: usize,
    pub samples: u64,
    pub bytes: u64,
    pub appended: u64,
    pub out_of_order: u64,
    pub wal_bytes: u64,
}

pub struct Db {
    series: HashMap<u32, Series>,
    ids: HashMap<Labels, u32>,
    postings: HashMap<String, HashMap<String, BTreeSet<u32>>>,
    next_id: u32,
    dir: Option<PathBuf>,
    wal: Option<BufWriter<File>>,
    wal_bytes: u64,
    appended: u64,
    out_of_order: u64,
}

impl Db {
    /// Base purement en mémoire (tests, démonstration sans disque).
    pub fn memory() -> Db {
        Db {
            series: HashMap::new(),
            ids: HashMap::new(),
            postings: HashMap::new(),
            next_id: 1,
            dir: None,
            wal: None,
            wal_bytes: 0,
            appended: 0,
            out_of_order: 0,
        }
    }

    pub fn open(dir: &Path) -> io::Result<Db> {
        fs::create_dir_all(dir)?;
        let mut db = Db::memory();
        let snap = dir.join("snapshot.bin");
        if snap.exists() {
            db.load_snapshot(&fs::read(&snap)?).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {e}", snap.display()),
                )
            })?;
        }
        let wal_path = dir.join("wal.log");
        let valid = if wal_path.exists() {
            db.replay_wal(&fs::read(&wal_path)?)
        } else {
            0
        };
        // On coupe une éventuelle fin d'enregistrement déchirée par un arrêt brutal.
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&wal_path)?;
        file.set_len(valid as u64)?;
        let mut file = file;
        io::Seek::seek(&mut file, io::SeekFrom::End(0))?;
        db.wal = Some(BufWriter::new(file));
        db.wal_bytes = valid as u64;
        db.dir = Some(dir.to_path_buf());
        Ok(db)
    }

    // ------------------------------------------------------------ écriture

    fn series_id(&mut self, labels: Labels) -> u32 {
        if let Some(&id) = self.ids.get(&labels) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut rec = vec![b'S'];
        put_u32(&mut rec, id);
        put_labels(&mut rec, &labels);
        self.log(&rec);
        self.insert_series(id, Series::new(labels));
        id
    }

    fn insert_series(&mut self, id: u32, series: Series) {
        for (k, v) in &series.labels {
            self.postings
                .entry(k.clone())
                .or_default()
                .entry(v.clone())
                .or_default()
                .insert(id);
        }
        self.ids.insert(series.labels.clone(), id);
        self.series.insert(id, series);
        self.next_id = self.next_id.max(id + 1);
    }

    /// Ajoute un échantillon ; renvoie faux s'il n'est pas plus récent que le dernier.
    pub fn append(&mut self, labels: Labels, t: i64, v: f64) -> bool {
        let id = self.series_id(labels);
        let ok = self.series.get_mut(&id).unwrap().append(t, v);
        if ok {
            self.appended += 1;
            let mut rec = vec![b'P'];
            put_u32(&mut rec, id);
            put_i64(&mut rec, t);
            put_u64(&mut rec, v.to_bits());
            self.log(&rec);
        } else {
            self.out_of_order += 1;
        }
        ok
    }

    fn log(&mut self, payload: &[u8]) {
        if let Some(wal) = &mut self.wal {
            let mut rec = Vec::with_capacity(payload.len() + 8);
            put_u32(&mut rec, payload.len() as u32);
            put_u32(&mut rec, crc32(payload));
            rec.extend_from_slice(payload);
            if wal.write_all(&rec).is_ok() {
                self.wal_bytes += rec.len() as u64;
            }
        }
    }

    /// Vide le tampon du journal : à appeler à la fin de chaque lot.
    pub fn commit(&mut self) {
        if let Some(wal) = &mut self.wal {
            let _ = wal.flush();
        }
    }

    // ------------------------------------------------------------ lecture

    fn candidates(&self, matchers: &[Matcher]) -> Vec<u32> {
        // Intersection des listes des égalités non vides, la plus courte d'abord.
        let mut sets: Vec<&BTreeSet<u32>> = Vec::new();
        for m in matchers {
            if m.op == MatchOp::Eq && !m.value.is_empty() {
                match self
                    .postings
                    .get(&m.name)
                    .and_then(|vals| vals.get(&m.value))
                {
                    Some(set) => sets.push(set),
                    None => return Vec::new(),
                }
            }
        }
        if sets.is_empty() {
            let mut all: Vec<u32> = self.series.keys().copied().collect();
            all.sort_unstable();
            return all;
        }
        sets.sort_by_key(|s| s.len());
        sets[0]
            .iter()
            .copied()
            .filter(|id| sets[1..].iter().all(|s| s.contains(id)))
            .collect()
    }

    pub fn select(
        &self,
        matchers: &[Matcher],
        start: i64,
        end: i64,
    ) -> Vec<(Labels, Vec<(i64, f64)>)> {
        let mut out = Vec::new();
        for id in self.candidates(matchers) {
            let s = &self.series[&id];
            if matchers.iter().all(|m| m.matches_labels(&s.labels)) {
                let samples = s.samples(start, end);
                if !samples.is_empty() {
                    out.push((s.labels.clone(), samples));
                }
            }
        }
        out
    }

    /// Séries correspondant aux sélecteurs, sans leurs échantillons.
    pub fn series_labels(&self, matchers: &[Matcher]) -> Vec<Labels> {
        self.candidates(matchers)
            .into_iter()
            .map(|id| &self.series[&id].labels)
            .filter(|l| matchers.iter().all(|m| m.matches_labels(l)))
            .cloned()
            .collect()
    }

    pub fn label_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.postings.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn label_values(&self, name: &str) -> Vec<String> {
        let mut values: Vec<String> = self
            .postings
            .get(name)
            .map(|v| {
                v.iter()
                    .filter(|(_, ids)| !ids.is_empty())
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        values.sort();
        values
    }

    pub fn stats(&self) -> Stats {
        Stats {
            series: self.series.len(),
            samples: self.series.values().map(Series::sample_count).sum(),
            bytes: self.series.values().map(Series::byte_size).sum(),
            appended: self.appended,
            out_of_order: self.out_of_order,
            wal_bytes: self.wal_bytes,
        }
    }

    // ------------------------------------------------------------ rétention et instantanés

    /// Oublie les blocs entièrement antérieurs à `cutoff` et les séries muettes depuis.
    pub fn apply_retention(&mut self, cutoff: i64) {
        let mut dead = Vec::new();
        for (id, s) in &mut self.series {
            s.chunks.retain(|c| c.max_t >= cutoff);
            if s.last_t < cutoff {
                dead.push(*id);
            }
        }
        for id in dead {
            let s = self.series.remove(&id).unwrap();
            self.ids.remove(&s.labels);
            for (k, v) in &s.labels {
                if let Some(vals) = self.postings.get_mut(k) {
                    if let Some(set) = vals.get_mut(v) {
                        set.remove(&id);
                        if set.is_empty() {
                            vals.remove(v);
                        }
                    }
                    if vals.is_empty() {
                        self.postings.remove(k);
                    }
                }
            }
        }
    }

    /// Écrit un instantané complet (fichier temporaire puis renommage), puis vide le journal.
    pub fn snapshot(&mut self) -> io::Result<()> {
        let Some(dir) = self.dir.clone() else {
            return Ok(());
        };
        let mut buf = SNAPSHOT_MAGIC.to_vec();
        put_u32(&mut buf, self.next_id);
        put_u32(&mut buf, self.series.len() as u32);
        let mut ids: Vec<&u32> = self.series.keys().collect();
        ids.sort();
        for id in ids {
            let s = &self.series[id];
            put_u32(&mut buf, *id);
            put_labels(&mut buf, &s.labels);
            put_u32(&mut buf, s.chunks.len() as u32);
            for c in &s.chunks {
                put_u32(&mut buf, c.count);
                put_i64(&mut buf, c.min_t);
                put_i64(&mut buf, c.max_t);
                put_u32(&mut buf, c.bytes.len() as u32);
                buf.extend_from_slice(&c.bytes);
            }
            put_u32(&mut buf, s.head.count());
            put_u32(&mut buf, s.head.bytes().len() as u32);
            buf.extend_from_slice(s.head.bytes());
        }
        let crc = crc32(&buf);
        put_u32(&mut buf, crc);

        let tmp = dir.join("snapshot.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, dir.join("snapshot.bin"))?;
        // L'instantané contient tout : le journal repart de zéro.
        if let Some(wal) = &mut self.wal {
            wal.flush()?;
            wal.get_mut().set_len(0)?;
            io::Seek::seek(wal.get_mut(), io::SeekFrom::Start(0))?;
        }
        self.wal_bytes = 0;
        Ok(())
    }

    fn load_snapshot(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() < 12 || &data[..4] != SNAPSHOT_MAGIC {
            return Err("not a vigil snapshot".into());
        }
        let (body, tail) = data.split_at(data.len() - 4);
        if crc32(body) != u32::from_le_bytes(tail.try_into().unwrap()) {
            return Err("snapshot checksum mismatch".into());
        }
        let mut r = Reader { data: body, pos: 4 };
        let next_id = r.u32()?;
        let n = r.u32()?;
        for _ in 0..n {
            let id = r.u32()?;
            let mut s = Series::new(r.labels()?);
            for _ in 0..r.u32()? {
                let count = r.u32()?;
                let min_t = r.i64()?;
                let max_t = r.i64()?;
                let len = r.u32()? as usize;
                s.chunks.push(Chunk {
                    bytes: r.take(len)?.to_vec(),
                    count,
                    min_t,
                    max_t,
                });
                s.last_t = max_t;
            }
            let head_count = r.u32()?;
            let len = r.u32()? as usize;
            let head = r.take(len)?;
            for (t, v) in Decoder::new(head, head_count) {
                s.append(t, v);
            }
            self.insert_series(id, s);
        }
        self.next_id = self.next_id.max(next_id);
        Ok(())
    }

    /// Rejoue le journal ; renvoie la longueur de la partie valide.
    fn replay_wal(&mut self, data: &[u8]) -> usize {
        let mut pos = 0;
        while pos + 8 <= data.len() {
            let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
            let Some(payload) = data.get(pos + 8..pos + 8 + len) else {
                break;
            };
            if crc32(payload) != crc || self.apply_record(payload).is_err() {
                break;
            }
            pos += 8 + len;
        }
        pos
    }

    fn apply_record(&mut self, payload: &[u8]) -> Result<(), String> {
        let mut r = Reader {
            data: payload,
            pos: 1,
        };
        match payload.first() {
            Some(b'S') => {
                let id = r.u32()?;
                let labels = r.labels()?;
                if !self.series.contains_key(&id) {
                    self.insert_series(id, Series::new(labels));
                }
            }
            Some(b'P') => {
                let id = r.u32()?;
                let t = r.i64()?;
                let v = f64::from_bits(r.u64()?);
                // Un échantillon déjà présent dans l'instantané est simplement ignoré.
                if let Some(s) = self.series.get_mut(&id) {
                    s.append(t, v);
                }
            }
            _ => return Err("unknown WAL record".into()),
        }
        Ok(())
    }
}

/// Sélecteurs à partir d'une liste `nom="valeur"` (raccourci pour les tests).
pub fn eq_matchers(pairs: &[(&str, &str)]) -> Vec<Matcher> {
    pairs.iter().map(|(k, v)| Matcher::eq(k, v)).collect()
}

// ---------------------------------------------------------------- encodage binaire

fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put_i64(b: &mut Vec<u8>, v: i64) {
    b.extend_from_slice(&v.to_le_bytes());
}
fn put_str(b: &mut Vec<u8>, s: &str) {
    b.extend_from_slice(&(s.len() as u16).to_le_bytes());
    b.extend_from_slice(s.as_bytes());
}
fn put_labels(b: &mut Vec<u8>, l: &Labels) {
    b.extend_from_slice(&(l.len() as u16).to_le_bytes());
    for (k, v) in l {
        put_str(b, k);
        put_str(b, v);
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let s = self
            .data
            .get(self.pos..self.pos + n)
            .ok_or("truncated data")?;
        self.pos += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64, String> {
        Ok(self.u64()? as i64)
    }
    fn str(&mut self) -> Result<String, String> {
        let n = self.u16()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|e| e.to_string())
    }
    fn labels(&mut self) -> Result<Labels, String> {
        let n = self.u16()?;
        let mut l = Vec::with_capacity(n as usize);
        for _ in 0..n {
            l.push((self.str()?, self.str()?));
        }
        Ok(l)
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        t
    });
    let mut crc = !0u32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::labels;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vigil-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn fill(db: &mut Db, n: i64) {
        for i in 0..n {
            for svc in ["api", "web"] {
                db.append(
                    labels([("__name__", "reqs"), ("svc", svc)]),
                    i * 1000,
                    i as f64,
                );
            }
        }
        db.commit();
    }

    #[test]
    fn select_with_matchers() {
        let mut db = Db::memory();
        fill(&mut db, 300);
        let r = db.select(
            &eq_matchers(&[("__name__", "reqs"), ("svc", "api")]),
            10_000,
            20_000,
        );
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].1.len(), 11);
        assert_eq!(r[0].1[0], (10_000, 10.0));
        let re = vec![Matcher::new("svc", MatchOp::Re, "a.*|w.b").unwrap()];
        assert_eq!(db.select(&re, 0, i64::MAX).len(), 2);
        let ne = vec![
            Matcher::eq("__name__", "reqs"),
            Matcher::new("svc", MatchOp::Ne, "api").unwrap(),
        ];
        assert_eq!(
            db.select(&ne, 0, i64::MAX)[0].0,
            labels([("__name__", "reqs"), ("svc", "web")])
        );
        assert!(
            !db.append(labels([("__name__", "reqs"), ("svc", "api")]), 5, 1.0),
            "out of order"
        );
    }

    #[test]
    fn survives_restart_through_wal_and_snapshot() {
        let dir = tmpdir("restart");
        {
            let mut db = Db::open(&dir).unwrap();
            fill(&mut db, 200);
            db.snapshot().unwrap();
            for i in 200..250 {
                db.append(
                    labels([("__name__", "reqs"), ("svc", "api")]),
                    i * 1000,
                    i as f64,
                );
            }
            db.commit();
        }
        let db = Db::open(&dir).unwrap();
        let r = db.select(&eq_matchers(&[("svc", "api")]), 0, i64::MAX);
        assert_eq!(r[0].1.len(), 250);
        assert_eq!(*r[0].1.last().unwrap(), (249_000, 249.0));
        assert_eq!(
            db.select(&eq_matchers(&[("svc", "web")]), 0, i64::MAX)[0]
                .1
                .len(),
            200
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn torn_wal_tail_is_dropped() {
        let dir = tmpdir("torn");
        {
            let mut db = Db::open(&dir).unwrap();
            fill(&mut db, 10);
        }
        // Simule un arrêt pendant l'écriture : quelques octets d'un enregistrement incomplet.
        let wal = dir.join("wal.log");
        let mut data = fs::read(&wal).unwrap();
        let good = data.len();
        data.extend_from_slice(&[40, 0, 0, 0, 1, 2, 3]);
        fs::write(&wal, &data).unwrap();
        {
            let mut db = Db::open(&dir).unwrap();
            assert_eq!(fs::metadata(&wal).unwrap().len() as usize, good);
            db.append(labels([("__name__", "reqs"), ("svc", "api")]), 99_000, 1.0);
            db.commit();
        }
        let db = Db::open(&dir).unwrap();
        assert_eq!(
            db.select(&eq_matchers(&[("svc", "api")]), 0, i64::MAX)[0]
                .1
                .len(),
            11
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retention_drops_old_data() {
        let mut db = Db::memory();
        fill(&mut db, 400);
        db.append(labels([("__name__", "old")]), 1, 1.0);
        db.apply_retention(250_000);
        assert!(db
            .select(&eq_matchers(&[("__name__", "old")]), 0, i64::MAX)
            .is_empty());
        assert!(!db.label_values("__name__").contains(&"old".to_string()));
        let r = db.select(&eq_matchers(&[("svc", "api")]), 0, i64::MAX);
        assert!(r[0].1[0].0 >= 240_000 - 120_000);
    }

    #[test]
    fn crc_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
