//! In-memory Matroska regression cases. No installed fonts or renderer needed.
use super::{ebml_elem as e, ebml_uint as u, mkv_block};
use dawnsight_engine::Error;
use dawnsight_engine::demux::{Demuxer, MatroskaDemuxer};
use dawnsight_engine::source::{MediaSource, MemorySource};
use dawnsight_engine::subtitle::ass::{RawLimits, Track};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};
use std::time::Duration;

const ATTACH: u32 = 0x1941_a469;
const HEAD: u32 = 0x114d_9b74;
const CLUSTER: u32 = 0x1f43_b675;
const HEADER: &[u8] = b"\xef\xbb\xbf[Script Info]\r\nPlayResX: 640\r\nPlayResY: 480\r\n[Events]\r\n";
const TEXT: &[u8] = br"7,3,Default,,0,0,0,,{\move(0,0,10,20)\k90}one,two\Nthree";
const DRAW: &[u8] = br"7,1,Default,,0,0,0,,{\p1}m 0 0 l 20 0 20 10";

fn tracks(codec: &[u8], header: Option<&[u8]>) -> Vec<u8> {
    let other = e(0xae, &[u(0xd7, 9), u(0x83, 17), e(0x86, b"S_TEXT/UTF8")].concat());
    let private = header.map(|bytes| e(0x63a2, bytes)).unwrap_or_default();
    let ass = e(0xae, &[u(0xd7, 3), u(0x83, 17), e(0x86, codec), private].concat());
    e(0x1654_ae6b, &[other, ass].concat())
}

fn segment(elements: &[Vec<u8>]) -> Vec<u8> {
    [e(0x1a45_dfa3, &[]), e(0x1853_8067, &elements.concat())].concat()
}

fn block(at: i16, data: &[u8], ms: Option<u64>) -> Vec<u8> {
    let payload = mkv_block(3, at, data);
    match ms {
        Some(n) => e(0xa0, &[e(0xa1, &payload), u(0x9b, n)].concat()),
        None => e(0xa3, &payload),
    }
}

fn open(data: Vec<u8>) -> MatroskaDemuxer {
    MatroskaDemuxer::open_for_subtitles(Box::new(MemorySource::new(data, "assets"))).unwrap()
}

#[test]
fn raw_preserves_originals_and_styled_output_even_when_limits_are_exceeded() {
    let samples: &[(i16, &[u8], Option<u64>)] = &[
        (900, TEXT, Some(250)),
        (100, DRAW, None),
        (300, b"", Some(0)),
        (450, b"\xff", Some(0)),
        (500, b"1,0,Default,,0,0,0,,missing end", None),
        (1500, b"9,0,Default,,0,0,0,,last", None),
    ];
    let mut body = e(0xa3, &mkv_block(9, 0, b"unrelated"));
    for &(pts, data, dur) in samples {
        body.extend(block(pts, data, dur));
    }
    let size = HEADER.len() + samples.iter().map(|s| s.1.len()).sum::<usize>();
    for codec in [b"S_TEXT/ASS", b"S_TEXT/SSA"] {
        let bytes = segment(&[tracks(codec, Some(HEADER)), e(CLUSTER, &body)]);
        let old = Track::extract(&mut open(bytes.clone()), 3).unwrap().unwrap();
        assert_eq!(old.resolution(), Some((640, 480)));
        // The last event has no end or following cue. Only the raw stream keeps it.
        assert_eq!(old.text().cues().len(), 2);
        assert_eq!(old.text().cues()[0].end, Duration::from_millis(900));
        let n = samples.len();
        for (max_bytes, max_packets, retained) in [
            (size, n, true),
            (size - 1, n, false),
            (size, n - 1, false),
            (HEADER.len() - 1, n, false),
            (0, 0, false),
        ] {
            let mut reader = open(bytes.clone());
            let limits = RawLimits { max_bytes, max_packets };
            let result = Track::extract_with_raw(&mut reader, 3, limits, || false)
                .unwrap()
                .unwrap();
            assert_eq!(result.track.text().cues(), old.text().cues());
            let at = Duration::from_millis(950);
            let active = result.track.active_at(at);
            assert_eq!(active[0].runs, old.active_at(at)[0].runs);
            assert_eq!((active[0].layer, active[0].read_order), (3, 7));
            assert_eq!(result.raw.is_some(), retained);
            assert!(reader.next_packet().unwrap().is_none());
            if let Some(raw) = result.raw {
                assert_eq!(raw.codec_private.as_deref(), Some(HEADER));
                assert_eq!(raw.packets.len(), n);
                for (sample, &(pts, data, dur)) in raw.packets.iter().zip(samples) {
                    assert_eq!(sample.packet.stream, 3);
                    assert_eq!(sample.packet.pts, Duration::from_millis(pts as u64));
                    assert_eq!(sample.packet.data, data);
                    assert_eq!(sample.duration, dur.map(Duration::from_millis));
                }
            }
        }
    }
}

