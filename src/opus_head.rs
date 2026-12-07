//! `OpusHead` identification-header parsing — RFC 7845 §5.1 + §5.1.1 —
//! and the `OpusTags` comment header (§5.2).
//!
//! Every Ogg-Opus logical stream begins with an *identification header*
//! (the "OpusHead" packet, RFC 7845 §5.1, Figure 2). It is the Opus
//! decoder's *configuration*: how many output channels to produce, how
//! many samples to discard at start-up (pre-skip), the original input
//! sample rate (metadata only), an output gain, and — crucially for
//! multichannel content — the *channel mapping* that ties one or more
//! coded Opus streams to the stream's output channels (RFC 7845 §5.1.1,
//! Figure 3).
//!
//! ## Why this lives in the codec crate
//!
//! `OpusHead` is the codec's own configuration record, not container
//! framing. The Ogg layer (`oxideav-ogg`) merely delivers the raw header
//! *packet bytes*; interpreting those bytes — validating the magic,
//! version, and the §5.1.1 stream/coupled counts, and deciding how the
//! per-stream decoder outputs combine into the final channels — is Opus
//! decoding. The same header is also what a non-Ogg transport (e.g. a
//! Matroska `CodecPrivate`) carries verbatim, so the parser belongs with
//! the codec, like the §3 framing rules already do.
//!
//! ## What this module produces
//!
//! [`OpusHead::parse`] consumes a header packet and returns a fully
//! validated [`OpusHead`] carrying the §5.1 scalar fields plus the
//! §5.1.1 [`ChannelMappingTable`]. For mapping family 0 the table is
//! synthesized from the defaults the RFC pins (N = 1, M = C − 1, the
//! identity channel map) since family 0 omits the on-wire table.
//!
//! ## Provenance
//!
//! RFC 7845 §5.1 (Figure 2, pp. 12–15) for the scalar fields and §5.1.1
//! (Figure 3, pp. 16–18) for the channel-mapping table, including the
//! family-0 / family-1 / family-255 allowed-channel rules and every MUST
//! validation (`Version`, `Output Channel Count`, `Stream Count`,
//! `Coupled Stream Count`, and the `M + N ≤ 255` decoded-channel bound).
//! RFC 8486 §3 for the Ambisonics families 2 (a Figure-3 table over
//! ACN-ordered channels) and 3 (a demixing matrix in place of the
//! mapping octets), and RFC 8486 §5 for its updates to RFC 7845.

/// The fixed 8-octet magic signature `"OpusHead"` (RFC 7845 §5.1, item
/// 1). A valid identification header begins with exactly these bytes.
pub const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";

/// The minimum byte length of an identification header packet: the
/// 8-octet magic, plus version / channel-count (2), pre-skip (2), input
/// sample rate (4), output gain (2), and the mapping-family octet (1).
/// A family-0 header is exactly this long; family ≥ 1 headers append the
/// §5.1.1 channel-mapping table.
pub const OPUS_HEAD_MIN_LEN: usize = 19;

/// The largest identification header that can be valid: 65,025 octets,
/// one full Ogg page (RFC 7845 §1: "A single page can contain up to
/// 65,025 octets of packet data"). RFC 7845 §3: the identification
/// header "is placed alone (without any other packet data) on the
/// first page of the logical Ogg bitstream and completes on that page".
///
/// Only the family-3 demixing matrix (RFC 8486 §3.2) can make the
/// *required* header bytes exceed this; [`OpusHead::parse`] and
/// [`OpusHead::compose_with_demixing`] reject such a header with
/// [`OpusHeadError::HeaderTooLong`].
pub const OPUS_HEAD_MAX_LEN: usize = 65_025;

/// The largest accepted raw version octet. RFC 7845 §5.1 item 2: an
/// implementation "SHOULD accept any stream with a version number of
/// '15' or less, and SHOULD assume any stream with a version number
/// '16' or greater is incompatible." The major version is the upper
/// nibble (0 for this specification) and the lower nibble is a
/// compatible minor revision, so raw versions `0x00..=0x0F` are
/// accepted and `0x10..=0xFF` are rejected.
pub const OPUS_HEAD_MAX_VERSION: u8 = 15;

/// Errors that can arise parsing an `OpusHead` identification header.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpusHeadError {
    /// The packet is shorter than the smallest valid header.
    TooShort {
        /// Length supplied.
        got: usize,
        /// Minimum required ([`OPUS_HEAD_MIN_LEN`], or more once the
        /// mapping family demands a channel-mapping table).
        need: usize,
    },
    /// The leading 8 octets are not the [`OPUS_HEAD_MAGIC`] signature.
    BadMagic,
    /// The version octet exceeds [`OPUS_HEAD_MAX_VERSION`] (its upper,
    /// "major" nibble is not 0); the stream is from an incompatible
    /// future encapsulation revision (RFC 7845 §5.1 item 2).
    IncompatibleVersion {
        /// The raw version octet.
        version: u8,
    },
    /// `Output Channel Count` is zero. RFC 7845 §5.1 item 3: "This value
    /// MUST NOT be zero."
    ZeroChannels,
    /// The output channel count is out of range for the signalled
    /// mapping family (family 0 allows 1..=2, family 1 allows 1..=8).
    ChannelCountForFamily {
        /// The mapping family octet.
        family: u8,
        /// The output channel count `C`.
        channels: u8,
    },
    /// `Stream Count` N is zero. RFC 7845 §5.1.1 item 1: "This value
    /// MUST NOT be zero."
    ZeroStreams,
    /// `Coupled Stream Count` M is larger than `Stream Count` N. RFC
    /// 7845 §5.1.1 item 2: "This MUST be no larger than the total number
    /// of streams, N."
    CoupledExceedsStreams {
        /// Stream count N.
        streams: u8,
        /// Coupled count M.
        coupled: u8,
    },
    /// `M + N` (the total decoded channel count) exceeds 255. RFC 7845
    /// §5.1.1 item 2: "The total number of decoded channels, (M + N),
    /// MUST be no larger than 255."
    TooManyDecodedChannels {
        /// Stream count N.
        streams: u8,
        /// Coupled count M.
        coupled: u8,
    },
    /// A per-output-channel mapping index is neither `< (M + N)` nor the
    /// reserved silence value 255. RFC 7845 §5.1.1 item 3: each index
    /// "MUST either be smaller than (M + N) or be the special value
    /// 255."
    MappingIndexOutOfRange {
        /// The offending output-channel position.
        output_channel: u8,
        /// The index value found there.
        index: u8,
        /// The decoded-channel bound `M + N`.
        decoded_channels: u8,
    },
    /// A family-3 demixing matrix (RFC 8486 §3.2) is not `C` rows by
    /// `K = M + N` columns, or its coefficient vector does not hold
    /// exactly `rows × columns` values.
    DemixingMatrixShape {
        /// Rows required: the output channel count `C`.
        expected_rows: usize,
        /// Columns required: the decoded channel count `K = M + N`.
        expected_columns: usize,
    },
    /// The demixing matrix and the mapping family disagree: a family-3
    /// header composed without its matrix (RFC 8486 §3.2: "The matrix
    /// MUST be provided"), a matrix asked of or supplied for another
    /// family, or a family-3 table whose mapping entries are not all
    /// 255.
    DemixingMatrixConflict,
    /// The identification header would be longer than
    /// [`OPUS_HEAD_MAX_LEN`] octets and so cannot complete on the first
    /// Ogg page (RFC 7845 §3).
    HeaderTooLong {
        /// Header length the fields require.
        len: usize,
    },
    /// The mapping family is not one this crate recognises (see
    /// [`OpusHead::is_defined_mapping_family`]); RFC 8486 §5.2 says a
    /// demuxer "SHOULD NOT attempt to decode the packets". Returned by
    /// [`crate::MultistreamDecoder::from_head_packet`]; plain
    /// [`OpusHead::parse`] still accepts such a header.
    UnsupportedMappingFamily {
        /// The mapping family octet.
        family: u8,
    },
}

impl core::fmt::Display for OpusHeadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            OpusHeadError::TooShort { got, need } => {
                write!(f, "OpusHead too short: {got} bytes, need {need}")
            }
            OpusHeadError::BadMagic => write!(f, "OpusHead missing 'OpusHead' magic signature"),
            OpusHeadError::IncompatibleVersion { version } => {
                write!(
                    f,
                    "OpusHead version {version} (major version {}) is incompatible: \
                     only versions 0..={OPUS_HEAD_MAX_VERSION} (major version 0) are supported",
                    version >> 4
                )
            }
            OpusHeadError::ZeroChannels => write!(f, "OpusHead output channel count is zero"),
            OpusHeadError::ChannelCountForFamily { family, channels } => write!(
                f,
                "OpusHead channel count {channels} invalid for mapping family {family}"
            ),
            OpusHeadError::ZeroStreams => write!(f, "OpusHead stream count N is zero"),
            OpusHeadError::CoupledExceedsStreams { streams, coupled } => {
                write!(
                    f,
                    "OpusHead coupled count {coupled} exceeds stream count {streams}"
                )
            }
            OpusHeadError::TooManyDecodedChannels { streams, coupled } => write!(
                f,
                "OpusHead decoded channels M+N = {}+{} exceeds 255",
                coupled, streams
            ),
            OpusHeadError::MappingIndexOutOfRange {
                output_channel,
                index,
                decoded_channels,
            } => write!(
                f,
                "OpusHead mapping index {index} for output channel {output_channel} \
                 is neither < {decoded_channels} nor 255"
            ),
            OpusHeadError::DemixingMatrixShape {
                expected_rows,
                expected_columns,
            } => write!(
                f,
                "OpusHead demixing matrix is not {expected_rows} x {expected_columns}"
            ),
            OpusHeadError::DemixingMatrixConflict => write!(
                f,
                "OpusHead demixing matrix does not match the mapping family or table"
            ),
            OpusHeadError::UnsupportedMappingFamily { family } => {
                write!(f, "OpusHead mapping family {family} is not supported")
            }
            OpusHeadError::HeaderTooLong { len } => write!(
                f,
                "OpusHead needs {len} bytes, more than one Ogg page ({OPUS_HEAD_MAX_LEN})"
            ),
        }
    }
}

impl std::error::Error for OpusHeadError {}

/// The §5.1.1 channel-mapping table: how the `N` coded streams (the
/// first `M` of which are stereo) combine into the stream's `C` output
/// channels.
///
/// For mapping family 0 this is synthesized from the RFC-pinned defaults
/// (the on-wire header omits the table entirely); for families ≥ 1 it is
/// read from the header bytes following the mapping-family octet.
///
/// Mapping family 3 (RFC 8486 §3.2) has no per-channel indices: its
/// table carries a [`DemixingMatrix`] instead. [`OpusHead::parse`]
/// gives such a stream a table of `N`, `M` and `C` mapping entries of
/// 255 (so it routes nothing on its own) and the matrix in
/// [`OpusHead::demixing`], which [`crate::MultistreamDecoder::from_head`]
/// applies.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChannelMappingTable {
    /// `N` — total number of coded Opus streams in each Ogg packet
    /// (§5.1.1 item 1). Always ≥ 1.
    pub stream_count: u8,
    /// `M` — number of those streams decoded as stereo (§5.1.1 item 2).
    /// The first `M` streams are stereo; the remaining `N − M` are mono.
    pub coupled_count: u8,
    /// One index per output channel (§5.1.1 item 3). `mapping[c]` selects
    /// the decoded channel feeding output channel `c`:
    ///
    /// * `index < 2*M` → stereo stream `index/2`, left channel if even
    ///   else right.
    /// * `2*M ≤ index < 255` → mono stream `index − M`.
    /// * `index == 255` → pure silence.
    pub mapping: Vec<u8>,
}

