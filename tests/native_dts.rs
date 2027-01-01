#![cfg(feature = "native-dts")]

use dawnsight_engine::backend::Registry;
use dawnsight_engine::demux::{Codec, Demuxer, MatroskaDemuxer};
use dawnsight_engine::source::FileSource;
use std::time::Duration;

fn fixture() -> MatroskaDemuxer {
    MatroskaDemuxer::open(Box::new(
        FileSource::open("tests/fixtures/dts_core_51.mka").unwrap(),
    ))
    .unwrap()
}

#[test]
fn core_surround_preserves_filter_history_and_channel_order() {
    let mut d = fixture();
    let s = &d.streams()[0];
    assert_eq!(
        (s.codec.clone(), s.channels, s.sample_rate),
        (Codec::Dts, 6, 48000)
    );
    assert!(s.seek_preroll >= Duration::from_millis(80));
    let mut dec = Registry::empty_with_native()
        .open_audio_decoder(s, None)
        .unwrap();
    let mut pcm = vec![];
    while let Some(p) = d.next_packet().unwrap() {
        dec.send_packet(&p).unwrap();
        let b = dec.receive_samples().unwrap().unwrap();
        assert_eq!(
            (b.pts, b.rate, b.channels, b.frames()),
            (p.pts, 48000, 6, 512)
        );
        pcm.extend(b.samples);
    }
    assert_eq!(pcm.len(), 72 * 512 * 6);
    assert!(pcm.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    // Half a second, away from startup and tail padding. A fresh filter
    // on each frame would introduce periodic gaps in the six tones.
    for (ch, hz) in [220, 330, 440, 60, 550, 660].into_iter().enumerate() {
        let mut re = 0.0;
        let mut im = 0.0;
        let mut energy = 0.0;
        for (n, frame) in pcm[4800 * 6..28800 * 6]
            .as_chunks::<6>()
            .0
            .iter()
            .enumerate()
        {
            let phase = std::f64::consts::TAU * f64::from(hz) * n as f64 / 48000.0;
            let value = f64::from(frame[ch]);
            re += value * phase.cos();
            im += value * phase.sin();
            energy += value * value;
        }
        let ratio = 2.0 * (re * re + im * im) / (24000.0 * energy);
        assert!(
            energy > 1.0 && ratio > 0.95,
            "channel {ch} energy {energy}, tone power {ratio}"
        );
    }
}

// Build only the ExSS framing required for a legacy decoder. The extension
// payload is deliberately opaque, including a false Core sync word.
fn extension(index: u8, wide: bool, header: usize, size: usize) -> Vec<u8> {
    let fields = if wide {
        format!("{index:02b}1{:012b}{:020b}", header - 1, size - 1)
    } else {
        format!("{index:02b}0{:08b}{:016b}", header - 1, size - 1)
    };
    let mut bytes = vec![0x64, 0x58, 0x20, 0x25, 0xa5];
    bytes.extend(fields.as_bytes().chunks(8).map(|bits| {
        u8::from_str_radix(std::str::from_utf8(bits).unwrap(), 2).unwrap() << (8 - bits.len())
    }));
    bytes.resize(header - 2, 0);
    bytes.extend_from_slice(&oxideav_dts::dts_crc16(&bytes[5..]).to_be_bytes());
    bytes.extend_from_slice(&[0x7f, 0xfe, 0x80, 0x01]);
    bytes.resize(size, 0x5a);
    bytes
}

#[test]
fn dts_hd_delivers_exact_core_pcm_across_packets_and_seek() {
    let mut d = fixture();
    let registry = Registry::empty_with_native();
    let mut stream = d.streams()[0].clone();
    let mut plain = registry.open_audio_decoder(&stream, None).unwrap();
    // The container can declare the HD presentation instead of the 48 kHz 5.1 Core.
    stream.channels = 8;
    stream.sample_rate = 96_000;
    let mut hd = registry.open_audio_decoder(&stream, None).unwrap();
    let short = extension(0, false, 32, 63);
    let long = extension(1, true, 300, 65_540);
    for start in [0, 384, 0] {
        d.seek(Duration::from_millis(start)).unwrap();
        plain.flush();
        hd.flush();
        for i in 0..12 {
            let mut p = d.next_packet().unwrap().unwrap();
            plain.send_packet(&p).unwrap();
            p.data.extend_from_slice(&short);
            if i % 2 == 0 {
                p.data.push(0);
                p.data.extend_from_slice(&long);
            }
            hd.send_packet(&p).unwrap();
            let expected = plain.receive_samples().unwrap().unwrap();
            assert_eq!(hd.receive_samples().unwrap().unwrap(), expected);
            assert!(hd.receive_samples().unwrap().is_none());
        }
    }
}

#[test]
fn core_alignment_skips_only_required_null_padding() {
    let mut d = fixture();
    let mut dec = Registry::empty_with_native()
        .open_audio_decoder(&d.streams()[0], None)
        .unwrap();
    let p = d.next_packet().unwrap().unwrap();
    dec.send_packet(&p).unwrap();
    let expected = dec.receive_samples().unwrap().unwrap();
    for padding in 1..=3 {
        let mut padded = p.clone();
        let mut header = oxideav_dts::parse_frame_header(&p.data).unwrap();
        header.frame_size_bytes += 4 - padding;
        let head = oxideav_dts::encode_frame_header_be(&header).unwrap();
        padded.data[..head.len()].copy_from_slice(&head);
        padded.data.resize(p.data.len() + 4, 0);
        padded.data.extend(extension(0, false, 32, 64));
        dec.flush();
        dec.send_packet(&padded).unwrap();
        assert_eq!(dec.receive_samples().unwrap().unwrap(), expected);
        padded.data[usize::from(header.frame_size_bytes)] = 1;
        assert!(dec.send_packet(&padded).is_err());
    }
}

#[test]
fn rejects_coreless_tracks_bad_extensions_and_concatenated_cores() {
    let mut d = fixture();
    let registry = Registry::empty_with_native();
    for id in ["A_DTS/LOSSLESS", "A_DTS/EXPRESS"] {
        let mut stream = d.streams()[0].clone();
        stream.codec = Codec::from_matroska_id(id);
        assert!(!registry.can_decode(&stream));
    }
    let mut dec = registry.open_audio_decoder(&d.streams()[0], None).unwrap();
    let p = d.next_packet().unwrap().unwrap();
    let ext = extension(0, false, 32, 64);
    let mut bad = p.clone();
    bad.data = ext.clone();
    assert!(dec.send_packet(&bad).is_err());
    for len in 1..ext.len() {
        bad.data = [p.data.as_slice(), &ext[..len]].concat();
        assert!(
            dec.send_packet(&bad).is_err(),
            "truncated extension at {len}"
        );
    }
    let mut crc = ext.clone();
    crc[16] ^= 1;
    let repeated = ext.repeat(2);
    // A second substream must have its own index.
    let mut bad_padding = extension(0, false, 32, 63);
    bad_padding.push(1);
    bad_padding.extend(extension(1, true, 32, 64));
    for tail in [
        crc,
        repeated,
        bad_padding,
        p.data.clone(),
        vec![0; 4],
        extension(0, true, 32, 32),
    ] {
        bad.data = [p.data.as_slice(), &tail].concat();
        assert!(dec.send_packet(&bad).is_err());
        assert!(dec.receive_samples().unwrap().is_none());
    }
    // A malformed tail must never advance the inter-frame filter.
    dec.send_packet(&p).unwrap();
    let first = dec.receive_samples().unwrap().unwrap();
    dec.flush();
    dec.send_packet(&p).unwrap();
    assert_eq!(dec.receive_samples().unwrap().unwrap(), first);
}

#[test]
fn corruption_and_seek_do_not_leak_audio() {
    let mut d = fixture();
    let mut dec = Registry::empty_with_native()
        .open_audio_decoder(&d.streams()[0], None)
        .unwrap();
    let p = d.next_packet().unwrap().unwrap();
    for end in [0, 4, 32, p.data.len() - 1] {
        let mut bad = p.clone();
        bad.data.truncate(end);
        assert!(dec.send_packet(&bad).is_err());
        assert!(dec.receive_samples().unwrap().is_none());
    }
    dec.send_packet(&p).unwrap();
    let first = dec.receive_samples().unwrap().unwrap();
    dec.send_packet(&d.next_packet().unwrap().unwrap()).unwrap();
    d.seek(Duration::ZERO).unwrap();
    dec.flush();
    assert!(dec.receive_samples().unwrap().is_none());
    dec.send_packet(&d.next_packet().unwrap().unwrap()).unwrap();
    assert_eq!(dec.receive_samples().unwrap().unwrap(), first);
}
