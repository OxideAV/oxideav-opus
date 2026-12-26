//! Framework registry integration: the [`oxideav_core::Decoder`] /
//! [`oxideav_core::Encoder`] adapters over this crate's native Opus
//! machinery, and the dual-API `make_decoder` / `make_encoder`
//! factories that [`crate::register`] wires into the
//! [`oxideav_core::registry::CodecRegistry`].
//!
//! The adapters follow the crate's decode/encode conventions:
//!
//! * **Decode** ([`OpusStreamDecoder`]): each [`Packet`] is one Opus
//!   packet (RFC 6716 §3). The stream geometry comes from
//!   [`CodecParameters`] — when `extradata` carries an RFC 7845 §5.1
//!   identification header (`OpusHead`) it is authoritative for the
//!   output channel count, the §5.1.1 channel mapping (multichannel
//!   streams decode through [`crate::multistream::MultistreamDecoder`];
//!   three channels and more of mapping family 1 come out in the order
//!   of the [`ChannelLayout`] that `output_params` names, not in the
//!   Vorbis order they are coded in),
//!   the pre-skip, and the §5.1 output gain; without extradata the
//!   parameter channel count (default: stereo) selects a plain 1-/2-
//!   channel [`crate::decoder::OpusDecoder`]. `sample_rate` selects
//!   any §4.2.9 supported output rate (8 / 12 / 16 / 24 / 48 kHz —
//!   the reduced-rate decode surface, pre-skip rescaled to the
//!   output-rate timeline). In the Opus 48 kHz time base, packet
//!   duration limits decoded samples before pre-skip (RFC 7845 §4.4).
//!   A zero-length packet payload is treated
//!   as a lost packet and concealed per RFC 6716 §4.4
//!   ([`crate::decoder::OpusDecoder::conceal_loss`]). The float and
//!   32-bit output layouts take the decoder's float path (unquantised
//!   CELT synthesis; never clipped for float, scaled by 2^31 for S32);
//!   S16 takes the 16-bit output. The [`OpusDecoderOptions`]
//!   `soft-clip` key switches the soft clipper of the integer layouts.
//! * **Encode** ([`OpusStreamEncoder`]): input in any layout of
//!   [`ENCODER_INPUT_FORMATS`] (16-bit, 32-bit and floating point,
//!   interleaved or planar — the wider ones reach the coder without a
//!   16-bit rounding step) at any
//!   RFC 6716 §2 rate (8 / 12 / 16 / 24 / 48 kHz; reduced rates are
//!   interpolated to 48 kHz, the bandwidth decision capped at the
//!   source's band limit, and the rate recorded as the `OpusHead`
//!   input sample rate) is re-blocked into 20 ms Opus frames and encoded through
//!   the unified [`crate::opus_encoder::OpusEncoder`] (bitrate-driven
//!   mode/bandwidth ladder, §4.5 transitions, every §2.1 knob)
//!   at the requested `bit_rate` (RFC 6716 §2.1.8), one packet per
//!   frame. `output_params` carries a composed `OpusHead` in
//!   `extradata` so container layers can encapsulate the stream per
//!   RFC 7845. Packet timing is in 48 kHz samples whatever the input
//!   rate; every packet is flagged as a random-access point; the
//!   packet durations add up to pre-skip + source length (the last
//!   packet's duration is shortened by the RFC 7845 §4.4 end trim).
//!
//! Both `make_decoder` and `make_encoder` keep the historical direct
//! factory signatures (`fn(&CodecParameters) -> Result<Box<dyn …>>`)
//! alongside the `register!` path, so callers can construct codecs
//! without a registry and registry resolution constructs the same
//! implementations.

use std::collections::VecDeque;

use oxideav_core::{
    AudioFrame, ChannelLayout, CodecId, CodecParameters, Frame, GaplessInfo, OptionField,
    OptionKind, OptionValue, Packet, Rational, SampleFormat, TimeBase,
};

use crate::decoder::{DecodedAudio, OUTPUT_SAMPLE_RATE_HZ, OpusDecoder};
use crate::multistream::MultistreamDecoder;
use crate::opus_head::{OpusHead, PreSkip};

/// The registry codec id this crate claims.
pub(crate) const CODEC_ID: &str = "opus";

fn codec_id() -> CodecId {
    CodecId::new(CODEC_ID)
}

/// Map a crate-level decode error onto the framework error space.
fn map_err(e: crate::Error) -> oxideav_core::Error {
    oxideav_core::Error::invalid(format!("{e}"))
}

// ─────────────────────────── decoder ───────────────────────────

/// The inner decode engine: a plain 1-/2-channel packet decoder, or
/// the RFC 7845 §5.1.1 multistream assembly for mapped multichannel
/// streams.
#[derive(Debug)]
enum DecodeEngine {
    Single(Box<OpusDecoder>),
    Multi(MultistreamDecoder),
}

/// [`oxideav_core::Decoder`] adapter over this crate's Opus decode
/// machinery. Build via [`make_decoder`] (directly or through the
/// registry).
#[derive(Debug)]
pub struct OpusStreamDecoder {
    id: CodecId,
    engine: DecodeEngine,
    /// Output channel count the adapter emits (every frame, regardless
    /// of the per-packet coded channel count).
    channels: u8,
    /// How the coded channels are rearranged into the framework's order
    /// ([`vorbis_places`]); `None` when they already are.
    places: Option<&'static [usize]>,
    /// The speakers of a mapping family 1 stream with more than two
    /// channels.
    layout: Option<ChannelLayout>,
    /// RFC 7845 §5.1 pre-skip accumulator (output-rate samples).
    pre_skip: PreSkip,
    /// Whether an `OpusHead` stated the pre-skip, so that this decoder
    /// is the one removing it. Without one nothing is trimmed here and
    /// a priming count the container states is still to be applied.
    trims_pre_skip: bool,
    /// RFC 7845 §5.1 output gain (Q7.8 dB); 0 = unity.
    gain_q7_8: i16,
    /// Decoded frames not yet pulled by `receive_frame`.
    queue: VecDeque<AudioFrame>,
    /// Set by `flush`: once the queue drains, `receive_frame` reports Eof.
    eof: bool,
    /// Output sample rate (Hz).
    rate: u32,
    /// Output sample layout (interleaved S16 unless the stream
    /// parameters asked for another one).
    format: SampleFormat,
    /// The `soft-clip` option ([`OpusDecoderOptions::soft_clip`]).
    soft_clip_on: bool,
    /// Soft clipper state for the integer layouts converted here from
    /// the float path: S32 always, S16 when an output gain applies (the
    /// gain runs before the integer conversion, so the conversion
    /// happens here rather than inside the decoder).
    out_clip: crate::soft_clip::SoftClip,
}

/// Typed decoder options, parsed from [`CodecParameters::options`]
/// and declared to the registry via
/// [`oxideav_core::registry::CodecInfo::decoder_options`].
///
/// Keys are taken bare or under the codec's own `opus.` namespace.
/// Keys this decoder does not know are ignored (a pipeline may hand
/// the decoder a bag meant for other stages); a known key with a
/// malformed value is an error.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OpusDecoderOptions {
    /// `soft-clip`: pass the integer output through the soft clipper
    /// (default `true`; see
    /// [`crate::decoder::OpusDecoder::set_soft_clip`]). `false`
    /// hard-saturates samples beyond full scale, as the RFC 6716
    /// reference decoder does. Only the integer layouts (S16 and S32)
    /// are affected: the float layouts are never clipped.
    pub soft_clip: bool,
}

impl OpusDecoderOptions {
    /// Set [`Self::soft_clip`].
    #[must_use]
    pub fn with_soft_clip(mut self, soft_clip: bool) -> Self {
        self.soft_clip = soft_clip;
        self
    }
}

impl Default for OpusDecoderOptions {
    fn default() -> Self {
        Self { soft_clip: true }
    }
}

impl oxideav_core::CodecOptionsStruct for OpusDecoderOptions {
    const SCHEMA: &'static [OptionField] = &[OptionField {
        name: "soft-clip",
        kind: OptionKind::Bool,
        default: OptionValue::Bool(true),
        help: "soft-clip integer output beyond full scale instead of hard saturation (default on; float output is never clipped)",
    }];

    fn apply(&mut self, key: &str, value: &OptionValue) -> oxideav_core::Result<()> {
        match key {
            "soft-clip" => self.soft_clip = value.as_bool()?,
            _ => unreachable!("guarded by SCHEMA"),
        }
        Ok(())
    }
}

