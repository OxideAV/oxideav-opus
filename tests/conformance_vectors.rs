//! Decoder conformance over a corpus built the way RFC 6716 §6
//! prescribes its own test vectors: bitstreams written by the Appendix A
//! reference listing's demo program (one mode-walk per SILK bandwidth,
//! per Hybrid bandwidth, and over every CELT bandwidth × frame size ×
//! channel count, plus bitrate sweeps with random frame sizes and FEC
//! toggles), each paired with that program's 48 kHz stereo decode.
//!
//! Two gates, both taken from §6:
//!
//! * the **final range** check — "the decoder's … final range coder
//!   state MUST match" the value the encoder recorded for every packet
//!   (the capture carries it per packet);
//! * the **quality measure** of §6.1 — the decode at every output rate
//!   (8 / 12 / 16 / 24 / 48 kHz) and both channel counts is compared
//!   with the 48 kHz stereo reference decode by the Appendix A.4
//!   comparison procedure (transcribed below from the listing embedded
//!   in the staged RFC text); a vector passes when the quality figure
//!   is non-negative.
//!
//! Capture format (the demo program's own): per packet a big-endian u32
//! payload length, a big-endian u32 final range, then the payload.
//! `<name>.dec` is raw s16le interleaved stereo at 48 kHz.
//!
//! The reference decodes are not part of the published package; when a
//! `.dec` file is absent the quality gate is skipped for that vector
//! and the final-range gate still runs.

use oxideav_opus::OpusDecoder;

#[path = "support/quality_measure.rs"]
mod quality_measure;
use quality_measure::{analyse_reference, quality};
use std::path::PathBuf;

const VECTORS: [&str; 12] = [
    "cv01-celt-modes",
    "cv02-celt-hq",
    "cv03-silk-nb-modes",
    "cv04-silk-mb-modes",
    "cv05-silk-wb-modes",
    "cv06-hybrid-swb-modes",
    "cv07-hybrid-fb-modes",
    "cv08-voip-sweep",
    "cv09-audio-sweep",
    "cv10-voip-mono-fec-dtx",
    "cv11-audio-cbr-lowrate",
    "cv12-lowdelay-cvbr",
];

const RATES: [u32; 5] = [48_000, 24_000, 16_000, 12_000, 8_000];

fn fixture(name: &str, ext: &str) -> Option<Vec<u8>> {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("tests/fixtures/conformance");
    p.push(format!("{name}.{ext}"));
    std::fs::read(p).ok()
}

/// One captured packet: payload and the encoder's final range.
struct Captured {
    final_range: u32,
    payload: Vec<u8>,
}

fn parse_capture(raw: &[u8]) -> Vec<Captured> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= raw.len() {
        let len = u32::from_be_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
        let final_range = u32::from_be_bytes(raw[off + 4..off + 8].try_into().unwrap());
        off += 8;
        assert!(off + len <= raw.len(), "truncated capture");
        out.push(Captured {
            final_range,
            payload: raw[off..off + len].to_vec(),
        });
        off += len;
    }
    out
}

