//! RFC 7845 §5 header packets of every committed Ogg Opus fixture:
//! the identification header (§5.1) and the comment header (§5.2) of
//! each file parse, validate and recompose byte-identically, and §3's
//! packet organisation holds (ID header first, comment header second,
//! no zero-octet audio packet).

use oxideav_opus::opus_head::OpusTags;
use oxideav_opus::{OpusHead, split_multistream_packet};

/// Test-only Ogg de-lacer: every logical packet of the file, in order.
fn ogg_packets(data: &[u8]) -> Vec<Vec<u8>> {
    let mut off = 0usize;
    let mut packets = Vec::new();
    let mut cur = Vec::new();
    while off + 27 <= data.len() {
        assert_eq!(&data[off..off + 4], b"OggS");
        let nseg = data[off + 26] as usize;
        let table = &data[off + 27..off + 27 + nseg];
        let mut p = off + 27 + nseg;
        for &s in table {
            cur.extend_from_slice(&data[p..p + s as usize]);
            p += s as usize;
            if s < 255 {
                packets.push(std::mem::take(&mut cur));
            }
        }
        off = p;
    }
    packets
}

fn fixtures() -> Vec<(String, Vec<u8>)> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let path = e.unwrap().path();
            (path.extension()? == "opus").then(|| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read(&path).unwrap())
            })
        })
        .collect();
    out.sort();
    assert!(out.len() >= 10, "fixture corpus missing");
    out
}

#[test]
fn every_fixture_has_valid_head_and_tags() {
    for (name, data) in fixtures() {
        let packets = ogg_packets(&data);
        assert!(packets.len() > 2, "{name}: no audio");

        let head = OpusHead::parse(&packets[0]).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(head.version, 1, "{name}: muxers MUST write version 1");
        assert_eq!(
            head.compose().unwrap(),
            packets[0],
            "{name}: OpusHead recompose"
        );
        assert_eq!(head.mapping.validate(), Ok(()), "{name}");
        assert!(head.speaker_positions().is_some(), "{name}: family 0/1");

        let tags = OpusTags::parse(&packets[1]).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            tags.compose().unwrap(),
            packets[1],
            "{name}: OpusTags recompose"
        );
        // §5.2.1 gain tags, when present, are well-formed.
        tags.r128_track_gain().unwrap();
        tags.r128_album_gain().unwrap();

        // §3: N Opus packets per audio data packet, none zero-octet.
        for (i, p) in packets[2..].iter().enumerate() {
            assert!(!p.is_empty(), "{name}: zero-octet audio packet {i}");
            let streams = split_multistream_packet(p, head.mapping.stream_count)
                .unwrap_or_else(|e| panic!("{name}: packet {i}: {e}"));
            assert_eq!(streams.len(), head.mapping.stream_count as usize);
        }
    }
}

#[test]
fn header_packets_are_not_interchangeable() {
    // §5.1 / §5.2: both magics start with "Op", an invalid TOC
    // sequence, so a header is never mistaken for audio; the two
    // header parsers reject each other's packets.
    for (name, data) in fixtures() {
        let packets = ogg_packets(&data);
        assert!(OpusHead::parse(&packets[1]).is_err(), "{name}");
        assert!(OpusTags::parse(&packets[0]).is_err(), "{name}");
    }
}

/// RFC 7845 §5.2: a comment header over 120 MB MAY be treated as
/// invalid; `OpusTags::parse` does so before allocating anything.
#[test]
fn comment_header_size_cap() {
    use oxideav_opus::opus_head::{OPUS_TAGS_MAX_LEN, OpusTagsError};
    assert_eq!(OPUS_TAGS_MAX_LEN, 125_829_120);

    // Exactly at the cap: a valid header padded with trailing data.
    let mut tags = OpusTags::new("v".into(), vec!["A=b".into()], Vec::new())
        .compose()
        .unwrap();
    let header_len = tags.len();
    tags.resize(OPUS_TAGS_MAX_LEN, 0);
    let parsed = OpusTags::parse(&tags).unwrap();
    assert_eq!(parsed.comments, ["A=b"]);
    assert_eq!(parsed.trailing.len(), OPUS_TAGS_MAX_LEN - header_len);
    drop(parsed);

    // One octet over: rejected.
    tags.push(0);
    assert_eq!(
        OpusTags::parse(&tags),
        Err(OpusTagsError::TooLarge {
            len: OPUS_TAGS_MAX_LEN + 1
        })
    );
}

/// A small header claiming the largest comment count its bytes allow
/// still parses (the count only bounds, never sizes, the allocation).
#[test]
fn comment_count_does_not_size_the_allocation() {
    let mut tags = b"OpusTags".to_vec();
    tags.extend_from_slice(&0u32.to_le_bytes());
    let count = 100_000u32;
    tags.extend_from_slice(&count.to_le_bytes());
    for _ in 0..count {
        tags.extend_from_slice(&0u32.to_le_bytes());
    }
    let parsed = OpusTags::parse(&tags).unwrap();
    assert_eq!(parsed.comments.len(), count as usize);
    assert!(parsed.comments.iter().all(String::is_empty));
}

/// RFC 7845 §6: 61,440 octets per Opus stream.
#[test]
fn audio_packet_size_limit() {
    use oxideav_opus::multistream::{MAX_AUDIO_PACKET_BYTES_PER_STREAM, ogg_audio_packet_limit};
    assert_eq!(MAX_AUDIO_PACKET_BYTES_PER_STREAM, 61_440);
    assert_eq!(ogg_audio_packet_limit(0), 61_440);
    assert_eq!(ogg_audio_packet_limit(1), 61_440);
    assert_eq!(ogg_audio_packet_limit(8), 491_520);
    assert_eq!(ogg_audio_packet_limit(255), 15_667_200);
    // §6: the largest valid packet without padding, (61,298 * N - 2)
    // octets, stays within the limit for every N.
    for n in 1..=255u8 {
        assert!(61_298 * usize::from(n) - 2 <= ogg_audio_packet_limit(n));
    }
    // The fixtures' packets all fit.
    for (name, data) in fixtures() {
        let packets = ogg_packets(&data);
        let n = OpusHead::parse(&packets[0]).unwrap().mapping.stream_count;
        for p in &packets[2..] {
            assert!(p.len() <= ogg_audio_packet_limit(n), "{name}");
        }
    }
}

/// RFC 7845 §4.6 seek pre-roll: 80 ms, falling back to the stream start.
#[test]
fn seek_pre_roll() {
    use oxideav_opus::opus_head::{PRE_ROLL_SAMPLES_48K, pre_roll_start};
    assert_eq!(PRE_ROLL_SAMPLES_48K, 3_840);
    assert_eq!(pre_roll_start(48_000, 0), Some(44_160));
    assert_eq!(pre_roll_start(3_840, 0), Some(0));
    assert_eq!(pre_roll_start(3_839, 0), None);
    assert_eq!(pre_roll_start(0, 0), None);
    // A stream whose initial PCM position is not 0 (§4.5).
    assert_eq!(pre_roll_start(10_000, 6_160), Some(6_160));
    assert_eq!(pre_roll_start(10_000, 6_161), None);
}