/// The option keys addressed to this decoder: bare or `opus.`-namespaced
/// keys its schema declares (everything else is not its business).
fn decoder_own_options(all: &oxideav_core::CodecOptions) -> oxideav_core::CodecOptions {
    use oxideav_core::CodecOptionsStruct as _;
    let mut own = oxideav_core::CodecOptions::new();
    for (k, v) in all.iter() {
        let key = match k.split_once('.') {
            None => k,
            Some((ns, rest)) if ns.eq_ignore_ascii_case(CODEC_ID) => rest,
            Some(_) => continue,
        };
        if OpusDecoderOptions::SCHEMA.iter().any(|f| f.name == key) {
            own.insert(key, v);
        }
    }
    own
}

/// Sample layouts the decoder adapter can deliver. S16 carries the
/// 16-bit decoder output; the float and S32 layouts come from the
/// decoder's float path
/// ([`crate::decoder::OpusDecoder::decode_packet_f32`] /
/// [`crate::multistream::MultistreamDecoder::decode_packet_f32`]), where
/// the CELT layer contributes its synthesis output before any 16-bit
/// rounding. Float output is never clipped (values may exceed ±1.0);
/// S32 is the float signal scaled by 2^31, rounded and saturated (soft
/// clipped first unless the `soft-clip` option is off). SILK audio is
/// integer-native, so it reads the same in every layout (S32 = the
/// 16-bit sample shifted left by 16).
pub const DECODER_OUTPUT_FORMATS: &[SampleFormat] = &[
    SampleFormat::S16,
    SampleFormat::S16P,
    SampleFormat::S32,
    SampleFormat::S32P,
    SampleFormat::F32,
    SampleFormat::F32P,
    SampleFormat::F64,
    SampleFormat::F64P,
];

/// For each channel of `ChannelLayout::from_count(channels)`, its place
/// in the Vorbis order RFC 7845 §5.1.1.2 codes mapping family 1 in.
/// `None` where the two orders are the same (up to four channels,
/// except three).
///
/// The framework's order is front left, front right, centre, LFE, then
/// the rest; Vorbis puts the centre second and the LFE last. Frames
/// handed over in the coded order would play the dialogue on the right
/// and the right channel in the centre.
fn vorbis_places(channels: u8) -> Option<&'static [usize]> {
    Some(match channels {
        3 => &[0, 2, 1],
        5 => &[0, 2, 1, 3, 4],
        6 => &[0, 2, 1, 5, 3, 4],
        // Rear centre comes before the sides in `Surround61`.
        7 => &[0, 2, 1, 6, 5, 3, 4],
        8 => &[0, 2, 1, 7, 3, 4, 5, 6],
        _ => return None,
    })
}

/// Rearrange interleaved PCM so that channel `i` is what stood at
/// `places[i]`.
fn reorder_channels<T: Copy + Default>(pcm: &mut [T], places: &[usize]) {
    let mut unit = [T::default(); 8];
    for frame in pcm.chunks_exact_mut(places.len()) {
        let unit = &mut unit[..places.len()];
        unit.copy_from_slice(frame);
        for (sample, &place) in frame.iter_mut().zip(places) {
            *sample = unit[place];
        }
    }
}

/// Whether `format` is a floating-point layout.
fn is_float_format(format: SampleFormat) -> bool {
    matches!(
        format,
        SampleFormat::F32 | SampleFormat::F32P | SampleFormat::F64 | SampleFormat::F64P
    )
}

/// Whether `format` is a 32-bit integer layout.
fn is_s32_format(format: SampleFormat) -> bool {
    matches!(format, SampleFormat::S32 | SampleFormat::S32P)
}

/// One float sample (full scale ±1.0) as a 32-bit integer sample:
/// scaled by 2^31, rounded, saturated. Exact for every 16-bit value
/// (`s / 32768` maps to `s << 16`).
fn f32_to_s32(v: f32) -> i32 {
    // `as` saturates out-of-range floats (and maps NaN to 0).
    (f64::from(v) * 2_147_483_648.0).round() as i32
}

/// Lay interleaved float PCM (full scale ±1.0) out as the planes of a
/// float or 32-bit integer `format`.
fn planes_from_f32(pcm: &[f32], channels: usize, format: SampleFormat) -> Vec<Vec<u8>> {
    let push = |dst: &mut Vec<u8>, v: f32| match format {
        SampleFormat::F64 | SampleFormat::F64P => {
            dst.extend_from_slice(&f64::from(v).to_le_bytes())
        }
        SampleFormat::S32 | SampleFormat::S32P => {
            dst.extend_from_slice(&f32_to_s32(v).to_le_bytes())
        }
        _ => dst.extend_from_slice(&v.to_le_bytes()),
    };
    let width = format.bytes_per_sample();
    if format.is_planar() {
        let per = pcm.len() / channels.max(1);
        (0..channels)
            .map(|c| {
                let mut plane = Vec::with_capacity(per * width);
                for &v in pcm.iter().skip(c).step_by(channels) {
                    push(&mut plane, v);
                }
                plane
            })
            .collect()
    } else {
        let mut plane = Vec::with_capacity(pcm.len() * width);
        for &v in pcm {
            push(&mut plane, v);
        }
        vec![plane]
    }
}

/// Remix interleaved PCM from `from` channels onto `to`: pass-through
/// when equal, duplicate mono into both stereo channels, average a
/// stereo pair down to mono (`avg`), else copy the overlapping
/// channels (zero-filling the rest).
fn remix_channels<T: Copy + Default>(
    pcm: Vec<T>,
    from: usize,
    to: usize,
    avg: impl Fn(T, T) -> T,
) -> Vec<T> {
    if from == to {
        return pcm;
    }
    let samples = pcm.len() / from;
    let mut out = Vec::with_capacity(samples * to);
    match (from, to) {
        (1, 2) => {
            for &s in &pcm {
                out.push(s);
                out.push(s);
            }
        }
        (2, 1) => {
            for pair in pcm.as_chunks::<2>().0 {
                out.push(avg(pair[0], pair[1]));
            }
        }
        _ => {
            // General fallback (multistream head vs adapter target
            // can never disagree, so this is unreachable in
            // practice): copy the overlapping channels.
            for s in 0..samples {
                for c in 0..to {
                    out.push(if c < from {
                        pcm[s * from + c]
                    } else {
                        T::default()
                    });
                }
            }
        }
    }
    out
}

/// Decoded packet audio on its way into the output queue: 16-bit for
/// S16 at unity gain, float otherwise.
enum PacketPcm {
    Int(Vec<i16>),
    Float(Vec<f32>),
}

/// Lay interleaved 16-bit PCM out as the planes of the S16 `format`.
fn planes_from_s16(pcm: &[i16], channels: usize, format: SampleFormat) -> Vec<Vec<u8>> {
    if format.is_planar() {
        let per = pcm.len() / channels.max(1);
        (0..channels)
            .map(|c| {
                let mut plane = Vec::with_capacity(per * 2);
                for &v in pcm.iter().skip(c).step_by(channels) {
                    plane.extend_from_slice(&v.to_le_bytes());
                }
                plane
            })
            .collect()
    } else {
        let mut plane = Vec::with_capacity(pcm.len() * 2);
        for &v in pcm {
            plane.extend_from_slice(&v.to_le_bytes());
        }
        vec![plane]
    }
}

