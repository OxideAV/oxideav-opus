//! Frame-level accuracy of the speech / music analyser
//! (`signal_analysis`, the input of the encoder's §5 "type of signal"
//! decision) on a labelled synthetic evaluation set: the measurement
//! matrix's signals (speech, low-level speech, two-talker stereo
//! speech, music, noise, clicks), a sweep and a tone chord, every
//! speech and music clip again at peak levels from −40 to 0 dBFS, and
//! mixtures (speech over a music bed, speech in noise, music with a
//! sung lead). Non-speech material (noise, clicks, sweeps, tones) is
//! labelled music: the class names the coding layer it wants (§2: the
//! MDCT layer for "non-speech signals").
//!
//! The score is per active 10 ms analysis block, read off the
//! verdict the encoder would act on (frames fed 20 ms at a time).
//! `OPUS_SIGNAL_REPORT=1` prints the per-clip table and the
//! confusion matrix.

#![allow(dead_code)]

#[path = "support/test_signals.rs"]
mod test_signals;

use oxideav_opus::signal_analysis::{SignalAnalyser, SignalClass};
use std::f64::consts::TAU;

const FS: f64 = 48_000.0;
const SECONDS: f64 = 8.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Truth {
    Speech,
    Music,
}

struct Clip {
    name: String,
    channels: usize,
    pcm: Vec<i16>,
    truth: Truth,
}

fn to_i16(x: &[f64]) -> Vec<i16> {
    x.iter()
        .map(|&v| (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect()
}

/// Scale to a peak of `dbfs`.
fn at_peak(x: &[f64], dbfs: f64) -> Vec<f64> {
    let m = x.iter().fold(1e-12f64, |m, v| m.max(v.abs()));
    let g = 10f64.powf(dbfs / 20.0) / m;
    x.iter().map(|v| v * g).collect()
}

fn dup(mono: &[f64]) -> Vec<f64> {
    mono.iter().flat_map(|&v| [v, v]).collect()
}

/// Interleaved `a + gain·b` (same layout).
fn mix(a: &[f64], b: &[f64], gain: f64) -> Vec<f64> {
    a.iter().zip(b).map(|(x, y)| x + gain * y).collect()
}

fn rms(x: &[f64]) -> f64 {
    (x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64).sqrt()
}

/// −12 dBFS exponential sweep 100 Hz → 8 kHz.
fn sweep(seconds: f64, channels: usize) -> Vec<f64> {
    let n = (seconds * FS) as usize;
    let amp = 10f64.powf(-12.0 / 20.0);
    let k = (8_000.0f64 / 100.0).ln() / n as f64;
    let mut ph = 0.0f64;
    let mut out = Vec::with_capacity(channels * n);
    for i in 0..n {
        ph += TAU * 100.0 * (k * i as f64).exp() / FS;
        out.push(amp * ph.sin());
        if channels == 2 {
            out.push(0.7 * amp * ph.sin());
        }
    }
    out
}

/// A sustained chord of three incommensurate partials.
fn tones(seconds: f64, channels: usize) -> Vec<f64> {
    let n = (seconds * FS) as usize;
    let v: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / FS;
            0.3 * ((TAU * 313.7 * t).sin()
                + 0.6 * (TAU * 741.3 * t).sin()
                + 0.4 * (TAU * 1327.9 * t).sin())
        })
        .collect();
    if channels == 2 { dup(&v) } else { v }
}