#[test]
fn missing_empty_and_non_utf8_headers_are_distinct_and_selection_is_non_consuming() {
    for header in [None, Some(&b""[..]), Some(&b"\xff\0\r\n"[..])] {
        let mut r = open(segment(&[
            tracks(b"S_TEXT/ASS", header),
            e(CLUSTER, &block(0, TEXT, None)),
        ]));
        for id in [0, 1, 9, 99] {
            assert!(
                Track::extract_with_raw(&mut r, id, RawLimits::default(), || panic!())
                    .unwrap()
                    .is_none()
            );
        }
        let raw = Track::extract_with_raw(&mut r, 3, RawLimits::default(), || false)
            .unwrap()
            .unwrap()
            .raw
            .unwrap();
        assert_eq!(raw.codec_private.as_deref(), header);
        assert_eq!(raw.packets[0].packet.data, TEXT);
    }
}

#[test]
fn interrupted_and_truncated_extractions_never_return_a_prefix() {
    let mut body = block(0, TEXT, None);
    body.extend(e(0xa3, &mkv_block(9, 1, b"skip")).repeat(100));
    body.extend(block(1000, DRAW, Some(200)));
    let mut bytes = segment(&[tracks(b"S_TEXT/ASS", None), e(CLUSTER, &body)]);
    let mut polls = 0;
    let _ = Track::extract_with_raw(&mut open(bytes.clone()), 3, RawLimits::default(), || {
        polls += 1;
        false
    })
    .unwrap();
    assert!(polls > 100);
    for stop in [1, 50, polls - 1, polls] {
        let mut count = 0;
        let result = Track::extract_with_raw(&mut open(bytes.clone()), 3, RawLimits::default(), || {
            count += 1;
            count == stop
        });
        assert!(matches!(result, Err(Error::Io(e)) if e.kind()==io::ErrorKind::Interrupted));
    }
    bytes.pop();
    assert!(Track::extract_with_raw(&mut open(bytes), 3, RawLimits::default(), || false).is_err());
}

fn font(magic: &[u8; 4], length: usize) -> Vec<u8> {
    let mut data = vec![0; length];
    data[..4].copy_from_slice(magic);
    data[5] = 1;
    data
}

fn file(name: &str, mime: &str, data: &[u8]) -> Vec<u8> {
    e(
        0x61a7,
        &[e(0x466e, name.as_bytes()), e(0x4660, mime.as_bytes()), e(0x465c, data)].concat(),
    )
}

fn movie(attachments: Vec<u8>) -> Vec<u8> {
    let first = e(0xa3, &[0x83, 0, 0, 4, 1, b'A', b'B']); // fixed lacing
    segment(&[
        tracks(b"S_TEXT/ASS", Some(HEADER)),
        attachments,
        e(CLUSTER, &[first, block(1000, TEXT, None)].concat()),
    ])
}

fn load(reader: &mut dyn Demuxer, index: usize) -> Option<Vec<u8>> {
    reader.read_font_attachment(index, usize::MAX, &mut || false).unwrap()
}