impl ChannelMappingTable {
    /// Build `ChannelMappingTable` from every field, in declaration order.
    pub fn new(stream_count: u8, coupled_count: u8, mapping: Vec<u8>) -> Self {
        Self {
            stream_count,
            coupled_count,
            mapping,
        }
    }
}

/// The demixing matrix `D` of mapping family 3 (RFC 8486 §3.2).
///
/// "C output channels (the channel count) are generated at the decoder
/// by multiplying K = N + M decoded channels with a designated demixing
/// matrix, D, having C rows and K columns": `S = D X`, where `X` holds
/// the decoded channels in the RFC 7845 §5.1.1 index order (both
/// channels of each coupled stream, then the mono streams).
/// Coefficients are signed Q15 (value / 32768), kept column-major as on
/// the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DemixingMatrix {
    /// Rows: the output channel count `C`.
    pub rows: u8,
    /// Columns: the decoded channel count `K = M + N`.
    pub columns: u16,
    /// `rows × columns` Q15 coefficients in column-major order: entry
    /// `(row, column)` is at `column * rows + row`.
    pub coefficients_q15: Vec<i16>,
}

impl DemixingMatrix {
    /// Build `DemixingMatrix` from every field, in declaration order.
    pub fn new(rows: u8, columns: u16, coefficients_q15: Vec<i16>) -> Self {
        Self {
            rows,
            columns,
            coefficients_q15,
        }
    }

    /// Read the demixing matrix of a family-3 identification header
    /// packet (RFC 8486 §3.2, Figure 4): the header is first parsed and
    /// fully validated by [`OpusHead::parse`], then the `C × (M + N)`
    /// little-endian Q15 coefficients after `N` and `M` are read.
    ///
    /// Fails with the parse error, or with
    /// [`OpusHeadError::DemixingMatrixConflict`] for a header of any
    /// other mapping family.
    pub fn from_head_packet(packet: &[u8]) -> Result<Self, OpusHeadError> {
        OpusHead::parse(packet)?
            .demixing
            .ok_or(OpusHeadError::DemixingMatrixConflict)
    }

    /// Read the `rows × columns` little-endian Q15 coefficients that
    /// follow `N` and `M` in a family-3 header. The caller has checked
    /// that `packet` holds them.
    fn read_from_header(packet: &[u8], rows: u8, columns: u16) -> Self {
        let start = OPUS_HEAD_MIN_LEN + 2;
        let end = start + 2 * usize::from(columns) * usize::from(rows);
        let coefficients_q15 = packet[start..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| i16::from_le_bytes(b))
            .collect();
        Self::new(rows, columns, coefficients_q15)
    }

    /// The Q15 coefficient `D[row][column]`, or `None` out of range.
    pub fn coefficient_q15(&self, row: usize, column: usize) -> Option<i16> {
        if row >= usize::from(self.rows) || column >= usize::from(self.columns) {
            return None;
        }
        self.coefficients_q15
            .get(column * usize::from(self.rows) + row)
            .copied()
    }

    /// `D[row][column]` as a real number (the Q15 value / 32768), or
    /// `None` out of range.
    pub fn coefficient(&self, row: usize, column: usize) -> Option<f64> {
        self.coefficient_q15(row, column)
            .map(|q| f64::from(q) / 32768.0)
    }

    /// Check this matrix fits `table`: `C` rows (the table's output
    /// channel count), `M + N` columns, exactly `rows × columns`
    /// coefficients, and a table whose mapping entries are all 255
    /// (RFC 8486 §3.2: "The matrix replaces the need for a channel
    /// mapping field"). The table itself must pass
    /// [`ChannelMappingTable::validate`].
    pub fn validate_for(&self, table: &ChannelMappingTable) -> Result<(), OpusHeadError> {
        table.validate()?;
        if table.mapping.iter().any(|&i| i != 255) {
            return Err(OpusHeadError::DemixingMatrixConflict);
        }
        let rows = table.mapping.len();
        let columns = usize::from(table.decoded_channels());
        if usize::from(self.rows) != rows
            || usize::from(self.columns) != columns
            || self.coefficients_q15.len() != rows * columns
        {
            return Err(OpusHeadError::DemixingMatrixShape {
                expected_rows: rows,
                expected_columns: columns,
            });
        }
        Ok(())
    }
}

/// The Ambisonics layout an output channel count stands for under
/// mapping families 2 and 3 (RFC 8486 §3.3): `Some((n, j))` when
/// `channel_count = (1 + n)² + 2j` for an order `n` in 0..=14, `j`
/// being `true` when the last two channels are a non-diegetic stereo
/// pair. `None` for every other count.
///
/// The allowed counts are 1, 3, 4, 6, 9, 11, 16, 18, 25, 27, 36, 38,
/// 49, 51, 64, 66, 81, 83, 100, 102, 121, 123, 144, 146, 169, 171,
/// 196, 198, 225 and 227.
pub fn ambisonic_layout(channel_count: u8) -> Option<(u8, bool)> {
    let c = u16::from(channel_count);
    (0..=14u8).find_map(|n| {
        let full = (u16::from(n) + 1).pow(2);
        if c == full {
            Some((n, false))
        } else if c == full + 2 {
            Some((n, true))
        } else {
            None
        }
    })
}

impl ChannelMappingTable {
    /// Total decoded channel count `M + N` (RFC 7845 §5.1.1 item 2).
    /// This is the number of distinct decoder channels the streams
    /// produce before the [`Self::mapping`] selects output channels.
    pub fn decoded_channels(&self) -> u16 {
        self.coupled_count as u16 + self.stream_count as u16
    }

    /// The output channel count `C` — the length of [`Self::mapping`].
    pub fn output_channels(&self) -> u8 {
        self.mapping.len() as u8
    }

    /// Check this table against every RFC 7845 §5.1.1 MUST that does
    /// not depend on the mapping family — the same checks
    /// [`OpusHead::parse`] applies to an on-wire table:
    ///
    /// * at least one output channel (§5.1 item 3: `C` "MUST NOT be
    ///   zero") and at most 255 (`C` is an 8-bit field);
    /// * `N ≥ 1` (§5.1.1 item 1);
    /// * `M ≤ N` and `M + N ≤ 255` (§5.1.1 item 2);
    /// * every mapping index `< M + N` or exactly 255 (§5.1.1 item 3).
    ///
    /// A table built field-by-field (e.g. through [`Self::new`]) is not
    /// validated on construction; [`crate::MultistreamDecoder`] runs this
    /// check before routing any decoded channel.
    pub fn validate(&self) -> Result<(), OpusHeadError> {
        if self.mapping.is_empty() {
            return Err(OpusHeadError::ZeroChannels);
        }
        if self.mapping.len() > 255 {
            return Err(OpusHeadError::ChannelCountForFamily {
                family: 255,
                channels: 255,
            });
        }
        if self.stream_count == 0 {
            return Err(OpusHeadError::ZeroStreams);
        }
        if self.coupled_count > self.stream_count {
            return Err(OpusHeadError::CoupledExceedsStreams {
                streams: self.stream_count,
                coupled: self.coupled_count,
            });
        }
        if self.decoded_channels() > 255 {
            return Err(OpusHeadError::TooManyDecodedChannels {
                streams: self.stream_count,
                coupled: self.coupled_count,
            });
        }
        let decoded_channels = self.decoded_channels() as u8;
        for (c, &index) in self.mapping.iter().enumerate() {
            if index != 255 && index >= decoded_channels {
                return Err(OpusHeadError::MappingIndexOutOfRange {
                    output_channel: c as u8,
                    index,
                    decoded_channels,
                });
            }
        }
        Ok(())
    }
}

/// A loudspeaker position named by RFC 7845 §5.1.1.1 (family 0) and
/// §5.1.1.2 (family 1, the Vorbis channel order).
///
/// The family-0/1 layouts name `left`/`right` (stereo) and `left`,
/// `center`, `right` (linear surround) without a front/rear
/// qualifier; they are reported as the front positions. "Side" and
/// "rear" follow the RFC's own wording (§5.1.1.2: implementations
/// "SHOULD identify 'side' or 'rear' speaker locations with 'surround'
/// and 'back' as appropriate" when talking to other systems).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SpeakerPosition {
    /// The single channel of a monophonic layout.
    Mono,
    /// Front left (also the left channel of stereo / linear surround).
    FrontLeft,
    /// Front center (also the center of linear surround).
    FrontCenter,
    /// Front right (also the right channel of stereo / linear surround).
    FrontRight,
    /// Side left (6.1 / 7.1).
    SideLeft,
    /// Side right (6.1 / 7.1).
    SideRight,
    /// Rear left (quadraphonic, 5.0, 5.1, 7.1).
    RearLeft,
    /// Rear right (quadraphonic, 5.0, 5.1, 7.1).
    RearRight,
    /// Rear center (6.1).
    RearCenter,
    /// Low Frequency Effects (5.1, 6.1, 7.1).
    Lfe,
}

/// RFC 7845 §5.1.1.2 family-1 (Vorbis order) layouts, indexed by
/// `C − 1` for `C` in 1..=8. Families 0 and 1 agree for `C ≤ 2`.
const VORBIS_LAYOUTS: [&[SpeakerPosition]; 8] = {
    use SpeakerPosition::*;
    [
        &[Mono],
        &[FrontLeft, FrontRight],
        &[FrontLeft, FrontCenter, FrontRight],
        &[FrontLeft, FrontRight, RearLeft, RearRight],
        &[FrontLeft, FrontCenter, FrontRight, RearLeft, RearRight],
        &[FrontLeft, FrontCenter, FrontRight, RearLeft, RearRight, Lfe],
        &[
            FrontLeft,
            FrontCenter,
            FrontRight,
            SideLeft,
            SideRight,
            RearCenter,
            Lfe,
        ],
        &[
            FrontLeft,
            FrontCenter,
            FrontRight,
            SideLeft,
            SideRight,
            RearLeft,
            RearRight,
            Lfe,
        ],
    ]
};

/// A decoded `OpusHead` identification header (RFC 7845 §5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpusHead {
    /// Raw version octet (RFC 7845 §5.1 item 2), validated
    /// ≤ [`OPUS_HEAD_MAX_VERSION`] (major nibble 0; any minor nibble).
    pub version: u8,
    /// Output channel count `C` (§5.1 item 3); always ≥ 1.
    pub channel_count: u8,
    /// Pre-skip: 48 kHz samples to discard at start-up (§5.1 item 4).
    pub pre_skip: u16,
    /// Original input sample rate in Hz; 0 means "unspecified" (§5.1
    /// item 5). Metadata only — playback is always at 48 kHz here.
    pub input_sample_rate: u32,
    /// Output gain, Q7.8 dB, signed (§5.1 item 6). Apply via
    /// `pow(10, gain / (20.0 * 256))`.
    pub output_gain_q7_8: i16,
    /// Channel mapping family octet (§5.1 item 7).
    pub mapping_family: u8,
    /// The resolved §5.1.1 channel-mapping table (synthesized for
    /// family 0, parsed for families ≥ 1).
    pub mapping: ChannelMappingTable,
    /// The RFC 8486 §3.2 demixing matrix: `Some` for a parsed family-3
    /// header (which carries it in place of a mapping table), `None`
    /// otherwise. [`crate::MultistreamDecoder::from_head`] applies it.
    pub demixing: Option<DemixingMatrix>,
}