fn pcm_from_bytes(raw: &[u8]) -> Vec<i16> {
    raw.as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// Decode a capture at `rate` onto `channels` output channels,
/// checking the final range of every packet when `check_range`.
fn decode_capture(packets: &[Captured], rate: u32, channels: u8, name: &str) -> Vec<i16> {
    let mut dec = OpusDecoder::with_output_rate(rate).expect("supported rate");
    let mut pcm = Vec::new();
    for (i, p) in packets.iter().enumerate() {
        let audio = dec
            .decode_packet(&p.payload)
            .unwrap_or_else(|e| panic!("{name}: packet {i} failed to decode: {e:?}"));
        if p.final_range != 0 {
            assert_eq!(
                dec.final_range(),
                p.final_range,
                "{name}: final range mismatch at packet {i} (toc {:#04x}, {} bytes)",
                p.payload[0],
                p.payload.len()
            );
        }
        pcm.extend_from_slice(&audio.into_channels(channels).pcm);
    }
    pcm
}

#[test]
fn quality_measure_is_100_on_identical_signals_and_fails_on_noise() {
    // A deterministic stereo signal against itself scores exactly 100;
    // against an unrelated one it fails.
    let mut seed = 0x1234_5678u32;
    let mut next = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as i16
    };
    let a: Vec<i16> = (0..2 * 9600).map(|_| next() / 4).collect();
    let tone: Vec<i16> = (0..2 * 9600)
        .map(|i| (8000.0 * ((i / 2) as f64 * 0.05).sin()) as i16)
        .collect();
    for nch in [1usize, 2] {
        let r = analyse_reference(&a, nch);
        let same: Vec<i16> = if nch == 2 {
            a.clone()
        } else {
            a.as_chunks::<2>()
                .0
                .iter()
                .map(|p| ((i32::from(p[0]) + i32::from(p[1])) / 2) as i16)
                .collect()
        };
        let q = quality(&r, &same, 48_000).unwrap();
        assert!(q > 99.9, "identical signals must score ~100, got {q}");
        let other: Vec<i16> = if nch == 2 {
            tone.clone()
        } else {
            tone.iter().step_by(2).copied().collect()
        };
        let q = quality(&r, &other, 48_000).unwrap();
        assert!(q < 0.0, "unrelated signals must fail, got {q}");
    }
}

/// The final-range gate: every packet of every vector, at 48 kHz.
#[test]
fn final_range_matches_on_every_packet() {
    let mut checked = 0usize;
    for name in VECTORS {
        let Some(raw) = fixture(name, "bit") else {
            eprintln!("skip {name}: capture not present");
            continue;
        };
        let packets = parse_capture(&raw);
        assert!(!packets.is_empty(), "{name}: empty capture");
        decode_capture(&packets, 48_000, 2, name);
        checked += packets.iter().filter(|p| p.final_range != 0).count();
    }
    eprintln!("final range verified on {checked} packets");
}

/// The same gate over the crate's older reference-encoder captures
/// (DTX run, configuration-switch seams, loss patterns): every packet
/// that carries a recorded range must reproduce it. A zero-length
/// record is a lost packet and is concealed.
#[test]
fn final_range_matches_on_the_legacy_captures() {
    const CAPTURES: [&str; 10] = [
        "dtx-refenc-voice-silence",
        "switch-celt-to-silkwb",
        "switch-hybrid-to-celt",
        "switch-hybrid-to-silkwb",
        "switch-silknb-to-silkwb",
        "switch-silkwb-to-celt",
        "switch-silkwb-to-silknb",
        "loss-celt",
        "loss-hybrid",
        "loss-silkwb",
    ];
    let mut checked = 0usize;
    for name in CAPTURES {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push(format!("tests/fixtures/{name}.bits"));
        let raw = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let packets = parse_capture(&raw);
        assert!(!packets.is_empty(), "{name}: empty capture");
        let mut dec = OpusDecoder::new();
        for (i, p) in packets.iter().enumerate() {
            if p.payload.is_empty() {
                dec.conceal_loss();
                assert_eq!(dec.final_range(), 0, "{name}: concealment reports zero");
                continue;
            }
            dec.decode_packet(&p.payload)
                .unwrap_or_else(|e| panic!("{name}: packet {i}: {e:?}"));
            if p.final_range != 0 {
                assert_eq!(
                    dec.final_range(),
                    p.final_range,
                    "{name}: final range mismatch at packet {i}"
                );
                checked += 1;
            }
        }
    }
    eprintln!("final range verified on {checked} legacy-capture packets");
    assert!(checked > 100);
}

/// 48 kHz stereo decode with the reference decoder's hard saturation
/// (no soft clipping), for waveform comparison against its output.
fn decode_hard_clipped(packets: &[Captured]) -> Vec<i16> {
    let mut dec = OpusDecoder::new();
    dec.set_soft_clip(false);
    let mut pcm = Vec::new();
    for p in packets {
        let audio = dec.decode_packet(&p.payload).expect("decodes");
        pcm.extend_from_slice(&audio.into_channels(2).pcm);
    }
    pcm
}

