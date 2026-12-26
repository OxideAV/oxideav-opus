//! Regressions found by the `silk_elected_roundtrip` fuzz target:
//! inputs on which the SILK-layer election must keep producing packets
//! its own decoder accepts.
//!
//! [`replay`] interprets an input exactly as the fuzz target does (a
//! configuration byte, a loss-percentage byte, then a per-packet byte
//! target followed by the PCM, cycled over the remaining bytes).

use oxideav_opus::decoder::OpusDecoder;
use oxideav_opus::silk_encoder::{SilkEncoderMono, SilkEncoderStereo};
use oxideav_opus::toc::Bandwidth;

fn replay(data: &[u8]) {
    let cfg = data[0];
    let bandwidth = match cfg & 3 {
        0 => Bandwidth::Nb,
        1 => Bandwidth::Mb,
        _ => Bandwidth::Wb,
    };
    let tenths: u16 = match (cfg >> 2) & 3 {
        0 => 100,
        1 => 200,
        2 => 400,
        _ => 600,
    };
    let stereo = (cfg >> 4) & 1 == 1;
    let fec = (cfg >> 5) & 1 == 1;
    let nsq_states = match (cfg >> 6) & 3 {
        0 | 1 => 1usize,
        2 => 2,
        _ => 4,
    };
    let loss_perc = data[1] % 101;
    let rest = &data[2..];
    assert!(rest.len() >= 4);

    let expected_per_channel_48k = 48 * usize::from(tenths) / 10;
    let mut dec = OpusDecoder::new();
    let max_packets = 6usize;

    if stereo {
        let mut enc = SilkEncoderStereo::with_packet_duration(bandwidth, tenths).expect("encoder");
        enc.set_fec(fec);
        enc.set_nsq_delayed_decision(nsq_states);
        enc.set_packet_loss_perc(loss_perc);
        let spf = enc.frame_samples();
        let mut pos = 0usize;
        for packet_index in 0..max_packets {
            if pos >= rest.len() {
                break;
            }
            let target = 2 + usize::from(rest[pos]) * 5;
            pos += 1;
            let mut left = Vec::with_capacity(spf);
            let mut right = Vec::with_capacity(spf);
            for i in 0..spf {
                let b = rest[(pos + 2 * i) % rest.len()] as i8;
                let c = rest[(pos + 2 * i + 1) % rest.len()] as i8;
                left.push(f32::from(b) / 128.0);
                right.push(f32::from(c) / 128.0);
            }
            pos += spf.min(rest.len());
            let out = enc
                .encode_packet_elected(&left, &right, None, target)
                .unwrap_or_else(|e| panic!("packet {packet_index}: stereo election failed: {e:?}"));
            assert!(out.packet.len() <= 1276, "packet {packet_index}");
            let audio = dec
                .decode_packet(&out.packet)
                .unwrap_or_else(|e| panic!("packet {packet_index}: decode failed: {e:?}"));
            assert_eq!(audio.channels, 2);
            assert_eq!(audio.samples_per_channel(), expected_per_channel_48k);
        }
    } else {
        let mut enc = SilkEncoderMono::with_packet_duration(bandwidth, tenths).expect("encoder");
        enc.set_fec(fec);
        enc.set_nsq_delayed_decision(nsq_states);
        enc.set_packet_loss_perc(loss_perc);
        let spf = enc.frame_samples();
        let mut pos = 0usize;
        for packet_index in 0..max_packets {
            if pos >= rest.len() {
                break;
            }
            let target = 2 + usize::from(rest[pos]) * 5;
            pos += 1;
            let mut pcm = Vec::with_capacity(spf);
            for i in 0..spf {
                let b = rest[(pos + i) % rest.len()] as i8;
                pcm.push(f32::from(b) / 128.0);
            }
            pos += spf.min(rest.len());
            let out = enc
                .encode_packet_elected(&pcm, target)
                .unwrap_or_else(|e| panic!("packet {packet_index}: mono election failed: {e:?}"));
            assert!(out.packet.len() <= 1276, "packet {packet_index}");
            let audio = dec
                .decode_packet(&out.packet)
                .unwrap_or_else(|e| panic!("packet {packet_index}: decode failed: {e:?}"));
            assert_eq!(audio.channels, 1);
            assert_eq!(audio.samples_per_channel(), expected_per_channel_48k);
        }
    }
}

#[test]
fn stereo_60ms_four_state_square_wave_a() {
    replay(&[0xff, 0xff, 0xfb, 0x00, 0xff, 0x06]);
}

#[test]
fn stereo_60ms_four_state_square_wave_b() {
    replay(&[0xfe, 0xff, 0xff, 0xff, 0x0a, 0x0a]);
}

#[test]
fn stereo_60ms_four_state_square_wave_c() {
    replay(&[0xff, 0x42, 0x4e, 0x0a, 0x4e, 0x0a]);
}