impl OpusStreamDecoder {
    fn from_params(params: &CodecParameters) -> oxideav_core::Result<Self> {
        let rate = params.sample_rate.unwrap_or(OUTPUT_SAMPLE_RATE_HZ);
        if !crate::silk_resampler::is_supported_output_rate(rate) {
            return Err(oxideav_core::Error::unsupported(format!(
                "opus: unsupported output sample rate {rate} Hz                  (8000 / 12000 / 16000 / 24000 / 48000)"
            )));
        }
        let format = params.sample_format.unwrap_or(SampleFormat::S16);
        if !DECODER_OUTPUT_FORMATS.contains(&format) {
            return Err(oxideav_core::Error::unsupported(format!(
                "opus: unsupported output sample format {format:?} \
                 (S16 / S32 / F32 / F64, interleaved or planar)"
            )));
        }

        let opts: OpusDecoderOptions =
            oxideav_core::parse_options(&decoder_own_options(&params.options))?;

        let (mut engine, channels, pre_skip, gain_q7_8);
        let (mut places, mut layout) = (None, None);
        if !params.extradata.is_empty() {
            // RFC 7845 §5.1 identification header: authoritative for
            // channel geometry, pre-skip, and output gain.
            let head = OpusHead::parse(&params.extradata)
                .map_err(|e| oxideav_core::Error::invalid(format!("opus extradata: {e}")))?;
            // RFC 8486 §5.2: a demuxer "SHOULD NOT attempt to decode the
            // packets" of a mapping family it does not recognise.
            if !head.is_defined_mapping_family() {
                return Err(oxideav_core::Error::unsupported(format!(
                    "opus: channel mapping family {} is not defined",
                    head.mapping_family
                )));
            }
            if let Some(c) = params.channels
                && c != u16::from(head.channel_count)
            {
                return Err(oxideav_core::Error::invalid(format!(
                    "opus: parameter channel count {c} contradicts the OpusHead \
                         channel count {}",
                    head.channel_count
                )));
            }
            channels = head.channel_count;
            // Only family 1 names the speakers of more than two channels
            // (§5.1.1.2); the others stay in the coded order.
            if head.mapping_family == 1 && (3..=8).contains(&channels) {
                places = vorbis_places(channels);
                layout = Some(ChannelLayout::from_count(u16::from(channels)));
            }
            // RFC 7845 §5.1 pre-skip counts 48 kHz samples; at a
            // reduced output rate the discarded interval is the same
            // duration, rounded up to whole output samples.
            let pre_skip_scaled = (u64::from(head.pre_skip) * u64::from(rate))
                .div_ceil(u64::from(OUTPUT_SAMPLE_RATE_HZ));
            pre_skip = PreSkip::new(pre_skip_scaled as u16);
            gain_q7_8 = head.output_gain_q7_8;
            // A single family-0/1 stream with ≤ 2 channels decodes
            // through the plain packet decoder (identical output, no
            // §3 self-delimited split); anything mapped goes through
            // the multistream assembly.
            // A family-3 demixing matrix always needs the multistream
            // assembly, which applies it.
            engine = if head.mapping.stream_count == 1
                && head.channel_count <= 2
                && head.demixing.is_none()
            {
                DecodeEngine::Single(Box::new(
                    OpusDecoder::with_output_rate(rate).expect("rate validated above"),
                ))
            } else {
                DecodeEngine::Multi(
                    MultistreamDecoder::from_head_with_output_rate(&head, rate)
                        .expect("rate validated above"),
                )
            };
        } else {
            let c = params.channels.unwrap_or(2);
            if c == 0 || c > 2 {
                return Err(oxideav_core::Error::unsupported(format!(
                    "opus: {c} channels need an RFC 7845 §5.1.1 channel mapping in extradata"
                )));
            }
            channels = c as u8;
            pre_skip = PreSkip::new(0);
            gain_q7_8 = 0;
            engine = DecodeEngine::Single(Box::new(
                OpusDecoder::with_output_rate(rate).expect("rate validated above"),
            ));
        }

        match &mut engine {
            DecodeEngine::Single(dec) => {
                // The stream's channel count is known: decode every
                // packet onto it with per-output-channel state, as the
                // RFC 6716 Appendix A decoder does (a stream may mix
                // mono and stereo packets).
                dec.set_output_channels(Some(if channels == 1 {
                    crate::toc::ChannelMapping::Mono
                } else {
                    crate::toc::ChannelMapping::Stereo
                }));
                dec.set_soft_clip(opts.soft_clip);
            }
            DecodeEngine::Multi(dec) => dec.set_soft_clip(opts.soft_clip),
        }

        Ok(Self {
            id: codec_id(),
            engine,
            channels,
            places,
            layout,
            pre_skip,
            trims_pre_skip: !params.extradata.is_empty(),
            gain_q7_8,
            queue: VecDeque::new(),
            eof: false,
            rate,
            format,
            soft_clip_on: opts.soft_clip,
            out_clip: crate::soft_clip::SoftClip::default(),
        })
    }

    /// Whether packets decode through the float path: the float and
    /// S32 layouts always, S16 only under an output gain.
    fn format_takes_float(&self) -> bool {
        is_float_format(self.format) || is_s32_format(self.format) || self.gain_q7_8 != 0
    }

    /// Apply both ends of the presentation interval to interleaved PCM.
    /// The final granule counts samples *including* pre-skip, so cap the
    /// end before dropping the start, even on a single-packet stream.
    /// Returns the timestamp of the first sample left.
    fn trim<T>(&mut self, pcm: &mut Vec<T>, ch: usize, packet: &Packet) -> Option<i64> {
        // Only sample-accurate Opus durations signal end trimming. Coarser
        // container clocks can round down even full packets.
        if packet.time_base == TimeBase::from_rate(OUTPUT_SAMPLE_RATE_HZ)
            && let Some(duration) = packet.duration.and_then(|d| usize::try_from(d).ok())
        {
            // All supported output rates divide 48 kHz. Round up as for
            // pre-skip so the last sample starting before the end survives.
            let end = duration.div_ceil((OUTPUT_SAMPLE_RATE_HZ / self.rate) as usize);
            pcm.truncate(end.saturating_mul(ch));
        }
        let dropped = self.pre_skip.consume(pcm.len() / ch);
        pcm.drain(..dropped * ch);
        // The packet's timestamp is that of its first coded sample.
        let skipped = TimeBase::from_rate(self.rate).rescale(dropped as i64, packet.time_base);
        packet.pts.map(|pts| pts.saturating_add(skipped))
    }

    /// Remix, apply output gain and trim, then queue the surviving samples.
    fn queue_decoded(&mut self, pcm: PacketPcm, coded_channels: u8, packet: &Packet) {
        let from = coded_channels.max(1) as usize;
        let ch = self.channels.max(1) as usize;
        let (data, kept, pts) = match pcm {
            PacketPcm::Int(pcm) => {
                let mut pcm = remix_channels(pcm, from, ch, |a, b| {
                    ((i32::from(a) + i32::from(b)) / 2) as i16
                });
                if let Some(places) = self.places {
                    reorder_channels(&mut pcm, places);
                }
                // (An output gain routes through the float path, so the
                // integer path only ever sees unity gain.)
                debug_assert_eq!(self.gain_q7_8, 0);
                let pts = self.trim(&mut pcm, ch, packet);
                let data = planes_from_s16(&pcm, ch, self.format);
                (data, pcm.len() / ch, pts)
            }
            PacketPcm::Float(pcm) => {
                let mut pcm = remix_channels(pcm, from, ch, |a, b| 0.5 * (a + b));
                if let Some(places) = self.places {
                    reorder_channels(&mut pcm, places);
                }
                if self.gain_q7_8 != 0 {
                    // RFC 7845 §5.1: `sample *= pow(10, gain / (20·256))`,
                    // unsaturated in float.
                    let scale = 10f64.powf(f64::from(self.gain_q7_8) / (20.0 * 256.0));
                    for v in &mut pcm {
                        *v = (f64::from(*v) * scale) as f32;
                    }
                }
                let pts = self.trim(&mut pcm, ch, packet);
                let data = if is_float_format(self.format) {
                    planes_from_f32(&pcm, ch, self.format)
                } else if is_s32_format(self.format) {
                    // S32 has 16 more bits of resolution than S16 but no
                    // more headroom: full scale is still ±1.0. Overs are
                    // soft clipped with the same gain dips the 16-bit
                    // output uses (so switching S16 → S32 does not
                    // bring back flat-topped saturation), or hard
                    // saturated with the option off. Material within
                    // full scale — all SILK-only audio among it — is
                    // untouched either way and converts exactly.
                    if self.soft_clip_on {
                        self.out_clip.process_unit_f32(&mut pcm, ch, self.rate);
                    }
                    planes_from_f32(&pcm, ch, self.format)
                } else {
                    // Integer layout with an output gain: convert the
                    // gained signal to 16 bits only now, through the
                    // soft clipper unless it is off.
                    let wide: Vec<i32> = pcm
                        .iter()
                        .map(|&v| {
                            (f64::from(v) * 32768.0)
                                .round()
                                .clamp(-1_073_741_824.0, 1_073_741_823.0)
                                as i32
                        })
                        .collect();
                    let mut out = vec![0i16; wide.len()];
                    if self.soft_clip_on {
                        self.out_clip.process(&wide, &mut out, ch, self.rate);
                    } else {
                        for (o, &x) in out.iter_mut().zip(&wide) {
                            *o = x.clamp(-32768, 32767) as i16;
                        }
                    }
                    planes_from_s16(&out, ch, self.format)
                };
                (data, pcm.len() / ch, pts)
            }
        };
        if kept == 0 {
            return;
        }
        self.queue.push_back(AudioFrame {
            samples: kept as u32,
            pts,
            data,
        });
    }
}