/// A sung line: a formant voice holding scale notes legato (0.3–0.7 s
/// each) with vibrato, continuously voiced, breathing pauses every
/// few notes.
fn sung(seconds: f64, seed: u64) -> Vec<f64> {
    struct Res {
        a1: f64,
        a2: f64,
        y1: f64,
        y2: f64,
    }
    impl Res {
        fn new(hz: f64, bw: f64) -> Self {
            let r = (-std::f64::consts::PI * bw / FS).exp();
            Self {
                a1: 2.0 * r * (TAU * hz / FS).cos(),
                a2: -r * r,
                y1: 0.0,
                y2: 0.0,
            }
        }
        fn run(&mut self, x: f64) -> f64 {
            let y = x + self.a1 * self.y1 + self.a2 * self.y2;
            self.y2 = self.y1;
            self.y1 = y;
            y
        }
    }
    let mut rng = test_signals::Noise::new(seed);
    let n = (seconds * FS) as usize;
    let notes = [261.63, 293.66, 329.63, 349.23, 392.0, 440.0, 493.88];
    let vowels = [
        (730.0, 1090.0, 2440.0),
        (530.0, 1840.0, 2480.0),
        (570.0, 840.0, 2410.0),
    ];
    let mut out = vec![0.0f64; n];
    let mut i = 0usize;
    let mut phase = 0.0f64;
    let mut glottal = [0.0f64; 2];
    let mut count = 0usize;
    while i < n {
        let f0 = notes[(rng.range(0.0, notes.len() as f64) as usize).min(notes.len() - 1)];
        let len = (rng.range(0.3, 0.7) * FS) as usize;
        let v = vowels[(rng.range(0.0, 3.0) as usize).min(2)];
        let mut f = [
            Res::new(v.0, 90.0),
            Res::new(v.1, 110.0),
            Res::new(v.2, 150.0),
        ];
        for k in 0..len.min(n - i) {
            let t = (i + k) as f64 / FS;
            let hz = f0 * (1.0 + 0.015 * (TAU * 5.5 * t).sin());
            phase += hz / FS;
            let pulse = if phase >= 1.0 {
                phase -= 1.0;
                1.0
            } else {
                0.0
            };
            glottal[0] += 0.2 * (pulse - glottal[0]);
            glottal[1] += 0.2 * (glottal[0] - glottal[1]);
            let e = glottal[1] * 5.0;
            let env = ((k as f64 / 1200.0).min(1.0)) * (((len - k) as f64 / 1200.0).min(1.0));
            out[i + k] = env * (f[0].run(e) + 0.6 * f[1].run(e) + 0.3 * f[2].run(e));
        }
        i += len;
        count += 1;
        if count.is_multiple_of(4) {
            i += (rng.range(0.15, 0.3) * FS) as usize;
        }
    }
    at_peak(&out, -6.0)
}

/// The labelled evaluation set.
fn corpus() -> Vec<Clip> {
    use test_signals as ts;
    let mut clips = Vec::new();
    let mut push = |name: String, channels: usize, x: &[f64], truth: Truth| {
        clips.push(Clip {
            name,
            channels,
            pcm: to_i16(x),
            truth,
        });
    };
    // The measurement matrix's signals.
    for ch in [1usize, 2] {
        push(
            format!("speech-{ch}"),
            ch,
            &ts::speech(SECONDS, ch),
            Truth::Speech,
        );
        push(
            format!("quiet-{ch}"),
            ch,
            &ts::quiet(SECONDS, ch),
            Truth::Speech,
        );
        push(
            format!("music-{ch}"),
            ch,
            &ts::music(SECONDS, ch),
            Truth::Music,
        );
        push(
            format!("noise-{ch}"),
            ch,
            &ts::noise(SECONDS, ch),
            Truth::Music,
        );
        push(
            format!("clicks-{ch}"),
            ch,
            &ts::transients(SECONDS, ch),
            Truth::Music,
        );
        push(format!("sweep-{ch}"), ch, &sweep(SECONDS, ch), Truth::Music);
        push(format!("tones-{ch}"), ch, &tones(SECONDS, ch), Truth::Music);
    }
    // More talkers (other seeds and pitches).
    for (seed, f0) in [(3u64, 100.0), (7, 165.0), (19, 230.0)] {
        push(
            format!("talker{f0:.0}-1"),
            1,
            &ts::voice(SECONDS, seed, f0),
            Truth::Speech,
        );
    }
    // Level variations, −40 … 0 dBFS peak.
    for db in [-40.0, -30.0, -20.0, -10.0, 0.0] {
        for ch in [1usize, 2] {
            push(
                format!("speech{db:.0}-{ch}"),
                ch,
                &at_peak(&ts::speech(SECONDS, ch), db),
                Truth::Speech,
            );
            push(
                format!("music{db:.0}-{ch}"),
                ch,
                &at_peak(&ts::music(SECONDS, ch), db),
                Truth::Music,
            );
        }
    }
    // Mixtures.
    for ch in [1usize, 2] {
        let s = ts::speech(SECONDS, ch);
        let m = ts::music(SECONDS, ch);
        let nz = ts::noise(SECONDS, ch);
        // Speech over a music bed 14 dB under the speech.
        let g = rms(&s) / rms(&m) * 10f64.powf(-14.0 / 20.0);
        push(
            format!("speech+bed-{ch}"),
            ch,
            &mix(&s, &m, g),
            Truth::Speech,
        );
        // Speech in noise at 15 dB SNR.
        let g = rms(&s) / rms(&nz) * 10f64.powf(-15.0 / 20.0);
        push(
            format!("speech+noise-{ch}"),
            ch,
            &mix(&s, &nz, g),
            Truth::Speech,
        );
        // Music with a sung lead 3 dB over the band.
        let v = sung(SECONDS, 23);
        let v = if ch == 2 { dup(&v) } else { v };
        let g = rms(&m) / rms(&v) * 10f64.powf(3.0 / 20.0);
        let x = at_peak(&mix(&m, &v, g), -3.0);
        push(format!("music+vocal-{ch}"), ch, &x, Truth::Music);
    }
    clips
}

