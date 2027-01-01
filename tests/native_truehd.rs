#![cfg(feature = "native")]
use dawnsight_engine::backend::Registry;
use dawnsight_engine::demux::{Codec, StreamInfo, StreamKind};

fn track() -> StreamInfo {
    let codec = Codec::from_matroska_id("A_TRUEHD");
    assert_eq!(codec, Codec::TrueHd);
    assert_ne!(Codec::from_matroska_id("A_MLP"), codec);
    StreamInfo::new(3, StreamKind::Audio, codec)
}

#[test]
fn registry_requires_explicit_opt_in() {
    assert_eq!(
        Registry::empty_with_native()
            .open_audio_decoder(&track(), None)
            .is_ok(),
        cfg!(feature = "native-truehd")
    );
}

#[cfg(feature = "native-truehd")]
mod native {
    use super::*;
    use dawnsight_engine::demux::Packet;
    use std::time::Duration;
    use truehd::process::EXAMPLE_DATA;

    fn packet(major: bool) -> Packet {
        // Two diagnostic access units following the example's 16-byte prefix.
        Packet {
            stream: 3,
            pts: Duration::from_micros(if major { 0 } else { 833 }),
            keyframe: major,
            data: if major {
                &EXAMPLE_DATA[16..100]
            } else {
                &EXAMPLE_DATA[100..]
            }
            .to_vec(),
            generation: 0,
        }
    }

    #[test]
    fn stereo_pcm_seek_and_delay() {
        let mut s = track();
        s.codec_delay = Duration::from_micros(250);
        let mut dec = Registry::empty_with_native()
            .open_audio_decoder(&s, None)
            .unwrap();
        for major in [true, false] {
            let p = packet(major);
            dec.send_packet(&p).unwrap();
            let b = dec.receive_samples().unwrap().unwrap();
            assert_eq!(
                (b.rate, b.channels, b.frames()),
                (48000, 2, if major { 28 } else { 40 })
            );
            assert_eq!(&b.samples[b.samples.len() - 2..], &[-1.0 / 32768.0; 2]);
            assert!(dec.receive_samples().unwrap().is_none());
        }
        dec.send_packet(&packet(true)).unwrap();
        dec.flush();
        dec.send_packet(&packet(false)).unwrap();
        assert!(dec.receive_samples().unwrap().is_none());
        let mut p = packet(true);
        p.pts = Duration::from_secs(8);
        dec.send_packet(&p).unwrap();
        let b = dec.receive_samples().unwrap().unwrap();
        assert_eq!((b.pts, b.frames()), (p.pts - s.codec_delay, 40));
    }

    #[test]
    fn registry_and_seek_fit_a_one_mib_stack() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(stereo_pcm_seek_and_delay)
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn invalid_units_drop_sync_and_recover() {
        let mut dec = Registry::empty_with_native()
            .open_audio_decoder(&track(), None)
            .unwrap();
        let mut bad = packet(true);
        bad.data[7] = 0xbb;
        assert!(dec.send_packet(&bad).is_err());
        let mut bad = packet(true);
        bad.data[30] ^= 1;
        assert!(dec.send_packet(&bad).is_err());
        for len in 0..84 {
            let mut p = packet(true);
            p.data.truncate(len);
            assert!(dec.send_packet(&p).is_err());
        }
        let mut p = packet(true);
        p.data.extend(packet(false).data);
        assert!(dec.send_packet(&p).is_err());
        for _ in 0..128 {
            dec.send_packet(&packet(false)).unwrap();
        }
        assert!(dec.send_packet(&packet(false)).is_err());
        assert!(dec.receive_samples().unwrap().is_none());
        dec.send_packet(&packet(true)).unwrap();
        assert_eq!(dec.receive_samples().unwrap().unwrap().frames(), 40);
    }
}