impl oxideav_core::Decoder for OpusStreamDecoder {
    fn codec_id(&self) -> &CodecId {
        &self.id
    }

    fn send_packet(&mut self, packet: &Packet) -> oxideav_core::Result<()> {
        // The float path feeds the float and S32 layouts, and also S16
        // when an RFC 7845 §5.1 output gain applies: the gain then
        // scales the unclipped signal and the integer conversion (soft
        // clipper or saturation) comes after it.
        let float = self.format_takes_float();
        if packet.data.is_empty() {
            // RFC 7845 §3 calls a zero-octet audio packet malformed;
            // this adapter deliberately conceals it as a lost packet
            // (RFC 6716 §4.4) instead of refusing it, so the output
            // timeline keeps its length (demuxers also hand over empty
            // payloads for packets lost in transit).
            let (pcm, ch) = match &mut self.engine {
                DecodeEngine::Single(dec) if float => {
                    let concealed = dec.conceal_loss_f32();
                    (PacketPcm::Float(concealed.pcm), concealed.channels)
                }
                DecodeEngine::Single(dec) => {
                    let concealed = dec.conceal_loss();
                    (PacketPcm::Int(concealed.pcm), concealed.channels)
                }
                DecodeEngine::Multi(dec) if float => {
                    let concealed = dec.conceal_loss_f32();
                    (PacketPcm::Float(concealed.pcm), concealed.channels)
                }
                DecodeEngine::Multi(dec) => {
                    let concealed = dec.conceal_loss();
                    (PacketPcm::Int(concealed.pcm), concealed.channels)
                }
            };
            self.queue_decoded(pcm, ch, packet);
            return Ok(());
        }
        let (pcm, ch) = match &mut self.engine {
            DecodeEngine::Single(dec) if float => {
                let audio = dec.decode_packet_f32(&packet.data).map_err(map_err)?;
                (PacketPcm::Float(audio.pcm), audio.channels)
            }
            DecodeEngine::Single(dec) => {
                let DecodedAudio { pcm, channels, .. } =
                    dec.decode_packet(&packet.data).map_err(map_err)?;
                (PacketPcm::Int(pcm), channels)
            }
            DecodeEngine::Multi(dec) if float => {
                let audio = dec.decode_packet_f32(&packet.data).map_err(map_err)?;
                (PacketPcm::Float(audio.pcm), audio.channels)
            }
            DecodeEngine::Multi(dec) => {
                let audio = dec.decode_packet(&packet.data).map_err(map_err)?;
                (PacketPcm::Int(audio.pcm), audio.channels)
            }
        };
        self.queue_decoded(pcm, ch, packet);
        Ok(())
    }

    fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
        match self.queue.pop_front() {
            Some(frame) => Ok(Frame::Audio(frame)),
            None if self.eof => Err(oxideav_core::Error::Eof),
            None => Err(oxideav_core::Error::NeedMore),
        }
    }

    fn flush(&mut self) -> oxideav_core::Result<()> {
        self.eof = true;
        Ok(())
    }

    fn output_params(&self) -> Option<CodecParameters> {
        // What the frames carry: fixed for the stream's lifetime (the
        // adapter remixes every packet onto one channel count and
        // resamples onto one rate), with the RFC 7845 §5.1 pre-skip
        // already removed.
        let mut p = CodecParameters::audio(self.id.clone());
        p.sample_rate = Some(self.rate);
        p.channels = Some(u16::from(self.channels));
        p.sample_format = Some(self.format);
        p.channel_layout = self.layout;
        // A container may state the same pre-skip as its own priming;
        // trimming it a second time would take real audio. Without an
        // `OpusHead` nothing was trimmed here, and the container's
        // count stays in force.
        if self.trims_pre_skip {
            p.gapless = GaplessInfo::new().with_priming(0);
        }
        Some(p)
    }

    fn reset(&mut self) -> oxideav_core::Result<()> {
        match &mut self.engine {
            DecodeEngine::Single(dec) => dec.reset(),
            DecodeEngine::Multi(dec) => dec.reset(),
        }
        self.queue.clear();
        self.eof = false;
        self.out_clip.reset();
        // The RFC 7845 §5.1 pre-skip applies once at stream start; a
        // seek resumes mid-stream, so it is NOT re-armed here (the
        // player discards its §4.6 pre-roll instead).
        Ok(())
    }
}

/// Registry factory: build an [`OpusStreamDecoder`] honouring the
/// stream's [`CodecParameters`] (extradata `OpusHead`, channel count,
/// sample rate / format). This is both the direct-call construction
/// path and the function [`crate::register`] installs as the codec's
/// [`oxideav_core::DecoderFactory`].
pub fn make_decoder(
    params: &CodecParameters,
) -> oxideav_core::Result<Box<dyn oxideav_core::Decoder>> {
    Ok(Box::new(OpusStreamDecoder::from_params(params)?))
}

// ─────────────────────────── encoder ───────────────────────────

/// Typed encoder options (RFC 6716 encoder-side knobs), parsed from
/// [`CodecParameters::options`] and declared to the registry via
/// [`oxideav_core::registry::CodecInfo::encoder_options`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct OpusEncoderOptions {
    /// §2.1 application profile steering the automatic mode /
    /// bandwidth decision: `"voip"`, `"audio"` (default), or
    /// `"lowdelay"` (CELT-only).
    pub application: String,
    /// §3.1 operating mode: `"auto"` (default — §2.1.1
    /// bitrate-driven, signal-adaptive unless `signal-adaptive=false`,
    /// with §4.5 transitions), `"silk"`, `"hybrid"`, or `"celt"`.
    pub mode: String,
    /// §2.1.3 audio bandwidth: `"auto"` (default — bitrate-driven),
    /// `"nb"`, `"mb"`, `"wb"`, `"swb"`, or `"fb"`.
    pub bandwidth: String,
    /// Packet duration in milliseconds: 2.5, 5, 10, 20 (default), 40,
    /// or 60 (40 / 60 ms are single SILK frames on the SILK-only mode
    /// and §3.2 code-3 packets of 20 ms frames on CELT / Hybrid).
    pub frame_ms: f32,
    /// §2.1.8 hard CBR (§3.2.5 code-3 padding to the exact
    /// per-packet byte target) instead of VBR.
    pub cbr: bool,
    /// §2.1.8 constrained VBR (bit-reservoir discipline) instead of
    /// unconstrained drift correction.
    pub constrained_vbr: bool,
    /// §2.1.9 discontinuous transmission.
    pub dtx: bool,
    /// §2.1.7 in-band FEC (§4.2.5 LBRR) on the SILK-bearing modes.
    pub fec: bool,
    /// §2.1.7 expected packet-loss percentage (0..=100; shapes LBRR).
    pub packet_loss: u32,
    /// §4.5.1 transition side information (redundant CELT frames at
    /// configuration switches; default on).
    pub redundancy: bool,
    /// §5.3.1 post-filter tapset election (CELT-only arm).
    pub tapset_election: bool,
    /// Complexity rung 0..=10 (`None` keeps the crate default, which
    /// is bit-identical to rung 4).
    pub complexity: Option<u32>,
    /// §5 signal-adaptive election under `mode=auto`: the encoder's
    /// own speech/music analyser and content-bandwidth estimate steer
    /// the mode / bandwidth decision (default on — measured to win on
    /// music, tones and mixed content at equal rate and to leave
    /// speech streams identical; see `tests/signal_adaptive_election.rs`).
    pub signal_adaptive: bool,
}

impl OpusEncoderOptions {
    /// Set `application`.
    #[must_use]
    pub fn with_application(mut self, application: String) -> Self {
        self.application = application;
        self
    }

    /// Set `mode`.
    #[must_use]
    pub fn with_mode(mut self, mode: String) -> Self {
        self.mode = mode;
        self
    }

    /// Set `bandwidth`.
    #[must_use]
    pub fn with_bandwidth(mut self, bandwidth: String) -> Self {
        self.bandwidth = bandwidth;
        self
    }

