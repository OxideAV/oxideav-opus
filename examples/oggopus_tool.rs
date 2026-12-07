//! Measurement tool behind the README's black-box matrix: moves audio
//! between raw PCM files and Ogg Opus files (RFC 7845) through this
//! crate's decoder and registry encoder, and compares two decodes.
//!
//! ```text
//! oggopus_tool decode  <in.opus> <out.s16> [--rate HZ] [--ranges FILE]
//!                      [--loss PERCENT[:SEED]] [--fec]
//! oggopus_tool encode  <in.pcm> <out.opus> --rate HZ --channels N
//!                      [--bitrate BPS] [--format s16|f32] [-o key=value]...
//! oggopus_tool compare <reference.s16> <test.s16> --channels N [--rate HZ]
//! oggopus_tool gen     <speech|music|transients|noise|quiet> <out.s16>
//!                      --channels N [--seconds S]
//! oggopus_tool measure <source.s16> <decoded.s16> --channels N
//! oggopus_tool info    <in.opus>
//! ```
//!
//! `gen` writes one of the synthetic 48 kHz test signals, `measure`
//! grades a 48 kHz decode against its source with the objective
//! measures of `tests/support/quality_metrics.rs` (their definitions
//! and limits are documented there), `info` prints the audio payload
//! size and bitrate of an Ogg Opus file whoever wrote it.
//!
//! The Ogg reader applies the RFC 7845 size limits while it reassembles
//! packets: a comment header over 120 MB (§5.2) fails the read, and an
//! audio data packet over 61,440 octets per Opus stream (§6) is not
//! buffered past that point but replaced by a zero-octet packet, which
//! `decode` conceals like any malformed packet (counted as
//! `oversized=`).
//!
//! The Ogg page layer here is deliberately minimal and lives only in
//! this example: the crate itself has no container. Page checksum
//! parameters (a 32-bit CRC, generator 0x04C11DB7, zero initial value,
//! no reflection, computed with the checksum field zeroed, stored
//! little-endian) were established by fitting the generic CRC-32
//! parameter space to pages written by a black-box muxer.

use std::fmt::Write as _;
use std::process::ExitCode;

use oxideav_core::{AudioFrame, CodecId, CodecOptions, CodecParameters, Frame, SampleFormat};
use oxideav_opus::decoder::OpusDecoder;
use oxideav_opus::frames::OpusPacket;
use oxideav_opus::framing_self_delim::parse_self_delimited;
use oxideav_opus::multistream::{
    MultistreamDecoder, ogg_audio_packet_limit, split_multistream_packet,
};
use oxideav_opus::opus_head::{OPUS_TAGS_MAX_LEN, OpusHead, OpusTags, apply_output_gain};
use oxideav_opus::{FrameCountCode, Mode};

#[path = "../tests/support/quality_measure.rs"]
mod quality_measure;
#[path = "../tests/support/quality_metrics.rs"]
mod quality_metrics;
#[path = "../tests/support/test_signals.rs"]
mod test_signals;

type Res<T> = Result<T, String>;

// ───────────────────────────── Ogg pages ─────────────────────────────

struct OggStream {
    packets: Vec<Vec<u8>>,
    /// Granule position of the last page (48 kHz samples, pre-skip
    /// included — RFC 7845 §4).
    last_granule: u64,
    /// Granule position of the first page that completes an audio
    /// packet, with the number of audio packets completed on it.
    first_audio_page: Option<(u64, usize)>,
    /// Whether that first audio page is also the end-of-stream page
    /// (RFC 7845 §4.5 treats that case specially).
    first_audio_page_eos: bool,
    /// Audio packets over the RFC 7845 §6 size limit. Each one is kept
    /// as a zero-octet placeholder (never buffered past the limit), so
    /// the decoder treats it as malformed and conceals it.
    oversized: usize,
}

/// The most octets `read_ogg` buffers for packet `index` before giving
/// up on it: the comment header stops at RFC 7845 §5.2's 120 MB, and an
/// audio data packet at §6's 61,440 octets per Opus stream (the stream
/// count comes from the already-read identification header).
fn packet_cap(index: usize, packets: &[Vec<u8>]) -> usize {
    match index {
        0 => usize::MAX,
        1 => OPUS_TAGS_MAX_LEN,
        _ => ogg_audio_packet_limit(
            packets
                .first()
                .and_then(|p| OpusHead::parse(p).ok())
                .map_or(1, |h| h.mapping.stream_count),
        ),
    }
}