impl OpusHead {
    /// Build `OpusHead` from every field, in declaration order.
    pub fn new(
        version: u8,
        channel_count: u8,
        pre_skip: u16,
        input_sample_rate: u32,
        output_gain_q7_8: i16,
        mapping_family: u8,
        mapping: ChannelMappingTable,
    ) -> Self {
        Self {
            version,
            channel_count,
            pre_skip,
            input_sample_rate,
            output_gain_q7_8,
            mapping_family,
            mapping,
            demixing: None,
        }
    }

    /// This header with `demixing` as its family-3 demixing matrix
    /// (RFC 8486 §3.2). [`Self::new`] leaves it `None`.
    pub fn with_demixing(mut self, demixing: Option<DemixingMatrix>) -> Self {
        self.demixing = demixing;
        self
    }
}

impl OpusHead {
    /// Parse and fully validate an identification-header packet per RFC
    /// 7845 §5.1 + §5.1.1.
    ///
    /// Enforces every MUST in the two sections: the magic signature, the
    /// version major-nibble bound, the non-zero channel count and its
    /// per-family range, the non-zero stream count, `M ≤ N`,
    /// `M + N ≤ 255`, and the per-output-channel mapping-index bound.
    ///
    /// Mapping families 2 and 3 follow RFC 8486 §3: both need a §3.3
    /// Ambisonics channel count ([`ambisonic_layout`]). Family 2
    /// carries the RFC 7845 Figure-3 table. Family 3 carries `N`, `M`
    /// and a `C × (M + N)` Q15 demixing matrix, which must be present in
    /// full and leave the header within one Ogg page
    /// ([`OPUS_HEAD_MAX_LEN`]); the same `N`/`M` MUSTs apply. The
    /// returned table has `C` entries of 255, and the matrix is in
    /// [`OpusHead::demixing`].
    ///
    /// Other families (4..=254) are read with the Figure-3 table, the
    /// format RFC 8486 §5.1 RECOMMENDS for new families. RFC 8486 §5.2
    /// says a demuxer that does not recognise the family "SHOULD NOT
    /// attempt to decode the packets and SHOULD NOT use any information
    /// except for the first 19 octets"; check
    /// [`Self::is_defined_mapping_family`] before decoding.
    pub fn parse(packet: &[u8]) -> Result<Self, OpusHeadError> {
        if packet.len() < OPUS_HEAD_MIN_LEN {
            return Err(OpusHeadError::TooShort {
                got: packet.len(),
                need: OPUS_HEAD_MIN_LEN,
            });
        }
        if &packet[0..8] != OPUS_HEAD_MAGIC.as_slice() {
            return Err(OpusHeadError::BadMagic);
        }
        let version = packet[8];
        if version > OPUS_HEAD_MAX_VERSION {
            return Err(OpusHeadError::IncompatibleVersion { version });
        }
        let channel_count = packet[9];
        if channel_count == 0 {
            return Err(OpusHeadError::ZeroChannels);
        }
        let pre_skip = u16::from_le_bytes([packet[10], packet[11]]);
        let input_sample_rate =
            u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
        let output_gain_q7_8 = i16::from_le_bytes([packet[16], packet[17]]);
        let mapping_family = packet[18];

        let mapping = if mapping_family == 0 {
            // §5.1.1.1 family 0: 1 or 2 channels; the table is omitted
            // and synthesized from the pinned defaults (N = 1,
            // M = C − 1, identity map).
            if channel_count > 2 {
                return Err(OpusHeadError::ChannelCountForFamily {
                    family: mapping_family,
                    channels: channel_count,
                });
            }
            ChannelMappingTable {
                stream_count: 1,
                coupled_count: channel_count - 1,
                mapping: (0..channel_count).collect(),
            }
        } else if mapping_family == 3 {
            parse_demixing_table(packet, channel_count)?
        } else {
            // §5.1.1 families ≥ 1 carry an explicit table: N (1 byte),
            // M (1 byte), then C mapping octets. Family 255 allows
            // 1..=255 channels (§5.1.1.3), and the reserved families
            // 2..=254 are read exactly like 255 (§5.1.1.4: a demuxer
            // "SHOULD act as though the value is 255"). Bytes after the
            // table are ignored: §5.1 forbids treating a header as
            // invalid for carrying extra data from a newer minor
            // version.
            // `channel_count` is already validated non-zero above, so
            // the family-1 range check is just the upper bound of 8.
            // RFC 8486 §3.1: family 2 uses this table over a §3.3
            // Ambisonics channel count.
            if (mapping_family == 1 && channel_count > 8)
                || (mapping_family == 2 && ambisonic_layout(channel_count).is_none())
            {
                return Err(OpusHeadError::ChannelCountForFamily {
                    family: mapping_family,
                    channels: channel_count,
                });
            }
            let table_len = 2 + channel_count as usize;
            let need = OPUS_HEAD_MIN_LEN + table_len;
            if packet.len() < need {
                return Err(OpusHeadError::TooShort {
                    got: packet.len(),
                    need,
                });
            }
            let stream_count = packet[19];
            let coupled_count = packet[20];
            if stream_count == 0 {
                return Err(OpusHeadError::ZeroStreams);
            }
            if coupled_count > stream_count {
                return Err(OpusHeadError::CoupledExceedsStreams {
                    streams: stream_count,
                    coupled: coupled_count,
                });
            }
            // M + N ≤ 255 (the index space cannot address more).
            if coupled_count as u16 + stream_count as u16 > 255 {
                return Err(OpusHeadError::TooManyDecodedChannels {
                    streams: stream_count,
                    coupled: coupled_count,
                });
            }
            let decoded_channels = coupled_count + stream_count; // ≤ 255, fits u8.
            let map_start = 21;
            let mut mapping = Vec::with_capacity(channel_count as usize);
            for c in 0..channel_count as usize {
                let index = packet[map_start + c];
                if index != 255 && index >= decoded_channels {
                    return Err(OpusHeadError::MappingIndexOutOfRange {
                        output_channel: c as u8,
                        index,
                        decoded_channels,
                    });
                }
                mapping.push(index);
            }
            ChannelMappingTable {
                stream_count,
                coupled_count,
                mapping,
            }
        };

        // Family 3: the checks above confirmed the matrix is all there.
        let demixing = (mapping_family == 3).then(|| {
            DemixingMatrix::read_from_header(packet, channel_count, mapping.decoded_channels())
        });

        Ok(OpusHead {
            version,
            channel_count,
            pre_skip,
            input_sample_rate,
            output_gain_q7_8,
            mapping_family,
            mapping,
            demixing,
        })
    }

    /// Compose the identification-header packet for this `OpusHead` —
    /// the write-side mirror of [`Self::parse`] (RFC 7845 §5.1 +
    /// §5.1.1).
    ///
    /// Validates the same MUSTs the parser enforces before emitting a
    /// single byte: the version major-nibble bound, the non-zero
    /// channel count and its per-family range, a mapping-table length
    /// equal to the channel count, the non-zero stream count, `M ≤ N`,
    /// `M + N ≤ 255`, and the per-output-channel mapping-index bound.
    /// For **family 0** the on-wire header omits the table (§5.1.1.1),
    /// so the held table must equal the RFC-pinned synthesized default
    /// (`N = 1`, `M = C − 1`, identity map) or composition fails —
    /// otherwise the parse of the produced bytes would not reconstruct
    /// this value. Successful output always reparses equal.
    ///
    /// A **family-3** header is composed with [`Self::demixing`]; without
    /// one this method fails with
    /// [`OpusHeadError::DemixingMatrixConflict`]
    /// ([`Self::compose_with_demixing`] takes the matrix explicitly).
    /// Family 2 is composed like family 1 with an RFC 8486 §3.3 channel
    /// count.
    pub fn compose(&self) -> Result<Vec<u8>, OpusHeadError> {
        if self.mapping_family == 3 {
            let matrix = self
                .demixing
                .as_ref()
                .ok_or(OpusHeadError::DemixingMatrixConflict)?;
            return self.compose_inner(Some(matrix));
        }
        self.compose_inner(None)
    }

    /// Compose a family-3 (RFC 8486 §3.2) identification header with its
    /// demixing matrix: the 19 fixed octets, `N`, `M`, then `matrix` as
    /// little-endian Q15 values in column-major order. The output
    /// reparses equal, and [`DemixingMatrix::from_head_packet`] returns
    /// `matrix` again.
    ///
    /// Requires `mapping_family == 3`, a §3.3 channel count, a table of
    /// `C` entries of 255 that passes [`ChannelMappingTable::validate`],
    /// a matrix that fits it ([`DemixingMatrix::validate_for`]), and a
    /// header no longer than [`OPUS_HEAD_MAX_LEN`].
    pub fn compose_with_demixing(&self, matrix: &DemixingMatrix) -> Result<Vec<u8>, OpusHeadError> {
        if self.mapping_family != 3 {
            return Err(OpusHeadError::DemixingMatrixConflict);
        }
        self.compose_inner(Some(matrix))
    }

    fn compose_inner(&self, matrix: Option<&DemixingMatrix>) -> Result<Vec<u8>, OpusHeadError> {
        if self.version > OPUS_HEAD_MAX_VERSION {
            return Err(OpusHeadError::IncompatibleVersion {
                version: self.version,
            });
        }
        if self.channel_count == 0 {
            return Err(OpusHeadError::ZeroChannels);
        }
        let mut out = Vec::with_capacity(OPUS_HEAD_MIN_LEN + 2 + self.channel_count as usize);
        out.extend_from_slice(OPUS_HEAD_MAGIC);
        out.push(self.version);
        out.push(self.channel_count);
        out.extend_from_slice(&self.pre_skip.to_le_bytes());
        out.extend_from_slice(&self.input_sample_rate.to_le_bytes());
        out.extend_from_slice(&self.output_gain_q7_8.to_le_bytes());
        out.push(self.mapping_family);

        if self.mapping_family == 0 {
            // §5.1.1.1: C ≤ 2, table omitted; the held table must be
            // exactly the synthesized default.
            if self.channel_count > 2 {
                return Err(OpusHeadError::ChannelCountForFamily {
                    family: 0,
                    channels: self.channel_count,
                });
            }
            let default = ChannelMappingTable {
                stream_count: 1,
                coupled_count: self.channel_count - 1,
                mapping: (0..self.channel_count).collect(),
            };
            if self.mapping != default {
                // A family-0 header cannot carry a non-default table;
                // surface it as the family/channel mismatch it is.
                return Err(OpusHeadError::ChannelCountForFamily {
                    family: 0,
                    channels: self.channel_count,
                });
            }
        } else if let Some(matrix) = matrix {
            // RFC 8486 §3.2 / Figure 4.
            if ambisonic_layout(self.channel_count).is_none() {
                return Err(OpusHeadError::ChannelCountForFamily {
                    family: 3,
                    channels: self.channel_count,
                });
            }
            if self.mapping.mapping.len() != self.channel_count as usize {
                return Err(OpusHeadError::DemixingMatrixShape {
                    expected_rows: self.channel_count as usize,
                    expected_columns: usize::from(self.mapping.decoded_channels()),
                });
            }
            matrix.validate_for(&self.mapping)?;
            let len = OPUS_HEAD_MIN_LEN + 2 + 2 * matrix.coefficients_q15.len();
            if len > OPUS_HEAD_MAX_LEN {
                return Err(OpusHeadError::HeaderTooLong { len });
            }
            out.push(self.mapping.stream_count);
            out.push(self.mapping.coupled_count);
            for q in &matrix.coefficients_q15 {
                out.extend_from_slice(&q.to_le_bytes());
            }
        } else {
            if (self.mapping_family == 1 && self.channel_count > 8)
                || (self.mapping_family == 2 && ambisonic_layout(self.channel_count).is_none())
            {
                return Err(OpusHeadError::ChannelCountForFamily {
                    family: self.mapping_family,
                    channels: self.channel_count,
                });
            }
            if self.mapping.mapping.len() != self.channel_count as usize {
                return Err(OpusHeadError::TooShort {
                    got: OPUS_HEAD_MIN_LEN + 2 + self.mapping.mapping.len(),
                    need: OPUS_HEAD_MIN_LEN + 2 + self.channel_count as usize,
                });
            }
            if self.mapping.stream_count == 0 {
                return Err(OpusHeadError::ZeroStreams);
            }
            if self.mapping.coupled_count > self.mapping.stream_count {
                return Err(OpusHeadError::CoupledExceedsStreams {
                    streams: self.mapping.stream_count,
                    coupled: self.mapping.coupled_count,
                });
            }
            if self.mapping.decoded_channels() > 255 {
                return Err(OpusHeadError::TooManyDecodedChannels {
                    streams: self.mapping.stream_count,
                    coupled: self.mapping.coupled_count,
                });
            }
            // `M + N ≤ 255` was checked above, so the u8 sum cannot wrap.
            let decoded_channels = self.mapping.coupled_count + self.mapping.stream_count;
            out.push(self.mapping.stream_count);
            out.push(self.mapping.coupled_count);
            for (c, &index) in self.mapping.mapping.iter().enumerate() {
                if index != 255 && index >= decoded_channels {
                    return Err(OpusHeadError::MappingIndexOutOfRange {
                        output_channel: c as u8,
                        index,
                        decoded_channels,
                    });
                }
                out.push(index);
            }
        }
        Ok(out)
    }

