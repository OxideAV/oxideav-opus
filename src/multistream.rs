//! Opus multistream packet handling — RFC 7845 §3 + §5.1.1.
//!
//! A multichannel Ogg-Opus stream encodes its `M + N` decoded channels
//! as `N` independent Opus streams (the first `M` of which are stereo).
//! Every Ogg packet therefore carries `N` separate Opus packets glued
//! together. RFC 7845 §3 (pp. 4–5) pins the layout:
//!
//! > The first (N − 1) Opus packets, if any, are packed one after
//! > another into the Ogg packet, using the self-delimiting framing from
//! > Appendix B of \[RFC6716\]. The remaining Opus packet is packed at
//! > the end of the Ogg packet using the regular, undelimited framing
//! > from Section 3 of \[RFC6716\].
//!
//! This module performs that split — and only the split. It takes a
//! whole multistream packet plus the stream count `N` (from the
//! [`crate::opus_head::ChannelMappingTable`]) and recovers the `N`
//! per-stream Opus packet byte-slices, each of which is a complete Opus
//! packet directly decodable by [`crate::decoder::OpusDecoder`].
//!
//! The actual per-stream decode + channel-map mixing is composed on top
//! of this split by the multistream decoder; keeping the split as a pure
//! function makes it independently testable against the §3 framing
//! rules.
//!
//! ## Provenance
//!
//! RFC 7845 §3 (pp. 4–5) for the N-packet layout and §5.1.1 for `N`.
//! The self-delimiting framing it relies on is RFC 6716 Appendix B,
//! already implemented in [`crate::framing_self_delim`]. No external
//! library source is consulted.

use crate::Error;
use crate::framing_self_delim::parse_self_delimited;
use crate::opus_head::{ChannelMappingTable, DemixingMatrix, OpusHead, OpusHeadError};

/// The audio data packet size RFC 7845 §6 expects every implementation
/// to handle, per Opus stream: 61,440 octets.
///
/// §6 derives it from 120 ms of 20 ms stereo CELT frames
/// ((7,664 × 8 − 2) octets for the 8 streams of the largest family-1
/// layout, rounded up to a multiple of 1,024). See
/// [`ogg_audio_packet_limit`].
pub const MAX_AUDIO_PACKET_BYTES_PER_STREAM: usize = 61_440;

/// The RFC 7845 §6 size limit for one Ogg Opus audio data packet
/// carrying `stream_count` Opus streams: 61,440 octets per stream
/// ([`MAX_AUDIO_PACKET_BYTES_PER_STREAM`] × `N`; a zero count is
/// treated as one stream).
///
/// §6: "Demuxers SHOULD treat audio data packets as invalid (treat them
/// as if they were malformed Opus packets with an invalid TOC sequence)
/// if they are larger than 61,440 octets per Opus stream, unless they
/// have a specific reason for allowing extra padding", and "MUST avoid
/// attempting to allocate excessive amounts of memory when presented
/// with a very large packet". Such a packet necessarily carries more
/// padding than CBR needs.
///
/// This is a demuxer-side check: the decoders here accept any packet
/// RFC 6716 allows, whatever its size. A demuxer reassembling a packet
/// from Ogg pages can stop buffering once it passes this limit, drop
/// the packet, and conceal it like a malformed one
/// ([`MultistreamDecoder::conceal_loss`]).
pub fn ogg_audio_packet_limit(stream_count: u8) -> usize {
    MAX_AUDIO_PACKET_BYTES_PER_STREAM * usize::from(stream_count.max(1))
}

/// One stream's raw Opus packet bytes within a multistream packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StreamPacket<'a> {
    /// The complete Opus packet bytes for this stream. For the first
    /// `N − 1` streams these are the bytes the self-delimited parser
    /// claimed *minus* the Appendix-B extra length fields — i.e. a
    /// reconstructed regular packet is NOT produced here; instead this
    /// slice is the self-delimited packet's full extent (TOC through its
    /// frames), which a stream decoder consumes via the self-delimited
    /// entry point. The final stream's slice is the undelimited
    /// remainder.
    pub bytes: &'a [u8],
    /// `true` if this stream's bytes use RFC 6716 Appendix-B
    /// self-delimited framing (the first `N − 1` streams); `false` for
    /// the final stream, which uses the regular §3 framing.
    pub self_delimited: bool,
}

impl<'a> StreamPacket<'a> {
    /// Build `StreamPacket` from every field, in declaration order.
    pub fn new(bytes: &'a [u8], self_delimited: bool) -> Self {
        Self {
            bytes,
            self_delimited,
        }
    }
}