fn read_ogg(data: &[u8]) -> Res<OggStream> {
    let mut off = 0usize;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut last_granule = 0u64;
    let mut first_audio_page = None;
    let mut first_audio_page_eos = false;
    let mut serial = None;
    let mut oversized = 0usize;
    // Set while the packet in progress has passed its size cap: its
    // remaining segments are skipped instead of buffered.
    let mut dropping = false;
    while off + 27 <= data.len() {
        if &data[off..off + 4] != b"OggS" {
            return Err(format!("lost page sync at byte {off}"));
        }
        let eos = data[off + 5] & 0x04 != 0;
        let granule = u64::from_le_bytes(data[off + 6..off + 14].try_into().unwrap());
        let page_serial = u32::from_le_bytes(data[off + 14..off + 18].try_into().unwrap());
        let nseg = data[off + 26] as usize;
        let table_end = off + 27 + nseg;
        if table_end > data.len() {
            return Err("truncated lacing table".into());
        }
        let table = &data[off + 27..table_end];
        let body: usize = table.iter().map(|&s| s as usize).sum();
        if table_end + body > data.len() {
            return Err("truncated page body".into());
        }
        if *serial.get_or_insert(page_serial) != page_serial {
            // Another logical stream: skip (a chained or multiplexed
            // file is outside this tool's scope).
            off = table_end + body;
            continue;
        }
        let before = packets.len();
        let mut p = table_end;
        for &s in table {
            let index = packets.len();
            if !dropping && cur.len() + s as usize > packet_cap(index, &packets) {
                if index == 1 {
                    return Err(format!(
                        "comment header exceeds the {OPUS_TAGS_MAX_LEN}-octet limit \
                         (RFC 7845 §5.2)"
                    ));
                }
                dropping = true;
                cur = Vec::new();
            }
            if !dropping {
                cur.extend_from_slice(&data[p..p + s as usize]);
            }
            p += s as usize;
            if s < 255 {
                if dropping {
                    // RFC 7845 §6: treat it like a malformed packet.
                    oversized += 1;
                    dropping = false;
                }
                packets.push(std::mem::take(&mut cur));
            }
        }
        let completed = packets.len() - before;
        if completed > 0 && granule != u64::MAX {
            last_granule = granule;
            if packets.len() > 2 && first_audio_page.is_none() {
                let audio = packets.len() - before.max(2);
                first_audio_page = Some((granule, audio));
                first_audio_page_eos = eos;
            }
        }
        off = p;
    }
    Ok(OggStream {
        packets,
        last_granule,
        first_audio_page,
        first_audio_page_eos,
        oversized,
    })
}