#[test]
fn font_hints_duplicates_cover_and_damaged_siblings() {
    let ttf = font(b"\0\x01\0\0", 48);
    let otf = font(b"OTTO", 80);
    let ttc = [b"ttcf\0\x02\0\0\0\0\0\x01\0\0\0\x10".as_slice(), &ttf].concat();
    let reversed = e(
        0x61a7,
        &[e(0x465c, &ttc), u(0x46ae, u64::MAX), e(0x466e, b"../test.OTC")].concat(),
    );
    let broken = e(0x61a7, &[0x46, 0x5c, 0xfe]);
    let duplicate = e(
        0x61a7,
        &[e(0x466e, b"duplicate.ttf"), e(0x465c, &ttf), e(0x465c, &otf)].concat(),
    );
    let files = [
        file("back.png", "image/png", b"back"),
        file("cover.png", "image/png", b"front"),
        file("a.txt", "text/plain", &ttf),
        file("cover.TtF", "application/octet-stream", &ttf),
        broken,
        duplicate,
        file("cover.TtF", "font/otf", &otf),
        reversed,
        file("no suffix", "APPLICATION/X-TRUETYPE-FONT; data=1", &ttf),
        file("true.bin", "application/vnd.ms-opentype", &otf),
        file("short.otf", "font/otf", b"OTTO"),
        file("zero.ttf", "font/ttf", &[0; 40]),
    ];
    let mut reader = open(movie(e(ATTACH, &files.concat())));
    assert_eq!(&*reader.metadata().unwrap().cover.as_ref().unwrap().data, b"front");
    let list = reader.font_attachments().unwrap();
    assert_eq!(list.len(), 6);
    assert_eq!(list[0].name, list[1].name);
    assert_eq!(list[2].uid, Some(u64::MAX));
    assert_eq!(list[2].name, "../test.OTC");
    for (i, expected) in [&ttf, &otf, &ttc, &ttf, &otf].into_iter().enumerate() {
        assert_eq!(load(&mut reader, i).as_ref(), Some(expected));
    }
    assert!(load(&mut reader, 5).is_none());
    assert!(load(&mut reader, usize::MAX).is_none());
}

#[test]
fn font_envelope_and_directory_limits() {
    let mut files = vec![];
    let mut invalid = font(b"OTTO", 28);
    invalid[5] = 2;
    files.push(file("broken.otf", "font/otf", &invalid));
    for (version, n, offset) in [
        (0, 1, 16),
        (1, 0, 16),
        (1, 65, 16),
        (2, 1, 8),
        (2, 1, 40),
        (1, 1, u32::MAX),
    ] {
        let mut bytes = font(b"ttcf", 48);
        bytes[5] = version;
        bytes[11] = n;
        bytes[12..16].copy_from_slice(&offset.to_be_bytes());
        files.push(file("broken.ttc", "font/collection", &bytes));
    }
    let bad = files.len();
    files.extend(vec![file("old.ttf", "", &font(b"true", 28)); 150]);
    let mut reader = open(movie(e(ATTACH, &files.concat())));
    assert_eq!(reader.font_attachments().unwrap().len(), 128);
    for i in 0..bad {
        assert!(load(&mut reader, i).is_none());
    }
    assert!(load(&mut reader, 127).is_some());
    assert!(load(&mut reader, 128).is_none());
}

fn index(want: u32, offset: u64) -> Vec<u8> {
    let seek = [e(0x53ab, &want.to_be_bytes()), e(0x53ac, &offset.to_be_bytes())].concat();
    e(HEAD, &e(0x4dbb, &seek))
}

#[test]
fn direct_secondary_cyclic_and_invalid_indexes_never_consume_packets() {
    let font = font(b"OTTO", 28);
    let fonts = e(ATTACH, &file("font.otf", "font/otf", &font));
    let tracks = tracks(b"S_TEXT/ASS", None);
    let cluster = e(CLUSTER, &block(0, TEXT, None));
    let offset = (index(HEAD, 0).len() + tracks.len() + cluster.len()) as u64;
    let beyond = e(CLUSTER, &[]).repeat(80);
    let far = offset + beyond.len() as u64;
    for (head, extra) in [
        (vec![], vec![]),
        (index(ATTACH, far), beyond.clone()),
        (
            index(HEAD, far),
            [beyond, index(ATTACH, far + index(HEAD, 0).len() as u64)].concat(),
        ),
        (index(HEAD, 0), vec![]),
        (index(HEAD, u64::MAX), vec![]),
        (index(ATTACH, u64::MAX), vec![]),
        (index(ATTACH, 0), vec![]),
        (e(HEAD, &[0x4d, 0xbb, 0xff]), vec![]),
    ] {
        let mut r = open(segment(&[head, tracks.clone(), cluster.clone(), extra, fonts.clone()]));
        assert_eq!(load(&mut r, 0).as_ref(), Some(&font));
        assert_eq!(r.next_packet().unwrap().unwrap().data, TEXT);
        assert!(r.next_packet().unwrap().is_none());
        assert_eq!(r.font_attachments().unwrap().len(), 1);
        assert_eq!(load(&mut r, 0).as_ref(), Some(&font));
        assert!(r.next_packet().unwrap().is_none());
    }
}