#[derive(Default, Clone, Copy)]
struct Score {
    active: usize,
    speech: usize,
    music: usize,
    unknown: usize,
    /// Speech ↔ music class changes.
    flips: usize,
    /// Feature sums over active blocks (diagnostics).
    feat: [f64; 8],
}

fn score(clip: &Clip) -> Score {
    let mut an = SignalAnalyser::new(clip.channels);
    let mut s = Score::default();
    let mut prev = SignalClass::Unknown;
    for frame in clip.pcm.chunks(960 * clip.channels) {
        // Per 10 ms block inside the 20 ms frame: the verdict the
        // encoder acts on is the one after the frame.
        for half in frame.chunks(480 * clip.channels) {
            let v = an.analyse(half);
            if v.class != prev {
                if prev != SignalClass::Unknown && v.class != SignalClass::Unknown {
                    s.flips += 1;
                }
                prev = v.class;
            }
            if !v.features.active {
                continue;
            }
            s.active += 1;
            let f = v.features;
            for (a, b) in s.feat.iter_mut().zip([
                f.envelope_modulation,
                f.harmonicity_variation,
                f.spectral_flux,
                f.tonality,
                f.pitch_stability,
                f.stereo_width,
                v.instant_probability,
                f.level_db,
            ]) {
                *a += f64::from(b);
            }
            match v.class {
                SignalClass::Speech => s.speech += 1,
                SignalClass::Music => s.music += 1,
                SignalClass::Unknown => s.unknown += 1,
            }
        }
    }
    s
}

impl Score {
    fn correct(&self, truth: Truth) -> usize {
        match truth {
            Truth::Speech => self.speech,
            Truth::Music => self.music,
        }
    }
    /// Share of decided active blocks that are correct.
    fn accuracy(&self, truth: Truth) -> f64 {
        let decided = self.speech + self.music;
        if decided == 0 {
            return f64::NAN;
        }
        self.correct(truth) as f64 / decided as f64
    }
}

fn evaluate() -> Vec<(Clip, Score)> {
    corpus()
        .into_iter()
        .map(|c| {
            let s = score(&c);
            (c, s)
        })
        .collect()
}