fn page_checksum(page: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in page {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Append one page holding exactly one whole packet.
fn write_page(out: &mut Vec<u8>, packet: &[u8], granule: u64, seq: u32, flags: u8) {
    let start = out.len();
    out.extend_from_slice(b"OggS");
    out.push(0);
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&0x4F58_4156u32.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    let full = packet.len() / 255;
    assert!(full < 255, "packet too large for one page");
    out.push(full as u8 + 1);
    out.extend(std::iter::repeat_n(255u8, full));
    out.push((packet.len() % 255) as u8);
    out.extend_from_slice(packet);
    let crc = page_checksum(&out[start..]);
    out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
}

// ───────────────────────────── arguments ─────────────────────────────

struct Args {
    positional: Vec<String>,
    named: Vec<(String, String)>,
    flags: Vec<String>,
}

impl Args {
    fn parse(raw: &[String], valued: &[&str]) -> Res<Self> {
        let mut a = Args {
            positional: Vec::new(),
            named: Vec::new(),
            flags: Vec::new(),
        };
        let mut it = raw.iter();
        while let Some(arg) = it.next() {
            if valued.contains(&arg.as_str()) {
                let v = it.next().ok_or_else(|| format!("{arg} needs a value"))?;
                a.named.push((arg.clone(), v.clone()));
            } else if arg.starts_with('-') && arg.len() > 1 {
                a.flags.push(arg.clone());
            } else {
                a.positional.push(arg.clone());
            }
        }
        Ok(a)
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.named
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn num<T: std::str::FromStr>(&self, key: &str, default: T) -> Res<T> {
        match self.get(key) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| format!("{key}: bad value '{v}'")),
        }
    }
}

fn read_s16(path: &str) -> Res<Vec<i16>> {
    let raw = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    Ok(raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect())
}

fn write_s16(path: &str, pcm: &[i16]) -> Res<()> {
    let mut raw = Vec::with_capacity(pcm.len() * 2);
    for v in pcm {
        raw.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, raw).map_err(|e| format!("{path}: {e}"))
}

// ────────────────────────────── decode ───────────────────────────────

enum Engine {
    Single(Box<OpusDecoder>, u8),
    Multi(MultistreamDecoder),
}

impl Engine {
    fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, oxideav_opus::Error> {
        match self {
            Engine::Single(d, ch) => Ok(d.decode_packet(packet)?.into_channels(*ch).pcm),
            Engine::Multi(d) => Ok(d.decode_packet(packet)?.pcm),
        }
    }

    fn final_range(&self) -> u32 {
        match self {
            Engine::Single(d, _) => d.final_range(),
            Engine::Multi(d) => d.final_range(),
        }
    }

    /// Loss concealment for a missing or invalid packet, so the output
    /// keeps the timeline the granule positions describe.
    fn conceal(&mut self) -> Vec<i16> {
        match self {
            Engine::Single(d, ch) => d.conceal_loss().into_channels(*ch).pcm,
            Engine::Multi(d) => d.conceal_loss().pcm,
        }
    }
}

/// 48 kHz duration of one audio data packet from its (first stream's)
/// TOC sequence, which is what RFC 7845 §4 granule arithmetic counts.
/// `None` for a packet that does not parse.
fn packet_samples_48k(packet: &[u8], stream_count: u8) -> Option<u64> {
    let first = split_multistream_packet(packet, stream_count).ok()?[0];
    let parsed = if first.self_delimited {
        parse_self_delimited(first.bytes).ok()?.packet
    } else {
        OpusPacket::parse(first.bytes).ok()?
    };
    Some(u64::from(parsed.toc.frame_size_tenths_ms) * parsed.frame_count() as u64 * 48 / 10)
}

fn cmd_decode(raw: &[String]) -> Res<()> {
    let args = Args::parse(raw, &["--rate", "--ranges", "--loss"])?;
    let [input, output] = args.positional.as_slice() else {
        return Err("decode <in.opus> <out.s16>".into());
    };
    let rate: u32 = args.num("--rate", 48_000)?;
    let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    let ogg = read_ogg(&data)?;
    if ogg.packets.len() < 2 {
        return Err("no Opus headers".into());
    }
    // RFC 7845 §3: packet 0 is the ID header, packet 1 the comment
    // header; both are validated.
    let head = OpusHead::parse(&ogg.packets[0]).map_err(|e| format!("OpusHead: {e}"))?;
    OpusTags::parse(&ogg.packets[1]).map_err(|e| format!("OpusTags: {e}"))?;
    let ch = usize::from(head.channel_count);
    let mut engine = if head.mapping.stream_count == 1 && head.channel_count <= 2 {
        Engine::Single(
            Box::new(OpusDecoder::with_output_rate(rate).ok_or("unsupported rate")?),
            head.channel_count,
        )
    } else {
        Engine::Multi(
            MultistreamDecoder::from_head_with_output_rate(&head, rate)
                .ok_or("unsupported rate")?,
        )
    };

    // Optional simulated loss (deterministic LCG).
    let (loss_pct, mut seed) = match args.get("--loss") {
        None => (0u32, 0u32),
        Some(v) => {
            let (p, s) = v.split_once(':').unwrap_or((v, "1"));
            (
                p.parse().map_err(|_| "bad --loss")?,
                s.parse().map_err(|_| "bad --loss seed")?,
            )
        }
    };
    let use_fec = args.flags.iter().any(|f| f == "--fec");

    let audio = &ogg.packets[2..];
    let mut pcm: Vec<i16> = Vec::new();
    let mut ranges = String::new();
    let mut errors = 0usize;
    let mut codes = [0usize; 4];
    let mut modes = [0usize; 3];
    let mut padded = 0usize;
    let mut empty_frames = 0usize;
    let mut durations: Vec<u32> = Vec::new();
    let mut lost = 0usize;
    let mut fec_used = 0usize;
    for (i, packet) in audio.iter().enumerate() {
        // Packet statistics (first stream's packet for multistream).
        if let (Engine::Single(..), Ok(parsed)) = (&engine, OpusPacket::parse(packet)) {
            codes[match parsed.toc.frame_count_code {
                FrameCountCode::One => 0,
                FrameCountCode::TwoEqual => 1,
                FrameCountCode::TwoUnequal => 2,
                FrameCountCode::Arbitrary => 3,
            }] += 1;
            modes[match parsed.toc.mode {
                Mode::SilkOnly => 0,
                Mode::Hybrid => 1,
                Mode::CeltOnly => 2,
            }] += 1;
            padded += usize::from(parsed.padding > 0);
            empty_frames += parsed.frames().iter().filter(|f| f.is_empty()).count();
            let d = u32::from(parsed.toc.frame_size_tenths_ms) * parsed.frame_count() as u32;
            if !durations.contains(&d) {
                durations.push(d);
            }
        }
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let drop = loss_pct > 0 && i > 4 && i + 1 < audio.len() && (seed >> 16) % 100 < loss_pct;
        if drop {
            lost += 1;
            if let Engine::Single(dec, out_ch) = &mut engine {
                let recovered = if use_fec {
                    dec.decode_packet_fec(&audio[i + 1])
                        .ok()
                        .filter(|r| !r.pcm.is_empty())
                } else {
                    None
                };
                match recovered {
                    Some(r) => {
                        fec_used += 1;
                        let got = oxideav_opus::decoder::DecodedAudio::new(
                            r.pcm,
                            r.channels,
                            r.sample_rate_hz,
                            Vec::new(),
                        )
                        .into_channels(*out_ch);
                        pcm.extend_from_slice(&got.pcm);
                    }
                    None => pcm.extend_from_slice(&dec.conceal_loss().into_channels(*out_ch).pcm),
                }
            } else {
                pcm.extend_from_slice(&engine.conceal());
            }
            let _ = writeln!(ranges, "lost");
            continue;
        }
        match engine.decode(packet) {
            Ok(samples) => {
                pcm.extend_from_slice(&samples);
                let _ = writeln!(ranges, "{}", engine.final_range());
            }
            Err(e) => {
                // RFC 7845 §3 / RFC 6716 §3.4: a malformed packet
                // (including a zero-octet one) is not decoded; conceal
                // it so later samples keep their granule positions.
                errors += 1;
                pcm.extend_from_slice(&engine.conceal());
                let _ = writeln!(ranges, "error {e}");
            }
        }
    }
    if head.output_gain_q7_8 != 0 {
        apply_output_gain(&mut pcm, head.output_gain_q7_8);
    }

    // RFC 7845 §4.5: the granule position of the sample just before
    // the first decoded one is the first audio page's granule minus
    // the samples completed on it. That granule MUST NOT be smaller
    // than those samples unless the page ends the stream; then it MUST
    // NOT be smaller than the pre-skip, and a granule below the page's
    // samples means "start from 0".
    let initial_granule = match ogg.first_audio_page {
        None => 0,
        Some((granule, count)) => {
            let on_page: u64 = audio[..count.min(audio.len())]
                .iter()
                .map(|p| packet_samples_48k(p, head.mapping.stream_count).unwrap_or(0))
                .sum();
            if ogg.first_audio_page_eos {
                if granule < u64::from(head.pre_skip) {
                    return Err(format!(
                        "invalid stream (RFC 7845 §4.5): end-of-stream granule {granule} \
                         is below the pre-skip {}",
                        head.pre_skip
                    ));
                }
                granule.saturating_sub(on_page)
            } else if granule < on_page {
                return Err(format!(
                    "invalid stream (RFC 7845 §4.5): first audio page granule {granule} \
                     is below the {on_page} samples completed on it"
                ));
            } else {
                granule - on_page
            }
        }
    };

    // RFC 7845 §4.2 pre-skip and §4.4 end trimming, on the output-rate
    // timeline: decoded sample k carries granule
    // `initial_granule + k + 1`, so the last granule bounds the kept
    // samples.
    let scale = |n: u64| (n * u64::from(rate)).div_ceil(48_000) as usize;
    let decoded = pcm.len() / ch.max(1);
    let skip = scale(u64::from(head.pre_skip)).min(decoded);
    let end = if ogg.last_granule > 0 {
        scale(ogg.last_granule.saturating_sub(initial_granule)).clamp(skip, decoded)
    } else {
        decoded
    };
    let trimmed = &pcm[skip * ch..end * ch];
    write_s16(output, trimmed)?;
    if let Some(path) = args.get("--ranges") {
        std::fs::write(path, ranges).map_err(|e| format!("{path}: {e}"))?;
    }
    durations.sort_unstable();
    println!(
        "channels={ch} family={} streams={} pre_skip={} packets={} errors={errors} \
         decoded={decoded} samples={} last_granule={} first_page={:?} codes={codes:?} \
         modes_silk_hybrid_celt={modes:?} padded={padded} empty_frames={empty_frames} \
         durations_tenths_ms={durations:?} lost={lost} fec_used={fec_used} \
         initial_granule={initial_granule} oversized={}",
        head.mapping_family,
        head.mapping.stream_count,
        head.pre_skip,
        audio.len(),
        end - skip,
        ogg.last_granule,
        ogg.first_audio_page,
        ogg.oversized,
    );
    Ok(())
}

// ────────────────────────────── encode ───────────────────────────────

fn cmd_encode(raw: &[String]) -> Res<()> {
    let args = Args::parse(
        raw,
        &["--rate", "--channels", "--bitrate", "--format", "-o"],
    )?;
    let [input, output] = args.positional.as_slice() else {
        return Err("encode <in.pcm> <out.opus>".into());
    };
    let rate: u32 = args.num("--rate", 48_000)?;
    let channels: u16 = args.num("--channels", 2)?;
    let format = match args.get("--format").unwrap_or("s16") {
        "s16" => SampleFormat::S16,
        "f32" => SampleFormat::F32,
        other => return Err(format!("--format {other}")),
    };
    let mut params = CodecParameters::audio(CodecId::new("opus"));
    params.sample_rate = Some(rate);
    params.channels = Some(channels);
    params.sample_format = Some(format);
    if let Some(b) = args.get("--bitrate") {
        params.bit_rate = Some(b.parse().map_err(|_| "bad --bitrate")?);
    }
    let mut options = CodecOptions::new();
    for (k, v) in &args.named {
        if k == "-o" {
            let (key, value) = v.split_once('=').ok_or("-o key=value")?;
            options.insert(key, value);
        }
    }
    params.options = options;
    let mut enc = oxideav_opus::registry::make_encoder(&params).map_err(|e| format!("{e}"))?;

    let raw_pcm = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    let frame_bytes = format.bytes_per_sample() * usize::from(channels);
    let mut packets = Vec::new();
    for chunk in raw_pcm.chunks(4_096 * frame_bytes) {
        let whole = chunk.len() / frame_bytes;
        if whole == 0 {
            break;
        }
        enc.send_frame(&Frame::Audio(AudioFrame {
            samples: whole as u32,
            pts: None,
            data: vec![chunk[..whole * frame_bytes].to_vec()],
        }))
        .map_err(|e| format!("send_frame: {e}"))?;
        while let Ok(p) = enc.receive_packet() {
            packets.push(p);
        }
    }
    enc.flush().map_err(|e| format!("flush: {e}"))?;
    while let Ok(p) = enc.receive_packet() {
        packets.push(p);
    }

    let mut out = Vec::new();
    write_page(&mut out, &enc.output_params().extradata, 0, 0, 0x02);
    let mut tags = Vec::new();
    tags.extend_from_slice(b"OpusTags");
    let vendor = b"oxideav-opus";
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0u32.to_le_bytes());
    write_page(&mut out, &tags, 0, 1, 0);
    let mut granule = 0u64;
    let mut bytes = 0usize;
    let mut unflagged = 0usize;
    for (i, p) in packets.iter().enumerate() {
        granule += p.duration.unwrap_or(0) as u64;
        bytes += p.data.len();
        unflagged += usize::from(!p.flags.keyframe);
        let last = i + 1 == packets.len();
        write_page(
            &mut out,
            &p.data,
            granule,
            2 + i as u32,
            if last { 0x04 } else { 0 },
        );
    }
    std::fs::write(output, out).map_err(|e| format!("{output}: {e}"))?;
    let head = OpusHead::parse(&enc.output_params().extradata).map_err(|e| format!("{e}"))?;
    println!(
        "packets={} bytes={bytes} pre_skip={} presented={granule} not_keyframe={unflagged}",
        packets.len(),
        head.pre_skip
    );
    Ok(())
}