/// Split a multistream Opus packet into its `N` per-stream packets.
///
/// `stream_count` is `N` from the channel-mapping table; it MUST be
/// ≥ 1 (RFC 7845 §5.1.1 item 1 forbids zero). The first `N − 1` streams
/// are parsed with the Appendix-B self-delimited framing to find each
/// one's exact byte extent; the final stream is the undelimited
/// remainder.
///
/// Returns [`Error::MalformedPacket`] if `stream_count` is zero, if a
/// self-delimited sub-packet is malformed, or if the self-delimited
/// prefixes overrun the buffer leaving nothing for the final stream.
///
/// This is the framing split only: it does not check the §3
/// equal-duration rule (nor parse the final stream). The decoder
/// ([`MultistreamDecoder::decode_packet`]) applies that rule on top —
/// equal total duration, the same one [`assemble_multistream_packet`]
/// enforces.
pub fn split_multistream_packet(
    packet: &[u8],
    stream_count: u8,
) -> Result<Vec<StreamPacket<'_>>, Error> {
    if stream_count == 0 {
        return Err(Error::MalformedPacket);
    }
    let n = stream_count as usize;
    let mut streams = Vec::with_capacity(n);
    let mut offset = 0usize;

    // The first N − 1 streams use self-delimited framing; consume each
    // one and advance past it.
    for _ in 0..(n - 1) {
        if offset >= packet.len() {
            // Ran out of bytes before reaching the final stream.
            return Err(Error::MalformedPacket);
        }
        let parsed = parse_self_delimited(&packet[offset..])?;
        let consumed = parsed.consumed;
        // `parse_self_delimited` guarantees `consumed ≥ 1` on success.
        streams.push(StreamPacket {
            bytes: &packet[offset..offset + consumed],
            self_delimited: true,
        });
        offset += consumed;
    }

    // The final stream is the undelimited remainder. RFC 7845 §3 +
    // RFC 6716 §3.4 R1: a zero-octet final Opus packet is malformed.
    if offset >= packet.len() {
        return Err(Error::MalformedPacket);
    }
    streams.push(StreamPacket {
        bytes: &packet[offset..],
        self_delimited: false,
    });

    Ok(streams)
}

/// Assemble `N` regular (undelimited) per-stream Opus packets into one
/// multistream packet — the write-side mirror of
/// [`split_multistream_packet`] (RFC 7845 §3).
///
/// Per §3 the first `N − 1` packets are re-framed with the RFC 6716
/// Appendix-B self-delimiting framing
/// ([`crate::packet_compose::compose_self_delimited`]) and packed one
/// after another; the final packet is appended verbatim with its
/// regular framing. Each input must parse as a complete Opus packet,
/// and every input must have the same total duration (frame duration
/// × frame count): RFC 7845 §3, "All of the Opus packets in a single
/// Ogg packet MUST be constrained to have the same duration". Their
/// modes, bandwidths, frame sizes and frame counts may differ (e.g. one
/// 20 ms CELT frame beside two 10 ms SILK frames) — the same rule
/// [`MultistreamDecoder::decode_packet`] applies when decoding.
///
/// A code-3 prefix packet is re-framed with its parsed padding
/// preserved and CBR/VBR chosen from its frame lengths (uniform →
/// CBR), so the self-delimited form is a valid §3.2-equivalent
/// encoding of the same frames — byte-identity with the original
/// code-3 header is not guaranteed for a VBR packet whose lengths
/// happen to be uniform, but the parsed content always is identical.
///
/// Returns [`Error::MalformedPacket`] on an empty stream list or a
/// duration mismatch, and the parse error of any unparsable input.
pub fn assemble_multistream_packet(packets: &[&[u8]]) -> Result<Vec<u8>, Error> {
    use crate::frames::OpusPacket;
    use crate::packet_compose::compose_self_delimited;

    let n = packets.len();
    if n == 0 {
        return Err(Error::MalformedPacket);
    }
    // §3: every stream's packet must carry the same total duration.
    let mut duration_tenths_ms: Option<u32> = None;
    let mut out = Vec::new();
    for (idx, &packet) in packets.iter().enumerate() {
        let parsed = OpusPacket::parse(packet)?;
        let d = packet_duration_tenths_ms(&parsed);
        if *duration_tenths_ms.get_or_insert(d) != d {
            return Err(Error::MalformedPacket);
        }
        if idx + 1 < n {
            // Prefix stream: re-frame self-delimited. CBR/VBR and
            // padding only apply to a code-3 packet, chosen from its
            // parsed frame lengths / padding.
            let frames = parsed.frames();
            let (vbr, padding) =
                if parsed.toc.frame_count_code == crate::toc::FrameCountCode::Arbitrary {
                    (
                        frames.iter().any(|f| f.len() != frames[0].len()),
                        parsed.padding,
                    )
                } else {
                    (false, 0)
                };
            let sd = compose_self_delimited(packet[0], frames, vbr, padding)?;
            out.extend_from_slice(&sd);
        } else {
            // Final stream: regular framing, verbatim.
            out.extend_from_slice(packet);
        }
    }
    Ok(out)
}

/// A stateful multistream (multichannel) Opus decoder — RFC 7845 §3 +
/// §5.1.1.
///
/// Wraps `N` independent [`crate::decoder::OpusDecoder`] instances (one
/// per coded stream) and the [`ChannelMappingTable`] that ties their
/// outputs to the stream's `C` output channels. Each Ogg packet is split
/// by [`split_multistream_packet`], every sub-stream is decoded by its
/// own decoder (so each carries its own inter-frame state), and the
/// per-stream PCM is assembled into the `C`-channel interleaved output
/// per the §5.1.1 mapping rule:
///
/// * `index < 2*M` → output is decoded channel `index` of coupled
///   (stereo) stream `index / 2` — left if `index` even, right if odd.
/// * `2*M ≤ index < 255` → output is mono stream `index − M`.
/// * `index == 255` → pure silence.
///
/// The same decoded channel MAY be routed to several output channels;
/// some decoded channels MAY be unused — the §5.1.1 mapping is arbitrary.
///
/// Each stream is decoded at its §5.1.1 item 2 width — stereo for the
/// first `M` (coupled) streams, mono for the rest — regardless of the
/// per-packet §3.1 stereo flag, by a decoder of that fixed width
/// ([`crate::decoder::OpusDecoder::set_output_channels`]): a mono
/// packet in a coupled stream feeds both channels (each keeping its own
/// synthesis state across the switch), a stereo packet in a mono
/// stream is folded down, as the RFC 6716 Appendix A decoder does.
///
/// For mapping family 3 (RFC 8486 §3.2) a [`DemixingMatrix`] replaces
/// the routing: the `C` outputs are the matrix times the `M + N`
/// decoded channels. [`Self::from_head`] and [`Self::from_head_packet`]
/// apply the matrix of a parsed header ([`OpusHead::demixing`]);
/// [`Self::set_demixing_matrix`] sets one by hand. Without a matrix a
/// family-3 table (all indices 255) decodes to silence.
#[derive(Debug)]
pub struct MultistreamDecoder {
    mapping: ChannelMappingTable,
    /// One decoder per coded stream (length `N`). The first `M` are
    /// coupled (stereo) streams; the rest are mono.
    decoders: Vec<crate::decoder::OpusDecoder>,
    /// The RFC 8486 §3.2 demixing matrix, validated against `mapping`.
    demixing: Option<DemixingMatrix>,
}

