//! Compression Gorilla (Pelkonen et al., VLDB 2015).
//!
//! - Horodatages : double différence (« delta of delta »). Pour une collecte régulière,
//!   elle vaut 0 et coûte un seul bit.
//! - Valeurs : XOR avec la valeur précédente. Une valeur identique coûte un bit ;
//!   sinon on n'écrit que les bits significatifs, en réutilisant la fenêtre
//!   (zéros de tête et de queue) du XOR précédent quand elle convient.
//!
//! Les horodatages sont en millisecondes ; les seuils des tranches sont ceux de Prometheus.

#[derive(Debug, Clone, Default)]
pub struct BitWriter {
    buf: Vec<u8>,
    len: u64,
}

impl BitWriter {
    pub fn write_bit(&mut self, bit: bool) {
        if self.len.is_multiple_of(8) {
            self.buf.push(0);
        }
        if bit {
            *self.buf.last_mut().unwrap() |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    pub fn write_bits(&mut self, value: u64, n: u32) {
        for i in (0..n).rev() {
            self.write_bit((value >> i) & 1 == 1);
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

pub struct BitReader<'a> {
    buf: &'a [u8],
    pos: u64,
}

impl<'a> BitReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        BitReader { buf, pos: 0 }
    }

    pub fn read_bit(&mut self) -> Option<bool> {
        let byte = *self.buf.get((self.pos / 8) as usize)?;
        let bit = byte & (0x80 >> (self.pos % 8)) != 0;
        self.pos += 1;
        Some(bit)
    }

    pub fn read_bits(&mut self, n: u32) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()? as u64;
        }
        Some(v)
    }
}

/// Tranches de la double différence : (préfixe, bits du préfixe, bits de la valeur).
const DOD_BUCKETS: [(u64, u32, u32); 3] = [(0b10, 2, 14), (0b110, 3, 17), (0b1110, 4, 20)];

fn fits(x: i64, bits: u32) -> bool {
    let lim = 1i64 << (bits - 1);
    x > -lim && x <= lim
}

fn sign_extend(v: u64, bits: u32) -> i64 {
    if v > 1 << (bits - 1) {
        v as i64 - (1i64 << bits)
    } else {
        v as i64
    }
}

#[derive(Debug, Clone)]
pub struct Encoder {
    w: BitWriter,
    count: u32,
    t: i64,
    delta: i64,
    v: u64,
    /// Fenêtre du dernier XOR écrit en entier ; `u32::MAX` tant qu'il n'y en a pas.
    leading: u32,
    trailing: u32,
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder {
            w: BitWriter::default(),
            count: 0,
            t: 0,
            delta: 0,
            v: 0,
            leading: u32::MAX,
            trailing: 0,
        }
    }
}

impl Encoder {
    pub fn count(&self) -> u32 {
        self.count
    }

    pub fn bytes(&self) -> &[u8] {
        self.w.bytes()
    }

    pub fn append(&mut self, t: i64, v: f64) {
        let bits = v.to_bits();
        if self.count == 0 {
            self.w.write_bits(t as u64, 64);
            self.w.write_bits(bits, 64);
        } else {
            let delta = t - self.t;
            self.write_dod(delta - self.delta);
            self.write_value(bits);
            self.delta = delta;
        }
        self.t = t;
        self.v = bits;
        self.count += 1;
    }

    fn write_dod(&mut self, dod: i64) {
        if dod == 0 {
            self.w.write_bit(false);
            return;
        }
        for (prefix, prefix_bits, bits) in DOD_BUCKETS {
            if fits(dod, bits) {
                self.w.write_bits(prefix, prefix_bits);
                self.w.write_bits(dod as u64 & ((1 << bits) - 1), bits);
                return;
            }
        }
        self.w.write_bits(0b1111, 4);
        self.w.write_bits(dod as u64, 64);
    }

    fn write_value(&mut self, bits: u64) {
        let xor = bits ^ self.v;
        if xor == 0 {
            self.w.write_bit(false);
            return;
        }
        self.w.write_bit(true);
        let leading = xor.leading_zeros().min(31);
        let trailing = xor.trailing_zeros();
        if self.leading != u32::MAX && leading >= self.leading && trailing >= self.trailing {
            // Les bits significatifs tiennent dans la fenêtre précédente.
            self.w.write_bit(false);
            self.w
                .write_bits(xor >> self.trailing, 64 - self.leading - self.trailing);
        } else {
            let significant = 64 - leading - trailing;
            self.w.write_bit(true);
            self.w.write_bits(leading as u64, 5);
            self.w.write_bits(significant as u64 & 63, 6); // 64 s'écrit 0
            self.w.write_bits(xor >> trailing, significant);
            self.leading = leading;
            self.trailing = trailing;
        }
    }
}