    /// Set `frame_ms`.
    #[must_use]
    pub fn with_frame_ms(mut self, frame_ms: f32) -> Self {
        self.frame_ms = frame_ms;
        self
    }

    /// Set `cbr`.
    #[must_use]
    pub fn with_cbr(mut self, cbr: bool) -> Self {
        self.cbr = cbr;
        self
    }

    /// Set `constrained_vbr`.
    #[must_use]
    pub fn with_constrained_vbr(mut self, constrained_vbr: bool) -> Self {
        self.constrained_vbr = constrained_vbr;
        self
    }

    /// Set `dtx`.
    #[must_use]
    pub fn with_dtx(mut self, dtx: bool) -> Self {
        self.dtx = dtx;
        self
    }

    /// Set `fec`.
    #[must_use]
    pub fn with_fec(mut self, fec: bool) -> Self {
        self.fec = fec;
        self
    }

    /// Set `packet_loss`.
    #[must_use]
    pub fn with_packet_loss(mut self, packet_loss: u32) -> Self {
        self.packet_loss = packet_loss;
        self
    }

    /// Set `redundancy`.
    #[must_use]
    pub fn with_redundancy(mut self, redundancy: bool) -> Self {
        self.redundancy = redundancy;
        self
    }

    /// Set `tapset_election`.
    #[must_use]
    pub fn with_tapset_election(mut self, tapset_election: bool) -> Self {
        self.tapset_election = tapset_election;
        self
    }

    /// Set `complexity`.
    #[must_use]
    pub fn with_complexity(mut self, complexity: Option<u32>) -> Self {
        self.complexity = complexity;
        self
    }

    /// Set `signal_adaptive`.
    #[must_use]
    pub fn with_signal_adaptive(mut self, signal_adaptive: bool) -> Self {
        self.signal_adaptive = signal_adaptive;
        self
    }
}

impl Default for OpusEncoderOptions {
    fn default() -> Self {
        Self {
            application: "audio".into(),
            mode: "auto".into(),
            bandwidth: "auto".into(),
            frame_ms: 20.0,
            cbr: false,
            constrained_vbr: false,
            dtx: false,
            fec: false,
            packet_loss: 0,
            redundancy: true,
            tapset_election: false,
            complexity: None,
            signal_adaptive: true,
        }
    }
}

impl oxideav_core::CodecOptionsStruct for OpusEncoderOptions {
    const SCHEMA: &'static [OptionField] = &[
        OptionField {
            name: "application",
            kind: OptionKind::Enum(&["voip", "audio", "lowdelay"]),
            default: OptionValue::String(String::new()),
            help: "application profile: voip, audio (default), or lowdelay",
        },
        OptionField {
            name: "mode",
            kind: OptionKind::Enum(&["auto", "silk", "hybrid", "celt"]),
            default: OptionValue::String(String::new()),
            help: "operating mode: auto (default, bitrate-driven), silk, hybrid, or celt",
        },
        OptionField {
            name: "bandwidth",
            kind: OptionKind::Enum(&["auto", "nb", "mb", "wb", "swb", "fb"]),
            default: OptionValue::String(String::new()),
            help: "audio bandwidth: auto (default), nb, mb, wb, swb, or fb",
        },
        OptionField {
            name: "frame-ms",
            kind: OptionKind::F32,
            default: OptionValue::F32(20.0),
            help: "packet duration in ms: 2.5, 5, 10, 20, 40, or 60 (40/60 pack 20 ms CELT/Hybrid frames)",
        },
        OptionField {
            name: "cbr",
            kind: OptionKind::Bool,
            default: OptionValue::Bool(false),
            help: "hard CBR (code-3 padding to the exact packet size) instead of VBR",
        },
        OptionField {
            name: "constrained-vbr",
            kind: OptionKind::Bool,
            default: OptionValue::Bool(false),
            help: "constrained VBR (bit-reservoir bound) instead of unconstrained",
        },
        OptionField {
            name: "dtx",
            kind: OptionKind::Bool,
            default: OptionValue::Bool(false),
            help: "discontinuous transmission (1-byte markers over silence)",
        },
        OptionField {
            name: "fec",
            kind: OptionKind::Bool,
            default: OptionValue::Bool(false),
            help: "in-band FEC (LBRR redundancy) on the SILK-bearing modes",
        },
        OptionField {
            name: "packet-loss",
            kind: OptionKind::U32,
            default: OptionValue::U32(0),
            help: "expected packet-loss percentage 0..=100 (shapes the FEC)",
        },
        OptionField {
            name: "redundancy",
            kind: OptionKind::Bool,
            default: OptionValue::Bool(true),
            help: "RFC 6716 §4.5.1 redundant CELT frames at configuration switches",
        },
        OptionField {
            name: "tapset-election",
            kind: OptionKind::Bool,
            default: OptionValue::Bool(false),
            help: "elect the post-filter tapset per frame by measured SNR",
        },
        OptionField {
            name: "complexity",
            kind: OptionKind::U32,
            default: OptionValue::U32(4),
            help: "complexity rung 0..=10 (default rung is bit-identical to 4)",
        },
        OptionField {
            name: "signal-adaptive",
            kind: OptionKind::Bool,
            default: OptionValue::Bool(true),
            help: "under mode=auto, let the speech/music analyser steer the mode and bandwidth (default on)",
        },
    ];

    fn apply(&mut self, key: &str, value: &OptionValue) -> oxideav_core::Result<()> {
        match key {
            "application" => self.application = value.as_str()?.to_ascii_lowercase(),
            "mode" => self.mode = value.as_str()?.to_ascii_lowercase(),
            "bandwidth" => self.bandwidth = value.as_str()?.to_ascii_lowercase(),
            "frame-ms" => self.frame_ms = value.as_f32()?,
            "cbr" => self.cbr = value.as_bool()?,
            "constrained-vbr" => self.constrained_vbr = value.as_bool()?,
            "dtx" => self.dtx = value.as_bool()?,
            "fec" => self.fec = value.as_bool()?,
            "packet-loss" => self.packet_loss = value.as_u32()?,
            "redundancy" => self.redundancy = value.as_bool()?,
            "tapset-election" => self.tapset_election = value.as_bool()?,
            "complexity" => self.complexity = Some(value.as_u32()?),
            "signal-adaptive" => self.signal_adaptive = value.as_bool()?,
            _ => unreachable!("guarded by SCHEMA"),
        }
        Ok(())
    }
}

/// The option keys that are this encoder's own.
///
/// A pipeline forwards the source track's container records to the
/// encoder as namespaced keys (`mkv.…`, `mp4.…`, `avi.…`); those are
/// not addressed to this codec and are skipped, exactly as the
/// decoder adapter disregards them. A bare key, or one under the
/// codec's own `opus.` namespace, is the encoder's and is validated
/// strictly (an unknown one is an error).
fn own_options(all: &oxideav_core::CodecOptions) -> oxideav_core::CodecOptions {
    let mut own = oxideav_core::CodecOptions::new();
    for (k, v) in all.iter() {
        match k.split_once('.') {
            None => own.insert(k, v),
            Some((ns, rest)) if ns.eq_ignore_ascii_case(CODEC_ID) => own.insert(rest, v),
            Some(_) => {}
        }
    }
    own
}

/// Encoder input sample rates (RFC 6716 §2: 8, 12, 16, 24 and 48 kHz).
/// Reduced-rate input is interpolated to the 48 kHz coding timeline by
/// [`crate::input_upsampler::InputUpsampler`] and the automatic
/// bandwidth decision is capped at the source's band limit.
pub const ENCODER_INPUT_RATES_HZ: &[u32] = &[8_000, 12_000, 16_000, 24_000, 48_000];

/// Audio bandwidth an input at `rate` Hz can carry (RFC 6716 §2.1.3
/// Table 1: NB 4 kHz, MB 6 kHz, WB 8 kHz, SWB 12 kHz, FB 20 kHz).
fn bandwidth_for_input_rate(rate: u32) -> crate::toc::Bandwidth {
    use crate::toc::Bandwidth;
    match rate {
        8_000 => Bandwidth::Nb,
        12_000 => Bandwidth::Mb,
        16_000 => Bandwidth::Wb,
        24_000 => Bandwidth::Swb,
        _ => Bandwidth::Fb,
    }
}

/// Decoder-side start-up samples the encoder's processing chain
/// introduces (the CELT MDCT overlap latency), declared as the RFC
/// 7845 §5.1 pre-skip in the composed `OpusHead`.
const ENCODE_PRE_SKIP: u16 = 120;

