#![cfg(feature = "native-dts")]

use alhazen_core::backend::Registry;
use alhazen_core::demux::{Codec, Demuxer, MatroskaDemuxer};
use alhazen_core::source::FileSource;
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