#[test]
fn unindexed_late_fonts_appear_after_natural_scan() {
    let fonts = e(ATTACH, &file("font.otf", "font/otf", &font(b"OTTO", 28)));
    for prefix in [e(CLUSTER, &[]).repeat(80), vec![0x1f, 0x43, 0xb6, 0x75, 0xff]] {
        let mut r = open(segment(&[
            tracks(b"S_TEXT/ASS", None),
            prefix,
            e(CLUSTER, &block(0, TEXT, None)),
            fonts.clone(),
        ]));
        assert!(r.font_attachments().unwrap().is_empty());
        let result = Track::extract_with_raw(&mut r, 3, RawLimits::default(), || false)
            .unwrap()
            .unwrap();
        assert_eq!(result.raw.unwrap().packets.len(), 1);
        assert_eq!(r.font_attachments().unwrap().len(), 1);
        assert!(load(&mut r, 0).is_some());
        assert!(r.next_packet().unwrap().is_none());
    }
}

#[derive(Default)]
struct Stats {
    bytes: AtomicUsize,
    fail_read: AtomicBool,
    fail_seek: AtomicBool,
}

struct Source {
    inner: MemorySource,
    stats: Arc<Stats>,
    mode: &'static str,
}

impl Source {
    fn new(data: Vec<u8>, mode: &'static str) -> Self {
        Self {
            inner: MemorySource::new(data, mode),
            stats: Arc::default(),
            mode,
        }
    }
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stats.fail_read.swap(false, Relaxed) {
            return Err(io::Error::other("read failed"));
        }
        let n = if self.mode == "tiny" {
            buf.len().min(1)
        } else {
            buf.len()
        };
        let n = self.inner.read(&mut buf[..n])?;
        self.stats.bytes.fetch_add(n, Relaxed);
        Ok(n)
    }
}
impl Seek for Source {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.mode == "stream" || self.stats.fail_seek.swap(false, Relaxed) {
            return Err(io::Error::other("seek failed"));
        }
        self.inner.seek(pos)
    }
}
impl MediaSource for Source {
    fn description(&self) -> String {
        self.mode.to_owned()
    }
    fn is_seekable(&self) -> bool {
        self.mode != "stream"
    }
    fn is_local(&self) -> bool {
        self.mode != "remote"
    }
    fn is_live(&self) -> bool {
        self.mode == "live"
    }
    fn byte_len(&self) -> Option<u64> {
        if self.mode == "unknown" {
            None
        } else {
            self.inner.byte_len()
        }
    }
}

#[test]
fn unsupported_inputs_never_probe_and_short_reads_work() {
    let payload = font(b"OTTO", 48);
    let data = movie(e(ATTACH, &file("font.otf", "font/otf", &payload)));
    for mode in ["stream", "remote", "live", "unknown", "tiny"] {
        let src = Source::new(data.clone(), mode);
        let stats = src.stats.clone();
        let mut r = MatroskaDemuxer::open_for_subtitles(Box::new(src)).unwrap();
        let before = stats.bytes.load(Relaxed);
        if mode == "tiny" {
            assert_eq!(load(&mut r, 0).as_ref(), Some(&payload));
        } else {
            assert!(r.font_attachments().unwrap().is_empty());
            assert!(load(&mut r, 0).is_none());
            assert_eq!(stats.bytes.load(Relaxed), before);
        }
        assert_eq!(r.next_packet().unwrap().unwrap().data, b"A");
    }
}

#[test]
fn lazy_io_budget_cancellation_and_faults_preserve_pending_frames() {
    let n = 512 * 1024;
    let first = font(b"OTTO", n);
    let other = font(b"true", n);
    let data = movie(e(
        ATTACH,
        &[file("1.otf", "", &first), file("2.ttf", "", &other)].concat(),
    ));
    for preview in [false, true] {
        let src = Source::new(data.clone(), "local");
        let stats = src.stats.clone();
        let bytes = || stats.bytes.load(Relaxed);
        let mut r = if preview {
            MatroskaDemuxer::open_for_subtitles(Box::new(src))
        } else {
            MatroskaDemuxer::open(Box::new(src))
        }
        .unwrap();
        let opened = bytes();
        assert!(opened <= 65536 + 2 * 4096, "open read {opened}");
        assert_eq!(r.font_attachments().unwrap().len(), 2);
        assert!(r.read_font_attachment(0, n - 1, &mut || false).unwrap().is_none());
        assert!(
            matches!(r.read_font_attachment(0,n,&mut ||true),Err(Error::Io(e)) if e.kind()==io::ErrorKind::Interrupted)
        );
        assert_eq!(bytes(), opened);
        assert_eq!(r.next_packet().unwrap().unwrap().data, b"A");
        let started = bytes();
        let result = r.read_font_attachment(1, n, &mut || bytes() > started + 4096);
        assert!(matches!(result,Err(Error::Io(e)) if e.kind()==io::ErrorKind::Interrupted));
        assert!((65536..=65536 + 4096).contains(&(bytes() - started)));
        stats.fail_read.store(true, Relaxed);
        assert!(matches!(r.read_font_attachment(0, n, &mut || false), Err(Error::Io(_))));
        stats.fail_seek.store(true, Relaxed);
        assert!(matches!(r.read_font_attachment(0, n, &mut || false), Err(Error::Io(_))));
        let restarted = bytes();
        assert_eq!(
            r.read_font_attachment(1, n, &mut || false).unwrap().as_ref(),
            Some(&other)
        );
        assert!((n..=n + 4096).contains(&(bytes() - restarted)));
        assert_eq!(r.next_packet().unwrap().unwrap().data, b"B");
        assert_eq!(r.next_packet().unwrap().unwrap().data, TEXT);
        assert!(r.next_packet().unwrap().is_none());
        assert_eq!(load(&mut r, 0).as_ref(), Some(&first));
        assert!(r.next_packet().unwrap().is_none());
    }
}

