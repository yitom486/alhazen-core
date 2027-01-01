//! CPU-only AVC and HEVC through the same demuxer and decoder registry used by the player.
//! These fixtures and HEVC reference pictures are checked in. No GPU or external tool needed.
#![cfg(feature = "native-h26x")]

use std::path::Path;
use std::time::Duration;

use dawnsight_engine::backend::Registry;
use dawnsight_engine::decode::{
    ColorMatrix, DecodedFrame, PixelLayout, VideoDecoder, YuvFrame, YuvPlanes,
};
use dawnsight_engine::demux::{self, Demuxer, Packet, StreamKind};
use dawnsight_engine::{OutputPrefs, Source, Transfer};
use md5::{Digest, Md5};

struct Video {
    demuxer: Box<dyn Demuxer>,
    id: u32,
    decoder: Box<dyn VideoDecoder>,
}

impl Video {
    fn open(name: &str, ten_bit: bool) -> Self {
        let registry = Registry::empty_with_native();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        let source = Source::File(path);
        let mut reader = source.open().unwrap();
        let format = demux::probe(reader.as_mut()).unwrap().unwrap();
        let demuxer = registry
            .open_demuxer(&source, format, reader, None)
            .unwrap();
        let video = demuxer
            .streams()
            .iter()
            .find(|s| s.kind == StreamKind::Video)
            .unwrap();
        let prefs = OutputPrefs {
            ten_bit,
            ..Default::default()
        };
        let (backend, decoder) = registry
            .open_video_decoder_except(video, 2, prefs, None, None)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(backend, "native");
        Self {
            id: video.id,
            demuxer,
            decoder,
        }
    }

    fn packet(&mut self) -> Option<Packet> {
        self.demuxer
            .next_packet_for(self.id)
            .unwrap()
            .map(|p| p.packet)
    }

    fn drain(&mut self, frames: &mut Vec<YuvFrame>) {
        while let Some(frame) = self.decoder.receive_frame().unwrap() {
            let DecodedFrame::Yuv(yuv) = frame else {
                panic!("expected CPU planes")
            };
            frames.push(yuv);
        }
    }

    // Each packet in these fixtures carries one picture. Only leading pictures
    // of an open GOP after a seek are allowed to be absent from the output.
    fn decode(&mut self, count: usize, first_pts: Duration) -> Vec<YuvFrame> {
        self.decode_as(count, first_pts, PixelLayout::I420)
    }

    fn decode_as(
        &mut self,
        count: usize,
        first_pts: Duration,
        layout: PixelLayout,
    ) -> Vec<YuvFrame> {
        let mut pts = vec![];
        let mut frames = vec![];
        while let Some(packet) = self.packet() {
            if packet.pts >= first_pts {
                pts.push(packet.pts);
            }
            self.decoder.send_packet(&packet).unwrap();
            self.drain(&mut frames);
        }
        assert!(!frames.is_empty(), "no picture before EOF");
        self.decoder.send_eof();
        self.drain(&mut frames);
        assert!(self.decoder.receive_frame().unwrap().is_none());
        pts.sort_unstable();
        assert_eq!(pts.len(), count);
        assert_eq!(frames.iter().map(|f| f.pts).collect::<Vec<_>>(), pts);
        assert!(frames.iter().all(|f| f.layout == layout));
        frames
    }

    fn seek_with_pending_pictures(&mut self, target: Duration) -> Duration {
        // Leave the last output unread as well as any B pictures in the reorder buffer.
        for _ in 0..8 {
            let packet = self.packet().unwrap();
            self.decoder.send_packet(&packet).unwrap();
            while self.decoder.receive_frame().unwrap().is_some() {}
        }
        let packet = self.packet().unwrap();
        self.decoder.send_packet(&packet).unwrap();
        let landed = self.demuxer.seek(target).unwrap();
        self.decoder.flush();
        assert!(self.decoder.receive_frame().unwrap().is_none());
        landed
    }
}