fn snr_db(reference: &[i16], got: &[i16]) -> f64 {
    assert_eq!(reference.len(), got.len(), "length");
    let (mut sig, mut noise) = (0.0f64, 0.0f64);
    for (r, g) in reference.iter().zip(got) {
        let d = f64::from(*r) - f64::from(*g);
        sig += f64::from(*r) * f64::from(*r);
        noise += d * d;
    }
    if noise == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (sig / noise).log10()
    }
}

/// Waveform agreement with the reference decodes, which come from the
/// Appendix A listing with the RFC 8251 updates applied. SILK-only
/// vectors are bit-exact; the rest sit at the float noise floor
/// (88 dB and up). Two RFC 8251 changes show here:
///
/// * §9 (hybrid folding): the Hybrid vectors `cv06` / `cv07` agree to
///   about 105 dB; decoded without the update they drop to 31 / 43 dB.
/// * §3 (SILK stereo state reset on a mode switch):
///   `rfc8251-stereo-switch.bits` (stereo SILK → CELT → SILK → Hybrid →
///   CELT → Hybrid, every switch carrying §4.5.1 redundancy) agrees to
///   about 95 dB; without the reset the decode is 30 dB away, the
///   difference sitting in the first SILK / Hybrid frame after CELT.
#[test]
fn waveform_matches_the_rfc8251_reference() {
    // The decode follows the listing's float build bit for bit; these
    // `.dec` files come from a build of the listing whose float
    // rounding differs in a few dozen isolated samples of the CELT
    // vectors (the canonical x86-64 build's decodes match ours
    // exactly), hence the floor for those.
    const EXACT: [&str; 7] = [
        "cv03-silk-nb-modes",
        "cv04-silk-mb-modes",
        "cv05-silk-wb-modes",
        "cv06-hybrid-swb-modes",
        "cv08-voip-sweep",
        "cv10-voip-mono-fec-dtx",
        "cv11-audio-cbr-lowrate",
    ];
    for name in VECTORS {
        let (Some(raw), Some(dec)) = (fixture(name, "bit"), fixture(name, "dec")) else {
            eprintln!("skip {name}: capture or reference decode not present");
            continue;
        };
        let reference = pcm_from_bytes(&dec);
        let pcm = decode_hard_clipped(&parse_capture(&raw));
        let snr = snr_db(&reference, &pcm);
        eprintln!("{name}: {snr:.1} dB");
        if EXACT.contains(&name) {
            assert!(pcm == reference, "{name}: decode not bit-exact");
        } else {
            assert!(snr >= 100.0, "{name}: {snr:.1} dB against the reference");
        }
    }

    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let raw = std::fs::read(dir.join("rfc8251-stereo-switch.bits")).unwrap();
    let reference =
        pcm_from_bytes(&std::fs::read(dir.join("rfc8251-stereo-switch.expected48.pcm")).unwrap());
    let pcm = decode_hard_clipped(&parse_capture(&raw));
    let snr = snr_db(&reference, &pcm);
    eprintln!("rfc8251-stereo-switch: {snr:.1} dB");
    assert!(
        pcm == reference,
        "stereo switch: {snr:.1} dB against the reference"
    );
}