impl MultistreamDecoder {
    /// Build a decoder for the given §5.1.1 channel-mapping table,
    /// producing 48 kHz output.
    ///
    /// The table is not validated here; [`Self::decode_packet`] rejects
    /// a table that fails [`ChannelMappingTable::validate`].
    pub fn new(mapping: ChannelMappingTable) -> Self {
        Self::with_output_rate(mapping, crate::decoder::OUTPUT_SAMPLE_RATE_HZ)
            .expect("48 kHz is always supported")
    }

    /// Build a decoder for the given mapping table at any §4.2.9
    /// supported output rate (8 / 12 / 16 / 24 / 48 kHz): every
    /// sub-stream decoder runs at the reduced rate (RFC 6716 §4.2.9 /
    /// the reduced-rate CELT construction), so the assembled
    /// `C`-channel output shares one output-rate timeline. Returns
    /// `None` for an unsupported rate.
    pub fn with_output_rate(mapping: ChannelMappingTable, output_rate_hz: u32) -> Option<Self> {
        let n = mapping.stream_count as usize;
        let coupled = mapping.coupled_count as usize;
        // Each stream decodes at its §5.1.1 item 2 width (stereo for
        // the coupled ones, mono for the rest) with the per-channel
        // state of a decoder of that width, so a packet whose §3.1
        // channel count differs folds onto it the way the RFC 6716
        // Appendix A decoder folds it.
        let decoders = (0..n)
            .map(|s| {
                let mut dec = crate::decoder::OpusDecoder::with_output_rate(output_rate_hz)?;
                dec.set_output_channels(Some(if s < coupled {
                    crate::toc::ChannelMapping::Stereo
                } else {
                    crate::toc::ChannelMapping::Mono
                }));
                Some(dec)
            })
            .collect::<Option<Vec<_>>>()?;
        Some(MultistreamDecoder {
            mapping,
            decoders,
            demixing: None,
        })
    }

    /// Build a 48 kHz decoder straight from identification header
    /// bytes, including a family-3 stream's demixing matrix (RFC 8486
    /// §3.2, read with [`DemixingMatrix::from_head_packet`]).
    ///
    /// Fails with the [`OpusHead::parse`] error, or with
    /// [`OpusHeadError::UnsupportedMappingFamily`] for a family this
    /// crate does not recognise
    /// ([`OpusHead::is_defined_mapping_family`]): RFC 8486 §5.2 says a
    /// demuxer "SHOULD NOT attempt to decode the packets" of such a
    /// stream.
    pub fn from_head_packet(packet: &[u8]) -> Result<Self, OpusHeadError> {
        let head = OpusHead::parse(packet)?;
        if !head.is_defined_mapping_family() {
            return Err(OpusHeadError::UnsupportedMappingFamily {
                family: head.mapping_family,
            });
        }
        let mut dec = Self::new(head.mapping.clone());
        dec.set_demixing_matrix(head.demixing)?;
        Ok(dec)
    }

    /// Build a multistream decoder straight from a parsed
    /// [`OpusHead`] identification header, applying its family-3
    /// demixing matrix ([`OpusHead::demixing`]) when it has one. A
    /// matrix that does not fit the header's table (possible only for a
    /// hand-built `OpusHead`; [`OpusHead::parse`] validates it) is left
    /// out, as [`Self::set_demixing_matrix`] would refuse it.
    pub fn from_head(head: &OpusHead) -> Self {
        let mut dec = Self::new(head.mapping.clone());
        let _ = dec.set_demixing_matrix(head.demixing.clone());
        dec
    }

    /// [`Self::from_head`] at a reduced output rate.
    pub fn from_head_with_output_rate(head: &OpusHead, output_rate_hz: u32) -> Option<Self> {
        let mut dec = Self::with_output_rate(head.mapping.clone(), output_rate_hz)?;
        let _ = dec.set_demixing_matrix(head.demixing.clone());
        Some(dec)
    }

    /// The output sample rate in Hz this decoder produces.
    pub fn output_rate_hz(&self) -> u32 {
        self.decoders
            .first()
            .map(|d| d.output_rate_hz())
            .unwrap_or(crate::decoder::OUTPUT_SAMPLE_RATE_HZ)
    }

    /// The §5.1.1 channel-mapping table this decoder was built with.
    pub fn mapping(&self) -> &ChannelMappingTable {
        &self.mapping
    }