    /// The RFC 8486 §3.3 Ambisonics layout of a family-2 or family-3
    /// stream, `Some((order, non_diegetic_stereo))` (see
    /// [`ambisonic_layout`]); `None` for every other family. Output
    /// channel `k < (order + 1)²` is Ambisonic Channel Number `k`
    /// (SN3D-normalised, RFC 8486 §3.1); with the non-diegetic pair the
    /// last two channels are its left and right.
    pub fn ambisonic_layout(&self) -> Option<(u8, bool)> {
        matches!(self.mapping_family, 2 | 3)
            .then(|| ambisonic_layout(self.channel_count))
            .flatten()
    }

    /// The speaker position of each output channel, in output-channel
    /// order, for the mapping families that define one: family 0
    /// (§5.1.1.1: mono / stereo) and family 1 (§5.1.1.2: the Vorbis
    /// channel order for 1..=8 channels).
    ///
    /// Returns `None` for family 255 (§5.1.1.3: "No defined channel
    /// meaning"), for the Ambisonics families 2 and 3 (see
    /// [`Self::ambisonic_layout`]) and for every other family.
    pub fn speaker_positions(&self) -> Option<&'static [SpeakerPosition]> {
        match self.mapping_family {
            0 if (1..=2).contains(&self.channel_count) => {
                Some(VORBIS_LAYOUTS[self.channel_count as usize - 1])
            }
            1 if (1..=8).contains(&self.channel_count) => {
                Some(VORBIS_LAYOUTS[self.channel_count as usize - 1])
            }
            _ => None,
        }
    }

    /// `true` when the mapping family is one this crate recognises:
    /// 0, 1 and 255 (RFC 7845 §5.1.1) and the Ambisonics families 2
    /// and 3 (RFC 8486 §3). `false` for the reserved families 4..=254
    /// (including the experimental 240..=254, RFC 8486 §6), which
    /// [`Self::parse`] reads with the Figure-3 table. RFC 8486 §5.2
    /// (updating RFC 7845 §5.1.1.4): a demuxer meeting a family it does
    /// not recognise "SHOULD NOT attempt to decode the packets and
    /// SHOULD NOT use any information except for the first 19 octets of
    /// the ID header packet".
    pub fn is_defined_mapping_family(&self) -> bool {
        matches!(self.mapping_family, 0..=3 | 255)
    }

    /// Linear playback scale factor derived from the §5.1 output gain:
    /// `pow(10, output_gain / (20.0 * 256))`. A gain of 0 returns 1.0.
    pub fn output_gain_linear(&self) -> f64 {
        10f64.powf(self.output_gain_q7_8 as f64 / (20.0 * 256.0))
    }

    /// Apply this header's §5.1 output gain in place to a buffer of
    /// interleaved 48 kHz PCM. A zero gain is a no-op; otherwise every
    /// sample is scaled by [`Self::output_gain_linear`] and saturated to
    /// the `i16` range. See [`apply_output_gain`].
    pub fn apply_gain(&self, pcm: &mut [i16]) {
        apply_output_gain(pcm, self.output_gain_q7_8);
    }
}

/// Check the family-3 channel mapping table of RFC 8486 §3.2 (Figure 4)
/// — `N`, `M`, then the `C × K` Q15 demixing matrix, `K = M + N` — and
/// return its routing-free table (`C` entries of 255). `channel_count`
/// is the already-validated non-zero `C`.
fn parse_demixing_table(
    packet: &[u8],
    channel_count: u8,
) -> Result<ChannelMappingTable, OpusHeadError> {
    if ambisonic_layout(channel_count).is_none() {
        return Err(OpusHeadError::ChannelCountForFamily {
            family: 3,
            channels: channel_count,
        });
    }
    let fixed = OPUS_HEAD_MIN_LEN + 2;
    if packet.len() < fixed {
        return Err(OpusHeadError::TooShort {
            got: packet.len(),
            need: fixed,
        });
    }
    let table = ChannelMappingTable {
        stream_count: packet[19],
        coupled_count: packet[20],
        mapping: vec![255; usize::from(channel_count)],
    };
    // N ≥ 1, M ≤ N, M + N ≤ 255: the RFC 7845 §5.1.1 field rules,
    // which RFC 8486 Figure 4 reuses.
    table.validate()?;
    let need = fixed + 2 * usize::from(table.decoded_channels()) * usize::from(channel_count);
    // RFC 7845 §3: the ID header completes on the first page.
    if need > OPUS_HEAD_MAX_LEN {
        return Err(OpusHeadError::HeaderTooLong { len: need });
    }
    // RFC 8486 §3.2: "The matrix MUST be provided".
    if packet.len() < need {
        return Err(OpusHeadError::TooShort {
            got: packet.len(),
            need,
        });
    }
    Ok(table)
}

/// Apply a §5.1 output gain (raw Q7.8 dB value) in place to a buffer of
/// PCM samples, saturating to the `i16` range.
///
/// RFC 7845 §5.1 item 6 defines the gain as a Q7.8 fixed-point dB value
/// and gives the application formula
/// `sample *= pow(10, output_gain / (20.0 * 256))`. "Players and media
/// frameworks SHOULD apply it by default." A gain of 0 leaves the buffer
/// untouched (the common case — muxers SHOULD write zero and bake any
/// gain into the encode).
pub fn apply_output_gain(pcm: &mut [i16], gain_q7_8: i16) {
    if gain_q7_8 == 0 {
        return;
    }
    let scale = 10f64.powf(gain_q7_8 as f64 / (20.0 * 256.0));
    for s in pcm.iter_mut() {
        let scaled = (*s as f64 * scale).round();
        *s = scaled.clamp(i16::MIN as f64, i16::MAX as f64) as i16;
    }
}

/// Stereo downmix coefficients `(left, right)` per input channel for
/// RFC 7845 §5.1.1.5 Figures 4–9, indexed by `C − 3` for `C` in 3..=8.
/// The exact values the figures give (e.g. 1 and 1/√2 multiplied by
/// 1/(1 + 1/√2) for 3 channels), to double precision; the figures print
/// them rounded to six places.
const VORBIS_STEREO_DOWNMIX: [&[[f64; 2]]; 6] = {
    // Figure 4, linear surround: L, C, R.
    const A: f64 = 0.585786437626905;
    const B: f64 = 0.41421356237309503;
    // Figure 5, quadraphonic: FL, FR, RL, RR.
    const Q1: f64 = 0.42264973081037427;
    const Q3: f64 = 0.36602540378443865;
    const Q2: f64 = 0.21132486540518713;
    // Figure 6, 5.0: FL, FC, FR, RL, RR.
    const F1: f64 = 0.6508018137914501;
    const FC: f64 = 0.4601863757404391;
    const F3: f64 = 0.5636109035723855;
    const F2: f64 = 0.32540090689572504;
    // Figure 7, 5.1: FL, FC, FR, RL, RR, LFE.
    const S1: f64 = 0.5290670822413438;
    const SC: f64 = 0.374106921555435;
    const S3: f64 = 0.45818553352711455;
    const S2: f64 = 0.2645335411206719;
    // Figure 8, 6.1: FL, FC, FR, SL, SR, RC, LFE.
    const G1: f64 = 0.4553100233624493;
    const GC: f64 = 0.32195280506179325;
    const G3: f64 = 0.39431004682956733;
    const G2: f64 = 0.22765501168122465;
    const GR: f64 = 0.2788193080031722;
    // Figure 9, 7.1: FL, FC, FR, SL, SR, RL, RR, LFE.
    const H1: f64 = 0.3886314142121213;
    const HC: f64 = 0.2748039083715089;
    const H3: f64 = 0.33656467741636975;
    const H2: f64 = 0.19431570710606064;
    [
        &[[A, 0.0], [B, B], [0.0, A]],
        &[[Q1, 0.0], [0.0, Q1], [Q3, Q2], [Q2, Q3]],
        &[[F1, 0.0], [FC, FC], [0.0, F1], [F3, F2], [F2, F3]],
        &[[S1, 0.0], [SC, SC], [0.0, S1], [S3, S2], [S2, S3], [SC, SC]],
        &[
            [G1, 0.0],
            [GC, GC],
            [0.0, G1],
            [G3, G2],
            [G2, G3],
            [GR, GR],
            [GC, GC],
        ],
        &[
            [H1, 0.0],
            [HC, HC],
            [0.0, H1],
            [H3, H2],
            [H2, H3],
            [H3, H2],
            [H2, H3],
            [HC, HC],
        ],
    ]
};

/// The stereo downmix matrix for a stream's channel layout, as one
/// `[left, right]` coefficient pair per input channel (so
/// `L = Σ coef[c][0] · x[c]`, `R = Σ coef[c][1] · x[c]`), or `None`
/// when no downmix is defined for the family and channel count.
///
/// * Families 0 and 1 (RFC 7845 §5.1.1.5): mono is copied to both
///   outputs and stereo passes through; 3–8 channels use Figures 4–9
///   ("known to give acceptable results for stereo"), with their exact
///   coefficient values.
/// * Families 2 and 3, Ambisonics (RFC 8486 §4), for any §3.3 channel
///   count ([`ambisonic_layout`]): Figure 5, `L = 0.5 W + 0.5 Y` and
///   `R = 0.5 W − 0.5 Y` (`W` and `Y` being ACN channels 0 and 1, every
///   other channel weighted 0); with a non-diegetic stereo pair,
///   Figure 6 halves those weights and adds `0.5 Ls` / `0.5 Rs`. At
///   order 0 there is no `Y`, so only `W` (and the pair) contribute.
///   For family 3 these apply to the demixed output channels.
/// * Family 255 and unrecognised families have no defined channel
///   meaning: `None`.
///
/// RFC 7845 §5.1.1.5: players "SHOULD perform channel mixing to
/// increase or reduce the number of channels as needed"; the matrices
/// are a MAY, so this is opt-in through [`downmix_to_stereo`] and
/// [`downmix_to_stereo_f32`].
pub fn stereo_downmix_matrix(mapping_family: u8, channel_count: u8) -> Option<Vec<[f64; 2]>> {
    match (mapping_family, channel_count) {
        (0 | 1, 1) => Some(vec![[1.0, 1.0]]),
        (0 | 1, 2) => Some(vec![[1.0, 0.0], [0.0, 1.0]]),
        (1, 3..=8) => Some(VORBIS_STEREO_DOWNMIX[usize::from(channel_count) - 3].to_vec()),
        (2 | 3, _) => {
            let (order, non_diegetic) = ambisonic_layout(channel_count)?;
            let c = usize::from(channel_count);
            let mut m = vec![[0.0; 2]; c];
            let w = if non_diegetic { 0.25 } else { 0.5 };
            m[0] = [w, w];
            if order >= 1 {
                m[1] = [w, -w];
            }
            if non_diegetic {
                m[c - 2] = [0.5, 0.0];
                m[c - 1] = [0.0, 0.5];
            }
            Some(m)
        }
        _ => None,
    }
}