/// The §6.1 matrix: every vector × output rate × channel count.
///
/// Debug builds (the default `cargo test`) run the 48 kHz stereo
/// column and one reduced-rate mono cell per vector to keep the suite
/// quick; release builds (or `OPUS_CONFORMANCE_FULL=1`) run the full
/// matrix.
#[test]
fn quality_measure_passes_at_every_rate_and_channel_count() {
    let full = !cfg!(debug_assertions) || std::env::var_os("OPUS_CONFORMANCE_FULL").is_some();
    let mut failures = Vec::new();
    let mut table = String::new();
    for (vi, name) in VECTORS.iter().enumerate() {
        let (Some(raw), Some(dec)) = (fixture(name, "bit"), fixture(name, "dec")) else {
            eprintln!("skip {name}: capture or reference decode not present");
            continue;
        };
        let packets = parse_capture(&raw);
        let reference = pcm_from_bytes(&dec);
        let mut row = format!("| `{name}` |");
        for channels in [2u8, 1] {
            let analysis = analyse_reference(&reference, channels as usize);
            for (ri, &rate) in RATES.iter().enumerate() {
                let quick_pick = if channels == 2 {
                    ri == 0
                } else {
                    ri == 1 + (vi % 4)
                };
                if !full && !quick_pick {
                    continue;
                }
                let pcm = decode_capture(&packets, rate, channels, name);
                match quality(&analysis, &pcm, rate) {
                    Ok(q) => {
                        row.push_str(&format!(" {q:.1} |"));
                        if q < 0.0 {
                            failures.push(format!("{name} {rate} Hz {channels} ch: Q = {q:.1}"));
                        }
                    }
                    Err(e) => failures.push(format!("{name} {rate} Hz {channels} ch: {e}")),
                }
            }
        }
        table.push_str(&row);
        table.push('\n');
    }
    eprintln!("{table}");
    assert!(
        failures.is_empty(),
        "conformance failures:\n{}",
        failures.join("\n")
    );
}

/// Diagnostic aid (no assertions): with `OPUS_CONFORMANCE_TRACE=<name>`
/// prints the per-packet agreement of the 48 kHz stereo decode with the
/// reference decode, and with `OPUS_CONFORMANCE_DUMP=<dir>` also writes
/// the decode there as `<name>.<rate>.<channels>.sw` for every rate and
/// channel count.
#[test]
fn trace_one_vector() {
    let Some(name) = std::env::var_os("OPUS_CONFORMANCE_TRACE") else {
        return;
    };
    let name = name.to_string_lossy().into_owned();
    let (Some(raw), Some(dec)) = (fixture(&name, "bit"), fixture(&name, "dec")) else {
        eprintln!("trace: {name} not present");
        return;
    };
    let packets = parse_capture(&raw);
    let reference = pcm_from_bytes(&dec);
    let mut decoder = OpusDecoder::new();
    let mut pos = 0usize;
    for (i, p) in packets.iter().enumerate() {
        let audio = decoder.decode_packet(&p.payload).unwrap().into_channels(2);
        let n = audio.pcm.len();
        let seg = &reference[pos.min(reference.len())..(pos + n).min(reference.len())];
        let (mut sig, mut noise) = (0.0f64, 0.0f64);
        for (a, b) in audio.pcm.iter().zip(seg) {
            let d = f64::from(*a) - f64::from(*b);
            sig += f64::from(*b) * f64::from(*b);
            noise += d * d;
        }
        let snr = if noise == 0.0 {
            f64::INFINITY
        } else {
            10.0 * (sig.max(1.0) / noise).log10()
        };
        let toc = p.payload.first().copied().unwrap_or(0);
        eprintln!(
            "pkt {i:4} t={:7.3}s cfg {:2} {} code {} len {:4} snr {snr:6.1} dB rms_ref {:7.1}",
            pos as f64 / 96_000.0,
            toc >> 3,
            if toc & 4 != 0 { "st" } else { "mo" },
            toc & 3,
            p.payload.len(),
            (sig / seg.len().max(1) as f64).sqrt(),
        );
        pos += n;
    }
    if let Some(dir) = std::env::var_os("OPUS_CONFORMANCE_DUMP") {
        for channels in [1u8, 2] {
            for rate in RATES {
                let pcm = decode_capture(&packets, rate, channels, &name);
                let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                let mut path = PathBuf::from(&dir);
                path.push(format!("{name}.{rate}.{channels}.sw"));
                std::fs::write(path, bytes).unwrap();
            }
        }
    }
}