    /// Install (or with `None`, remove) the RFC 8486 §3.2 demixing
    /// matrix of a mapping-family-3 stream. While one is set every
    /// decoded or concealed packet's `C` outputs are `S = D X`: output
    /// `c` is `Σₖ D[c][k] · X[k]` over the `M + N` decoded channels `X`
    /// in §5.1.1 index order, with `D` in Q15 (coefficient / 32768).
    /// The 16-bit output rounds each sum to nearest and saturates it to
    /// the `i16` range; the float output is not clipped.
    ///
    /// The matrix must fit this decoder's table
    /// ([`DemixingMatrix::validate_for`]: `C` rows, `M + N` columns, a
    /// table of all-255 indices); otherwise the error is returned and
    /// nothing changes.
    pub fn set_demixing_matrix(
        &mut self,
        matrix: Option<DemixingMatrix>,
    ) -> Result<(), OpusHeadError> {
        if let Some(m) = &matrix {
            m.validate_for(&self.mapping)?;
        }
        self.demixing = matrix;
        Ok(())
    }

    /// The demixing matrix in use, if any ([`Self::set_demixing_matrix`]).
    pub fn demixing_matrix(&self) -> Option<&DemixingMatrix> {
        self.demixing.as_ref()
    }

    /// Turn the output soft clipper of every stream's decoder on (the
    /// default) or off; see [`crate::OpusDecoder::set_soft_clip`].
    pub fn set_soft_clip(&mut self, enabled: bool) {
        for dec in &mut self.decoders {
            dec.set_soft_clip(enabled);
        }
    }

    /// Disable (or re-enable) the CELT intensity-stereo phase inversion
    /// in every stream's decoder (RFC 8251 §10); see
    /// [`crate::OpusDecoder::set_phase_inversion_disabled`].
    pub fn set_phase_inversion_disabled(&mut self, disabled: bool) {
        for dec in &mut self.decoders {
            dec.set_phase_inversion_disabled(disabled);
        }
    }

    /// Number of output channels `C`.
    pub fn output_channels(&self) -> u8 {
        self.mapping.output_channels()
    }

    /// Reset every per-stream decoder (the §4.5.2 decoder reset, e.g.
    /// after a container seek).
    pub fn reset(&mut self) {
        for d in &mut self.decoders {
            d.reset();
        }
    }

    /// The RFC 6716 §6 final range decoder state of the last decoded
    /// packet: the per-stream values
    /// ([`crate::decoder::OpusDecoder::final_range`]) combined by
    /// exclusive-or, the same way one frame's main and redundant
    /// coders combine.
    pub fn final_range(&self) -> u32 {
        self.decoders.iter().fold(0, |acc, d| acc ^ d.final_range())
    }

    /// Decode one multistream Ogg packet into `C`-channel interleaved
    /// 48 kHz PCM.
    ///
    /// Splits the packet into its `N` per-stream Opus packets, decodes
    /// each through its own decoder, and assembles the `C` output
    /// channels per the §5.1.1 mapping. Index-255 output channels are
    /// filled with silence.
    ///
    /// Every sub-packet is parsed and checked *before* any decoder
    /// state is touched, so a rejected packet leaves the decoder exactly
    /// as it was. Returns [`Error::MalformedPacket`] when:
    ///
    /// * the mapping table breaks a §5.1.1 MUST
    ///   ([`ChannelMappingTable::validate`]);
    /// * the split fails (a zero-octet packet — RFC 7845 §3 requires
    ///   treating it as malformed — a malformed self-delimited prefix, or
    ///   no bytes left for the final stream);
    /// * a sub-packet violates RFC 6716 §3.2 (reported as that error);
    /// * the sub-packets do not all have the first one's duration (RFC
    ///   7845 §3: "All of the Opus packets in a single Ogg packet MUST be
    ///   constrained to have the same duration", and a packet that
    ///   differs SHOULD be treated as having an invalid TOC sequence).
    ///
    /// Per §5.1.1 item 2 the first `M` streams decode as stereo and the
    /// rest as mono whatever each packet's own §3.1 stereo flag says:
    /// a mono packet in a coupled stream feeds both of its channels, and
    /// a stereo packet in a mono stream is folded down to one channel
    /// (RFC 6716 §2.1.2), each with the state handling of the Appendix A
    /// decoder opened at the stream's width.
    pub fn decode_packet(&mut self, packet: &[u8]) -> Result<MultistreamAudio, Error> {
        let streams = self.checked_split(packet)?;
        let mut decoded = Vec::with_capacity(streams.len());
        for (s, stream) in streams.iter().enumerate() {
            let dec = &mut self.decoders[s];
            let audio = if stream.self_delimited {
                dec.decode_self_delimited_packet(stream.bytes)
            } else {
                dec.decode_packet(stream.bytes)
            }
            .map_err(|_| Error::MalformedPacket)?;
            decoded.push(audio);
        }
        Ok(self.assemble(decoded))
    }

    /// [`Self::decode_packet`] with floating-point output: every stream
    /// decodes through [`crate::decoder::OpusDecoder::decode_packet_f32`]
    /// (or its self-delimited twin), and the per-stream float audio is
    /// assembled through the §5.1.1 mapping exactly like the 16-bit
    /// output — coupled streams first, a stereo packet in a mono stream
    /// averaged to one channel, index 255 silent. Full scale is ±1.0
    /// and nothing is clipped (see
    /// [`crate::decoder::OpusDecoder::decode_packet_f32`]).
    ///
    /// The same up-front checks apply and fail the same way, leaving
    /// the decoder untouched. The decoder state advances exactly as for
    /// [`Self::decode_packet`], so the two may be mixed within a stream.
    pub fn decode_packet_f32(&mut self, packet: &[u8]) -> Result<MultistreamAudioF32, Error> {
        let streams = self.checked_split(packet)?;
        let mut decoded = Vec::with_capacity(streams.len());
        for (s, stream) in streams.iter().enumerate() {
            let dec = &mut self.decoders[s];
            let audio = if stream.self_delimited {
                dec.decode_self_delimited_packet_f32(stream.bytes)
            } else {
                dec.decode_packet_f32(stream.bytes)
            }
            .map_err(|_| Error::MalformedPacket)?;
            decoded.push(audio);
        }
        Ok(self.assemble_f32(decoded))
    }

