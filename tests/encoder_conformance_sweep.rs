//! Property-style conformance sweep of the unified encoder.
//!
//! Drives [`OpusEncoder`] across the RFC 6716 §2.1 knob matrix (mode,
//! bandwidth, packet duration 2.5–60 ms, mono / stereo, CBR / VBR /
//! constrained VBR, FEC, DTX, complexity 0–10, 6–510 kb/s, the three
//! application profiles, transitions between them) on assorted inputs
//! — speech-like tones, noise, digital silence, DC, full-scale square
//! waves, and float input carrying NaN / ±inf / huge values — and
//! holds every packet to:
//!
//! * §3.1 / §3.2 R1–R7: it parses with the crate's own
//!   [`OpusPacket::parse`]; every frame is at most 1275 bytes (R2);
//!   the TOC is a Table 2 row whose mode / bandwidth combination is one
//!   the mode can code (SILK-only NB/MB/WB, Hybrid SWB/FB at 10/20 ms,
//!   CELT-only never MB; 2.5 / 5 ms only in CELT-only); the TOC's
//!   channel flag matches the encoder's coded channels (§2.1.2: mono
//!   packets for stereo input below 11 kb/s, stereo ones from 12
//!   kb/s); the packet's total duration is the requested one (and at
//!   most 120 ms, R5);
//! * the forced mode / bandwidth knobs are honoured where §2.1 allows;
//! * hard CBR packets are exactly the requested size (§2.1.8), except
//!   §2.1.9 DTX packets;
//! * the packet decodes with the crate's decoder to exactly one
//!   packet's worth of samples, no decode error, and the decoder's §6
//!   final range equals the encoder's.

use oxideav_opus::toc::{Bandwidth, ChannelMapping, Mode};
use oxideav_opus::{Application, FrameDecodeStatus, OpusDecoder, OpusEncoder, OpusPacket};

macro_rules! ensure {
    ($c:expr, $($fmt:tt)+) => {
        if !$c {
            return Err(format!($($fmt)+));
        }
    };
}

macro_rules! ensure_eq {
    ($a:expr, $b:expr, $($fmt:tt)+) => {{
        let (a, b) = (&$a, &$b);
        if a != b {
            return Err(format!("{} (left {:?}, right {:?})", format!($($fmt)+), a, b));
        }
    }};
}

const DURATIONS: [u16; 6] = [25, 50, 100, 200, 400, 600];
const BITRATES: [u32; 9] = [
    6_000, 9_000, 12_000, 16_000, 24_000, 40_000, 64_000, 128_000, 510_000,
];

/// Tiny deterministic PRNG (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0
    }
}

#[derive(Debug, Clone, Copy)]
enum Signal {
    Tones,
    Noise,
    Silence,
    Dc,
    FullScaleSquare,
    /// Float-only: NaN / ±inf / out-of-range values sprinkled in.
    Hostile,
}

const SIGNALS: [Signal; 6] = [
    Signal::Tones,
    Signal::Noise,
    Signal::Silence,
    Signal::Dc,
    Signal::FullScaleSquare,
    Signal::Hostile,
];

fn signal_pcm(signal: Signal, rng: &mut Rng, t0: usize, n: usize, channels: usize) -> Vec<f32> {
    (0..n * channels)
        .map(|i| {
            let t = (t0 + i / channels) as f32 / 48_000.0;
            let c = (i % channels) as f32;
            match signal {
                Signal::Tones => {
                    0.3 * (std::f32::consts::TAU * (220.0 + 50.0 * c) * t).sin()
                        + 0.1 * (std::f32::consts::TAU * 3_100.0 * t).sin()
                        + 0.05 * (std::f32::consts::TAU * 11_000.0 * t).sin()
                }
                Signal::Noise => 0.5 * rng.unit(),
                Signal::Silence => 0.0,
                Signal::Dc => 0.7 - 1.4 * c,
                Signal::FullScaleSquare => {
                    if (t * 997.0).fract() < 0.5 {
                        1.0
                    } else {
                        -1.0
                    }
                }
                Signal::Hostile => match rng.below(12) {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    2 => f32::NEG_INFINITY,
                    3 => 1.0e30,
                    4 => -7.5,
                    5 => f32::MIN_POSITIVE / 4.0,
                    _ => rng.unit(),
                },
            }
        })
        .collect()
}