#[test]
fn avc_mp4_preserves_timing_and_signalled_colour() {
    let frames = Video::open("h264_aac.mp4", false).decode(30, Duration::ZERO);
    assert_ne!(picture_md5(&frames[0]), picture_md5(&frames[29]));
    let tagged = Video::open("h264_bt709.mp4", false).decode(15, Duration::ZERO);
    assert!(
        tagged
            .iter()
            .all(|f| f.color.matrix == ColorMatrix::Bt709 && !f.color.full_range)
    );
}

#[test]
fn avc_ts_crops_macroblock_padding_and_flushes_on_seek() {
    let mut video = Video::open("h264_aac.ts", false);
    let full = video.decode(75, Duration::ZERO);
    assert!(
        full.iter()
            .all(|f| (f.width, f.height, f.bit_depth) == (320, 180, 8))
    );
    video.demuxer.seek(Duration::ZERO).unwrap();
    video.decoder.flush();
    let landed = video.seek_with_pending_pictures(Duration::from_millis(2500));
    assert_eq!(landed, full[50].pts);
    let tail = video.decode(25, landed);
    assert_eq!(picture_md5(&tail[0]), picture_md5(&full[50]));
}

#[test]
fn avc_high10_retains_precision_or_reduces_to_eight_bits() {
    let wide = Video::open("h264_10bit.mkv", true).decode(30, Duration::ZERO);
    check_eight_bit_output("h264_10bit.mkv", &wide);
}

fn check_eight_bit_output(name: &str, wide: &[YuvFrame]) {
    let narrow = Video::open(name, false).decode(wide.len(), Duration::ZERO);
    for (a, b) in wide.iter().zip(&narrow) {
        assert_eq!((a.bit_depth, b.bit_depth), (10, 8));
        let y10 = &a.u16_planes().unwrap()[0];
        let y8 = &b.u8_planes().unwrap()[0];
        assert!(y10.iter().any(|s| *s > 255 && s & 3 != 0));
        assert!(y10.iter().all(|s| *s < 1024));
        assert!(y10.iter().map(|s| (s >> 2) as u8).eq(y8.iter().copied()));
    }
}

// Hash only visible samples, in Y, U, V order. The Main 10 references
// store each unshifted 10-bit sample in a little-endian 16-bit word.
fn picture_md5(frame: &YuvFrame) -> String {
    let mut digest = Md5::new();
    for (i, stride) in frame.strides.into_iter().enumerate() {
        let (w, h) = if i == 0 {
            (frame.width, frame.height)
        } else {
            frame.chroma_size()
        };
        for y in 0..h as usize {
            let row = y * stride..y * stride + w as usize;
            match &frame.planes {
                YuvPlanes::U8(planes) => digest.update(&planes[i][row]),
                YuvPlanes::U16(planes) => {
                    for sample in &planes[i][row] {
                        digest.update(sample.to_le_bytes());
                    }
                }
            }
        }
    }
    format!("{:x}", digest.finalize())
}

// Compare to a full, uninterrupted decode using the same backend. Include
// timestamps between pictures, the delayed EOF frame and backward seeks.
fn check_seek_preroll(mut video: Video) {
    let full = video.decode(30, Duration::ZERO);
    let last = full.last().unwrap().pts;
    for target in [
        Duration::from_millis(717),
        last,
        Duration::ZERO,
        full[9].pts,
    ] {
        video.demuxer.seek(target).unwrap();
        video.decoder.flush();
        let floor = video.demuxer.video_seek_floor(video.id, target).unwrap();
        let first = full.iter().rposition(|frame| frame.pts <= target).unwrap();
        assert_eq!(floor, full[first].pts);
        assert_eq!(video.demuxer.video_seek_floor(u32::MAX, target), None);
        if !target.is_zero() {
            video.decoder.discard_output_before(floor);
        }
        let mut frames = Vec::new();
        while let Some(packet) = video.packet() {
            video.decoder.send_packet(&packet).unwrap();
            video.drain(&mut frames);
        }
        video.decoder.send_eof();
        video.drain(&mut frames);
        assert_eq!(frames.len(), full.len() - first);
        for (actual, expected) in frames.iter().zip(&full[first..]) {
            assert_eq!(actual.pts, expected.pts);
            assert_eq!(picture_md5(actual), picture_md5(expected));
        }
        // Simulate a superseded seek whose first packet never arrived.
        video.decoder.discard_output_before(last);
    }
}