// ────────────────────────────── compare ──────────────────────────────

fn cmd_compare(raw: &[String]) -> Res<()> {
    let args = Args::parse(raw, &["--channels", "--rate"])?;
    let [reference, test] = args.positional.as_slice() else {
        return Err("compare <reference.s16> <test.s16>".into());
    };
    let ch: usize = args.num("--channels", 2)?;
    let rate: u32 = args.num("--rate", 48_000)?;
    let want = read_s16(reference)?;
    let got = read_s16(test)?;
    let (len_ref, len_test) = (want.len() / ch, got.len() / ch);

    // Waveform SNR and largest difference (same-rate decodes only).
    let (mut snr, mut max_diff) = (f64::NAN, -1i32);
    if rate == 48_000 {
        let n = want.len().min(got.len());
        let (mut sig, mut err) = (0f64, 0f64);
        max_diff = 0;
        for i in 0..n {
            let (w, g) = (f64::from(want[i]), f64::from(got[i]));
            sig += w * w;
            err += (w - g) * (w - g);
            max_diff = max_diff.max((i32::from(want[i]) - i32::from(got[i])).abs());
        }
        snr = if err == 0.0 {
            200.0
        } else if sig == 0.0 {
            -200.0
        } else {
            10.0 * (sig / err).log10()
        };
    }

    // Level sanity for a decode against its SOURCE: the overall
    // energy ratio, and the worst 20 ms block of the test signal
    // relative to the loudest of the three reference blocks around it
    // (a coder that rings or blows up shows here whatever the
    // waveform match).
    let (mut level_db, mut burst) = (f64::NAN, f64::NAN);
    if rate == 48_000 && len_ref > 0 && len_test > 0 {
        let block = 960 * ch;
        let rms = |x: &[i16]| -> Vec<f64> {
            x.chunks(block)
                .map(|b| {
                    (b.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / b.len() as f64)
                        .sqrt()
                })
                .collect()
        };
        let (r, t) = (rms(&want), rms(&got));
        let energy = |v: &[f64]| v.iter().map(|x| x * x).sum::<f64>().max(1e-9);
        level_db = 10.0 * (energy(&t) / energy(&r)).log10();
        burst = 0.0;
        for (i, &tv) in t.iter().enumerate() {
            let lo = i.saturating_sub(1);
            let hi = (i + 2).min(r.len());
            let near = r[lo.min(r.len())..hi]
                .iter()
                .copied()
                .fold(0.0f64, f64::max);
            burst = burst.max(tv / (near + 50.0));
        }
    }

    // The RFC 6716 §6.1 quality figure: channel pairs (the measure is
    // defined on mono and stereo), the worst pair reported.
    let mut quality = f64::INFINITY;
    let mut note = String::new();
    let mut c = 0usize;
    while c < ch {
        let pair = if c + 1 < ch { 2 } else { 1 };
        let reference_stereo: Vec<i16> = (0..len_ref)
            .flat_map(|i| {
                let l = want[i * ch + c];
                let r = if pair == 2 { want[i * ch + c + 1] } else { l };
                [l, r]
            })
            .collect();
        let decoded: Vec<i16> = (0..len_test)
            .flat_map(|i| (0..pair).map(move |k| (i, k)))
            .map(|(i, k)| got[i * ch + c + k])
            .collect();
        if len_ref < 480 {
            note = "reference shorter than one analysis window".into();
            quality = f64::NAN;
            break;
        }
        let analysis = quality_measure::analyse_reference(&reference_stereo, pair);
        match quality_measure::quality(&analysis, &decoded, rate) {
            Ok(q) => quality = quality.min(q),
            Err(e) => {
                note = e;
                quality = f64::NAN;
                break;
            }
        }
        c += pair;
    }
    println!(
        "len_ref={len_ref} len_test={len_test} snr={snr:.2} max_diff={max_diff} \
         quality={quality:.2} level_db={level_db:.2} burst={burst:.2} note={note:?}"
    );
    Ok(())
}