    /// Validate the mapping table, split `packet` into its `N` streams,
    /// and check every sub-packet plus the §3 equal-duration rule from
    /// the TOC sequences alone — before any decoder state is touched.
    fn checked_split<'a>(&self, packet: &'a [u8]) -> Result<Vec<StreamPacket<'a>>, Error> {
        self.mapping
            .validate()
            .map_err(|_| Error::MalformedPacket)?;
        let streams = split_multistream_packet(packet, self.mapping.stream_count)?;
        let mut duration_tenths_ms: Option<u32> = None;
        for stream in &streams {
            let parsed = if stream.self_delimited {
                parse_self_delimited(stream.bytes)?.packet
            } else {
                crate::frames::OpusPacket::parse(stream.bytes)?
            };
            let d = packet_duration_tenths_ms(&parsed);
            if *duration_tenths_ms.get_or_insert(d) != d {
                return Err(Error::MalformedPacket);
            }
        }
        Ok(streams)
    }

    /// Conceal one lost multistream packet: every stream's decoder runs
    /// its loss concealment ([`crate::decoder::OpusDecoder::conceal_loss`])
    /// and the results are assembled through the §5.1.1 mapping exactly
    /// like a decoded packet. The concealed duration is the last decoded
    /// packet's (20 ms with no history).
    ///
    /// Use this where a packet is missing from the stream (e.g. a gap a
    /// demuxer could not repair per RFC 7845 §4.1), so the output keeps
    /// its timeline. An invalid mapping table yields silence.
    pub fn conceal_loss(&mut self) -> MultistreamAudio {
        let decoded = self.decoders.iter_mut().map(|d| d.conceal_loss()).collect();
        self.assemble(decoded)
    }

    /// [`Self::conceal_loss`] with floating-point output: every stream
    /// runs [`crate::decoder::OpusDecoder::conceal_loss_f32`] and the
    /// results are assembled like [`Self::decode_packet_f32`].
    pub fn conceal_loss_f32(&mut self) -> MultistreamAudioF32 {
        let decoded = self
            .decoders
            .iter_mut()
            .map(|d| d.conceal_loss_f32())
            .collect();
        self.assemble_f32(decoded)
    }

    /// Route per-stream decoder outputs into the `C` output channels
    /// (§5.1.1 item 3). Streams are first brought to their configured
    /// width — stereo for the first `M`, mono for the rest — and the
    /// output length is the shortest stream's.
    fn assemble(&self, decoded: Vec<crate::decoder::DecodedAudio>) -> MultistreamAudio {
        let coupled = self.mapping.coupled_count as usize;
        let decoded: Vec<_> = decoded
            .into_iter()
            .enumerate()
            .map(|(s, audio)| {
                let audio = audio.into_channels(if s < coupled { 2 } else { 1 });
                (audio.pcm, audio.channels)
            })
            .collect();
        let (pcm, samples_per_channel) = match &self.demixing {
            Some(matrix) => self.demix(matrix, &decoded, f64::from, |v| {
                v.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16
            }),
            None => self.route(&decoded),
        };
        MultistreamAudio {
            pcm,
            channels: self.mapping.output_channels(),
            sample_rate_hz: self.output_rate_hz(),
            samples_per_channel,
        }
    }

    /// [`Self::assemble`] for float per-stream audio.
    fn assemble_f32(&self, decoded: Vec<crate::decoder::DecodedAudioF32>) -> MultistreamAudioF32 {
        let coupled = self.mapping.coupled_count as usize;
        let decoded: Vec<_> = decoded
            .into_iter()
            .enumerate()
            .map(|(s, audio)| {
                let audio = audio.into_channels(if s < coupled { 2 } else { 1 });
                (audio.pcm, audio.channels)
            })
            .collect();
        let (pcm, samples_per_channel) = match &self.demixing {
            Some(matrix) => self.demix(matrix, &decoded, f64::from, |v| v as f32),
            None => self.route(&decoded),
        };
        MultistreamAudioF32 {
            pcm,
            channels: self.mapping.output_channels(),
            sample_rate_hz: self.output_rate_hz(),
            samples_per_channel,
        }
    }

    /// The §5.1.1 item 3 channel routing over width-normalised
    /// per-stream `(interleaved pcm, channels)`: returns the `C`-channel
    /// interleaved output and its per-channel length.
    fn route<T: Copy + Default>(&self, decoded: &[(Vec<T>, u8)]) -> (Vec<T>, usize) {
        let coupled = self.mapping.coupled_count as usize;
        let samples_per_channel = decoded
            .iter()
            .map(|(pcm, ch)| pcm.len() / (*ch).max(1) as usize)
            .min()
            .unwrap_or(0);

        let c = self.mapping.output_channels() as usize;
        let mut out = vec![T::default(); samples_per_channel * c];
        let table_ok = self.mapping.validate().is_ok();

        for (out_ch, &index) in self.mapping.mapping.iter().enumerate() {
            if index == 255 || !table_ok {
                // §5.1.1: pure silence; `out` already zeroed.
                continue;
            }
            // §5.1.1 item 3: index < 2*M selects coupled (stereo)
            // stream index/2, left if even and right if odd;
            // 2*M ≤ index < 255 selects mono stream index − M.
            let (stream_idx, chan_in_stream) = if (index as usize) < 2 * coupled {
                (index as usize / 2, index as usize % 2)
            } else {
                ((index as usize) - coupled, 0usize)
            };
            let Some((pcm, channels)) = decoded.get(stream_idx) else {
                continue;
            };
            let width = (*channels).max(1) as usize;
            for sample in 0..samples_per_channel {
                out[sample * c + out_ch] = pcm[sample * width + chan_in_stream];
            }
        }
        (out, samples_per_channel)
    }

    /// The RFC 8486 §3.2 demixing `S = D X` over width-normalised
    /// per-stream `(interleaved pcm, channels)`: decoded channel `k`
    /// is channel `k % 2` of coupled stream `k / 2` for `k < 2M`, else
    /// mono stream `k − M` (the §5.1.1 index order). Sums run in `f64`
    /// and `out` converts each to the sample type.
    fn demix<T: Copy + Default>(
        &self,
        matrix: &DemixingMatrix,
        decoded: &[(Vec<T>, u8)],
        to_f64: fn(T) -> f64,
        out: fn(f64) -> T,
    ) -> (Vec<T>, usize) {
        let coupled = self.mapping.coupled_count as usize;
        let samples_per_channel = decoded
            .iter()
            .map(|(pcm, ch)| pcm.len() / (*ch).max(1) as usize)
            .min()
            .unwrap_or(0);
        let rows = usize::from(matrix.rows);
        let columns = usize::from(matrix.columns);
        let coefficients: Vec<f64> = matrix
            .coefficients_q15
            .iter()
            .map(|&q| f64::from(q) / 32768.0)
            .collect();
        // (stream, channel within stream) of each decoded channel.
        let sources: Vec<(usize, usize)> = (0..columns)
            .map(|k| {
                if k < 2 * coupled {
                    (k / 2, k % 2)
                } else {
                    (k - coupled, 0)
                }
            })
            .collect();
        let mut x = vec![0f64; columns];
        let mut pcm = Vec::with_capacity(samples_per_channel * rows);
        for sample in 0..samples_per_channel {
            for (xk, &(stream, chan)) in x.iter_mut().zip(&sources) {
                *xk = decoded.get(stream).map_or(0.0, |(pcm, channels)| {
                    to_f64(pcm[sample * (*channels).max(1) as usize + chan])
                });
            }
            for row in 0..rows {
                let s: f64 = x
                    .iter()
                    .enumerate()
                    .map(|(k, &xk)| coefficients[k * rows + row] * xk)
                    .sum();
                pcm.push(out(s));
            }
        }
        (pcm, samples_per_channel)
    }
}