/// The decoder pre-roll RFC 7845 §4.6 recommends after a seek, in
/// 48 kHz samples (80 ms): a player that lands on an arbitrary packet
/// decodes this much audio before the target and discards it, so the
/// predictors have converged by the time output starts. Container
/// muxers that record a seek pre-roll for the track (a Matroska
/// `SeekPreRoll`, an ISO base media roll-distance sample group)
/// derive it from this value; it does not depend on the encoder
/// settings.
pub const SEEK_PRE_ROLL_SAMPLES: u32 = 3_840;

/// Sample layouts the encoder adapter accepts. The 16-bit layouts
/// reach the coder unchanged; the wider integer and the floating-point
/// layouts are handed over in floating point with no rounding to
/// 16 bits on the way (floats: nominal range ±1.0, non-finite values
/// read as silence, amplitudes beyond full scale limited).
pub const ENCODER_INPUT_FORMATS: &[SampleFormat] = &[
    SampleFormat::S16,
    SampleFormat::S16P,
    SampleFormat::F32,
    SampleFormat::F32P,
    SampleFormat::S32,
    SampleFormat::S32P,
    SampleFormat::F64,
    SampleFormat::F64P,
    SampleFormat::S24,
    SampleFormat::U8,
    SampleFormat::U8P,
    SampleFormat::S8,
];

/// Decode sample `i` of a plane in `format` onto the 16-bit amplitude
/// scale (see [`crate::pcm_sample`]).
#[inline]
fn read_scaled(plane: &[u8], i: usize, format: SampleFormat) -> f32 {
    match format {
        SampleFormat::U8 | SampleFormat::U8P => (f32::from(plane[i]) - 128.0) * 256.0,
        SampleFormat::S8 => f32::from(plane[i] as i8) * 256.0,
        SampleFormat::S16 | SampleFormat::S16P => {
            f32::from(i16::from_le_bytes([plane[2 * i], plane[2 * i + 1]]))
        }
        SampleFormat::S24 => {
            let b = &plane[3 * i..3 * i + 3];
            // Sign-extend the 24-bit value; 24 bits are exact in f32.
            let v = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
            v as f32 / 256.0
        }
        SampleFormat::S32 | SampleFormat::S32P => {
            let b = &plane[4 * i..4 * i + 4];
            (f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) / 65_536.0) as f32
        }
        SampleFormat::F32 | SampleFormat::F32P => {
            let b = &plane[4 * i..4 * i + 4];
            crate::pcm_sample::sanitize_unit_float(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        }
        SampleFormat::F64 | SampleFormat::F64P => {
            let b: [u8; 8] = plane[8 * i..8 * i + 8].try_into().expect("8 bytes");
            crate::pcm_sample::sanitize_unit_float(f64::from_le_bytes(b) as f32)
        }
        // Unreachable: the constructor admits only the layouts above.
        _ => 0.0,
    }
}

/// [`oxideav_core::Encoder`] adapter over the unified
/// [`crate::opus_encoder::OpusEncoder`]: audio frames (any layout of
/// [`ENCODER_INPUT_FORMATS`]) at 8 / 12 / 16 / 24 / 48 kHz in, one Opus packet per frame out, with the §2.1.1
/// bitrate-driven mode/bandwidth ladder and the §4.5 transition
/// machinery behind the `mode`/`bandwidth`/`application` options.
/// Build via [`make_encoder`].
#[derive(Debug)]
pub struct OpusStreamEncoder {
    id: CodecId,
    enc: crate::opus_encoder::OpusEncoder,
    out_params: CodecParameters,
    channels: usize,
    /// Samples per channel in one Opus frame (options-selected
    /// duration at 48 kHz).
    frame_samples: usize,
    /// Reduced-rate input → 48 kHz interpolator (`None` at 48 kHz).
    upsampler: Option<crate::input_upsampler::InputUpsampler>,
    /// Input sample rate in Hz.
    input_rate: u32,
    /// Input sample layout.
    format: SampleFormat,
    /// Interleaved 48 kHz samples (16-bit amplitude scale) awaiting a
    /// full frame.
    pending: Vec<f32>,
    /// Encoded packets not yet pulled by `receive_packet`.
    queue: VecDeque<Packet>,
    /// Timestamp of the first packet (1/48000 units): the first input
    /// frame's timestamp rescaled from the input rate, 0 without one.
    base_pts: Option<i64>,
    /// 48 kHz samples coded so far (whole packets).
    coded_samples: u64,
    /// Source samples received so far on the 48 kHz timeline
    /// (input samples × interpolation factor).
    source_samples: u64,
    /// RFC 7845 §5.1 pre-skip declared in the `OpusHead`.
    pre_skip: u16,
    flushed: bool,
}

impl OpusStreamEncoder {
    fn from_params(params: &CodecParameters) -> oxideav_core::Result<Self> {
        let input_rate = params.sample_rate.unwrap_or(OUTPUT_SAMPLE_RATE_HZ);
        if !ENCODER_INPUT_RATES_HZ.contains(&input_rate) {
            return Err(oxideav_core::Error::unsupported(format!(
                "opus encode: unsupported input sample rate {input_rate} Hz \
                 (8000 / 12000 / 16000 / 24000 / 48000; resample other rates first)"
            )));
        }
        let format = params.sample_format.unwrap_or(SampleFormat::S16);
        if !ENCODER_INPUT_FORMATS.contains(&format) {
            return Err(oxideav_core::Error::unsupported(format!(
                "opus encode: unsupported sample format {format:?}"
            )));
        }
        let channels = params.channels.unwrap_or(2);
        if channels == 0 || channels > 2 {
            return Err(oxideav_core::Error::unsupported(format!(
                "opus encode: {channels} channels unsupported (mono or stereo)"
            )));
        }
        let stereo = channels == 2;
        let opts: OpusEncoderOptions = oxideav_core::parse_options(&own_options(&params.options))?;
        let application = match opts.application.as_str() {
            "voip" => crate::opus_encoder::Application::Voip,
            "audio" => crate::opus_encoder::Application::Audio,
            "lowdelay" => crate::opus_encoder::Application::RestrictedLowDelay,
            other => {
                return Err(oxideav_core::Error::invalid(format!(
                    "opus encode: application '{other}' (voip / audio / lowdelay)"
                )));
            }
        };
        let forced_mode = match opts.mode.as_str() {
            "auto" => None,
            "silk" => Some(crate::toc::Mode::SilkOnly),
            "hybrid" => Some(crate::toc::Mode::Hybrid),
            "celt" => Some(crate::toc::Mode::CeltOnly),
            other => {
                return Err(oxideav_core::Error::invalid(format!(
                    "opus encode: mode '{other}' (auto / silk / hybrid / celt)"
                )));
            }
        };
        let forced_bandwidth = match opts.bandwidth.as_str() {
            "auto" => None,
            "nb" => Some(crate::toc::Bandwidth::Nb),
            "mb" => Some(crate::toc::Bandwidth::Mb),
            "wb" => Some(crate::toc::Bandwidth::Wb),
            "swb" => Some(crate::toc::Bandwidth::Swb),
            "fb" => Some(crate::toc::Bandwidth::Fb),
            other => {
                return Err(oxideav_core::Error::invalid(format!(
                    "opus encode: bandwidth '{other}' (auto / nb / mb / wb / swb / fb)"
                )));
            }
        };
        let frame_tenths = (opts.frame_ms * 10.0).round() as u16;
        if !matches!(frame_tenths, 25 | 50 | 100 | 200 | 400 | 600) {
            return Err(oxideav_core::Error::invalid(format!(
                "opus encode: frame-ms {} (2.5 / 5 / 10 / 20 / 40 / 60)",
                opts.frame_ms
            )));
        }
        // Default rate: 64 kb/s per channel, a comfortable fullband
        // music operating point for the §2.1.8 VBR controller.
        let bit_rate = params
            .bit_rate
            .unwrap_or(64_000 * channels as u64)
            .clamp(6_000, 510_000) as u32;
        let mut enc =
            crate::opus_encoder::OpusEncoder::new(channels as usize, application, bit_rate)
                .map_err(map_err)?;
        enc.set_frame_tenths_ms(frame_tenths).map_err(|_| {
            oxideav_core::Error::invalid(format!(
                "opus encode: frame-ms {} unsupported at this configuration",
                opts.frame_ms
            ))
        })?;
        enc.set_mode(forced_mode).map_err(|_| {
            oxideav_core::Error::invalid(format!(
                "opus encode: mode '{}' incompatible with frame-ms {}",
                opts.mode, opts.frame_ms
            ))
        })?;
        enc.set_bandwidth(forced_bandwidth);
        enc.set_vbr(!opts.cbr);
        enc.set_constrained_vbr(opts.constrained_vbr)
            .map_err(map_err)?;
        enc.set_dtx(opts.dtx);
        enc.set_fec(opts.fec);
        enc.set_packet_loss_perc(opts.packet_loss.min(100) as u8);
        enc.set_transition_redundancy(opts.redundancy);
        enc.set_tapset_election(opts.tapset_election);
        if let Some(c) = opts.complexity {
            enc.set_complexity(c.min(10) as u8);
        }
        enc.set_signal_adaptive(opts.signal_adaptive);
        enc.set_max_bandwidth(bandwidth_for_input_rate(input_rate));
        let frame_samples = enc.frame_samples();
        let upsampler = crate::input_upsampler::InputUpsampler::new(input_rate, channels as usize);
        // The interpolation filter delays the signal on the 48 kHz
        // timeline; the decoder discards that start-up too (RFC 7845
        // §5.1 pre-skip counts 48 kHz samples).
        let pre_skip = ENCODE_PRE_SKIP + upsampler.as_ref().map_or(0, |u| u.delay_samples() as u16);

        let head = OpusHead::new(
            1,
            channels as u8,
            pre_skip,
            // RFC 7845 §5.1: the original input rate, informational
            // for players that want to restore it on output.
            input_rate,
            0,
            0,
            crate::opus_head::ChannelMappingTable::new(
                1,
                if stereo { 1 } else { 0 },
                if stereo { vec![0, 1] } else { vec![0] },
            ),
        );
        // Family 0 synthesizes the mapping on parse; compose validates.
        let extradata = head
            .compose()
            .map_err(|e| oxideav_core::Error::invalid(format!("opus encode: {e}")))?;

        let mut out_params = CodecParameters::audio(codec_id());
        out_params.sample_rate = Some(OUTPUT_SAMPLE_RATE_HZ);
        out_params.channels = Some(channels);
        out_params.sample_format = Some(SampleFormat::S16);
        out_params.bit_rate = Some(u64::from(bit_rate));
        out_params.extradata = extradata;

        Ok(Self {
            id: codec_id(),
            enc,
            out_params,
            channels: channels as usize,
            frame_samples,
            upsampler,
            input_rate,
            format,
            pending: Vec::new(),
            queue: VecDeque::new(),
            base_pts: None,
            coded_samples: 0,
            source_samples: 0,
            pre_skip,
            flushed: false,
        })
    }

