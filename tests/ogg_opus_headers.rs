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