// ───────────────────────── gen / measure / info ──────────────────────

fn cmd_gen(raw: &[String]) -> Res<()> {
    let args = Args::parse(raw, &["--channels", "--seconds"])?;
    let [name, output] = args.positional.as_slice() else {
        return Err("gen <signal> <out.s16>".into());
    };
    let ch: usize = args.num("--channels", 1)?;
    let seconds: f64 = args.num("--seconds", 10.0)?;
    let x = test_signals::by_name(name, seconds, ch)
        .ok_or_else(|| format!("unknown signal '{name}' (one of {:?})", test_signals::NAMES))?;
    let pcm: Vec<i16> = x
        .iter()
        .map(|&v| (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16)
        .collect();
    write_s16(output, &pcm)
}

fn cmd_measure(raw: &[String]) -> Res<()> {
    let args = Args::parse(raw, &["--channels"])?;
    let [source, decoded] = args.positional.as_slice() else {
        return Err("measure <source.s16> <decoded.s16>".into());
    };
    let ch: usize = args.num("--channels", 1)?;
    let unit = |x: Vec<i16>| -> Vec<f64> { x.iter().map(|&v| f64::from(v) / 32_768.0).collect() };
    let m = quality_metrics::measure(&unit(read_s16(source)?), &unit(read_s16(decoded)?), ch);
    println!(
        "delay={} level_db={:.2} segsnr={:.2} lsd={:.3} nmr={:.2} preecho={:.2} ild_err={:.3} icc_err={:.4}",
        m.delay,
        m.level_db,
        m.seg_snr_db,
        m.lsd_db,
        m.nmr_db,
        m.pre_echo_db,
        m.ild_err_db,
        m.icc_err
    );
    Ok(())
}

fn cmd_info(raw: &[String]) -> Res<()> {
    let [input] = raw else {
        return Err("info <in.opus>".into());
    };
    let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
    let ogg = read_ogg(&data)?;
    if ogg.packets.len() < 2 {
        return Err("no Opus headers".into());
    }
    let head = OpusHead::parse(&ogg.packets[0]).map_err(|e| format!("OpusHead: {e}"))?;
    let audio = &ogg.packets[2..];
    let bytes: usize = audio.iter().map(Vec::len).sum();
    let mut samples = 0u64;
    let mut modes = [0usize; 3];
    let (mut min, mut max) = (usize::MAX, 0usize);
    for p in audio {
        if let Ok(parsed) = OpusPacket::parse(p) {
            samples +=
                u64::from(parsed.toc.frame_size_tenths_ms) * parsed.frame_count() as u64 * 48 / 10;
            modes[match parsed.toc.mode {
                Mode::SilkOnly => 0,
                Mode::Hybrid => 1,
                Mode::CeltOnly => 2,
            }] += 1;
        }
        min = min.min(p.len());
        max = max.max(p.len());
    }
    let seconds = samples as f64 / 48_000.0;
    println!(
        "channels={} packets={} bytes={bytes} seconds={seconds:.3} kbps={:.2} min={min} max={max} \
         modes_silk_hybrid_celt={modes:?}",
        head.channel_count,
        audio.len(),
        if seconds > 0.0 {
            bytes as f64 * 8.0 / seconds / 1000.0
        } else {
            0.0
        }
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("decode") => cmd_decode(&args[1..]),
        Some("encode") => cmd_encode(&args[1..]),
        Some("compare") => cmd_compare(&args[1..]),
        Some("gen") => cmd_gen(&args[1..]),
        Some("measure") => cmd_measure(&args[1..]),
        Some("info") => cmd_info(&args[1..]),
        _ => Err(
            "usage: oggopus_tool decode|encode|compare|gen|measure|info … (see the file header)"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("oggopus_tool: {e}");
            ExitCode::FAILURE
        }
    }
}