    /// The RFC 7845 §5.1 pre-skip (48 kHz samples) the stream's
    /// `OpusHead` declares: the encoder's start-up delay, which a
    /// decoder discards from the front of its output.
    pub fn pre_skip(&self) -> u16 {
        self.pre_skip
    }

    /// 48 kHz samples the packets emitted so far must present
    /// (pre-skip included): everything coded while the stream is
    /// open, and exactly pre-skip + source length once it is flushed
    /// — the RFC 7845 §4 granule position of the last packet.
    pub fn presented_samples(&self) -> u64 {
        if self.flushed {
            self.coded_samples
                .min(u64::from(self.pre_skip) + self.source_samples)
        } else {
            self.coded_samples
        }
    }

    /// Whether `format` carries at most 16 bits per sample.
    fn is_16_bit(format: SampleFormat) -> bool {
        matches!(
            format,
            SampleFormat::U8
                | SampleFormat::U8P
                | SampleFormat::S8
                | SampleFormat::S16
                | SampleFormat::S16P
        )
    }

    /// The input sample rate this encoder was built for (Hz).
    pub fn input_sample_rate(&self) -> u32 {
        self.input_rate
    }

    fn encode_ready_frames(&mut self) -> oxideav_core::Result<()> {
        let frame_len = self.frame_samples * self.channels;
        let mut start = 0;
        while self.pending.len() - start >= frame_len {
            let frame = &self.pending[start..start + frame_len];
            let bytes = self.enc.encode_frame_scaled_f32(frame).map_err(map_err)?;
            start += frame_len;
            let mut packet = Packet::new(
                0,
                TimeBase(Rational::new(1, OUTPUT_SAMPLE_RATE_HZ as i64)),
                bytes,
            );
            let pts = self.base_pts.unwrap_or(0) + self.coded_samples as i64;
            packet.pts = Some(pts);
            packet.dts = Some(pts);
            packet.duration = Some(self.frame_samples as i64);
            // Every Opus packet is a point a container can seek to:
            // nothing in a packet refers to a specific earlier packet,
            // and the decoder's adaptive state converges over the
            // RFC 7845 §4.6 pre-roll. Containers that mark random
            // access per packet (Matroska SimpleBlock key flag, ISO
            // base media sync samples) expect all of them marked.
            packet.flags.keyframe = true;
            self.coded_samples += self.frame_samples as u64;
            self.queue.push_back(packet);
        }
        self.pending.drain(..start);
        Ok(())
    }
}

impl oxideav_core::Encoder for OpusStreamEncoder {
    fn codec_id(&self) -> &CodecId {
        &self.id
    }

    fn output_params(&self) -> &CodecParameters {
        &self.out_params
    }

    fn send_frame(&mut self, frame: &Frame) -> oxideav_core::Result<()> {
        if self.flushed {
            return Err(oxideav_core::Error::invalid(
                "opus encode: send_frame after flush",
            ));
        }
        let audio = match frame {
            Frame::Audio(a) => a,
            _ => {
                return Err(oxideav_core::Error::invalid(
                    "opus encode: expected an audio frame",
                ));
            }
        };
        let format = self.format;
        let ch = self.channels;
        let n = audio.samples as usize;
        let width = format.bytes_per_sample();
        let planes = format.plane_count(ch as u16);
        let per_plane = if format.is_planar() { n } else { n * ch } * width;
        if audio.data.len() != planes || audio.data.iter().any(|p| p.len() != per_plane) {
            return Err(oxideav_core::Error::invalid(format!(
                "opus encode: {format:?} frame of {n} samples × {ch} channels needs \
                 {planes} plane(s) of {per_plane} bytes, got {:?}",
                audio.data.iter().map(Vec::len).collect::<Vec<_>>()
            )));
        }
        if self.base_pts.is_none() {
            // The stream's timeline starts where the first input
            // frame says it does (input timestamps count input-rate
            // samples; packets count 48 kHz samples).
            self.base_pts = Some(audio.pts.map_or(0, |p| {
                (i128::from(p) * i128::from(OUTPUT_SAMPLE_RATE_HZ) / i128::from(self.input_rate))
                    as i64
            }));
        }
        let factor = (OUTPUT_SAMPLE_RATE_HZ / self.input_rate) as u64;
        self.source_samples += n as u64 * factor;
        // Bring the frame onto the coder's interleaved float layout.
        let mut scaled = Vec::new();
        let dst: &mut Vec<f32> = if self.upsampler.is_some() {
            &mut scaled
        } else {
            &mut self.pending
        };
        dst.reserve(n * ch);
        if format.is_planar() {
            for i in 0..n {
                for plane in &audio.data {
                    dst.push(read_scaled(plane, i, format));
                }
            }
        } else {
            let plane = &audio.data[0];
            dst.extend((0..n * ch).map(|i| read_scaled(plane, i, format)));
        }
        if let Some(up) = self.upsampler.as_mut() {
            // Input that is 16-bit to begin with keeps the integer
            // interpolation result; anything wider stays unrounded.
            up.process_f32(&scaled, &mut self.pending, Self::is_16_bit(format));
        }
        self.encode_ready_frames()
    }

    fn receive_packet(&mut self) -> oxideav_core::Result<Packet> {
        match self.queue.pop_front() {
            Some(p) => Ok(p),
            None if self.flushed => Err(oxideav_core::Error::Eof),
            None => Err(oxideav_core::Error::NeedMore),
        }
    }