fn to_i16(v: &[f32]) -> Vec<i16> {
    v.iter()
        .map(|&x| {
            if x.is_nan() {
                0
            } else {
                (x * 32_767.0).clamp(-32_768.0, 32_767.0) as i16
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct Config {
    channels: usize,
    application: Application,
    bitrate: u32,
    tenths: u16,
    mode: Option<Mode>,
    bandwidth: Option<Bandwidth>,
    /// 0 = VBR, 1 = constrained VBR, 2 = hard CBR.
    rate_mode: u8,
    fec: bool,
    loss: u8,
    dtx: bool,
    complexity: u8,
    redundancy: bool,
    adaptive: bool,
    signal: Signal,
    float_input: bool,
}

impl Config {
    fn random(rng: &mut Rng) -> Self {
        let tenths = DURATIONS[rng.below(DURATIONS.len())];
        let mut mode = match rng.below(4) {
            0 => None,
            1 => Some(Mode::SilkOnly),
            2 => Some(Mode::Hybrid),
            _ => Some(Mode::CeltOnly),
        };
        if matches!(tenths, 25 | 50) && matches!(mode, Some(Mode::SilkOnly | Mode::Hybrid)) {
            mode = Some(Mode::CeltOnly);
        }
        let bandwidth = match rng.below(6) {
            0 => None,
            1 => Some(Bandwidth::Nb),
            2 => Some(Bandwidth::Mb),
            3 => Some(Bandwidth::Wb),
            4 => Some(Bandwidth::Swb),
            _ => Some(Bandwidth::Fb),
        };
        let signal = SIGNALS[rng.below(SIGNALS.len())];
        let fec = rng.below(3) == 0;
        Self {
            channels: 1 + rng.below(2),
            application: match rng.below(3) {
                0 => Application::Voip,
                1 => Application::Audio,
                _ => Application::RestrictedLowDelay,
            },
            bitrate: BITRATES[rng.below(BITRATES.len())],
            tenths,
            mode,
            bandwidth,
            rate_mode: rng.below(3) as u8,
            fec,
            loss: if fec { rng.below(40) as u8 } else { 0 },
            dtx: rng.below(3) == 0,
            complexity: rng.below(11) as u8,
            redundancy: rng.below(4) != 0,
            adaptive: rng.below(3) == 0,
            float_input: matches!(signal, Signal::Hostile) || rng.below(2) == 0,
            signal,
        }
    }

    fn apply(&self, enc: &mut OpusEncoder) {
        enc.set_bitrate(self.bitrate).unwrap();
        // Order matters: a CELT-only duration with a SILK-bearing
        // forced mode is refused (the mode knob is set first to `None`).
        enc.set_mode(None).unwrap();
        enc.set_frame_tenths_ms(self.tenths).unwrap();
        enc.set_mode(self.mode).unwrap();
        enc.set_bandwidth(self.bandwidth);
        enc.set_vbr(self.rate_mode != 2);
        enc.set_constrained_vbr(self.rate_mode == 1).unwrap();
        enc.set_fec(self.fec);
        enc.set_packet_loss_perc(self.loss);
        enc.set_dtx(self.dtx);
        enc.set_complexity(self.complexity);
        enc.set_transition_redundancy(self.redundancy);
        enc.set_signal_adaptive(self.adaptive);
    }
}

/// Table 2 / §2.1 constraints on one TOC.
fn check_toc_row(mode: Mode, bw: Bandwidth, tenths: u16, ctx: &str) -> Result<(), String> {
    match mode {
        Mode::SilkOnly => {
            ensure!(
                matches!(bw, Bandwidth::Nb | Bandwidth::Mb | Bandwidth::Wb),
                "{ctx}: SILK-only at {bw:?}"
            );
            ensure!(matches!(tenths, 100 | 200 | 400 | 600), "{ctx}");
        }
        Mode::Hybrid => {
            ensure!(
                matches!(bw, Bandwidth::Swb | Bandwidth::Fb),
                "{ctx}: Hybrid at {bw:?}"
            );
            ensure!(matches!(tenths, 100 | 200), "{ctx}: Hybrid {tenths}");
        }
        Mode::CeltOnly => {
            ensure!(bw != Bandwidth::Mb, "{ctx}: CELT-only MB");
            ensure!(matches!(tenths, 25 | 50 | 100 | 200), "{ctx}");
        }
    }
    Ok(())
}

struct Stream {
    enc: OpusEncoder,
    dec: OpusDecoder,
    rng: Rng,
    t: usize,
}

impl Stream {
    fn new(cfg: &Config, seed: u64) -> Self {
        let mut enc = OpusEncoder::new(cfg.channels, cfg.application, cfg.bitrate).unwrap();
        cfg.apply(&mut enc);
        Self {
            enc,
            dec: OpusDecoder::new(),
            rng: Rng(seed | 1),
            t: 0,
        }
    }

    /// Encode and verify one packet under `cfg` (already applied).
    /// `settled` = the configuration has had time to take effect (the
    /// §4.5 one-packet transition latency), so the forced knobs must
    /// show in the TOC.
    fn step(&mut self, cfg: &Config, settled: bool, ctx: &str) -> Result<(), String> {
        let spf = self.enc.frame_samples();
        ensure_eq!(spf, usize::from(cfg.tenths) * 48 / 10, "{ctx}");
        let pcm = signal_pcm(cfg.signal, &mut self.rng, self.t, spf, cfg.channels);
        self.t += spf;
        let packet = if cfg.float_input {
            self.enc.encode_frame_f32(&pcm)
        } else {
            self.enc.encode_frame(&to_i16(&pcm))
        }
        .map_err(|e| format!("{ctx}: encode failed: {e:?}"))?;

        // §3.2 R1–R7.
        let parsed =
            OpusPacket::parse(&packet).map_err(|e| format!("{ctx}: parse failed: {e:?}"))?;
        let toc = parsed.toc;
        let ctx = &format!(
            "{ctx} toc={:?}/{:?}/{}",
            toc.mode, toc.bandwidth, toc.frame_size_tenths_ms
        );
        for f in parsed.frames() {
            ensure!(f.len() <= 1275, "{ctx}: frame of {} bytes (R2)", f.len());
        }
        let dur = usize::from(toc.frame_size_tenths_ms) * parsed.frame_count();
        ensure_eq!(dur, usize::from(cfg.tenths), "{ctx}: packet duration");
        ensure!(dur <= 1200, "{ctx}: R5");
        check_toc_row(toc.mode, toc.bandwidth, toc.frame_size_tenths_ms, ctx)?;
        // §2.1.2: stereo input travels as mono packets below 11 kb/s
        // and as stereo ones from 12 kb/s (either in between, by
        // hysteresis); mono input is always mono.
        let stereo = toc.channels == ChannelMapping::Stereo;
        ensure_eq!(
            1 + usize::from(stereo),
            self.enc.coded_channels(),
            "{ctx}: coded channels"
        );
        ensure!(
            !stereo || cfg.channels == 2,
            "{ctx}: stereo TOC, mono input"
        );
        if settled && cfg.channels == 2 {
            if cfg.bitrate >= 12_000 {
                ensure!(stereo, "{ctx}: mono packets at {} b/s", cfg.bitrate);
            } else if cfg.bitrate < 11_000 {
                ensure!(!stereo, "{ctx}: stereo packets at {} b/s", cfg.bitrate);
            }
        }
        let dtx = parsed.frames().iter().all(|f| f.is_empty());
        if std::env::var("SWEEP_TRACE").is_ok_and(|w| ctx.starts_with(&w)) {
            let lens: Vec<usize> = parsed.frames().iter().map(|f| f.len()).collect();
            eprintln!("TRACE len={} frames={lens:?} {ctx}", packet.len());
        }

        if settled {
            if let Some(m) = cfg.mode {
                ensure_eq!(toc.mode, m, "{ctx}: forced mode not honoured");
            }
            if cfg.application == Application::RestrictedLowDelay && cfg.mode.is_none() {
                ensure_eq!(toc.mode, Mode::CeltOnly, "{ctx}: restricted low delay");
            }
            if let Some(bw) = cfg.bandwidth {
                let expect = match toc.mode {
                    Mode::SilkOnly => match bw {
                        Bandwidth::Nb | Bandwidth::Mb => bw,
                        _ => Bandwidth::Wb,
                    },
                    Mode::Hybrid => match bw {
                        Bandwidth::Fb => Bandwidth::Fb,
                        _ => Bandwidth::Swb,
                    },
                    Mode::CeltOnly => match bw {
                        Bandwidth::Mb => Bandwidth::Wb,
                        _ => bw,
                    },
                };
                // Hard CBR may narrow SILK below the knob when the
                // fixed size cannot hold the forced bandwidth's
                // smallest frame (a 7-byte 10 ms stereo packet).
                let narrowed = cfg.rate_mode == 2
                    && toc.mode == Mode::SilkOnly
                    && cfg.channels == 2
                    && cfg.tenths == 100
                    && cfg.bitrate * u32::from(cfg.tenths) / 80_000 <= 7
                    && toc.bandwidth == Bandwidth::Nb;
                if !narrowed {
                    ensure_eq!(toc.bandwidth, expect, "{ctx}: forced bandwidth");
                }
            }
            if cfg.rate_mode == 2 && !dtx {
                let target = (cfg.bitrate as usize * usize::from(cfg.tenths) / 80_000).max(3);
                ensure_eq!(packet.len(), target, "{ctx}: hard CBR size");
            }
        }

        let out = self
            .dec
            .decode_packet(&packet)
            .map_err(|e| format!("{ctx}: decode failed: {e:?}"))?;
        ensure_eq!(out.samples_per_channel(), spf, "{ctx}: decoded samples");
        for o in &out.frame_outcomes {
            ensure!(
                !matches!(
                    o.status,
                    FrameDecodeStatus::SilkDecodeError | FrameDecodeStatus::CeltDecodeError
                ),
                "{ctx}: {:?}",
                o.status
            );
        }
        ensure_eq!(
            self.dec.final_range(),
            self.enc.final_range(),
            "{ctx}: final range"
        );
        Ok(())
    }
}

/// `SWEEP_SCALE=n` multiplies the random case counts (deeper local
/// runs); `SWEEP_SEED=n` re-seeds them.
fn scale() -> usize {
    std::env::var("SWEEP_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

fn seed_salt() -> u64 {
    std::env::var("SWEEP_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Fail with every collected violation (one per offending stream).
fn report(fails: &[String]) {
    for f in fails.iter().take(25) {
        eprintln!("{f}\n");
    }
    assert!(fails.is_empty(), "{} non-conformant stream(s)", fails.len());
}

/// Random single-configuration streams: every knob combination is
/// drawn from the matrix; a few packets each.
#[test]
fn random_configurations_emit_conformant_packets() {
    let mut rng = Rng(0x005e_ed0f_0905 ^ seed_salt());
    let mut fails = Vec::new();
    for case in 0..260 * scale() {
        let cfg = Config::random(&mut rng);
        let mut s = Stream::new(&cfg, rng.next());
        for p in 0..5 {
            if let Err(e) = s.step(&cfg, p >= 1, &format!("case {case} packet {p} {cfg:?}")) {
                fails.push(e);
                break;
            }
        }
    }
    report(&fails);
}

#[test]
fn random_knob_walks_stay_conformant() {
    let mut rng = Rng(0x7a11_c0de ^ seed_salt());
    let mut fails = Vec::new();
    for walk in 0..40 * scale() {
        let mut cfg = Config::random(&mut rng);
        let mut s = Stream::new(&cfg, rng.next());
        let mut since = 0;
        for p in 0..14 {
            if p > 0 && rng.below(3) == 0 {
                let mut next = Config::random(&mut rng);
                next.channels = cfg.channels;
                next.application = cfg.application;
                next.adaptive = cfg.adaptive;
                next.apply(&mut s.enc);
                since = 0;
                cfg = next;
            }
            if let Err(e) = s.step(&cfg, since >= 2, &format!("walk {walk} packet {p} {cfg:?}")) {
                fails.push(e);
                break;
            }
            since += 1;
        }
    }
    report(&fails);
}

#[test]
fn full_forced_matrix_cbr() {
    let mut seed = 1u64;
    let mut fails = Vec::new();
    for channels in 1..=2 {
        for mode in [Mode::SilkOnly, Mode::Hybrid, Mode::CeltOnly] {
            for bw in [
                Bandwidth::Nb,
                Bandwidth::Mb,
                Bandwidth::Wb,
                Bandwidth::Swb,
                Bandwidth::Fb,
            ] {
                for tenths in DURATIONS {
                    if matches!(tenths, 25 | 50) && mode != Mode::CeltOnly {
                        continue;
                    }
                    for bitrate in [6_000, 510_000] {
                        seed += 1;
                        let cfg = Config {
                            channels,
                            application: Application::Audio,
                            bitrate,
                            tenths,
                            mode: Some(mode),
                            bandwidth: Some(bw),
                            rate_mode: 2,
                            fec: mode != Mode::CeltOnly,
                            loss: 10,
                            dtx: false,
                            complexity: (seed % 11) as u8,
                            redundancy: true,
                            adaptive: false,
                            signal: Signal::Tones,
                            float_input: false,
                        };
                        let mut s = Stream::new(&cfg, seed);
                        for p in 0..3 {
                            if let Err(e) = s.step(&cfg, true, &format!("packet {p} {cfg:?}")) {
                                fails.push(e);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    report(&fails);
}

/// Forced SILK-only / Hybrid under hard CBR at the smallest budgets
/// (6–16 kb/s: 7–40 bytes a packet) sends real frames, not the
/// last-resort zero-length frame the decoder conceals (§2.1.8 CBR,
/// §4.2 SILK frame floor). Before the floor encoding learnt to
/// economise on its side information (rate-weighted §4.2.7.5 NLSF,
/// one gain a frame, the cheapest §4.2.7.3 frame type and §4.2.7.1
/// weights) and the Hybrid layer to give up its CELT tail under a hard
/// ceiling, 596 of these 1920 frames (31%) were concealed — every 10 ms
/// mono SILK packet at 6 kb/s and every 10 ms Hybrid packet up to 16 kb/s;
/// now 14 (0.7%), all in the corner below.
///
/// The one corner left is a 10 ms stereo Hybrid packet at 6 kb/s
/// (7 bytes, 48 payload bits): its WB SILK layer needs 48–51 bits at
/// its cheapest (4 header bits, ~9.3 bits of §4.2.7.1 weights, the
/// §4.2.7.2 mid-only flag, frame type, gain, NLSF, seed, rate level
/// and ten empty shell blocks), so loud content does not fit, and
/// Hybrid has no narrower SILK bandwidth to fall back to. A 10 ms
/// stereo SILK packet of 7 bytes narrows to NB.
#[test]
fn hard_cbr_tiny_budgets_send_real_frames() {
    let mut concealed_total = 0usize;
    let mut frames_total = 0usize;
    let mut fails = Vec::new();
    for channels in 1..=2usize {
        for mode in [Mode::SilkOnly, Mode::Hybrid] {
            let durations: &[u16] = if mode == Mode::Hybrid {
                &[100, 200]
            } else {
                &[100, 200, 400, 600]
            };
            let bandwidths: &[Bandwidth] = if mode == Mode::Hybrid {
                &[Bandwidth::Swb, Bandwidth::Fb]
            } else {
                &[Bandwidth::Nb, Bandwidth::Mb, Bandwidth::Wb]
            };
            for &bw in bandwidths {
                for &tenths in durations {
                    for bitrate in [6_000u32, 8_000, 12_000, 16_000] {
                        for signal in [Signal::Tones, Signal::Noise, Signal::FullScaleSquare] {
                            let cfg = Config {
                                channels,
                                application: Application::Audio,
                                bitrate,
                                tenths,
                                mode: Some(mode),
                                bandwidth: Some(bw),
                                rate_mode: 2,
                                fec: false,
                                loss: 0,
                                dtx: false,
                                complexity: 10,
                                redundancy: false,
                                adaptive: false,
                                signal,
                                float_input: false,
                            };
                            let mut s = Stream::new(&cfg, u64::from(bitrate) ^ u64::from(tenths));
                            let mut concealed = 0usize;
                            let mut frames = 0usize;
                            for p in 0..6 {
                                let spf = s.enc.frame_samples();
                                let pcm = signal_pcm(signal, &mut s.rng, s.t, spf, channels);
                                s.t += spf;
                                let packet = s.enc.encode_frame(&to_i16(&pcm)).unwrap();
                                let parsed = OpusPacket::parse(&packet).unwrap();
                                assert_eq!(
                                    packet.len(),
                                    (bitrate as usize * usize::from(tenths) / 80_000).max(3)
                                );
                                s.dec.decode_packet(&packet).unwrap();
                                assert_eq!(s.dec.final_range(), s.enc.final_range());
                                if p == 0 {
                                    continue;
                                }
                                frames += parsed.frame_count();
                                concealed +=
                                    parsed.frames().iter().filter(|f| f.is_empty()).count();
                            }
                            concealed_total += concealed;
                            frames_total += frames;
                            let stereo_10ms_7_bytes =
                                channels == 2 && tenths == 100 && bitrate == 6_000;
                            let allowed = match (mode, stereo_10ms_7_bytes) {
                                (_, false) => 0,
                                (Mode::SilkOnly, true) => 0,
                                (_, true) => frames,
                            };
                            if concealed > allowed {
                                fails.push(format!(
                                    "{channels} ch {mode:?} {bw:?} {tenths} {bitrate} b/s {signal:?}: \
                                     {concealed} of {frames} frames concealed"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    eprintln!("concealed {concealed_total} of {frames_total} frames");
    assert!(
        concealed_total * 50 <= frames_total,
        "concealed {concealed_total} of {frames_total}"
    );
    report(&fails);
}

/// RFC 7845 §4.2 / §7: the registry adapter declares a 120-sample
/// pre-skip for every configuration, so every operating mode must put
/// the source on that one timeline — the decoded output, shifted back
/// by 120 samples, lines up with the input (correlation peak within
/// 0.6 samples of 120, every mode, both channel counts).
#[test]
fn every_mode_decodes_on_the_120_sample_timeline() {
    const PRE_SKIP: usize = 120;
    let cases: [(Mode, Bandwidth, u32); 5] = [
        (Mode::SilkOnly, Bandwidth::Nb, 40_000),
        (Mode::SilkOnly, Bandwidth::Mb, 40_000),
        (Mode::SilkOnly, Bandwidth::Wb, 48_000),
        (Mode::Hybrid, Bandwidth::Fb, 64_000),
        (Mode::CeltOnly, Bandwidth::Fb, 96_000),
    ];
    for channels in 1..=2 {
        for (mode, bw, rate) in cases {
            let mut enc = OpusEncoder::new(channels, Application::Audio, rate).unwrap();
            enc.set_mode(Some(mode)).unwrap();
            enc.set_bandwidth(Some(bw));
            let mut dec = OpusDecoder::new();
            let spf = enc.frame_samples();
            let packets = 25;
            // Band-limited content every bandwidth carries in full.
            let x: Vec<f64> = (0..spf * packets)
                .map(|i| {
                    let t = i as f64 / 48_000.0;
                    0.25 * (std::f64::consts::TAU * 330.0 * t).sin()
                        + 0.15 * (std::f64::consts::TAU * 1_270.0 * t).sin()
                        + 0.1 * (std::f64::consts::TAU * 2_710.0 * t).sin()
                })
                .collect();
            let mut out = Vec::new();
            for k in 0..packets {
                let pcm: Vec<i16> = x[k * spf..(k + 1) * spf]
                    .iter()
                    .flat_map(|&v| std::iter::repeat_n((v * 32_767.0) as i16, channels))
                    .collect();
                let packet = enc.encode_frame(&pcm).unwrap();
                let audio = dec.decode_packet(&packet).unwrap();
                out.extend(
                    audio
                        .pcm
                        .iter()
                        .step_by(channels)
                        .map(|&v| f64::from(v) / 32_767.0),
                );
            }
            // Skip the start-up, correlate over the steady state.
            let (from, to) = (4_800, x.len() - 200);
            let corr = |lag: usize| -> f64 { (from..to).map(|i| x[i] * out[i + lag]).sum::<f64>() };
            let best = (PRE_SKIP - 40..=PRE_SKIP + 40)
                .max_by(|&a, &b| corr(a).total_cmp(&corr(b)))
                .unwrap();
            // Sub-sample peak (parabolic fit). The SILK chains'
            // decimators equalise the §4.2.9 resampler's frequency-
            // dependent delay (to 0.1 sample); what is left is the
            // SILK coding's own phase error on this tone set
            // (measured 0.1 NB, 0.2 MB, 0.4 WB / Hybrid; the
            // whole-sample linear-phase decimators missed by up to
            // 1.5).
            let (a, b, c) = (corr(best - 1), corr(best), corr(best + 1));
            let delay = best as f64 + 0.5 * (a - c) / (a - 2.0 * b + c);
            assert!(
                (delay - PRE_SKIP as f64).abs() <= 0.6,
                "{channels} ch {mode:?} {bw:?}: delay {delay:.2} samples"
            );
        }
    }
}