/// Downmix interleaved 16-bit PCM of `head`'s layout to interleaved
/// stereo with [`stereo_downmix_matrix`] (RFC 7845 §5.1.1.5 for
/// families 0 and 1, RFC 8486 §4 for the Ambisonics families 2 and 3).
///
/// `pcm` holds `head.channel_count` channels per sample frame; a
/// trailing partial frame is ignored. Each output is the weighted sum
/// in `f64`, rounded to nearest and saturated to the `i16` range — the
/// same convention as [`apply_output_gain`]. The family-1 matrices for
/// 5 or more channels have rows summing to 2 (§5.1.1.5: "a compromise
/// between clipping and dynamic range reduction"), so loud input can
/// saturate. Mono is copied to both channels and stereo is returned
/// unchanged. Returns `None` when the layout has no defined downmix.
pub fn downmix_to_stereo(head: &OpusHead, pcm: &[i16]) -> Option<Vec<i16>> {
    downmix(head, pcm, f64::from, |v| {
        v.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16
    })
}

/// [`downmix_to_stereo`] for floating-point PCM (full scale ±1.0).
/// The weighted sums are computed in `f64` and not clipped, like the
/// decoder's float output.
pub fn downmix_to_stereo_f32(head: &OpusHead, pcm: &[f32]) -> Option<Vec<f32>> {
    downmix(head, pcm, f64::from, |v| v as f32)
}

fn downmix<T: Copy>(
    head: &OpusHead,
    pcm: &[T],
    to_f64: fn(T) -> f64,
    out: fn(f64) -> T,
) -> Option<Vec<T>> {
    let matrix = stereo_downmix_matrix(head.mapping_family, head.channel_count)?;
    let c = matrix.len();
    let mut stereo = Vec::with_capacity(pcm.len() / c * 2);
    for frame in pcm.chunks_exact(c) {
        let (mut l, mut r) = (0f64, 0f64);
        for (&x, &[cl, cr]) in frame.iter().zip(&matrix) {
            let x = to_f64(x);
            l += cl * x;
            r += cr * x;
        }
        stereo.push(out(l));
        stereo.push(out(r));
    }
    Some(stereo)
}

/// Pre-skip accumulator (RFC 7845 §5.1 item 4 / §4.2 trimming).
///
/// The §5.1 pre-skip is the number of 48 kHz samples (per channel) to
/// discard from the *start* of the decoded output, giving the decoder's
/// internal filters time to converge before audible playback begins.
/// This helper threads the remaining pre-skip count across packets: feed
/// it each decoded packet's per-channel sample count and it reports how
/// many leading per-channel samples of that packet to drop.
///
/// Trimming is applied to the per-channel sample stream; for interleaved
/// PCM with `C` channels, multiply the returned count by `C` to get the
/// number of interleaved samples to drop from the front of the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreSkip {
    remaining: u32,
}

impl PreSkip {
    /// Construct a pre-skip accumulator with `pre_skip` per-channel
    /// samples still to discard.
    pub fn new(pre_skip: u16) -> Self {
        PreSkip {
            remaining: pre_skip as u32,
        }
    }

    /// Build the pre-skip accumulator for a parsed [`OpusHead`].
    pub fn from_head(head: &OpusHead) -> Self {
        Self::new(head.pre_skip)
    }

    /// Per-channel samples still to discard.
    pub fn remaining(&self) -> u32 {
        self.remaining
    }

    /// `true` once the pre-skip region has been fully consumed.
    pub fn is_done(&self) -> bool {
        self.remaining == 0
    }

    /// Register `samples_per_channel` newly-decoded per-channel samples
    /// and return how many of them (from the front) fall inside the
    /// pre-skip region and must be discarded. The remaining count is
    /// advanced accordingly.
    pub fn consume(&mut self, samples_per_channel: usize) -> usize {
        let drop = (samples_per_channel as u32).min(self.remaining);
        self.remaining -= drop;
        drop as usize
    }
}

/// The seek pre-roll of RFC 7845 §4.6, in 48 kHz samples (80 ms).
///
/// "When seeking within an Ogg Opus stream, an implementation SHOULD
/// start decoding (and discarding the output) at least 3840 samples
/// (80 ms) prior to the seek target", so the decoder's predictors have
/// converged by the time output reaches the target. This pre-roll is
/// separate from, and unrelated to, the §5.1 pre-skip. Seeking is the
/// caller's job (this crate has no container); [`pre_roll_start`]
/// applies the rule to a seek target.
pub const PRE_ROLL_SAMPLES_48K: u32 = 3_840;

/// Where to start decoding for a seek to `seek_target` (RFC 7845 §4.6).
///
/// Both positions are PCM sample positions on the 48 kHz timeline;
/// `initial_pcm_position` is the stream's initial PCM sample position
/// (§4.5; 0 for a stream that starts at the beginning). Returns
/// `Some(seek_target − PRE_ROLL_SAMPLES_48K)` — decode from there and
/// discard the output until `seek_target` is reached. Returns `None`
/// when that point comes before `initial_pcm_position`: §4.6 then says
/// to "start decoding from the beginning of the stream, applying
/// pre-skip as normal, regardless of whether the pre-skip is larger or
/// smaller than 80 ms, and then continue to discard samples to reach
/// the seek target".
///
/// After jumping to the returned position, reset the decoder
/// ([`crate::OpusDecoder::reset`] / [`crate::MultistreamDecoder::reset`])
/// before feeding it the first packet.
pub fn pre_roll_start(seek_target: u64, initial_pcm_position: u64) -> Option<u64> {
    seek_target
        .checked_sub(u64::from(PRE_ROLL_SAMPLES_48K))
        .filter(|&start| start >= initial_pcm_position)
}

/// The fixed 8-octet magic signature `"OpusTags"` opening the comment
/// header (RFC 7845 §5.2, item 1).
pub const OPUS_TAGS_MAGIC: &[u8; 8] = b"OpusTags";

/// The largest comment header [`OpusTags::parse`] accepts:
/// 125,829,120 octets (120 MB).
///
/// RFC 7845 §5.2: "Implementations MUST avoid attempting to allocate
/// excessive amounts of memory when presented with a very large
/// comment header. To accomplish this, implementations MAY treat a
/// stream as invalid if it has a comment header larger than
/// 125,829,120 octets (120 MB)". A demuxer reassembling the comment
/// header from Ogg pages can stop buffering once this many octets have
/// arrived and treat the stream as invalid.
pub const OPUS_TAGS_MAX_LEN: usize = 125_829_120;

/// Errors that can arise parsing or composing an `OpusTags` comment
/// header (RFC 7845 §5.2 / §5.2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpusTagsError {
    /// The packet ends before a REQUIRED fixed field (the magic, the
    /// vendor string length, the user comment list length, or a
    /// comment's own length field).
    TooShort {
        /// Length supplied.
        got: usize,
        /// Length the next required field needs.
        need: usize,
    },
    /// The leading 8 octets are not the [`OPUS_TAGS_MAGIC`] signature.
    BadMagic,
    /// The vendor string length claims more bytes than the rest of the
    /// packet holds (§5.2 item 2: it "MUST NOT indicate that the vendor
    /// string is longer than the rest of the packet").
    VendorOverrun {
        /// The declared vendor string length.
        length: u32,
        /// Bytes actually left in the packet.
        available: usize,
    },
    /// The user comment list length claims more comments than the rest
    /// of the packet could hold even if every one were empty (§5.2
    /// item 4: it "MUST NOT indicate that there are so many comments
    /// that the comment string lengths would require more data than is
    /// available").
    CommentCountOverrun {
        /// The declared number of user comments.
        count: u32,
        /// Bytes actually left in the packet.
        available: usize,
    },
    /// A user comment's length claims more bytes than the rest of the
    /// packet holds (§5.2 item 5).
    CommentOverrun {
        /// Zero-based index of the comment.
        index: u32,
        /// The declared string length.
        length: u32,
        /// Bytes actually left in the packet.
        available: usize,
    },
    /// The vendor string (`index == None`) or a user comment is not
    /// valid UTF-8 (§5.2 items 3 and 6 are "UTF-8 vector"s).
    InvalidUtf8 {
        /// `None` for the vendor string, `Some(i)` for user comment `i`.
        index: Option<u32>,
    },
    /// A string or the comment list is too long for its 32-bit length
    /// field (compose only).
    FieldTooLong,
    /// A gain tag occurs more than once (§5.2.1: a stream "MUST NOT
    /// have more than one of each of these tags").
    DuplicateTag {
        /// The tag name (`"R128_TRACK_GAIN"` or `"R128_ALBUM_GAIN"`).
        name: &'static str,
    },
    /// A gain tag's value is not an integer in -32768..=32767 written
    /// as at most 6 characters of optional sign plus decimal digits
    /// (§5.2.1).
    InvalidGainValue {
        /// The tag name (`"R128_TRACK_GAIN"` or `"R128_ALBUM_GAIN"`).
        name: &'static str,
    },
    /// The comment header is larger than [`OPUS_TAGS_MAX_LEN`]
    /// (RFC 7845 §5.2 allows treating such a stream as invalid).
    TooLarge {
        /// Length supplied.
        len: usize,
    },
}

impl core::fmt::Display for OpusTagsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            OpusTagsError::TooShort { got, need } => {
                write!(f, "OpusTags too short: {got} bytes, need {need}")
            }
            OpusTagsError::BadMagic => write!(f, "OpusTags missing 'OpusTags' magic signature"),
            OpusTagsError::VendorOverrun { length, available } => write!(
                f,
                "OpusTags vendor string length {length} exceeds the {available} bytes left"
            ),
            OpusTagsError::CommentCountOverrun { count, available } => write!(
                f,
                "OpusTags claims {count} comments but only {available} bytes are left"
            ),
            OpusTagsError::CommentOverrun {
                index,
                length,
                available,
            } => write!(
                f,
                "OpusTags comment {index} length {length} exceeds the {available} bytes left"
            ),
            OpusTagsError::InvalidUtf8 { index: None } => {
                write!(f, "OpusTags vendor string is not valid UTF-8")
            }
            OpusTagsError::InvalidUtf8 { index: Some(i) } => {
                write!(f, "OpusTags comment {i} is not valid UTF-8")
            }
            OpusTagsError::FieldTooLong => {
                write!(f, "OpusTags field does not fit its 32-bit length")
            }
            OpusTagsError::DuplicateTag { name } => {
                write!(f, "OpusTags carries more than one {name} tag")
            }
            OpusTagsError::InvalidGainValue { name } => write!(
                f,
                "OpusTags {name} is not a base-10 integer in -32768..=32767 of at most 6 characters"
            ),
            OpusTagsError::TooLarge { len } => write!(
                f,
                "OpusTags is {len} bytes, over the {OPUS_TAGS_MAX_LEN}-byte limit"
            ),
        }
    }
}

impl std::error::Error for OpusTagsError {}