/// Decoded audio for one multistream Ogg packet: `C`-channel interleaved
/// 48 kHz PCM.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MultistreamAudio {
    /// Interleaved signed 16-bit PCM at 48 kHz, `C` channels. Length is
    /// `samples_per_channel * channels`.
    pub pcm: Vec<i16>,
    /// Output channel count `C`.
    pub channels: u8,
    /// Output sample rate in Hz (48 kHz unless the decoder was built
    /// with [`MultistreamDecoder::with_output_rate`]).
    pub sample_rate_hz: u32,
    /// Per-channel 48 kHz sample count.
    pub samples_per_channel: usize,
}

impl MultistreamAudio {
    /// Build `MultistreamAudio` from every field, in declaration order.
    pub fn new(
        pcm: Vec<i16>,
        channels: u8,
        sample_rate_hz: u32,
        samples_per_channel: usize,
    ) -> Self {
        Self {
            pcm,
            channels,
            sample_rate_hz,
            samples_per_channel,
        }
    }
}

/// Decoded floating-point audio for one multistream Ogg packet
/// ([`MultistreamDecoder::decode_packet_f32`]): `C`-channel interleaved
/// PCM, full scale ±1.0.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MultistreamAudioF32 {
    /// Interleaved PCM, full scale ±1.0 (values beyond it are kept, not
    /// clipped), `C` channels. Length is `samples_per_channel *
    /// channels`.
    pub pcm: Vec<f32>,
    /// Output channel count `C`.
    pub channels: u8,
    /// Output sample rate in Hz (48 kHz unless the decoder was built
    /// with [`MultistreamDecoder::with_output_rate`]).
    pub sample_rate_hz: u32,
    /// Per-channel sample count.
    pub samples_per_channel: usize,
}

impl MultistreamAudioF32 {
    /// Build `MultistreamAudioF32` from every field, in declaration
    /// order.
    pub fn new(
        pcm: Vec<f32>,
        channels: u8,
        sample_rate_hz: u32,
        samples_per_channel: usize,
    ) -> Self {
        Self {
            pcm,
            channels,
            sample_rate_hz,
            samples_per_channel,
        }
    }
}

