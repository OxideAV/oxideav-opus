//! The registry decoder hands surround frames over in the order of the
//! layout it names, whatever order the stream codes them in
//! (RFC 7845 §5.1.1.2 puts the centre second and the LFE last).
#![cfg(feature = "registry")]

use oxideav_core::{
    ChannelLayout, CodecId, CodecParameters, Error, ExecutionContext, Frame, Packet, TimeBase,
};
use oxideav_opus::multistream::MultistreamDecoder;
use oxideav_opus::opus_head::OpusHead;
use oxideav_opus::registry::make_decoder;

/// The packets of a single-stream Ogg file.
fn ogg_packets(mut data: &[u8]) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut current = Vec::new();
    while data.len() >= 27 {
        assert_eq!(&data[..4], b"OggS");
        let segments = data[26] as usize;
        let (table, mut body) = data[27..].split_at(segments);
        for &len in table {
            let (segment, rest) = body.split_at(usize::from(len));
            current.extend_from_slice(segment);
            body = rest;
            if len < 255 {
                packets.push(std::mem::take(&mut current));
            }
        }
        data = body;
    }
    packets
}

#[test]
fn surround_51_is_delivered_in_the_order_of_its_layout() {
    let packets = ogg_packets(include_bytes!("fixtures/multistream-5.1.opus"));
    let head = OpusHead::parse(&packets[0]).expect("OpusHead");
    assert_eq!((head.mapping_family, head.channel_count), (1, 6));

    // The coded order: FL, FC, FR, RL, RR, LFE.
    let mut coded = Vec::new();
    let mut multistream = MultistreamDecoder::from_head(&head);
    for packet in &packets[2..] {
        coded.extend(multistream.decode_packet(packet).expect("decode").pcm);
    }
    let coded = &coded[usize::from(head.pre_skip) * 6..];

    let mut params = CodecParameters::audio(CodecId::new("opus"));
    params.extradata = packets[0].clone();
    let mut dec = make_decoder(&params).expect("decoder");
    dec.set_execution_context(&ExecutionContext::serial());
    let shape = dec.output_params().expect("known from the OpusHead");
    assert_eq!(shape.channel_layout, Some(ChannelLayout::Surround51));
    let mut delivered = Vec::new();
    for packet in &packets[2..] {
        dec.send_packet(&Packet::new(0, TimeBase::new(1, 1000), packet.clone()))
            .expect("send");
        loop {
            match dec.receive_frame() {
                Ok(Frame::Audio(a)) => delivered.extend(
                    a.data[0]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(i16::from_le_bytes),
                ),
                Ok(other) => panic!("unexpected {other:?}"),
                Err(Error::NeedMore) => break,
                Err(e) => panic!("receive_frame: {e}"),
            }
        }
    }

    assert_eq!(delivered.len(), coded.len());
    let channel =
        |pcm: &[i16], c: usize| -> Vec<i16> { pcm.iter().skip(c).step_by(6).copied().collect() };
    // `Surround51`: FL, FR, FC, LFE, then the surrounds.
    for (i, place) in [0, 2, 1, 5, 3, 4].into_iter().enumerate() {
        assert_eq!(channel(&delivered, i), channel(coded, place), "channel {i}");
    }
    // The fixture tells the channels apart, so the order is really checked.
    assert_ne!(channel(coded, 1), channel(coded, 2));
    assert_ne!(channel(coded, 3), channel(coded, 5));
}
