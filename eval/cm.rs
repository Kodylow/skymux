//! cm PRIME FILE...: bytes each FILE takes after a context-mixing model has read PRIME ("-" for none).
use std::{env, fs, time::Instant};
const N: usize = 9; // orders 0,1,2,3,4,6, word, word pair, and the match
const BITS: usize = 22;
#[derive(Clone)]
struct Model { t: Vec<u16>, n: Vec<u8>, chk: Vec<u8>, base: [usize; N], ctx: [u32; N], w: Vec<[f32; N + 1]>, st: [f32; N + 1], hist: Vec<u8>, last: Vec<u32>, mat: usize, mlen: u32, c0: usize, c4: u64, word: u32, prev: u32, mprob: [[u16; 2]; 64], apm: Vec<u16>, lut: std::rc::Rc<Vec<f32>> }
fn h(a: u32, b: u32) -> u32 { let x = (a as u64 + 1).wrapping_mul(0x9E3779B97F4A7C15) ^ (b as u64).wrapping_mul(0xD6E8FEB86659FD93); ((x ^ (x >> 29)).wrapping_mul(0xBF58476D1CE4E5B9) >> 32) as u32 }
fn squash(x: f32) -> f32 { 1.0 / (1.0 + (-x).exp()) }
impl Model {
    fn new() -> Self {
        let lut = (0..4096).map(|i| { let p = (i as f32 + 0.5) / 4096.0; (p / (1.0 - p)).ln() }).collect();
        let mut m = Model { t: vec![32768; N << BITS], n: vec![0; N << BITS], chk: vec![], base: [0; N], ctx: [0; N], w: vec![[0.3; N + 1]; 256 * 3], st: [0.0; N + 1], hist: vec![], last: vec![0; 1 << 20], mat: 0, mlen: 0, c0: 1, c4: 0, word: 0, prev: 0, mprob: [[32768; 2]; 64], apm: vec![], lut: std::rc::Rc::new(lut) };
        m.apm = (0..65536 * 33).map(|i| (squash((i % 33) as f32 - 16.0 + 0.0).clamp(0.0005, 0.9995) * 65535.0) as u16).collect();
        m.set(); m
    }
    fn set(&mut self) {
        let c = self.c4;
        let o = [0, c & 0xff, c & 0xffff, c & 0xffffff, c & 0xffffffff, c & 0xffffffffffff];
        for (i, v) in o.iter().enumerate() { self.ctx[i] = h(*v as u32 ^ (i as u32) << 24, (*v >> 32) as u32 + i as u32 * 77); }
        self.ctx[6] = h(self.word, 600 + (c & 0xff) as u32); self.ctx[7] = h(self.word, self.prev ^ 0x5555);
    }
    fn slot(&self, i: usize) -> usize { (i << BITS) + ((self.ctx[i].wrapping_add((self.c0 as u32).wrapping_mul(0x9E3779B1))).wrapping_mul(0x2545F491) >> (32 - BITS)) as usize }
    fn p(&mut self) -> (f32, usize, usize) {
        let set = 256 * (if self.mlen == 0 { 0 } else if self.mlen < 16 { 1 } else { 2 }) + self.c0;
        for i in 0..N - 1 { let s = self.slot(i); self.base[i] = s; let conf = [0.0, 0.5, 0.75, 0.9, 1.0, 1.1, 1.2, 1.25][(self.n[s] as usize).min(7)]; self.st[i] = self.lut[(self.t[s] >> 4) as usize] * conf; }
        self.st[N - 1] = 0.0;
        if self.mlen > 0 { let b = self.hist[self.mat] as usize | 256; let k = 8 - (self.c0.leading_zeros() as i32 - (usize::BITS as i32 - 9)) ; let shift = k as usize; if b >> (8 - shift) == self.c0 { let bit = b >> (7 - shift) & 1; let q = self.lut[(self.mprob[self.mlen.min(63) as usize][0] >> 4) as usize]; self.st[N - 1] = if bit == 1 { q } else { -q }; } else { self.mlen = 0; } }
        self.st[N] = 0.2;
        let mut d = 0.0; for i in 0..=N { d += self.w[set][i] * self.st[i]; }
        let d = d.clamp(-11.9, 11.9); let pr = squash(d);
        let a = ((self.c4 & 0xff) as usize * 256 + self.c0) * 33; let x = (d + 16.0) / 1.0; let j = x as usize; let f = x - j as f32;
        let q = (self.apm[a + j] as f32 * (1.0 - f) + self.apm[a + j + 1] as f32 * f) / 65536.0;
        ((pr * 0.6 + q * 0.4).clamp(0.0003, 0.9997), set, a + if f > 0.5 { j + 1 } else { j })
    }
    fn up(&mut self, bit: usize, pr: f32, set: usize, ap: usize) {
        let e = (bit as f32 - pr) * 0.02;
        for i in 0..=N { self.w[set][i] += e * self.st[i]; }
        let t = if bit == 1 { 65535i32 } else { 0 };
        self.apm[ap] = (self.apm[ap] as i32 + (t - self.apm[ap] as i32) / 64) as u16;
        for i in 0..N - 1 { let s = self.base[i]; let n = self.n[s]; let r = [2, 3, 4, 5, 6, 8, 10, 12, 14, 16][n.min(9) as usize]; self.t[s] = (self.t[s] as i32 + (t - self.t[s] as i32) / r) as u16; if n < 9 { self.n[s] = n + 1; } }
        if self.mlen > 0 && self.st[N - 1] != 0.0 { let k = self.mlen.min(63) as usize; let q = self.lut[(self.mprob[k][0] >> 4) as usize]; let hit = (self.st[N - 1] == q) == (bit == 1) || (q == 0.0); let t = if hit { 65535 } else { 0 }; self.mprob[k][0] = ((self.mprob[k][0] as i32 + (t - self.mprob[k][0] as i32) / 32) as u16).max(33000); }
        self.c0 = self.c0 << 1 | bit;
        if self.c0 >= 256 { let b = (self.c0 & 255) as u8; self.byte(b); }
    }
    fn byte(&mut self, b: u8) {
        self.c0 = 1; self.c4 = self.c4 << 8 | b as u64; self.hist.push(b);
        let l = b.to_ascii_lowercase();
        if l.is_ascii_alphanumeric() || b >= 128 { self.word = h(self.word, l as u32); } else if self.word != 0 { self.prev = self.word; self.word = 0; }
        let p = self.hist.len();
        if self.mlen > 0 && self.hist[self.mat] == b { self.mlen += 1; self.mat += 1; } else { self.mlen = 0; }
        if p >= 6 { let k = (h(self.c4 as u32, (self.c4 >> 32) as u32 & 0xffff) >> 12) as usize;
            if self.mlen == 0 { let m = self.last[k] as usize; if m > 0 { let mut n = 0; while n < 40 && n < m && self.hist[m - 1 - n] == self.hist[p - 1 - n] { n += 1; } if n >= 5 { self.mat = m; self.mlen = n as u32; } } }
            self.last[k] = p as u32; }
        self.set();
    }
    fn cost(&mut self, data: &[u8]) -> f64 {
        let mut bits = 0.0;
        for b in data { for i in (0..8).rev() { let bit = (b >> i & 1) as usize; let (p, s, a) = self.p(); bits -= (if bit == 1 { p } else { 1.0 - p }).log2() as f64; self.up(bit, p, s, a); } }
        bits / 8.0
    }
}
fn main() {
    let a: Vec<String> = env::args().skip(1).collect();
    let mut m = Model::new();
    let t = Instant::now();
    if a[0] != "-" { m.cost(&fs::read(&a[0]).unwrap()); }
    eprintln!("prime {:.2}s", t.elapsed().as_secs_f32());
    for f in &a[1..] { let d = fs::read(f).unwrap(); let t = Instant::now(); let mut c = m.clone(); let k = t.elapsed(); println!("{f}\t{}\t{:.0}\t{:.3}\t{:.3}", d.len(), c.cost(&d), t.elapsed().as_secs_f32(), k.as_secs_f32()); }
}
