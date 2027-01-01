//! Headless multi-track tests. One channel per track, so the samples prove what was played.
#![cfg(feature = "native")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use dawnsight_engine::audio::{AudioOutputConfig, NullOutput};
use dawnsight_engine::backend::{Backend, Registry};
use dawnsight_engine::decode::{AudioBuffer, AudioDecoder, VideoDecoder};
use dawnsight_engine::demux::ContainerFormat;
use dawnsight_engine::demux::{Codec, Demuxer, Packet, PcmFormat, StreamInfo, StreamKind};
use dawnsight_engine::source::MediaSource;
use dawnsight_engine::subtitle::{SubtitleCodec, SubtitleTrackInfo};
use dawnsight_engine::{Player, PlayerConfig, PlayerState, Result};

struct StereoTracks {
    streams: Vec<StreamInfo>,
    subtitle: SubtitleTrackInfo,
    cursor: u64,
}

// A platform decoder can accept the stream metadata but reject its bitstream.
struct BrokenAudio;

impl Backend for BrokenAudio {
    fn name(&self) -> &'static str {
        "broken"
    }
    fn priority(&self) -> i32 {
        100
    }
    fn supports_container(&self, _: ContainerFormat) -> bool {
        false
    }
    fn open_demuxer(
        &self,
        _: ContainerFormat,
        _: Box<dyn MediaSource>,
    ) -> Result<Box<dyn Demuxer>> {
        unreachable!()
    }
    fn supports_video(&self, _: &StreamInfo) -> bool {
        false
    }
    fn open_video_decoder(
        &self,
        _: &StreamInfo,
        _: usize,
        _: dawnsight_engine::OutputPrefs,
    ) -> Result<Box<dyn VideoDecoder>> {
        unreachable!()
    }
    fn supports_audio(&self, _: &StreamInfo) -> bool {
        true
    }
    fn open_audio_decoder(&self, _: &StreamInfo) -> Result<Box<dyn AudioDecoder>> {
        Ok(Box::new(Self))
    }
}

impl AudioDecoder for BrokenAudio {
    fn send_packet(&mut self, _: &Packet) -> Result<()> {
        Err(dawnsight_engine::Error::Decode("unsupported bitstream".into()))
    }
    fn receive_samples(&mut self) -> Result<Option<AudioBuffer>> {
        Ok(None)
    }
    fn flush(&mut self) {}
}

#[test]
fn decoder_failure_keeps_the_selected_track_and_recovers_once_per_selection() {
    let mut registry = Registry::empty_with_native();
    registry.register(Arc::new(BrokenAudio));
    let out = NullOutput::new(48_000, 2);
    let config = PlayerConfig {
        registry: Some(Arc::new(registry)),
        audio_output: AudioOutputConfig::Null(out.clone()),
        packet_queue_len: 1,
        ..Default::default()
    };
    let player = Player::open_with_demuxer(Box::new(StereoTracks::new()), true, config).unwrap();
    player.play();
    check_channel(&out, 1);
    assert_eq!(player.selected_audio_track(), Some(7));
    player.seek(Duration::from_secs(1));
    check_channel(&out, 1);
    player.set_audio_track(42).unwrap();
    check_channel(&out, 0);
    assert_eq!(player.selected_audio_track(), Some(42));
    let switches = player.events().try_iter().filter(|event| matches!(
        event, dawnsight_engine::PlayerEvent::Warning(msg) if msg.contains("from broken to native")
    )).count();
    assert_eq!(switches, 2);
}

impl StereoTracks {
    fn new() -> Self {
        let pcm = |id, rate, default| {
            let mut s = StreamInfo::new(
                id,
                StreamKind::Audio,
                Codec::Pcm(PcmFormat::int(16, false, true)),
            );
            s.channels = 2;
            s.sample_rate = rate;
            s.duration = Some(Duration::from_secs(5));
            s.default = default;
            s
        };
        Self {
            streams: vec![
                pcm(42, 48_000, false),
                StreamInfo::new(19, StreamKind::Other, Codec::Other("S_TEXT/UTF8".into())),
                pcm(7, 24_000, true),
                StreamInfo::new(90, StreamKind::Audio, Codec::Other("unsupported".into())),
            ],
            subtitle: SubtitleTrackInfo::new(19, SubtitleCodec::SubRip),
            cursor: 0,
        }
    }
}