    fn flush(&mut self) -> oxideav_core::Result<()> {
        if !self.flushed {
            self.flushed = true;
            if self.source_samples == 0 {
                return Ok(());
            }
            if let Some(up) = self.upsampler.as_mut() {
                // Push the interpolator's tail (the last real input
                // still inside the filter) out with silence.
                let tail = vec![0f32; up.tail_input_samples() * self.channels];
                let round = Self::is_16_bit(self.format);
                up.process_f32(&tail, &mut self.pending, round);
            }
            // The decoder returns the source delayed by the pre-skip,
            // so the packets must cover pre-skip + source samples:
            // pad with silence up to the first packet boundary at or
            // past that point (a source that ends exactly on a packet
            // boundary still needs one more packet for its last
            // pre-skip samples).
            let needed = u64::from(self.pre_skip) + self.source_samples;
            let frame = self.frame_samples as u64;
            let packets = needed.div_ceil(frame);
            let total = (packets * frame - self.coded_samples) as usize * self.channels;
            if total > self.pending.len() {
                self.pending.resize(total, 0.0);
            }
            self.encode_ready_frames()?;
            self.pending.clear();
            // RFC 7845 §4.4 end trimming: the last packet presents
            // only the samples up to the end of the source, so its
            // duration is shortened to that (the packet itself still
            // decodes to a whole frame; a muxer turns the difference
            // into its end-trim record — the final Ogg granule
            // position, a Matroska DiscardPadding, a shortened last
            // sample).
            let trim = self.coded_samples.saturating_sub(needed);
            if trim > 0
                && let Some(last) = self.queue.back_mut()
            {
                last.duration = Some((frame - trim) as i64);
            }
        }
        Ok(())
    }
}

/// Registry factory: build an [`OpusStreamEncoder`] honouring the
/// stream's [`CodecParameters`] (channel count, bit rate, sample rate /
/// format). This is both the direct-call construction path and the
/// function [`crate::register`] installs as the codec's
/// [`oxideav_core::EncoderFactory`].
pub fn make_encoder(
    params: &CodecParameters,
) -> oxideav_core::Result<Box<dyn oxideav_core::Encoder>> {
    Ok(Box::new(OpusStreamEncoder::from_params(params)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{Decoder as _, Encoder as _};

    fn audio_params(channels: u16) -> CodecParameters {
        let mut p = CodecParameters::audio(codec_id());
        p.channels = Some(channels);
        p
    }

    #[test]
    fn decoder_rejects_wrong_rate_and_format() {
        let mut p = audio_params(1);
        p.sample_rate = Some(44_100);
        assert!(make_decoder(&p).is_err());
        let mut p = audio_params(1);
        p.sample_format = Some(SampleFormat::U8);
        assert!(make_decoder(&p).is_err());
    }

    #[test]
    fn decoder_requires_mapping_for_many_channels() {
        assert!(make_decoder(&audio_params(6)).is_err());
    }

    #[test]
    fn extradata_channel_conflict_is_rejected() {
        // Minimal family-0 stereo OpusHead vs params claiming mono.
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.extend_from_slice(&[1, 2]);
        head.extend_from_slice(&312u16.to_le_bytes());
        head.extend_from_slice(&48_000u32.to_le_bytes());
        head.extend_from_slice(&[0, 0, 0]);
        let mut p = audio_params(1);
        p.extradata = head;
        assert!(make_decoder(&p).is_err());
    }

    #[test]
    fn encoder_decoder_roundtrip_tone() {
        // 100 ms of a 440 Hz tone through the registry-facing encoder
        // and back through the registry-facing decoder.
        let params = audio_params(1);
        let mut enc = OpusStreamEncoder::from_params(&params).expect("encoder");
        let samples = 4_800usize;
        let pcm: Vec<i16> = (0..samples)
            .map(|i| (8_000.0 * (std::f64::consts::TAU * 440.0 * i as f64 / 48_000.0).sin()) as i16)
            .collect();
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for s in &pcm {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        enc.send_frame(&Frame::Audio(AudioFrame {
            samples: samples as u32,
            pts: Some(0),
            data: vec![bytes],
        }))
        .expect("send");
        enc.flush().expect("flush");

        let mut dec_params = audio_params(1);
        dec_params.extradata = enc.output_params().extradata.clone();
        let mut dec = OpusStreamDecoder::from_params(&dec_params).expect("decoder");
        let mut decoded = 0usize;
        let mut presented = 0i64;
        let mut energy = 0f64;
        loop {
            let packet = match enc.receive_packet() {
                Ok(p) => p,
                Err(oxideav_core::Error::Eof) => break,
                Err(e) => panic!("receive_packet: {e}"),
            };
            assert!(packet.flags.keyframe);
            presented += packet.duration.expect("duration");
            dec.send_packet(&packet).expect("decode");
            while let Ok(Frame::Audio(f)) = dec.receive_frame() {
                decoded += f.samples as usize;
                for b in f.data[0].as_chunks::<2>().0 {
                    let v = f64::from(i16::from_le_bytes([b[0], b[1]]));
                    energy += v * v;
                }
            }
        }
        // The packets present pre-skip + source samples: six 20 ms
        // packets, the last one trimmed to its first 120 samples.
        assert_eq!(presented, 4_800 + i64::from(ENCODE_PRE_SKIP));
        assert_eq!(decoded, samples);
        assert!(energy > 0.0, "decoded audio must carry signal");
    }

    /// Encode `secs` of a `freq` Hz mono tone at `rate` and decode it
    /// at 48 kHz: returns (encoder, decoded 48 kHz samples).
    fn reduced_rate_roundtrip(rate: u32, freq: f64, secs: f64) -> (OpusStreamEncoder, Vec<i16>) {
        let mut params = audio_params(1);
        params.sample_rate = Some(rate);
        let mut enc = OpusStreamEncoder::from_params(&params).expect("encoder");
        let n = (rate as f64 * secs) as usize;
        let mut bytes = Vec::with_capacity(n * 2);
        for i in 0..n {
            let v =
                (10_000.0 * (std::f64::consts::TAU * freq * i as f64 / rate as f64).sin()) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        enc.send_frame(&Frame::Audio(AudioFrame {
            samples: n as u32,
            pts: Some(0),
            data: vec![bytes],
        }))
        .expect("send");
        enc.flush().expect("flush");
        let mut dec_params = audio_params(1);
        dec_params.extradata = enc.output_params().extradata.clone();
        let mut dec = OpusStreamDecoder::from_params(&dec_params).expect("decoder");
        let mut out = Vec::new();
        while let Ok(packet) = enc.receive_packet() {
            dec.send_packet(&packet).expect("decode");
            while let Ok(Frame::Audio(f)) = dec.receive_frame() {
                out.extend(
                    f.data[0]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| i16::from_le_bytes([b[0], b[1]])),
                );
            }
        }
        (enc, out)
    }

    #[test]
    fn encoder_accepts_every_rfc6716_input_rate() {
        for rate in [8_000u32, 12_000, 16_000, 24_000, 48_000] {
            let (enc, out) = reduced_rate_roundtrip(rate, 440.0, 0.5);
            assert_eq!(enc.input_sample_rate(), rate);
            let head = OpusHead::parse(&enc.output_params().extradata).expect("OpusHead");
            assert_eq!(head.input_sample_rate, rate, "OpusHead input rate");
            assert_eq!(enc.output_params().sample_rate, Some(OUTPUT_SAMPLE_RATE_HZ));
            assert_eq!(out.len(), 24_000, "{rate} Hz");
        }
        let mut p = audio_params(1);
        p.sample_rate = Some(44_100);
        assert!(OpusStreamEncoder::from_params(&p).is_err());
    }

    /// A reduced-rate tone decodes at 48 kHz as the same tone, aligned
    /// to the input by the declared pre-skip (the interpolator's delay
    /// is folded into it).
    #[test]
    fn reduced_rate_tone_is_aligned_and_at_the_right_pitch() {
        let freq = 1_000.0;
        for rate in [8_000u32, 16_000, 24_000] {
            let (_, out) = reduced_rate_roundtrip(rate, freq, 0.5);
            // Correlate against the ideal 48 kHz tone over a stable
            // window: a correct pitch and alignment give a high
            // normalised correlation at lag 0.
            let (mut xy, mut xx, mut yy) = (0f64, 0f64, 0f64);
            for (i, &v) in out.iter().enumerate().take(20_000).skip(4_000) {
                let want = (std::f64::consts::TAU * freq * i as f64 / 48_000.0).sin();
                let got = f64::from(v);
                xy += want * got;
                xx += want * want;
                yy += got * got;
            }
            let corr = xy / (xx * yy).sqrt();
            assert!(corr > 0.95, "{rate} Hz: correlation {corr:.3}");
        }
    }
}
