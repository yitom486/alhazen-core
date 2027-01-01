//! Run with --no-default-features --features native-ac3. The native suite
//! does not launch external programs. An explicit reference binary is opt-in.
#![cfg(feature = "native-ac3")]

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dawnsight_engine::audio::{AudioOutputConfig, NullOutput};
use dawnsight_engine::backend::Registry;
use dawnsight_engine::demux::{Demuxer, MatroskaDemuxer, StreamKind};
use dawnsight_engine::source::FileSource;
use dawnsight_engine::{Player, PlayerConfig, Source};

#[test]
fn stereo_and_surround_decode_in_wave_order() {
    for (name, rate, channels, packets) in [
        ("ac3.mkv", 48_000, 2, 16),
        ("eac3.mkv", 48_000, 2, 16),
        ("ac3_51.mkv", 44_100, 6, 58),
        ("eac3_51.mkv", 44_100, 6, 58),
    ] {
        let path = format!("tests/fixtures/{name}");
        let mut demux = MatroskaDemuxer::open(Box::new(FileSource::open(&path).unwrap())).unwrap();
        let stream = demux
            .streams()
            .iter()
            .find(|s| s.kind == StreamKind::Audio)
            .unwrap()
            .clone();
        let registry = Registry::empty_with_native();
        assert!(registry.can_decode(&stream));
        let mut decoder = registry.open_audio_decoder(&stream, None).unwrap();
        let mut pcm = Vec::new();
        let mut last = None;
        loop {
            let packet = demux.next_packet().unwrap();
            if let Some(p) = &packet {
                if p.stream != stream.id {
                    continue;
                }
                decoder.send_packet(p).unwrap();
            } else {
                decoder.send_eof();
            }
            while let Some(buffer) = decoder.receive_samples().unwrap() {
                assert_eq!((buffer.rate, buffer.channels), (rate, channels), "{name}");
                assert!(last.is_none_or(|pts| pts < buffer.pts), "{name}");
                last = Some(buffer.pts);
                pcm.extend(buffer.samples);
            }
            if packet.is_none() {
                break;
            }
        }
        // These Matroska tracks signal a CodecDelay of 256 sample frames.
        assert_eq!(
            pcm.len(),
            (packets * 1536 - 256) * channels as usize,
            "{name}"
        );
        assert!(pcm.iter().all(|s| s.is_finite()));
        assert!(pcm.iter().any(|s| s.abs() > 0.01), "{name} was silent");
        if channels == 6 {
            // Each WAVE channel in these fixtures carries a different sine.
            for (ch, hz) in [220, 330, 440, 60, 550, 660].into_iter().enumerate() {
                let samples = &pcm[6 * 4410..6 * (4410 + 44100)];
                let crossings = samples
                    .as_chunks::<6>()
                    .0
                    .iter()
                    .map(|f| f[ch])
                    .filter(|s| s.abs() > 0.02)
                    .collect::<Vec<_>>()
                    .windows(2)
                    .filter(|pair| pair[0] * pair[1] < 0.0)
                    .count();
                assert!(
                    crossings.abs_diff(2 * hz) <= 4,
                    "{name} channel {ch}: {crossings} crossings"
                );
            }
        }
        let Some(binary) = std::env::var_os("ALHAZEN_REFERENCE_FFMPEG") else {
            continue;
        };
        let reference = Command::new(binary)
            .args(["-v", "error", "-i", &path, "-vn", "-f", "f32le", "-"])
            .output()
            .expect("configured reference decoder should run");
        assert!(reference.status.success());
        // The demuxer does not expose Matroska DiscardPadding on the final block.
        let frame_bytes = channels as usize * 4;
        assert!(reference.stdout.len().abs_diff(pcm.len() * 4) < 1536 * frame_bytes);
        let (mut signal, mut noise) = (0.0_f64, 0.0_f64);
        for (bytes, sample) in reference.stdout.as_chunks::<4>().0.iter().zip(pcm) {
            let expected = f32::from_le_bytes(*bytes) as f64;
            signal += expected.powi(2);
            noise += (expected - sample as f64).powi(2);
        }
        let db = 10.0 * (signal / noise).log10();
        eprintln!("{name}: {db:.1} dB against ffmpeg");
        assert!(db > 30.0, "{name}: {db:.1} dB");
    }
}

#[test]
fn eac3_plays_and_seeks_without_platform_decoders() {
    let out = NullOutput::new(48_000, 2);
    let config = PlayerConfig {
        registry: Some(Arc::new(Registry::empty_with_native())),
        audio_output: AudioOutputConfig::Null(out.clone()),
        ..Default::default()
    };
    let player =
        Player::open(Source::parse("tests/fixtures/eac3_51.mkv").unwrap(), config).unwrap();
    assert!(player.has_audio());
    assert!(player.selected_audio_track().is_some());
    player.play();
    for ms in [0, 1100, 0] {
        player.seek(Duration::from_millis(ms));
        let start = Instant::now();
        while !out.pull(480).iter().any(|s| s.abs() > 0.01) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "silent after seek to {ms} ms"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