pub struct Decoder<'a> {
    r: BitReader<'a>,
    total: u32,
    read: u32,
    t: i64,
    delta: i64,
    v: u64,
    leading: u32,
    trailing: u32,
}

impl<'a> Decoder<'a> {
    pub fn new(bytes: &'a [u8], count: u32) -> Self {
        Decoder {
            r: BitReader::new(bytes),
            total: count,
            read: 0,
            t: 0,
            delta: 0,
            v: 0,
            leading: 0,
            trailing: 0,
        }
    }

    fn read_dod(&mut self) -> Option<i64> {
        if !self.r.read_bit()? {
            return Some(0);
        }
        for (_, _, bits) in DOD_BUCKETS {
            if !self.r.read_bit()? {
                return Some(sign_extend(self.r.read_bits(bits)?, bits));
            }
        }
        Some(self.r.read_bits(64)? as i64)
    }

    fn read_value(&mut self) -> Option<()> {
        if !self.r.read_bit()? {
            return Some(());
        }
        if self.r.read_bit()? {
            self.leading = self.r.read_bits(5)? as u32;
            let significant = match self.r.read_bits(6)? as u32 {
                0 => 64,
                n => n,
            };
            self.trailing = 64 - self.leading - significant;
        }
        let significant = 64 - self.leading - self.trailing;
        self.v ^= self.r.read_bits(significant)? << self.trailing;
        Some(())
    }
}

impl Iterator for Decoder<'_> {
    type Item = (i64, f64);

    fn next(&mut self) -> Option<(i64, f64)> {
        if self.read == self.total {
            return None;
        }
        if self.read == 0 {
            self.t = self.r.read_bits(64)? as i64;
            self.v = self.r.read_bits(64)?;
        } else {
            self.delta += self.read_dod()?;
            self.t += self.delta;
            self.read_value()?;
        }
        self.read += 1;
        Some((self.t, f64::from_bits(self.v)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(samples: &[(i64, f64)]) -> usize {
        let mut e = Encoder::default();
        for &(t, v) in samples {
            e.append(t, v);
        }
        let out: Vec<_> = Decoder::new(e.bytes(), e.count()).collect();
        assert_eq!(out.len(), samples.len());
        for (a, b) in out.iter().zip(samples) {
            assert_eq!(a.0, b.0);
            assert_eq!(a.1.to_bits(), b.1.to_bits(), "value {} vs {}", a.1, b.1);
        }
        e.bytes().len()
    }

    #[test]
    fn regular_counter_compresses_well() {
        // Compteur collecté toutes les 15 s, avec une petite gigue.
        let mut samples = Vec::new();
        let mut v = 1000.0;
        for i in 0..120 {
            v += (i % 7) as f64;
            samples.push((1_700_000_000_000 + i * 15_000 + (i % 3) * 2, v));
        }
        let bytes = roundtrip(&samples);
        let per_sample = bytes as f64 / samples.len() as f64;
        assert!(per_sample < 3.0, "{per_sample} bytes/sample");
    }

    #[test]
    fn constant_series_is_tiny() {
        // En-tête de 16 octets, premier écart de 20 bits, puis 2 bits par échantillon.
        let samples: Vec<_> = (0..120).map(|i| (i * 10_000, 42.0)).collect();
        assert!(roundtrip(&samples) <= 49);
    }

    #[test]
    fn special_values_and_irregular_times() {
        let values = [
            0.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e-300,
            -7.25,
            f64::MAX,
            3.0,
        ];
        let mut t = -5_000i64;
        let mut samples = Vec::new();
        for (i, v) in values.iter().cycle().take(200).enumerate() {
            // Écarts de toutes tailles pour couvrir chaque tranche.
            t += [1, 15_000, 9_000, 70_000, 600_000, 10_000_000, 3][i % 7];
            samples.push((t, *v));
        }
        roundtrip(&samples);
    }

    #[test]
    fn random_values() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let samples: Vec<_> = (0..500)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (i * 1000, f64::from_bits(x) % 1e9)
            })
            .collect();
        roundtrip(&samples);
    }
}
