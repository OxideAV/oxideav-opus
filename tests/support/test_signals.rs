//! Deterministic synthetic test signals at 48 kHz (interleaved, full
//! scale ±1.0) for the encoder-quality measurements: what the
//! `oggopus_tool gen` command writes and the regression tests encode.
#![allow(dead_code)]

use std::f64::consts::TAU;

const FS: f64 = 48_000.0;

/// Deterministic generator, uniform in [-1, 1).
pub struct Noise(u64);

impl Noise {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
    }

    pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (self.next() + 1.0) * 0.5 * (hi - lo)
    }
}

/// Two-pole resonator.
struct Resonator {
    a1: f64,
    a2: f64,
    y1: f64,
    y2: f64,
}

impl Resonator {
    fn new(hz: f64, bandwidth_hz: f64) -> Self {
        let r = (-std::f64::consts::PI * bandwidth_hz / FS).exp();
        Self {
            a1: 2.0 * r * (TAU * hz / FS).cos(),
            a2: -r * r,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn retune(&mut self, hz: f64, bandwidth_hz: f64) {
        let r = (-std::f64::consts::PI * bandwidth_hz / FS).exp();
        self.a1 = 2.0 * r * (TAU * hz / FS).cos();
        self.a2 = -r * r;
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = x + self.a1 * self.y1 + self.a2 * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

fn normalise(x: &mut [f64], peak: f64) {
    let max = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    if max > 0.0 {
        let g = peak / max;
        for v in x.iter_mut() {
            *v *= g;
        }
    }
}

fn interleave(left: &[f64], right: &[f64]) -> Vec<f64> {
    left.iter().zip(right).flat_map(|(&l, &r)| [l, r]).collect()
}

/// One voice of the speech-like signal: a glottal pulse train with a
/// gliding fundamental through three moving formants, unvoiced noise
/// bursts between syllables, pauses between phrases.
pub fn voice(seconds: f64, seed: u64, f0_base: f64) -> Vec<f64> {
    let mut rng = Noise::new(seed);
    let n = (seconds * FS) as usize;
    let vowels: [(f64, f64, f64); 6] = [
        (730.0, 1090.0, 2440.0),
        (270.0, 2290.0, 3010.0),
        (300.0, 870.0, 2240.0),
        (530.0, 1840.0, 2480.0),
        (570.0, 840.0, 2410.0),
        (440.0, 1020.0, 2240.0),
    ];
    let mut formants = [
        Resonator::new(500.0, 80.0),
        Resonator::new(1500.0, 110.0),
        Resonator::new(2500.0, 160.0),
    ];
    let mut fric = Resonator::new(5200.0, 1800.0);
    let mut out = vec![0.0f64; n];
    let mut phase = 0.0f64;
    let mut i = 0usize;
    let mut vowel = 0usize;
    while i < n {
        // A phrase of 3–7 syllables, then a pause.
        let syllables = 3 + (rng.range(0.0, 5.0) as usize);
        for _ in 0..syllables {
            let next = (vowel + 1 + rng.range(0.0, 4.0) as usize) % vowels.len();
            let len = (rng.range(0.11, 0.24) * FS) as usize;
            let fric_len = if rng.next() > 0.2 {
                (rng.range(0.03, 0.07) * FS) as usize
            } else {
                0
            };
            let f0_from = f0_base * rng.range(0.9, 1.2);
            let f0_to = f0_base * rng.range(0.8, 1.1);
            for k in 0..fric_len {
                if i >= n {
                    break;
                }
                let env = (std::f64::consts::PI * k as f64 / fric_len as f64).sin();
                out[i] += 0.25 * env * fric.run(rng.next()) * 0.05;
                i += 1;
            }
            for k in 0..len {
                if i >= n {
                    break;
                }
                let t = k as f64 / len as f64;
                let (a, b) = (vowels[vowel], vowels[next]);
                let mix = (t * 1.6).min(1.0);
                formants[0].retune(a.0 + (b.0 - a.0) * mix, 80.0);
                formants[1].retune(a.1 + (b.1 - a.1) * mix, 110.0);
                formants[2].retune(a.2 + (b.2 - a.2) * mix, 160.0);
                let f0 = f0_from + (f0_to - f0_from) * t;
                phase += f0 / FS;
                let mut pulse = 0.0;
                if phase >= 1.0 {
                    phase -= 1.0;
                    pulse = 1.0;
                }
                let excitation = pulse + 0.004 * rng.next();
                let env = (t * 12.0).min(1.0) * ((1.0 - t) * 6.0).min(1.0);
                let v = formants[0].run(excitation)
                    + 0.6 * formants[1].run(excitation)
                    + 0.3 * formants[2].run(excitation);
                out[i] += env * v;
                i += 1;
            }
            vowel = next;
        }
        i += (rng.range(0.15, 0.45) * FS) as usize;
    }
    normalise(&mut out, 0.5);
    out
}

/// Speech-like signal. Stereo: one voice left of centre, a second,
/// lower voice right of centre, both in both channels.
pub fn speech(seconds: f64, channels: usize) -> Vec<f64> {
    let a = voice(seconds, 11, 125.0);
    if channels == 1 {
        return a;
    }
    let b = voice(seconds, 29, 205.0);
    let left: Vec<f64> = a.iter().zip(&b).map(|(x, y)| 0.8 * x + 0.3 * y).collect();
    let right: Vec<f64> = a.iter().zip(&b).map(|(x, y)| 0.35 * x + 0.75 * y).collect();
    interleave(&left, &right)
}

/// One instrument line of the music-like signal: notes with harmonic
/// partials and a decaying envelope, on a fixed tempo grid.
fn line(seconds: f64, seed: u64, notes_hz: &[f64], note_s: f64, brightness: f64) -> Vec<f64> {
    let mut rng = Noise::new(seed);
    let n = (seconds * FS) as usize;
    let mut out = vec![0.0f64; n];
    let step = (note_s * FS) as usize;
    let mut at = 0usize;
    while at < n {
        let f = notes_hz[(rng.range(0.0, notes_hz.len() as f64) as usize).min(notes_hz.len() - 1)];
        let hold = step * (1 + rng.range(0.0, 2.0) as usize);
        let decay = rng.range(1.5, 5.0);
        for k in 0..hold.min(n - at) {
            let t = k as f64 / FS;
            let attack = (t / 0.004).min(1.0);
            let env = attack * (-decay * t).exp();
            let mut v = 0.0;
            let mut h = 1.0f64;
            while h * f < 16_000.0 && h <= 12.0 {
                v += (TAU * f * h * t).sin() * brightness.powf(h - 1.0) / h;
                h += 1.0;
            }
            out[at + k] += env * v;
        }
        at += hold;
    }
    out
}

/// Percussion: decaying noise bursts (hi-hat-like) on a grid and
/// low thumps, with sharp attacks.
fn percussion(seconds: f64, seed: u64) -> Vec<f64> {
    let mut rng = Noise::new(seed);
    let n = (seconds * FS) as usize;
    let mut out = vec![0.0f64; n];
    let beat = (0.25 * FS) as usize;
    let mut hat = Resonator::new(8000.0, 5000.0);
    let mut at = beat / 2;
    let mut count = 0usize;
    while at < n {
        if count.is_multiple_of(4) {
            for k in 0..((0.12 * FS) as usize).min(n - at) {
                let t = k as f64 / FS;
                out[at + k] +=
                    0.9 * (-28.0 * t).exp() * (TAU * (55.0 + 90.0 * (-40.0 * t).exp()) * t).sin();
            }
        } else {
            for k in 0..((0.05 * FS) as usize).min(n - at) {
                let t = k as f64 / FS;
                out[at + k] += 0.1 * (-90.0 * t).exp() * hat.run(rng.next());
            }
        }
        at += beat;
        count += 1;
    }
    out
}

/// Music-like signal: three polyphonic lines plus percussion. Stereo:
/// each source at its own pan position.
pub fn music(seconds: f64, channels: usize) -> Vec<f64> {
    let bass = line(seconds, 3, &[55.0, 65.41, 73.42, 82.41], 0.5, 0.7);
    let chords_a = line(seconds, 5, &[220.0, 261.63, 329.63, 392.0], 0.5, 0.55);
    let chords_b = line(seconds, 7, &[277.18, 329.63, 440.0, 493.88], 0.75, 0.6);
    let lead = line(
        seconds,
        9,
        &[523.25, 587.33, 659.25, 783.99, 880.0],
        0.25,
        0.8,
    );
    let drums = percussion(seconds, 13);
    let n = bass.len();
    let sources: [(&[f64], f64, f64); 5] = [
        (&bass, 0.5, 0.9),
        (&chords_a, 0.25, 0.5),
        (&chords_b, 0.75, 0.5),
        (&lead, 0.62, 0.45),
        (&drums, 0.42, 0.8),
    ];
    let mut left = vec![0.0f64; n];
    let mut right = vec![0.0f64; n];
    for (src, pan, gain) in sources {
        let (gl, gr) = ((1.0 - pan).sqrt(), pan.sqrt());
        for i in 0..n {
            left[i] += gain * gl * src[i];
            right[i] += gain * gr * src[i];
        }
    }
    if channels == 1 {
        let mut mono: Vec<f64> = left
            .iter()
            .zip(&right)
            .map(|(l, r)| 0.5 * (l + r))
            .collect();
        normalise(&mut mono, 0.6);
        return mono;
    }
    let mut both = interleave(&left, &right);
    normalise(&mut both, 0.6);
    both
}

/// Sharp isolated attacks on a quiet tonal bed: castanet-like clicks
/// (2 ms decaying noise) every 180–420 ms.
pub fn transients(seconds: f64, channels: usize) -> Vec<f64> {
    let mut rng = Noise::new(17);
    let n = (seconds * FS) as usize;
    let mut out: Vec<f64> = (0..n)
        .map(|i| 0.01 * (TAU * 330.0 * i as f64 / FS).sin())
        .collect();
    let mut body = Resonator::new(2400.0, 900.0);
    let mut at = (0.2 * FS) as usize;
    while at + 2400 < n {
        for k in 0..2400 {
            let t = k as f64 / FS;
            out[at + k] += 0.12 * (-320.0 * t).exp() * body.run(rng.next());
        }
        at += (rng.range(0.18, 0.42) * FS) as usize;
    }
    normalise(&mut out, 0.6);
    if channels == 1 {
        return out;
    }
    let right: Vec<f64> = out.iter().map(|v| 0.6 * v).collect();
    interleave(&out, &right)
}

/// Noise with a pink-like slope (sum of octave-spaced one-pole
/// low-passes). Stereo: independent noise per channel plus a common
/// part.
pub fn noise(seconds: f64, channels: usize) -> Vec<f64> {
    let n = (seconds * FS) as usize;
    let one = |seed: u64| -> Vec<f64> {
        let mut rng = Noise::new(seed);
        let mut state = [0.0f64; 6];
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let w = rng.next();
            let mut v = 0.0;
            for (k, s) in state.iter_mut().enumerate() {
                let a = 1.0 - 0.5f64.powi(k as i32 + 1);
                *s = a * *s + (1.0 - a) * w;
                v += *s;
            }
            out.push(v + 0.15 * w);
        }
        normalise(&mut out, 0.4);
        out
    };
    let common = one(41);
    if channels == 1 {
        return common;
    }
    let (a, b) = (one(43), one(47));
    let left: Vec<f64> = common
        .iter()
        .zip(&a)
        .map(|(c, x)| 0.6 * c + 0.4 * x)
        .collect();
    let right: Vec<f64> = common
        .iter()
        .zip(&b)
        .map(|(c, x)| 0.6 * c + 0.4 * x)
        .collect();
    interleave(&left, &right)
}

/// Low-level material: a second of digital silence, then the
/// speech-like signal 46 dB down over a −78 dBFS noise floor, with a
/// second of the floor alone in the middle.
pub fn quiet(seconds: f64, channels: usize) -> Vec<f64> {
    let n = (seconds * FS) as usize;
    let speech = speech(seconds, channels);
    let mut rng = Noise::new(53);
    let mut out = vec![0.0f64; n * channels];
    let silent_until = (FS as usize).min(n);
    let (gap_from, gap_to) = (n / 2, (n / 2 + FS as usize).min(n));
    for i in silent_until..n {
        for c in 0..channels {
            let floor = 0.00012 * rng.next();
            let s = if (gap_from..gap_to).contains(&i) {
                0.0
            } else {
                0.005 * speech[i * channels + c] / 0.5
            };
            out[i * channels + c] = s + floor;
        }
    }
    out
}

/// The named signals of the measurement matrix.
pub const NAMES: [&str; 5] = ["speech", "music", "transients", "noise", "quiet"];

pub fn by_name(name: &str, seconds: f64, channels: usize) -> Option<Vec<f64>> {
    Some(match name {
        "speech" => speech(seconds, channels),
        "music" => music(seconds, channels),
        "transients" => transients(seconds, channels),
        "noise" => noise(seconds, channels),
        "quiet" => quiet(seconds, channels),
        _ => return None,
    })
}