/// A decoded `OpusTags` comment header (RFC 7845 §5.2).
///
/// The comment header is the second mandatory header packet of an
/// Ogg Opus stream (§3). It carries Vorbis-comment-style metadata: a
/// vendor string and a list of `NAME=value` user comments, optionally
/// followed by unspecified binary data.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpusTags {
    /// The vendor string (§5.2 item 3).
    pub vendor: String,
    /// The user comments in packet order (§5.2 item 6), normally
    /// `NAME=value` strings (§5.2.1).
    pub comments: Vec<String>,
    /// Any bytes following the user comment list (§5.2: "zero-padding
    /// or other binary data that is not specified here"). See
    /// [`Self::trailing_data_should_be_preserved`].
    pub trailing: Vec<u8>,
}

impl OpusTags {
    /// Build `OpusTags` from every field, in declaration order.
    pub fn new(vendor: String, comments: Vec<String>, trailing: Vec<u8>) -> Self {
        Self {
            vendor,
            comments,
            trailing,
        }
    }

    /// Parse and validate a comment-header packet per RFC 7845 §5.2.
    ///
    /// Enforces the magic signature and every length MUST of §5.2: the
    /// vendor length, the comment count (checked against the space the
    /// comment length fields alone would need, *before* anything is
    /// allocated, as §5.2 advises against small headers claiming huge
    /// lists) and each comment length must all fit in the packet. The
    /// strings must be UTF-8. Anything after the comment list is kept
    /// verbatim in [`Self::trailing`].
    ///
    /// Memory (RFC 7845 §5.2: implementations "MUST avoid attempting to
    /// allocate excessive amounts of memory when presented with a very
    /// large comment header"): a packet larger than
    /// [`OPUS_TAGS_MAX_LEN`] (120 MB) is rejected with
    /// [`OpusTagsError::TooLarge`] before anything is allocated, as
    /// §5.2 allows, and the comment list grows with the comments
    /// actually read rather than being sized up front from the declared
    /// count. What is allocated is therefore bounded by the packet's
    /// own size.
    pub fn parse(packet: &[u8]) -> Result<Self, OpusTagsError> {
        fn read_u32(packet: &[u8], off: usize) -> Result<u32, OpusTagsError> {
            let bytes = packet.get(off..off + 4).ok_or(OpusTagsError::TooShort {
                got: packet.len(),
                need: off + 4,
            })?;
            Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }

        if packet.len() > OPUS_TAGS_MAX_LEN {
            return Err(OpusTagsError::TooLarge { len: packet.len() });
        }
        if packet.len() < OPUS_TAGS_MAGIC.len() {
            return Err(OpusTagsError::TooShort {
                got: packet.len(),
                need: 16,
            });
        }
        if &packet[..8] != OPUS_TAGS_MAGIC.as_slice() {
            return Err(OpusTagsError::BadMagic);
        }
        let vendor_len = read_u32(packet, 8)?;
        let mut off = 12;
        let available = packet.len() - off;
        if vendor_len as usize > available {
            return Err(OpusTagsError::VendorOverrun {
                length: vendor_len,
                available,
            });
        }
        let vendor = core::str::from_utf8(&packet[off..off + vendor_len as usize])
            .map_err(|_| OpusTagsError::InvalidUtf8 { index: None })?
            .to_owned();
        off += vendor_len as usize;

        let count = read_u32(packet, off)?;
        off += 4;
        let available = packet.len() - off;
        // Each comment needs at least its 4-byte length field.
        if u64::from(count) * 4 > available as u64 {
            return Err(OpusTagsError::CommentCountOverrun { count, available });
        }
        // Each `String` takes several times its 4-byte length field, so
        // the declared count only seeds a bounded reservation.
        let mut comments = Vec::with_capacity((count as usize).min(1024));
        for index in 0..count {
            let length = read_u32(packet, off)?;
            off += 4;
            let available = packet.len() - off;
            if length as usize > available {
                return Err(OpusTagsError::CommentOverrun {
                    index,
                    length,
                    available,
                });
            }
            let comment = core::str::from_utf8(&packet[off..off + length as usize])
                .map_err(|_| OpusTagsError::InvalidUtf8 { index: Some(index) })?;
            comments.push(comment.to_owned());
            off += length as usize;
        }
        Ok(OpusTags {
            vendor,
            comments,
            trailing: packet[off..].to_vec(),
        })
    }

    /// Compose the comment-header packet — the write-side mirror of
    /// [`Self::parse`]; the output always reparses equal.
    pub fn compose(&self) -> Result<Vec<u8>, OpusTagsError> {
        fn len32(n: usize) -> Result<[u8; 4], OpusTagsError> {
            u32::try_from(n)
                .map(u32::to_le_bytes)
                .map_err(|_| OpusTagsError::FieldTooLong)
        }
        let total = 16
            + self.vendor.len()
            + self.comments.iter().map(|c| 4 + c.len()).sum::<usize>()
            + self.trailing.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(OPUS_TAGS_MAGIC);
        out.extend_from_slice(&len32(self.vendor.len())?);
        out.extend_from_slice(self.vendor.as_bytes());
        out.extend_from_slice(&len32(self.comments.len())?);
        for c in &self.comments {
            out.extend_from_slice(&len32(c.len())?);
            out.extend_from_slice(c.as_bytes());
        }
        out.extend_from_slice(&self.trailing);
        Ok(out)
    }