impl Demuxer for StereoTracks {
    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    fn subtitle_tracks(&self) -> &[SubtitleTrackInfo] {
        std::slice::from_ref(&self.subtitle)
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        let ms = self.cursor / 2 * 10;
        if ms >= 5000 {
            return Ok(None);
        }
        let right = self.cursor % 2 == 1;
        self.cursor += 1;
        let (stream, data) = if right {
            (7, [0, 0, 0, 32].repeat(240))
        } else {
            (42, [0, 32, 0, 0].repeat(480))
        };
        Ok(Some(Packet {
            stream,
            data,
            pts: Duration::from_millis(ms),
            keyframe: true,
            generation: 0,
        }))
    }

    fn seek(&mut self, target: Duration) -> Result<Duration> {
        self.cursor = (target.as_millis() as u64 / 10) * 2;
        Ok(Duration::from_millis(self.cursor * 5))
    }
}

fn open(seekable: bool) -> (Player, Arc<NullOutput>) {
    let output = NullOutput::new(48_000, 2);
    let config = PlayerConfig {
        audio_output: AudioOutputConfig::Null(output.clone()),
        packet_queue_len: 1,
        ..Default::default()
    };
    let player =
        Player::open_with_demuxer(Box::new(StereoTracks::new()), seekable, config).unwrap();
    (player, output)
}