#[test]
fn indexed_preroll_keeps_the_right_picture_and_all_following_frames() {
    for file in ["h264_aac.mp4", "hevc_10bit.mp4"] {
        check_seek_preroll(Video::open(file, true));
    }
}

#[cfg(all(target_os = "linux", feature = "nvdec"))]
#[test]
fn nvdec_preroll_keeps_the_right_picture_and_all_following_frames() {
    if !dawnsight_engine::nvdec::available() {
        eprintln!("skipped: no NVDEC on this machine");
        return;
    }
    for file in ["h264_aac.mp4", "hevc_10bit.mp4"] {
        let mut video = Video::open(file, true);
        let stream = video
            .demuxer
            .streams()
            .iter()
            .find(|s| s.id == video.id)
            .unwrap();
        let prefs = OutputPrefs {
            ten_bit: true,
            ..Default::default()
        };
        video.decoder =
            Box::new(dawnsight_engine::nvdec::NvdecVideoDecoder::new(stream, prefs).unwrap());
        check_seek_preroll(video);
    }
}

#[test]
fn hevc_main_and_main10_match_every_reference_picture_in_display_order() {
    for (name, depth, reference) in [
        ("hevc.mkv", 8, include_str!("fixtures/hevc.mkv.md5")),
        (
            "hevc_10bit.mp4",
            10,
            include_str!("fixtures/hevc_10bit.mp4.md5"),
        ),
    ] {
        let frames = Video::open(name, true).decode(30, Duration::ZERO);
        if depth == 10 {
            check_eight_bit_output(name, &frames);
        }
        assert_eq!(frames.len(), reference.lines().count());
        for (frame, expected) in frames.iter().zip(reference.lines()) {
            assert_eq!(
                (frame.width, frame.height, frame.bit_depth),
                (320, 240, depth)
            );
            assert_eq!(picture_md5(frame), expected, "{name} at {:?}", frame.pts);
        }
    }
}

#[test]
fn hevc_seek_starts_at_cra_without_leading_pictures_from_the_previous_gop() {
    let mut video = Video::open("hevc_open_gop.mkv", false);
    let landed = video.seek_with_pending_pictures(Duration::from_millis(1250));
    assert_eq!(landed, Duration::from_secs(1));
    let tail = video.decode(30, landed);
    assert_eq!(tail[0].pts, landed);
    let full = Video::open("hevc_open_gop.mkv", false).decode(60, Duration::ZERO);
    for (a, b) in tail.iter().zip(&full[30..]) {
        assert_eq!(a.pts, b.pts);
        assert_eq!(picture_md5(a), picture_md5(b), "CRA seek at {:?}", a.pts);
    }
}

#[test]
fn hevc_range_extensions_keep_full_resolution_chroma() {
    let frames =
        Video::open("hevc_444.mkv", false).decode_as(30, Duration::ZERO, PixelLayout::I444);
    for frame in frames {
        assert_eq!((frame.width, frame.height), (320, 240));
        assert!(
            frame
                .u8_planes()
                .unwrap()
                .iter()
                .all(|p| p.len() == 320 * 240)
        );
    }
}

#[test]
fn hevc_preserves_hdr_colour_from_the_sps_without_container_tags() {
    let frames = Video::open("hdr_pq_nometa.mkv", true).decode(48, Duration::ZERO);
    for frame in frames {
        assert_eq!((frame.width, frame.height, frame.bit_depth), (320, 180, 10));
        assert_eq!(frame.color.transfer, Transfer::Pq);
        assert_eq!(frame.color.matrix, ColorMatrix::Bt2020);
    }
}