    /// The values of every user comment named `name`, in packet order.
    ///
    /// A comment is `NAME=value` (§5.2.1, the Vorbis-comment format);
    /// names compare ASCII case-insensitively. Comments without an `=`
    /// never match.
    pub fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.comments.iter().filter_map(move |c| {
            let (n, v) = c.split_once('=')?;
            n.eq_ignore_ascii_case(name).then_some(v)
        })
    }

    /// The `R128_TRACK_GAIN` tag (§5.2.1) as a Q7.8 dB value, or
    /// `None` when absent. A player using it MUST apply it *in
    /// addition to* the identification header's output gain.
    ///
    /// Errors if the tag occurs more than once or its value breaks the
    /// §5.2.1 syntax (optional `+`/`-`, decimal digits only, at most 6
    /// characters, within -32768..=32767).
    pub fn r128_track_gain(&self) -> Result<Option<i16>, OpusTagsError> {
        self.r128_gain("R128_TRACK_GAIN")
    }

    /// The `R128_ALBUM_GAIN` tag (§5.2.1); same rules as
    /// [`Self::r128_track_gain`].
    pub fn r128_album_gain(&self) -> Result<Option<i16>, OpusTagsError> {
        self.r128_gain("R128_ALBUM_GAIN")
    }

    fn r128_gain(&self, name: &'static str) -> Result<Option<i16>, OpusTagsError> {
        let mut values = self.values(name);
        let Some(value) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some() {
            return Err(OpusTagsError::DuplicateTag { name });
        }
        let invalid = OpusTagsError::InvalidGainValue { name };
        let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
        if value.len() > 6 || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid);
        }
        // ≤ 6 characters always fit an i32; the range check is §5.2.1's.
        let n: i32 = value.parse().map_err(|_| invalid.clone())?;
        i16::try_from(n).map(Some).map_err(|_| invalid)
    }

    /// Whether editors SHOULD preserve [`Self::trailing`] when
    /// rewriting the tags: §5.2 — the data is significant when the
    /// least-significant bit of its first byte is 1; otherwise it MAY
    /// be treated as padding and dropped.
    pub fn trailing_data_should_be_preserved(&self) -> bool {
        self.trailing.first().is_some_and(|b| b & 1 == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal family-0 header with the given channel count.
    fn family0_header(channels: u8) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(OPUS_HEAD_MAGIC);
        h.push(1); // version
        h.push(channels);
        h.extend_from_slice(&3840u16.to_le_bytes()); // pre-skip
        h.extend_from_slice(&48000u32.to_le_bytes()); // input rate
        h.extend_from_slice(&0i16.to_le_bytes()); // gain
        h.push(0); // mapping family 0
        h
    }

    #[test]
    fn family0_mono_defaults() {
        let head = OpusHead::parse(&family0_header(1)).unwrap();
        assert_eq!(head.channel_count, 1);
        assert_eq!(head.pre_skip, 3840);
        assert_eq!(head.input_sample_rate, 48000);
        assert_eq!(head.mapping.stream_count, 1);
        assert_eq!(head.mapping.coupled_count, 0);
        assert_eq!(head.mapping.mapping, vec![0]);
        assert_eq!(head.mapping.decoded_channels(), 1);
    }

    #[test]
    fn family0_stereo_defaults() {
        let head = OpusHead::parse(&family0_header(2)).unwrap();
        assert_eq!(head.mapping.stream_count, 1);
        assert_eq!(head.mapping.coupled_count, 1); // C − 1
        assert_eq!(head.mapping.mapping, vec![0, 1]);
        assert_eq!(head.mapping.decoded_channels(), 2);
    }

    #[test]
    fn family0_rejects_more_than_two_channels() {
        assert_eq!(
            OpusHead::parse(&family0_header(3)),
            Err(OpusHeadError::ChannelCountForFamily {
                family: 0,
                channels: 3,
            })
        );
    }

    #[test]
    fn bad_magic_rejected() {
        let mut h = family0_header(1);
        h[0] = b'X';
        assert_eq!(OpusHead::parse(&h), Err(OpusHeadError::BadMagic));
    }

    #[test]
    fn too_short_rejected() {
        let h = vec![0u8; 10];
        assert_eq!(
            OpusHead::parse(&h),
            Err(OpusHeadError::TooShort { got: 10, need: 19 })
        );
    }

    #[test]
    fn incompatible_major_version_rejected() {
        let mut h = family0_header(1);
        h[8] = 0x10; // major version 1 ⇒ incompatible
        assert_eq!(
            OpusHead::parse(&h),
            Err(OpusHeadError::IncompatibleVersion { version: 0x10 })
        );
        // Minor-version bump within major 0 stays compatible.
        let mut h = family0_header(1);
        h[8] = 0x0F;
        assert!(OpusHead::parse(&h).is_ok());
    }

    #[test]
    fn zero_channels_rejected() {
        let mut h = family0_header(1);
        h[9] = 0;
        assert_eq!(OpusHead::parse(&h), Err(OpusHeadError::ZeroChannels));
    }

    /// A 6-channel (5.1) family-1 header: N = 4 streams, M = 2 coupled,
    /// Vorbis-order identity mapping `[0,1,2,3,4,5]`.
    fn family1_5_1_header() -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(OPUS_HEAD_MAGIC);
        h.push(1);
        h.push(6); // 6 output channels
        h.extend_from_slice(&312u16.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&0i16.to_le_bytes());
        h.push(1); // mapping family 1
        h.push(4); // N
        h.push(2); // M
        h.extend_from_slice(&[0, 1, 2, 3, 4, 5]); // C mapping octets
        h
    }

    #[test]
    fn family1_surround_table() {
        let head = OpusHead::parse(&family1_5_1_header()).unwrap();
        assert_eq!(head.mapping_family, 1);
        assert_eq!(head.channel_count, 6);
        assert_eq!(head.mapping.stream_count, 4);
        assert_eq!(head.mapping.coupled_count, 2);
        assert_eq!(head.mapping.decoded_channels(), 6); // M + N
        assert_eq!(head.mapping.mapping, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(head.mapping.output_channels(), 6);
    }

    #[test]
    fn family1_rejects_coupled_gt_streams() {
        let mut h = family1_5_1_header();
        h[20] = 5; // M = 5 > N = 4
        assert_eq!(
            OpusHead::parse(&h),
            Err(OpusHeadError::CoupledExceedsStreams {
                streams: 4,
                coupled: 5,
            })
        );
    }

    #[test]
    fn family1_rejects_zero_streams() {
        let mut h = family1_5_1_header();
        h[19] = 0;
        assert_eq!(OpusHead::parse(&h), Err(OpusHeadError::ZeroStreams));
    }

    #[test]
    fn family1_rejects_out_of_range_mapping_index() {
        let mut h = family1_5_1_header();
        h[21 + 5] = 6; // M + N = 6, so index 6 is out of range (and not 255)
        assert_eq!(
            OpusHead::parse(&h),
            Err(OpusHeadError::MappingIndexOutOfRange {
                output_channel: 5,
                index: 6,
                decoded_channels: 6,
            })
        );
        // The reserved silence index 255 is always accepted.
        let mut h = family1_5_1_header();
        h[21 + 5] = 255;
        assert!(OpusHead::parse(&h).is_ok());
    }

    #[test]
    fn family1_rejects_truncated_table() {
        let mut h = family1_5_1_header();
        h.truncate(22); // cut into the mapping octets
        assert!(matches!(
            OpusHead::parse(&h),
            Err(OpusHeadError::TooShort { .. })
        ));
    }

    #[test]
    fn family1_channel_count_bounds() {
        // Family 1 allows 1..=8; 9 channels is rejected.
        let mut h = Vec::new();
        h.extend_from_slice(OPUS_HEAD_MAGIC);
        h.push(1);
        h.push(9);
        h.extend_from_slice(&0u16.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&0i16.to_le_bytes());
        h.push(1);
        h.push(6);
        h.push(2);
        h.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 0]);
        assert_eq!(
            OpusHead::parse(&h),
            Err(OpusHeadError::ChannelCountForFamily {
                family: 1,
                channels: 9,
            })
        );
    }

    #[test]
    fn output_gain_linear_unity_at_zero() {
        let head = OpusHead::parse(&family0_header(1)).unwrap();
        assert!((head.output_gain_linear() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn output_gain_linear_positive_amplifies() {
        let mut h = family0_header(1);
        // +6.02 dB ≈ Q7.8 value 256*6 = 1536 → ~2x linear.
        let g: i16 = 1536;
        h[16..18].copy_from_slice(&g.to_le_bytes());
        let head = OpusHead::parse(&h).unwrap();
        assert!(head.output_gain_linear() > 1.9 && head.output_gain_linear() < 2.1);
    }

    #[test]
    fn apply_output_gain_zero_is_noop() {
        let mut pcm = vec![100i16, -200, 32767, -32768];
        let before = pcm.clone();
        apply_output_gain(&mut pcm, 0);
        assert_eq!(pcm, before);
    }

    #[test]
    fn apply_output_gain_doubles_at_plus_6db() {
        // +6.02 dB ≈ Q7.8 1536 → ×2.
        let mut pcm = vec![100i16, -100, 50];
        apply_output_gain(&mut pcm, 1536);
        assert_eq!(pcm[0], 200);
        assert_eq!(pcm[1], -200);
        assert_eq!(pcm[2], 100);
    }

    #[test]
    fn apply_output_gain_saturates() {
        // A large positive gain pushes a mid-scale sample past i16::MAX;
        // it must clamp, not wrap.
        let mut pcm = vec![20000i16, -20000];
        apply_output_gain(&mut pcm, 1536); // ×2 → 40000 > 32767
        assert_eq!(pcm[0], i16::MAX);
        assert_eq!(pcm[1], i16::MIN);
    }

    #[test]
    fn apply_gain_via_head() {
        let mut h = family0_header(1);
        h[16..18].copy_from_slice(&1536i16.to_le_bytes());
        let head = OpusHead::parse(&h).unwrap();
        let mut pcm = vec![10i16, -10];
        head.apply_gain(&mut pcm);
        assert_eq!(pcm, vec![20, -20]);
    }

    #[test]
    fn pre_skip_consumes_across_packets() {
        // 312-sample pre-skip (the fixture value) spread across 20 ms
        // packets of 960 samples each: the first packet drops all 312,
        // subsequent packets drop none.
        let mut ps = PreSkip::new(312);
        assert!(!ps.is_done());
        assert_eq!(ps.remaining(), 312);
        assert_eq!(ps.consume(960), 312);
        assert!(ps.is_done());
        assert_eq!(ps.consume(960), 0);
    }

    /// compose ∘ parse is the identity on header bytes: the family-0
    /// mono/stereo defaults and the family-1 5.1 table all re-emit
    /// byte-identically, and compose ∘ parse on a composed value
    /// roundtrips the struct.
    #[test]
    fn compose_roundtrips_parse() {
        for bytes in [family0_header(1), family0_header(2), family1_5_1_header()] {
            let head = OpusHead::parse(&bytes).unwrap();
            let composed = head.compose().unwrap();
            assert_eq!(composed, bytes);
            assert_eq!(OpusHead::parse(&composed).unwrap(), head);
        }
    }

    /// compose enforces the same MUSTs as parse: bad version nibble,
    /// zero channels, family-0 with a non-default table or > 2
    /// channels, zero streams, M > N, oversized index space, mapping
    /// length mismatch, and out-of-range mapping indices.
    #[test]
    fn compose_rejects_invalid_headers() {
        let base = OpusHead::parse(&family1_5_1_header()).unwrap();

        let mut h = base.clone();
        h.version = 0x20;
        assert!(matches!(
            h.compose(),
            Err(OpusHeadError::IncompatibleVersion { .. })
        ));

        let mut h = base.clone();
        h.channel_count = 0;
        assert_eq!(h.compose(), Err(OpusHeadError::ZeroChannels));

        // Family 0 with a non-default table.
        let mut h = OpusHead::parse(&family0_header(2)).unwrap();
        h.mapping.mapping = vec![1, 0];
        assert!(matches!(
            h.compose(),
            Err(OpusHeadError::ChannelCountForFamily { family: 0, .. })
        ));

        // Family 0 cannot carry more than 2 channels.
        let mut h = OpusHead::parse(&family0_header(2)).unwrap();
        h.channel_count = 3;
        h.mapping.mapping = vec![0, 1, 2];
        assert!(matches!(
            h.compose(),
            Err(OpusHeadError::ChannelCountForFamily { family: 0, .. })
        ));

        let mut h = base.clone();
        h.mapping.stream_count = 0;
        h.mapping.coupled_count = 0;
        assert_eq!(h.compose(), Err(OpusHeadError::ZeroStreams));

        let mut h = base.clone();
        h.mapping.coupled_count = h.mapping.stream_count + 1;
        assert!(matches!(
            h.compose(),
            Err(OpusHeadError::CoupledExceedsStreams { .. })
        ));

        let mut h = base.clone();
        h.mapping.stream_count = 200;
        h.mapping.coupled_count = 100;
        assert!(matches!(
            h.compose(),
            Err(OpusHeadError::TooManyDecodedChannels { .. })
        ));

        // Mapping-table length must equal the channel count.
        let mut h = base.clone();
        h.mapping.mapping.pop();
        assert!(matches!(h.compose(), Err(OpusHeadError::TooShort { .. })));

        // Mapping index outside the decoded-channel space (and != 255).
        let mut h = base.clone();
        h.mapping.mapping[3] = 6; // decoded channels = M + N = 6 ⇒ max 5
        assert!(matches!(
            h.compose(),
            Err(OpusHeadError::MappingIndexOutOfRange { .. })
        ));
        // ... while 255 (silence) is legal.
        let mut h = base.clone();
        h.mapping.mapping[3] = 255;
        let bytes = h.compose().unwrap();
        assert_eq!(OpusHead::parse(&bytes).unwrap(), h);
    }

    #[test]
    fn pre_skip_spanning_multiple_packets() {
        // A pre-skip larger than one packet drains over several.
        let mut ps = PreSkip::new(1500);
        assert_eq!(ps.consume(960), 960);
        assert_eq!(ps.remaining(), 540);
        assert_eq!(ps.consume(960), 540);
        assert!(ps.is_done());
        assert_eq!(ps.consume(960), 0);
    }

    /// Build a family-`family` header with an explicit table.
    fn table_header(family: u8, version: u8, n: u8, m: u8, map: &[u8]) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(OPUS_HEAD_MAGIC);
        h.push(version);
        h.push(map.len() as u8);
        h.extend_from_slice(&312u16.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&0i16.to_le_bytes());
        h.push(family);
        h.push(n);
        h.push(m);
        h.extend_from_slice(map);
        h
    }

    /// §5.1 item 2: every version 0..=15 (major nibble 0, any minor
    /// nibble) is accepted; every version ≥ 16 is incompatible.
    #[test]
    fn version_nibble_rule_exhaustive() {
        for v in 0u8..=255 {
            let mut h = family0_header(2);
            h[8] = v;
            let got = OpusHead::parse(&h);
            if v <= 15 {
                assert_eq!(got.unwrap().version, v, "version {v} must be accepted");
            } else {
                assert_eq!(
                    got,
                    Err(OpusHeadError::IncompatibleVersion { version: v }),
                    "version {v} must be rejected"
                );
            }
        }
        let msg = OpusHeadError::IncompatibleVersion { version: 16 }.to_string();
        assert!(msg.contains("version 16"), "{msg}");
        assert!(msg.contains("major version 1"), "{msg}");
    }

    /// §5.1: a compatible-major / newer-minor header MUST NOT be
    /// rejected for carrying data after the fields specified here.
    #[test]
    fn trailing_data_from_newer_minor_version_accepted() {
        let mut h = family0_header(2);
        h[8] = 0x03;
        let base = OpusHead::parse(&h).unwrap();
        h.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(OpusHead::parse(&h).unwrap(), base);

        let mut h = table_header(1, 0x0F, 4, 2, &[0, 4, 1, 2, 3, 5]);
        let base = OpusHead::parse(&h).unwrap();
        h.extend_from_slice(&[1, 2, 3]);
        assert_eq!(OpusHead::parse(&h).unwrap(), base);
    }

    /// §5.1.1 item 2: `M + N ≤ 255` on the parse side (N = M = 128).
    #[test]
    fn parse_rejects_more_than_255_decoded_channels() {
        let h = table_header(255, 1, 128, 128, &[0]);
        assert_eq!(
            OpusHead::parse(&h),
            Err(OpusHeadError::TooManyDecodedChannels {
                streams: 128,
                coupled: 128,
            })
        );
        // The bound itself (M + N = 255) is legal.
        let h = table_header(255, 1, 128, 127, &[254, 255]);
        let head = OpusHead::parse(&h).unwrap();
        assert_eq!(head.mapping.decoded_channels(), 255);
    }

    /// §5.1.1 item 2: `M = N` (every stream coupled) is legal; §5.1.1
    /// item 3: `C` need not equal `M + N`, indices may repeat and
    /// decoded channels may go unused.
    #[test]
    fn mapping_shapes_the_rfc_allows() {
        let head = OpusHead::parse(&table_header(1, 1, 2, 2, &[0, 1, 2, 3])).unwrap();
        assert_eq!(head.mapping.decoded_channels(), 4);
        // C = 1 from M + N = 3 decoded channels.
        let head = OpusHead::parse(&table_header(1, 1, 2, 1, &[2])).unwrap();
        assert_eq!(head.channel_count, 1);
        // Repeated index, unused channels.
        let head = OpusHead::parse(&table_header(1, 1, 3, 0, &[1, 1, 1])).unwrap();
        assert_eq!(head.mapping.mapping, vec![1, 1, 1]);
    }

    /// §5.1.1.3: family 255 allows up to 255 output channels;
    /// §5.1.1.4: reserved families 4..=254 are read with the same
    /// table (RFC 8486 §5.1), but are not recognised (RFC 8486 §5.2).
    #[test]
    fn family_255_and_reserved_families() {
        let map: Vec<u8> = (0..255u8)
            .map(|c| if c % 7 == 0 { 255 } else { c % 3 })
            .collect();
        let head = OpusHead::parse(&table_header(255, 1, 2, 1, &map)).unwrap();
        assert_eq!(head.channel_count, 255);
        assert_eq!(head.mapping.mapping, map);
        assert!(head.is_defined_mapping_family());
        assert_eq!(head.speaker_positions(), None);

        for family in [4u8, 100, 240, 254] {
            let h = table_header(family, 1, 1, 0, &[0, 255, 0]);
            let head = OpusHead::parse(&h).unwrap();
            assert_eq!(head.mapping_family, family);
            assert_eq!(
                head.mapping,
                ChannelMappingTable::new(1, 0, vec![0, 255, 0])
            );
            assert!(!head.is_defined_mapping_family());
            assert_eq!(head.speaker_positions(), None);
            // Reserved families get the same MUST checks as 255.
            let bad = table_header(family, 1, 1, 0, &[1]);
            assert!(matches!(
                OpusHead::parse(&bad),
                Err(OpusHeadError::MappingIndexOutOfRange { .. })
            ));
            assert_eq!(head.compose().unwrap(), h);
        }
    }

    /// §5.1.1.1 / §5.1.1.2 speaker positions (Vorbis channel order).
    #[test]
    fn speaker_positions_follow_the_vorbis_order() {
        use SpeakerPosition::*;
        let head = OpusHead::parse(&family0_header(1)).unwrap();
        assert_eq!(head.speaker_positions(), Some(&[Mono][..]));
        let head = OpusHead::parse(&family0_header(2)).unwrap();
        assert_eq!(head.speaker_positions(), Some(&[FrontLeft, FrontRight][..]));

        let want: [&[SpeakerPosition]; 8] = [
            &[Mono],
            &[FrontLeft, FrontRight],
            &[FrontLeft, FrontCenter, FrontRight],
            &[FrontLeft, FrontRight, RearLeft, RearRight],
            &[FrontLeft, FrontCenter, FrontRight, RearLeft, RearRight],
            &[FrontLeft, FrontCenter, FrontRight, RearLeft, RearRight, Lfe],
            &[
                FrontLeft,
                FrontCenter,
                FrontRight,
                SideLeft,
                SideRight,
                RearCenter,
                Lfe,
            ],
            &[
                FrontLeft,
                FrontCenter,
                FrontRight,
                SideLeft,
                SideRight,
                RearLeft,
                RearRight,
                Lfe,
            ],
        ];
        for (i, layout) in want.iter().enumerate() {
            let c = i as u8 + 1;
            let map: Vec<u8> = (0..c).collect();
            let head = OpusHead::parse(&table_header(1, 1, c, 0, &map)).unwrap();
            assert_eq!(head.speaker_positions(), Some(*layout), "C = {c}");
        }
    }

    /// §5.1 item 6: the gain is exactly `pow(10, g / (20 * 256))`, i.e.
    /// Q7.8 dB — 256 units are 1 dB — over the whole signed range.
    #[test]
    fn output_gain_formula_is_exact_q7_8_db() {
        for g in [i16::MIN, -5120, -573, -1, 0, 1, 111, 256, 5120, i16::MAX] {
            let mut h = family0_header(1);
            h[16..18].copy_from_slice(&g.to_le_bytes());
            let head = OpusHead::parse(&h).unwrap();
            assert_eq!(head.output_gain_q7_8, g, "signed little-endian field");
            let want = 10f64.powf(f64::from(g) / 5120.0);
            assert!(
                (head.output_gain_linear() / want - 1.0).abs() < 1e-12,
                "g = {g}"
            );
        }
        // 256 = +1 dB; 5120 = +20 dB = ×10; −5120 = ×0.1.
        let mut pcm = vec![1000i16, -1000, 1001];
        apply_output_gain(&mut pcm, 5120);
        assert_eq!(pcm, vec![10000, -10000, 10010]);
        apply_output_gain(&mut pcm, -5120);
        assert_eq!(pcm, vec![1000, -1000, 1001]);
        // −128 dB drives full scale to silence.
        let mut pcm = vec![i16::MAX, i16::MIN];
        apply_output_gain(&mut pcm, i16::MIN);
        assert_eq!(pcm, vec![0, 0]);
    }

    /// `ChannelMappingTable::validate` enforces every §5.1.1 MUST.
    #[test]
    fn mapping_table_validate() {
        assert_eq!(
            ChannelMappingTable::new(4, 2, vec![0, 1, 2, 3, 4, 5]).validate(),
            Ok(())
        );
        assert_eq!(ChannelMappingTable::new(1, 0, vec![255]).validate(), Ok(()));
        assert_eq!(
            ChannelMappingTable::new(1, 0, vec![]).validate(),
            Err(OpusHeadError::ZeroChannels)
        );
        assert_eq!(
            ChannelMappingTable::new(0, 0, vec![255]).validate(),
            Err(OpusHeadError::ZeroStreams)
        );
        assert_eq!(
            ChannelMappingTable::new(1, 2, vec![0]).validate(),
            Err(OpusHeadError::CoupledExceedsStreams {
                streams: 1,
                coupled: 2
            })
        );
        assert_eq!(
            ChannelMappingTable::new(200, 100, vec![0]).validate(),
            Err(OpusHeadError::TooManyDecodedChannels {
                streams: 200,
                coupled: 100
            })
        );
        assert_eq!(
            ChannelMappingTable::new(2, 1, vec![0, 3]).validate(),
            Err(OpusHeadError::MappingIndexOutOfRange {
                output_channel: 1,
                index: 3,
                decoded_channels: 3
            })
        );
        assert!(
            ChannelMappingTable::new(1, 0, vec![0; 256])
                .validate()
                .is_err()
        );
    }

    /// Build an OpusTags packet from raw parts.
    fn tags_packet(vendor: &[u8], comments: &[&[u8]], trailing: &[u8]) -> Vec<u8> {
        let mut p = OPUS_TAGS_MAGIC.to_vec();
        p.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        p.extend_from_slice(vendor);
        p.extend_from_slice(&(comments.len() as u32).to_le_bytes());
        for c in comments {
            p.extend_from_slice(&(c.len() as u32).to_le_bytes());
            p.extend_from_slice(c);
        }
        p.extend_from_slice(trailing);
        p
    }

    #[test]
    fn opus_tags_roundtrip() {
        let bytes = tags_packet(
            b"vendor \xC3\xA9",
            &[b"TITLE=x", b"ARTIST=y", b""],
            &[1, 0, 0],
        );
        let tags = OpusTags::parse(&bytes).unwrap();
        assert_eq!(tags.vendor, "vendor \u{e9}");
        assert_eq!(tags.comments, vec!["TITLE=x", "ARTIST=y", ""]);
        assert_eq!(tags.trailing, vec![1, 0, 0]);
        assert!(tags.trailing_data_should_be_preserved());
        assert_eq!(tags.compose().unwrap(), bytes);
        assert_eq!(tags.values("title").collect::<Vec<_>>(), vec!["x"]);

        // Zero comments, no trailing data: the minimal 16-byte header.
        let bytes = tags_packet(b"", &[], &[]);
        assert_eq!(bytes.len(), 16);
        let tags = OpusTags::parse(&bytes).unwrap();
        assert!(tags.comments.is_empty() && !tags.trailing_data_should_be_preserved());
        assert_eq!(OpusTags::new(String::new(), vec![], vec![]), tags);
        // LSB 0 trailing data is padding.
        let tags = OpusTags::parse(&tags_packet(b"v", &[], &[0, 0xFF])).unwrap();
        assert!(!tags.trailing_data_should_be_preserved());
    }

    /// Every §5.2 length MUST is enforced before allocation.
    #[test]
    fn opus_tags_rejects_malformed_lengths() {
        let good = tags_packet(b"vend", &[b"A=1"], &[]);
        assert_eq!(
            OpusTags::parse(&good[..6]),
            Err(OpusTagsError::TooShort { got: 6, need: 16 })
        );
        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(OpusTags::parse(&bad), Err(OpusTagsError::BadMagic));
        // Missing vendor length / comment count fields.
        assert!(matches!(
            OpusTags::parse(&good[..10]),
            Err(OpusTagsError::TooShort { .. })
        ));
        assert!(matches!(
            OpusTags::parse(&good[..17]),
            Err(OpusTagsError::TooShort { .. })
        ));
        // Vendor length past the end.
        let mut bad = good.clone();
        bad[8..12].copy_from_slice(&1000u32.to_le_bytes());
        assert!(matches!(
            OpusTags::parse(&bad),
            Err(OpusTagsError::VendorOverrun { length: 1000, .. })
        ));
        // A huge comment count in a tiny packet fails before allocating.
        let mut bad = tags_packet(b"vend", &[], &[]);
        bad[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            OpusTags::parse(&bad),
            Err(OpusTagsError::CommentCountOverrun {
                count: u32::MAX,
                ..
            })
        ));
        // Comment length past the end.
        let mut bad = good.clone();
        bad[20..24].copy_from_slice(&4u32.to_le_bytes());
        assert!(matches!(
            OpusTags::parse(&bad),
            Err(OpusTagsError::CommentOverrun {
                index: 0,
                length: 4,
                ..
            })
        ));
        // Invalid UTF-8.
        assert_eq!(
            OpusTags::parse(&tags_packet(b"\xFF", &[], &[])),
            Err(OpusTagsError::InvalidUtf8 { index: None })
        );
        assert_eq!(
            OpusTags::parse(&tags_packet(b"v", &[b"A=1", b"B=\xC3"], &[])),
            Err(OpusTagsError::InvalidUtf8 { index: Some(1) })
        );
    }

    /// §5.2.1 R128 gain tag syntax and uniqueness.
    #[test]
    fn opus_tags_r128_gains() {
        let tags = |c: &[&str]| {
            OpusTags::new(
                "v".into(),
                c.iter().map(|s| s.to_string()).collect(),
                vec![],
            )
        };
        let t = tags(&["R128_TRACK_GAIN=-573", "r128_album_gain=111"]);
        assert_eq!(t.r128_track_gain(), Ok(Some(-573)));
        assert_eq!(t.r128_album_gain(), Ok(Some(111)));
        assert_eq!(tags(&[]).r128_track_gain(), Ok(None));
        for ok in ["+32767", "-32768", "000001", "0", "+0"] {
            let want: i16 = ok.parse().unwrap();
            assert_eq!(
                tags(&[&format!("R128_TRACK_GAIN={ok}")]).r128_track_gain(),
                Ok(Some(want)),
                "{ok}"
            );
        }
        for bad in [
            "32768", "-32769", "0000001", "", "+", "1.5", " 1", "1 ", "0x10", "--1",
        ] {
            assert_eq!(
                tags(&[&format!("R128_TRACK_GAIN={bad}")]).r128_track_gain(),
                Err(OpusTagsError::InvalidGainValue {
                    name: "R128_TRACK_GAIN"
                }),
                "{bad:?}"
            );
        }
        assert_eq!(
            tags(&["R128_ALBUM_GAIN=1", "R128_ALBUM_GAIN=1"]).r128_album_gain(),
            Err(OpusTagsError::DuplicateTag {
                name: "R128_ALBUM_GAIN"
            })
        );
    }

    #[test]
    fn pre_skip_from_head() {
        let head = OpusHead::parse(&family0_header(1)).unwrap();
        // family0_header sets pre-skip 3840.
        let ps = PreSkip::from_head(&head);
        assert_eq!(ps.remaining(), 3840);
    }
}