fn check_channel(output: &NullOutput, channel: usize) {
    let start = Instant::now();
    loop {
        let samples = output.pull(480);
        assert!(
            samples
                .as_chunks::<2>()
                .0
                .iter()
                .all(|frame| frame[1 - channel].abs() < 0.0001),
            "stale audio"
        );
        if samples
            .as_chunks::<2>()
            .0
            .iter()
            .any(|frame| frame[channel].abs() > 0.1)
        {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "no audio on channel {channel}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn mixed_stream_indices_resolve_subtitles_without_consuming_audio() {
    let mut source = StereoTracks::new();
    assert!(
        SubtitleTrackInfo::for_stream_index(&source, 0)
            .unwrap()
            .is_none()
    );
    let selected = SubtitleTrackInfo::for_stream_index(&source, 1)
        .unwrap()
        .unwrap();
    assert_eq!(selected.id, 19);
    assert!(selected.is_text());
    assert!(
        SubtitleTrackInfo::for_stream_index(&source, 2)
            .unwrap()
            .is_none()
    );
    assert_eq!(source.next_packet().unwrap().unwrap().stream, 42);
    let packet = source.next_packet_for(7).unwrap().unwrap().packet;
    assert_eq!((packet.stream, packet.pts), (7, Duration::ZERO));
}

#[cfg(not(feature = "native-truehd"))]
#[test]
fn truehd_backup_respects_defaults_language_and_manual_selection() {
    for (tag, second_default, expected) in [
        ("ENG", false, 7),
        ("und", false, 42),
        ("fra", false, 42),
        ("eng", true, 42),
    ] {
        let mut source = StereoTracks::new();
        source.streams[0].default = second_default;
        source.streams[0].audio_language = Some("fra".into());
        source.streams[2].default = false;
        source.streams[2].audio_language = Some("eng".into());
        let mut primary = source.streams.remove(3);
        primary.codec = Codec::TrueHd;
        primary.audio_language = Some(tag.into());
        source.streams.insert(0, primary);
        let config = PlayerConfig {
            registry: Some(Arc::new(Registry::empty_with_native())),
            audio_output: AudioOutputConfig::Null(NullOutput::new(48_000, 2)),
            ..Default::default()
        };
        let player = Player::open_with_demuxer(Box::new(source), true, config).unwrap();
        assert_eq!(player.selected_audio_track(), Some(expected));
        assert!(player.set_audio_track(90).is_err());
        assert_eq!(player.selected_audio_track(), Some(expected));
    }
}

#[test]
fn unsupported_default_falls_back_to_playable_audio_and_allows_switching() {
    let mut source = StereoTracks::new();
    source.streams[2].default = false;
    source.streams[3].default = true;
    source.streams[3].duration = Some(Duration::from_secs(8));
    let out = NullOutput::new(48_000, 2);
    let config = PlayerConfig {
        audio_output: AudioOutputConfig::Null(out.clone()),
        ..Default::default()
    };
    let player = Player::open_with_demuxer(Box::new(source), true, config).unwrap();
    assert_eq!(player.duration(), Some(Duration::from_secs(5)));
    assert_eq!(player.selected_audio_track(), Some(42));
    player.play();
    check_channel(&out, 0);
    assert!(player.set_audio_track(90).is_err());
    assert_eq!(player.selected_audio_track(), Some(42));
    player.set_audio_track(7).unwrap();
    check_channel(&out, 1);
}

#[test]
fn video_prefers_another_default_without_reordering_the_streams() {
    let mut source = StereoTracks::new();
    source.streams[3].default = true;
    source.streams.swap(1, 3);
    source
        .streams
        .push(StreamInfo::new(55, StreamKind::Video, Codec::Vp9));
    let config = PlayerConfig {
        registry: Some(Arc::new(
            dawnsight_engine::backend::Registry::empty_with_native(),
        )),
        audio_output: AudioOutputConfig::Null(NullOutput::new(48_000, 2)),
        ..Default::default()
    };
    let player = Player::open_with_demuxer(Box::new(source), true, config).unwrap();
    assert!(player.has_video() && player.has_audio());
    assert_eq!(player.selected_audio_track(), Some(7));
    assert_eq!(player.streams()[0].id, 42);
    assert_eq!(player.streams()[1].id, 90);
    assert!(player.events().try_iter().any(|event| matches!(
        event, dawnsight_engine::PlayerEvent::Warning(msg) if msg.contains("audio track 90")
    )));
}

#[test]
fn selected_track_changes_the_pcm_without_restarting_the_clock() {
    let (player, out) = open(true);
    assert_eq!(player.selected_audio_track(), Some(7));
    player.play();
    check_channel(&out, 1);
    player.pause();
    player.seek(Duration::from_millis(1230));
    player.set_audio_track(42).unwrap();
    assert_eq!(player.state(), PlayerState::Paused);
    assert_eq!(player.position(), Duration::from_millis(1230));
    assert!(out.pull(480).iter().all(|s| *s == 0.0));
    player.play();
    check_channel(&out, 0);
    let now = player.position();
    player.set_audio_track(7).unwrap();
    assert_eq!(player.position(), now);
    check_channel(&out, 1);
}

#[test]
fn invalid_tracks_and_unseekable_sources_keep_the_previous_audio() {
    for seekable in [true, false] {
        let (player, out) = open(seekable);
        for id in [19, 90, 999] {
            assert!(player.set_audio_track(id).is_err());
        }
        if !seekable {
            assert!(player.set_audio_track(42).is_err());
        }
        assert_eq!(player.selected_audio_track(), Some(7));
        player.play();
        check_channel(&out, 1);
    }
}

#[test]
fn a_seek_after_rapid_switches_keeps_the_last_decoder() {
    let (player, out) = open(true);
    player.play();
    check_channel(&out, 1);
    for id in [42, 7, 42, 7, 42] {
        player.set_audio_track(id).unwrap();
    }
    player.seek(Duration::from_millis(2020));
    assert_eq!(player.selected_audio_track(), Some(42));
    check_channel(&out, 0);
    assert!(player.position() >= Duration::from_millis(2020));
}

#[test]
fn reselecting_the_active_track_does_not_rebuffer() {
    let (player, out) = open(true);
    player.play();
    check_channel(&out, 1);
    let events = player.events();
    let _ = events.try_iter().count();
    let position = player.position();
    player.set_audio_track(7).unwrap();
    assert_eq!(player.position(), position);
    assert_eq!(player.state(), PlayerState::Playing);
    assert!(events.try_recv().is_err());
    player.pause();
    player.set_speed(1.5);
    player.set_volume(0.25);
    player.set_audio_track(42).unwrap();
    assert_eq!(player.speed(), 1.5);
    assert_eq!(player.volume(), 0.25);
    assert_eq!(player.position(), position);
}

#[test]
fn ambiguous_ids_are_rejected_before_replacing_the_decoder() {
    let mut source = StereoTracks::new();
    source.streams[1].id = 42;
    let out = NullOutput::new(48_000, 2);
    let config = PlayerConfig {
        audio_output: AudioOutputConfig::Null(out.clone()),
        ..Default::default()
    };
    let player = Player::open_with_demuxer(Box::new(source), true, config).unwrap();
    assert!(player.set_audio_track(42).is_err());
    assert_eq!(player.selected_audio_track(), Some(7));
    player.play();
    check_channel(&out, 1);
}