#[test]
fn restoration_failure_is_reported_even_on_cancellation() {
    let src = Source::new(movie(e(ATTACH, &file("x.ttf", "", &font(b"true", 100)))), "local");
    let stats = src.stats.clone();
    let mut r = MatroskaDemuxer::open(Box::new(src)).unwrap();
    let before = stats.bytes.load(Relaxed);
    let result = r.read_font_attachment(0, 100, &mut || {
        let read = stats.bytes.load(Relaxed) > before;
        stats.fail_seek.store(read, Relaxed);
        read
    });
    assert!(matches!(result,Err(Error::Io(e)) if e.kind()==io::ErrorKind::Other));
}

#[test]
#[ignore = "run scripts/test-subtitle-assets.sh with a TTF and a TTC"]
fn ffmpeg_round_trip() {
    use dawnsight_engine::source::FileSource;
    let src = FileSource::open(std::env::var_os("ALHAZEN_MKV").unwrap()).unwrap();
    let mut r = MatroskaDemuxer::open_for_subtitles(Box::new(src)).unwrap();
    let id = r
        .subtitle_tracks()
        .iter()
        .find(|t| t.codec == super::SubtitleCodec::Ass)
        .unwrap()
        .id;
    let found = r.font_attachments().unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[1].name, "多言語.ttc");
    let result = Track::extract_with_raw(&mut r, id, RawLimits::default(), || false)
        .unwrap()
        .unwrap();
    assert_eq!(result.track.resolution(), Some((640, 360)));
    assert_eq!(result.track.text().cues().len(), 2);
    let raw = result.raw.unwrap();
    assert!(
        String::from_utf8(raw.codec_private.unwrap())
            .unwrap()
            .contains("Noto Sans CJK SC")
    );
    assert_eq!(raw.packets.len(), 3);
    for (sample, (ms, duration, pattern)) in raw.packets.iter().zip([
        (200, 1500, r"{\k30}杭州,東京駅\N한국어"),
        (1000, 1500, r"\fnDejaVu Sans\move"),
        (2500, 500, r"\p1}m 0 0"),
    ]) {
        assert_eq!(sample.packet.pts, Duration::from_millis(ms));
        assert_eq!(sample.duration, Some(Duration::from_millis(duration)));
        assert!(std::str::from_utf8(&sample.packet.data).unwrap().contains(pattern));
    }
    for (i, key) in ["ALHAZEN_TTF", "ALHAZEN_TTC"].into_iter().enumerate() {
        let expected = std::fs::read(std::env::var_os(key).unwrap()).unwrap();
        let actual = r
            .read_font_attachment(i, expected.len(), &mut || false)
            .unwrap()
            .unwrap();
        assert!(actual == expected, "font {i} changed");
    }
}