fn print_report(rows: &[(Clip, Score)]) {
    println!(
        "{:<18} {:>6} {:>6} {:>6} {:>6} {:>7} {:>5}",
        "clip", "truth", "active", "speech", "music", "acc%", "flips"
    );
    let mut cm = [[0usize; 3]; 2];
    let mut flips = 0usize;
    let mut seconds = 0.0;
    for (c, s) in rows {
        println!(
            "{:<18} {:>6} {:>6} {:>6} {:>6} {:>7.1} {:>5}",
            c.name,
            format!("{:?}", c.truth),
            s.active,
            s.speech,
            s.music,
            100.0 * s.accuracy(c.truth),
            s.flips
        );
        if std::env::var_os("OPUS_SIGNAL_FEATURES").is_some() {
            let n = s.active.max(1) as f64;
            let m: Vec<String> = s.feat.iter().map(|v| format!("{:6.2}", v / n)).collect();
            println!("    env hvar flux ton pstab width p lvl: {}", m.join(" "));
        }
        let r = usize::from(c.truth == Truth::Music);
        cm[r][0] += s.speech;
        cm[r][1] += s.music;
        cm[r][2] += s.unknown;
        flips += s.flips;
        seconds += c.pcm.len() as f64 / c.channels as f64 / FS;
    }
    println!("confusion (active 10 ms blocks): truth \\ verdict  speech  music  unknown");
    for (r, name) in ["speech", "music"].iter().enumerate() {
        let tot = (cm[r][0] + cm[r][1]).max(1) as f64;
        println!(
            "  {name:<7} {:>7} {:>7} {:>7}   ({:.1}% / {:.1}% of decided)",
            cm[r][0],
            cm[r][1],
            cm[r][2],
            100.0 * cm[r][0] as f64 / tot,
            100.0 * cm[r][1] as f64 / tot
        );
    }
    println!(
        "flips: {flips} over {seconds:.0} s ({:.2} per minute)",
        flips as f64 * 60.0 / seconds
    );
}

/// Every clip of the set is classified correctly on at least 90 % of
/// its decided active blocks (low-level speech and the two-talker
/// stereo clip included, at every level), the set as a whole on 97 %
/// per class, with at most one class change per clip and a first
/// decision within the first second of active input.
#[test]
fn classifier_accuracy_on_synthetic_set() {
    let rows = evaluate();
    if std::env::var_os("OPUS_SIGNAL_REPORT").is_some() {
        print_report(&rows);
    }
    let mut correct = [0usize; 2];
    let mut decided = [0usize; 2];
    for (c, s) in &rows {
        let acc = s.accuracy(c.truth);
        assert!(acc >= 0.9, "{}: {:.1} % correct", c.name, 100.0 * acc);
        assert!(s.flips <= 1, "{}: {} class changes", c.name, s.flips);
        assert!(
            s.unknown <= 100,
            "{}: {} undecided blocks",
            c.name,
            s.unknown
        );
        let r = usize::from(c.truth == Truth::Music);
        correct[r] += s.correct(c.truth);
        decided[r] += s.speech + s.music;
    }
    for (r, name) in ["speech", "music"].iter().enumerate() {
        let acc = correct[r] as f64 / decided[r] as f64;
        assert!(acc >= 0.97, "{name}: {:.2} % correct", 100.0 * acc);
    }
}

/// The verdict does not depend on the input level: the speech and
/// music clips at peak levels −40 … 0 dBFS land on the same class
/// share within a few blocks.
#[test]
fn classifier_is_level_invariant() {
    for ch in [1usize, 2] {
        for (truth, make) in [
            (
                Truth::Speech,
                test_signals::speech as fn(f64, usize) -> Vec<f64>,
            ),
            (Truth::Music, test_signals::music),
        ] {
            let x = make(4.0, ch);
            let accs: Vec<f64> = [-40.0, -20.0, 0.0]
                .iter()
                .map(|&db| {
                    let clip = Clip {
                        name: String::new(),
                        channels: ch,
                        pcm: to_i16(&at_peak(&x, db)),
                        truth,
                    };
                    score(&clip).accuracy(truth)
                })
                .collect();
            for a in &accs {
                assert!(
                    (a - accs[2]).abs() < 0.03 && *a >= 0.9,
                    "{truth:?} {ch} ch: {accs:?}"
                );
            }
        }
    }
}

/// Digital silence with a faint noise tail never leaves `Unknown`.
#[test]
fn silence_stays_undecided() {
    let n = 48_000 * 3;
    let mut rng = test_signals::Noise::new(5);
    let x: Vec<f64> = (0..n)
        .map(|i| if i < n / 2 { 0.0 } else { 2e-4 * rng.next() })
        .collect();
    let mut an = SignalAnalyser::new(1);
    for frame in to_i16(&x).chunks(960) {
        let v = an.analyse(frame);
        assert_eq!(v.class, SignalClass::Unknown);
    }
}