/// A parsed Opus packet's total duration in tenths of a millisecond
/// (per-frame duration from the TOC `config` × §3.2 frame count) — the
/// quantity RFC 7845 §3 requires to be equal across the streams of one
/// multistream packet.
fn packet_duration_tenths_ms(parsed: &crate::frames::OpusPacket<'_>) -> u32 {
    u32::from(parsed.toc.frame_size_tenths_ms) * parsed.frame_count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toc::OpusTocByte;

    /// A minimal self-delimited code-0 packet: TOC byte | 1-byte length
    /// `len` | `len` frame bytes. `config` selects the TOC config so the
    /// duration is well-defined.
    fn sd_code0(config: u8, frame: &[u8]) -> Vec<u8> {
        let toc = (config << 3) & 0xF8; // s = 0 (mono), code 0
        let mut v = vec![toc];
        assert!(frame.len() < 252, "test helper only emits 1-byte lengths");
        v.push(frame.len() as u8);
        v.extend_from_slice(frame);
        v
    }

    /// A regular (undelimited) code-0 packet: TOC byte | frame bytes.
    fn regular_code0(config: u8, frame: &[u8]) -> Vec<u8> {
        let toc = (config << 3) & 0xF8;
        let mut v = vec![toc];
        v.extend_from_slice(frame);
        v
    }

    #[test]
    fn single_stream_is_whole_packet() {
        // N = 1 → no self-delimited prefixes; the whole packet is the
        // final (regular) stream.
        let pkt = regular_code0(1, &[1, 2, 3, 4]);
        let streams = split_multistream_packet(&pkt, 1).unwrap();
        assert_eq!(streams.len(), 1);
        assert!(!streams[0].self_delimited);
        assert_eq!(streams[0].bytes, pkt.as_slice());
    }

    #[test]
    fn two_streams_split_at_self_delim_boundary() {
        // N = 2: one self-delimited stream then one regular remainder.
        let s0 = sd_code0(1, &[0xAA, 0xBB]);
        let s1 = regular_code0(1, &[0xCC, 0xDD, 0xEE]);
        let mut pkt = s0.clone();
        pkt.extend_from_slice(&s1);
        let streams = split_multistream_packet(&pkt, 2).unwrap();
        assert_eq!(streams.len(), 2);
        assert!(streams[0].self_delimited);
        assert_eq!(streams[0].bytes, s0.as_slice());
        assert!(!streams[1].self_delimited);
        assert_eq!(streams[1].bytes, s1.as_slice());
        // The two halves recover their TOCs.
        assert_eq!(
            OpusTocByte::from_byte(streams[0].bytes[0]).frame_size_tenths_ms,
            OpusTocByte::from_byte(streams[1].bytes[0]).frame_size_tenths_ms
        );
    }

    #[test]
    fn four_streams_5_1_layout() {
        // A 5.1 layout has N = 4 (2 coupled + 2 mono). Build 3
        // self-delimited prefixes + 1 regular tail.
        let s0 = sd_code0(1, &[1]);
        let s1 = sd_code0(1, &[2, 2]);
        let s2 = sd_code0(1, &[3, 3, 3]);
        let s3 = regular_code0(1, &[4, 4, 4, 4]);
        let mut pkt = Vec::new();
        for s in [&s0, &s1, &s2] {
            pkt.extend_from_slice(s);
        }
        pkt.extend_from_slice(&s3);
        let streams = split_multistream_packet(&pkt, 4).unwrap();
        assert_eq!(streams.len(), 4);
        assert_eq!(streams[0].bytes, s0.as_slice());
        assert_eq!(streams[1].bytes, s1.as_slice());
        assert_eq!(streams[2].bytes, s2.as_slice());
        assert_eq!(streams[3].bytes, s3.as_slice());
        assert!(streams[3].bytes.starts_with(&[(1u8 << 3) & 0xF8]));
    }

    #[test]
    fn zero_stream_count_rejected() {
        assert_eq!(
            split_multistream_packet(&[0x08, 1, 2], 0),
            Err(Error::MalformedPacket)
        );
    }

    #[test]
    fn missing_final_stream_rejected() {
        // N = 2 but the self-delimited prefix consumes the whole buffer,
        // leaving nothing for the final regular stream.
        let s0 = sd_code0(1, &[0xAA, 0xBB]);
        assert_eq!(
            split_multistream_packet(&s0, 2),
            Err(Error::MalformedPacket)
        );
    }

    #[test]
    fn truncated_self_delim_prefix_rejected() {
        // A self-delimited length that runs off the end is malformed.
        let bad = vec![(1u8 << 3) & 0xF8, 200, 1, 2]; // claims 200 bytes
        assert_eq!(
            split_multistream_packet(&bad, 2),
            Err(Error::MalformedPacket)
        );
    }

    /// assemble → split roundtrip: three streams (a code-2 prefix, a
    /// padded code-3 VBR prefix, and a code-3 final packet appended
    /// verbatim) reassemble into per-stream packets whose parsed frames
    /// and padding match the originals.
    #[test]
    fn assemble_split_roundtrip_mixed_codes() {
        use crate::frames::OpusPacket;
        use crate::framing_self_delim::parse_self_delimited;
        use crate::packet_compose::{compose_packet, compose_packet_code3};
        use crate::toc::{Bandwidth, FrameCountCode, Mode};

        let toc2 = OpusTocByte::compose_byte(
            Mode::SilkOnly,
            Bandwidth::Nb,
            200,
            false,
            FrameCountCode::TwoUnequal,
        )
        .unwrap();
        let toc3 = OpusTocByte::compose_byte(
            Mode::SilkOnly,
            Bandwidth::Nb,
            200,
            true,
            FrameCountCode::Arbitrary,
        )
        .unwrap();
        let fa: &[u8] = &[1, 2, 3];
        let fb: &[u8] = &[4, 5, 6, 7, 8];
        let p0 = compose_packet(toc2, &[fa, fb]).unwrap();
        let p1 = compose_packet_code3(toc3, &[fb, fa], true, 300).unwrap();
        let p2 = compose_packet_code3(toc3, &[fa, fa], false, 0).unwrap();

        let assembled = assemble_multistream_packet(&[&p0, &p1, &p2]).unwrap();
        let streams = split_multistream_packet(&assembled, 3).unwrap();
        assert_eq!(streams.len(), 3);
        assert!(streams[0].self_delimited && streams[1].self_delimited);
        assert!(!streams[2].self_delimited);

        let s0 = parse_self_delimited(streams[0].bytes).unwrap();
        assert_eq!(s0.packet.frames(), &[fa, fb]);
        assert_eq!(s0.packet.padding, 0);
        let s1 = parse_self_delimited(streams[1].bytes).unwrap();
        assert_eq!(s1.packet.frames(), &[fb, fa]);
        assert_eq!(s1.packet.padding, 300);
        // Final stream is byte-verbatim.
        assert_eq!(streams[2].bytes, p2.as_slice());
        let s2 = OpusPacket::parse(streams[2].bytes).unwrap();
        assert_eq!(s2.frames(), &[fa, fa]);
    }

    /// RFC 7845 §3 only requires equal duration: streams with
    /// different modes, frame sizes and frame counts assemble as long
    /// as their totals match, and split back into the same packets.
    #[test]
    fn assemble_accepts_equal_duration_different_shapes() {
        use crate::frames::OpusPacket;
        use crate::framing_self_delim::parse_self_delimited;
        use crate::packet_compose::compose_packet;
        use crate::toc::{Bandwidth, FrameCountCode, Mode};

        // 2 × 10 ms SILK NB (code 1) — 20 ms.
        let silk_2x10 = OpusTocByte::compose_byte(
            Mode::SilkOnly,
            Bandwidth::Nb,
            100,
            false,
            FrameCountCode::TwoEqual,
        )
        .unwrap();
        // 1 × 20 ms CELT FB stereo (code 0) — 20 ms.
        let celt_20 = OpusTocByte::compose_byte(
            Mode::CeltOnly,
            Bandwidth::Fb,
            200,
            true,
            FrameCountCode::One,
        )
        .unwrap();
        // 4 × 5 ms CELT NB (code 3) — 20 ms.
        let celt_4x5 = OpusTocByte::compose_byte(
            Mode::CeltOnly,
            Bandwidth::Nb,
            50,
            false,
            FrameCountCode::Arbitrary,
        )
        .unwrap();
        let f: &[u8] = &[9, 8, 7];
        let p0 = compose_packet(silk_2x10, &[f, f]).unwrap();
        let p1 = compose_packet(celt_20, &[f]).unwrap();
        let p2 =
            crate::packet_compose::compose_packet_code3(celt_4x5, &[f, f, f, f], false, 0).unwrap();

        for order in [[&p0, &p1, &p2], [&p2, &p0, &p1], [&p1, &p2, &p0]] {
            let refs: Vec<&[u8]> = order.iter().map(|p| p.as_slice()).collect();
            let assembled = assemble_multistream_packet(&refs).unwrap();
            let streams = split_multistream_packet(&assembled, 3).unwrap();
            for (k, stream) in streams.iter().enumerate() {
                let original = OpusPacket::parse(refs[k]).unwrap();
                let got = if stream.self_delimited {
                    parse_self_delimited(stream.bytes).unwrap().packet
                } else {
                    OpusPacket::parse(stream.bytes).unwrap()
                };
                assert_eq!(got.toc, original.toc);
                assert_eq!(got.frames(), original.frames());
                assert_eq!(packet_duration_tenths_ms(&got), 200);
            }
        }
    }

    /// assemble rejects an empty stream list, a §3 duration mismatch
    /// (different frame size, or different frame count), and
    /// unparsable input.
    #[test]
    fn assemble_rejects_mismatch_and_garbage() {
        use crate::packet_compose::compose_packet;
        use crate::toc::{Bandwidth, FrameCountCode, Mode};

        assert_eq!(
            assemble_multistream_packet(&[]),
            Err(Error::MalformedPacket)
        );

        let toc_20 = OpusTocByte::compose_byte(
            Mode::SilkOnly,
            Bandwidth::Nb,
            200,
            false,
            FrameCountCode::One,
        )
        .unwrap();
        let toc_40 = OpusTocByte::compose_byte(
            Mode::SilkOnly,
            Bandwidth::Nb,
            400,
            false,
            FrameCountCode::One,
        )
        .unwrap();
        let a = compose_packet(toc_20, &[&[1, 2][..]]).unwrap();
        let b = compose_packet(toc_40, &[&[3, 4][..]]).unwrap();
        // Config (duration) mismatch.
        assert_eq!(
            assemble_multistream_packet(&[&a, &b]),
            Err(Error::MalformedPacket)
        );
        // Frame-count mismatch at equal config: one 20 ms frame vs
        // two 20 ms frames (40 ms) differs in duration.
        let toc_c1 = OpusTocByte::compose_byte(
            Mode::SilkOnly,
            Bandwidth::Nb,
            200,
            false,
            FrameCountCode::TwoEqual,
        )
        .unwrap();
        let c = compose_packet(toc_c1, &[&[1, 2][..], &[3, 4][..]]).unwrap();
        assert_eq!(
            assemble_multistream_packet(&[&a, &c]),
            Err(Error::MalformedPacket)
        );
        // Unparsable input (empty inner packet → §3.4 R1 EmptyPacket).
        assert_eq!(
            assemble_multistream_packet(&[&a, &[][..]]),
            Err(Error::EmptyPacket)
        );
    }
}