#[test]
fn generic_attachments_are_sniffed_only_on_request_then_cached() {
    let a = font(b"true", 96 * 1024);
    let b = font(b"OTTO", 96 * 1024);
    let files = [
        file("binary", "application/octet-stream", &[0; 64]),
        file("no extension", "APPLICATION/OCTET-STREAM", &a),
        file("binary", "", &[1; 64]),
        file("b.ttf", "font/ttf", &b),
        file("ambiguous.bin", "", &b),
    ];
    let src = Source::new(movie(e(ATTACH, &files.concat())), "local");
    let stats = src.stats.clone();
    let mut r = MatroskaDemuxer::open_for_subtitles(Box::new(src)).unwrap();
    let before = stats.bytes.load(Relaxed);
    assert!(before <= 65536 + 3 * 4096, "opening read {before} bytes");
    stats.fail_read.store(true, Relaxed);
    assert!(r.font_attachments().is_err());
    let list = r.font_attachments().unwrap();
    assert_eq!(
        list.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        ["no extension", "b.ttf", "ambiguous.bin"]
    );
    let after = stats.bytes.load(Relaxed);
    assert!(after > before && after - before <= 4 * 4096);
    assert_eq!(r.font_attachments().unwrap().len(), 3);
    assert_eq!(after, stats.bytes.load(Relaxed));
    assert_eq!(load(&mut r, 0).as_ref(), Some(&a));
    assert_eq!(load(&mut r, 2).as_ref(), Some(&b));
    assert_eq!(r.next_packet().unwrap().unwrap().data, b"A");
}

#[test]
fn preview_font_probes_and_complete_extraction_share_one_reader() {
    let payload = font(b"OTTO", 128);
    let bytes = segment(&[
        tracks(b"S_TEXT/ASS", Some(HEADER)),
        e(
            CLUSTER,
            &[u(0xe7, 0), block(200, TEXT, Some(1000)), block(1200, DRAW, Some(500))].concat(),
        ),
        e(ATTACH, &file("test.otf", "", &payload)),
    ]);
    let mut reader = open(bytes);
    let window = Duration::ZERO..Duration::from_secs(2);
    let before = reader.preview_subtitles(3, window.clone(), || false).unwrap().unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(load(&mut reader, 0).as_ref(), Some(&payload));
    let after = reader.preview_subtitles(3, window, || false).unwrap().unwrap();
    assert_eq!(before, after);
    let result = Track::extract_with_raw(&mut reader, 3, RawLimits::default(), || false)
        .unwrap()
        .unwrap();
    assert_eq!(result.track.text().cues(), before);
    assert_eq!(result.raw.unwrap().packets.len(), 2);
    assert_eq!(load(&mut reader, 0).as_ref(), Some(&payload));
}

#[test]
fn truncated_children_cannot_consume_the_next_attachment_or_cluster() {
    let fields = [
        e(0x466e, b"truncated.ttf"),
        e(0x4660, b"font/ttf"),
        e(0x465c, &font(b"true", 128)),
    ]
    .concat();
    let data = font(b"OTTO", 48);
    let good = file("good.otf", "font/otf", &data);
    // Keep the outer boundaries intact. Truncate every part of the inner
    // filename, MIME and FileData headers, including multi-byte VINTs.
    for n in 0..fields.len() {
        let malformed = e(0x61a7, &fields[..n]);
        let input = movie(e(ATTACH, &[malformed, good.clone()].concat()));
        for mode in ["local", "stream"] {
            let src = Source::new(input.clone(), mode);
            let mut reader = MatroskaDemuxer::open(Box::new(src)).unwrap();
            if mode == "local" {
                assert_eq!(reader.font_attachments().unwrap().len(), 1);
                assert_eq!(load(&mut reader, 0).as_ref(), Some(&data));
            }
            assert_eq!(reader.next_packet().unwrap().unwrap().data, b"A");
        }
    }
}

#[test]
fn cancelling_directory_discovery_allows_a_fresh_retry() {
    let payload = font(b"true", 60);
    let cluster = e(CLUSTER, &block(0, TEXT, None));
    let files = e(
        ATTACH,
        &[file("unknown", "", &payload), file("other", "", &[0; 48])].concat(),
    );
    for input in [
        segment(&[tracks(b"S_TEXT/ASS", None), cluster.repeat(15), files.clone()]),
        segment(&[tracks(b"S_TEXT/ASS", None), files, cluster]),
    ] {
        let src = Source::new(input, "local");
        let stats = src.stats.clone();
        let mut reader = MatroskaDemuxer::open(Box::new(src)).unwrap();
        let opened = stats.bytes.load(Relaxed);
        let result = reader.read_font_attachment(0, 60, &mut || stats.bytes.load(Relaxed) > opened);
        assert!(matches!(result, Err(Error::Io(e)) if e.kind()==io::ErrorKind::Interrupted));
        assert_eq!(reader.font_attachments().unwrap().len(), 1);
        assert_eq!(load(&mut reader, 0).as_ref(), Some(&payload));
        assert_eq!(reader.next_packet().unwrap().unwrap().data, TEXT);
    }
}
