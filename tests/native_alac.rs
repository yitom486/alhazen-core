#![cfg(feature = "native-alac")]

use std::time::Duration;

use dawnsight_engine::backend::Registry;
use dawnsight_engine::decode::{AlacAudioDecoder, AudioDecoder};
use dawnsight_engine::demux::{Codec, Demuxer, Mp4Demuxer, Packet, StreamInfo, StreamKind};
use dawnsight_engine::source::FileSource;

fn fixture() -> Mp4Demuxer {
    Mp4Demuxer::open(Box::new(
        FileSource::open("tests/fixtures/alac.m4a").unwrap(),
    ))
    .unwrap()
}

#[test]
fn compressed_m4a_seeks_without_platform_decoders() {
    let mut demux = fixture();
    let stream = &demux.streams()[0];
    let registry = Registry::empty_with_native();
    assert!(registry.can_decode(stream));
    let mut dec = registry.open_audio_decoder(stream, None).unwrap();
    let mut blocks = vec![];
    while let Some(packet) = demux.next_packet().unwrap() {
        dec.send_packet(&packet).unwrap();
        blocks.push(dec.receive_samples().unwrap().unwrap());
    }
    dec.send_eof();
    assert!(dec.receive_samples().unwrap().is_none());
    assert_eq!(blocks.len(), 6);
    assert_eq!(blocks.iter().map(|b| b.frames()).sum::<usize>(), 24_000);
    assert!(blocks.iter().all(|b| b.channels == 2 && b.rate == 48_000));
    assert!(
        blocks
            .iter()
            .any(|b| b.samples.iter().any(|s| s.abs() > 0.01))
    );
    for ms in [250, 0] {
        demux.seek(Duration::from_millis(ms)).unwrap();
        let p = demux.next_packet().unwrap().unwrap();
        dec.send_packet(&p).unwrap();
        dec.flush();
        assert!(dec.receive_samples().unwrap().is_none());
        dec.send_packet(&p).unwrap();
        assert_eq!(
            &dec.receive_samples().unwrap().unwrap(),
            blocks.iter().find(|b| b.pts == p.pts).unwrap()
        );
    }
}

// Two signed 24-bit samples per channel in three single/pair elements plus LFE.
// ALAC 5.1 order C, L, R, Ls, Rs, LFE. Use distinct low bytes and signed extremes.
fn surround() -> (StreamInfo, Packet) {
    let mut s = StreamInfo::new(0, StreamKind::Audio, Codec::Alac);
    s.extradata = Some(vec![
        0, 0, 0, 2, 0, 24, 40, 10, 14, 6, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 119, 0, 0, 0, 0,
        24, b'c', b'h', b'a', b'n', 0, 0, 0, 0, 0, 124, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    let mut bits = String::new();
    for (tag, values) in [
        (0, &[1, -1][..]),
        (1, &[2, -3, -8_388_608, 8_388_607][..]),
        (1, &[4, -5, 6, -7][..]),
        (3, &[8, -9][..]),
    ] {
        bits.push_str(&format!("{tag:03b}{:020b}", 1));
        for &value in values {
            bits.push_str(&format!("{:024b}", value & 0xffffff));
        }
    }
    bits.push_str("1110");
    let data = bits
        .as_bytes()
        .as_chunks::<8>()
        .0
        .iter()
        .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 2).unwrap())
        .collect();
    (
        s,
        Packet {
            stream: 0,
            pts: Duration::ZERO,
            keyframe: true,
            data,
            generation: 0,
        },
    )
}

#[test]
fn signed_24_bit_surround_reorders_and_trims() {
    let (mut s, p) = surround();
    let mut d = AlacAudioDecoder::new(&s).unwrap();
    d.send_packet(&p).unwrap();
    let b = d.receive_samples().unwrap().unwrap();
    assert_eq!((b.channels, b.rate), (6, 96_000));
    let expected =
        [2, -3, 1, 8, 4, -5, -8_388_608, 8_388_607, -1, -9, 6, -7].map(|v| v as f32 / 8_388_608.0);
    assert_eq!(b.samples, expected);
    s.codec_delay = Duration::from_secs_f64(1.0 / 96_000.0);
    s.end_trim = Some(s.codec_delay);
    let mut d = AlacAudioDecoder::new(&s).unwrap();
    d.send_packet(&p).unwrap();
    assert_eq!(
        d.receive_samples().unwrap().unwrap().samples,
        &expected[6..]
    );
}

#[test]
fn bad_cookies_and_truncated_packets_do_not_poison_next_packet() {
    let (s, p) = surround();
    for (i, v) in [(0, 255), (4, 2), (5, 0), (8, 32), (9, 255), (37, 101)] {
        let mut bad = s.clone();
        bad.extradata.as_mut().unwrap()[i] = v;
        assert!(AlacAudioDecoder::new(&bad).is_err());
    }
    let mut d = AlacAudioDecoder::new(&s).unwrap();
    for end in 0..p.data.len() {
        let mut bad = p.clone();
        bad.data.truncate(end);
        assert!(d.send_packet(&bad).is_err());
        assert!(d.receive_samples().unwrap().is_none());
    }
    d.send_packet(&p).unwrap();
    assert_eq!(d.receive_samples().unwrap().unwrap().frames(), 2);
}
