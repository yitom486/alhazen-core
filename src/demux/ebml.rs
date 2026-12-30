//! Minimal EBML element reader used by the Matroska demuxer.

use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::time::{Duration, Instant};

use crate::source::MediaSource;

pub mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const COLOUR: u32 = 0x55B0;
    pub const MATRIX_COEFFICIENTS: u32 = 0x55B1;
    pub const RANGE: u32 = 0x55B9;
    pub const TRANSFER_CHARACTERISTICS: u32 = 0x55BA;
    pub const PRIMARIES: u32 = 0x55BB;
    pub const MAX_CLL: u32 = 0x55BC;
    pub const MAX_FALL: u32 = 0x55BD;
    pub const MASTERING_METADATA: u32 = 0x55D0;
    /// PrimaryRChromaticityX … WhitePointChromaticityY: 0x55D1–0x55D8 (R x, R y, G x, G y, B x, B y, W x, W y).
    pub const PRIMARY_R_X: u32 = 0x55D1;
    pub const WHITE_POINT_Y: u32 = 0x55D8;
    pub const LUMINANCE_MAX: u32 = 0x55D9;
    pub const LUMINANCE_MIN: u32 = 0x55DA;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const CHANNELS: u32 = 0x9F;
    pub const BIT_DEPTH: u32 = 0x6264;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const SEEK_PRE_ROLL: u32 = 0x56BB;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const LANGUAGE_BCP47: u32 = 0x22_B59D;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const FLAG_FORCED: u32 = 0x55AA;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CUE_RELATIVE_POSITION: u32 = 0xF0;
    pub const CUE_DURATION: u32 = 0xB2;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const CRC32: u32 = 0xBF;
    pub const VOID: u32 = 0xEC;
    pub const TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const REFERENCE_BLOCK: u32 = 0xFB;
    pub const TITLE: u32 = 0x7BA9;
    pub const TAGS: u32 = 0x1254_C367;
    pub const TAG: u32 = 0x7373;
    pub const SIMPLE_TAG: u32 = 0x67C8;
    pub const TAG_NAME: u32 = 0x45A3;
    pub const TAG_STRING: u32 = 0x4487;
    pub const ATTACHMENTS: u32 = 0x1941_A469;
    pub const ATTACHED_FILE: u32 = 0x61A7;
    pub const FILE_NAME: u32 = 0x466E;
    pub const FILE_MIME_TYPE: u32 = 0x4660;
    pub const FILE_UID: u32 = 0x46AE;
    pub const FILE_DATA: u32 = 0x465C;
}

/// `size` is `None` for "unknown size" elements (live-written Segments/Clusters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub id: u32,
    pub size: Option<u64>,
    /// Absolute offset of the element's data (just after the header).
    pub data_start: u64,
}

const READ_AHEAD: usize = 64 * 1024;
const HEADER_READ: usize = 4096;
const SCAN_AHEAD: usize = 1024 * 1024;

// A file with interleaved video can require one blocking read per frame when
// the OS doesn't coalesce the short forward skips. Sample actual refills, not
// packet count or time between calls (which includes time spent by the caller).
#[derive(Default)]
struct ScanWindow {
    samples: u8,
    slow: u8,
    wide_left: u8,
}

impl ScanWindow {
    fn size(&self) -> usize {
        if self.wide_left > 0 { SCAN_AHEAD } else { HEADER_READ }
    }

    fn observe(&mut self, elapsed: Duration) {
        if self.wide_left > 0 {
            self.wide_left -= 1;
            return;
        }
        self.samples += 1;
        self.slow += u8::from(elapsed >= Duration::from_micros(100));
        if self.samples == 32 {
            // Ignore isolated stalls. Recheck after at most 64 MiB so a slow
            // region doesn't force the rest of a cached file through memory.
            if self.slow >= 8 {
                self.wide_left = 64;
            }
            self.samples = 0;
            self.slow = 0;
        }
    }
}

enum Refill {
    Normal,
    Sparse,
    Scan(ScanWindow),
}

struct Input {
    src: Box<dyn MediaSource>,
    capacity: usize,
    refill: Refill,
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Preserve direct payload reads that bypass BufReader's own buffer.
        if buf.len() != self.capacity {
            return self.src.read(buf);
        }
        match &mut self.refill {
            Refill::Normal => self.src.read(&mut buf[..READ_AHEAD]),
            Refill::Sparse => self.src.read(&mut buf[..HEADER_READ]),
            Refill::Scan(window) => {
                let size = window.size();
                let start = Instant::now();
                let n = self.src.read(&mut buf[..size])?;
                // Count short wide reads against the burst budget too.
                if n == size || size == SCAN_AHEAD {
                    window.observe(start.elapsed());
                }
                Ok(n)
            }
        }
    }
}

impl Seek for Input {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        // BufReader has already accounted for the bytes it holds. Large
        // gaps won't benefit from reading the intervening payloads.
        if let Refill::Scan(window) = &mut self.refill
            && !matches!(pos, SeekFrom::Current(n) if (0..=SCAN_AHEAD as i64 / 4).contains(&n))
        {
            *window = ScanWindow::default();
        }
        self.src.seek(pos)
    }
}

pub struct EbmlReader {
    inner: BufReader<Input>,
    seekable: bool,
    pos: u64,
}

impl EbmlReader {
    pub fn new(src: Box<dyn MediaSource>, subtitles: bool) -> Self {
        let seekable = src.is_seekable();
        // Only dedicated readers of large, finite local files reserve a larger
        // buffer. Metadata and probes retain their original refill limits.
        let capacity = if subtitles && src.byte_len().is_some_and(|n| n >= 16 * SCAN_AHEAD as u64) {
            SCAN_AHEAD
        } else {
            READ_AHEAD
        };
        let inner = BufReader::with_capacity(capacity, Input { src, capacity, refill: Refill::Normal });
        Self { inner, seekable, pos: 0 }
    }

    pub fn source(&self) -> &dyn MediaSource {
        self.inner.get_ref().src.as_ref()
    }

    pub fn set_sparse(&mut self, enabled: bool) {
        if !enabled {
            self.inner.get_mut().refill = Refill::Normal;
        } else if matches!(self.inner.get_ref().refill, Refill::Normal) {
            self.inner.get_mut().refill = if self.inner.capacity() == SCAN_AHEAD {
                Refill::Scan(ScanWindow::default())
            } else {
                Refill::Sparse
            };
        }
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    pub fn is_seekable(&self) -> bool {
        self.seekable
    }

    /// Returns `Ok(None)` on a clean EOF at an element boundary.
    pub fn read_header(&mut self) -> io::Result<Option<Header>> {
        if self.inner.fill_buf()?.is_empty() {
            return Ok(None);
        }
        self.read_child_header(u64::MAX).map(Some)
    }

    /// Even a malformed header must not consume the next sibling. In
    /// particular, a forward-only source cannot rewind over a bad size VINT.
    #[inline]
    pub fn read_child_header(&mut self, end: u64) -> io::Result<Header> {
        let remaining = end.saturating_sub(self.pos);
        if remaining < 2 {
            return Err(invalid("truncated EBML element header"));
        }
        let (id, _) = self.read_vint((remaining - 1).min(4) as u32, true)?;
        let (raw, len) = self.read_vint((end - self.pos).min(8) as u32, false)?;
        let unknown = raw == (1u64 << (7 * len)) - 1;
        Ok(Header { id: id as u32, size: (!unknown).then_some(raw), data_start: self.pos })
    }

    /// Reads a variable-length integer. IDs keep their marker bit; sizes do not.
    fn read_vint(&mut self, max_len: u32, keep_marker: bool) -> io::Result<(u64, u32)> {
        let first = self.read_u8()?;
        let len = first.leading_zeros() + 1;
        if len > max_len {
            return Err(invalid("invalid EBML variable-length integer"));
        }
        let mut value = if keep_marker { first as u64 } else { (first as u64) & (0xFF >> len) };
        for _ in 1..len {
            value = (value << 8) | self.read_u8()? as u64;
        }
        Ok((value, len))
    }

    pub fn read_u8(&mut self) -> io::Result<u8> {
        let mut b = [0u8; 1];
        self.inner.read_exact(&mut b)?;
        self.pos += 1;
        Ok(b[0])
    }

    /// A prefix of the current element without advancing. May be shorter than the header.
    pub fn peek(&mut self, size: u64) -> io::Result<&[u8]> {
        let buf = self.inner.fill_buf()?;
        Ok(&buf[..size.min(buf.len() as u64) as usize])
    }

    pub fn read_bytes(&mut self, size: u64) -> io::Result<Vec<u8>> {
        if size > 256 * 1024 * 1024 {
            return Err(invalid("EBML element too large"));
        }
        let mut buf = vec![0u8; size as usize];
        self.read_into(&mut buf)?;
        Ok(buf)
    }

    pub fn read_into(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }

    pub fn read_uint(&mut self, size: u64) -> io::Result<u64> {
        if size > 8 {
            return Err(invalid("EBML unsigned int longer than 8 bytes"));
        }
        let mut bytes = [0u8; 8];
        self.inner.read_exact(&mut bytes[8 - size as usize..])?;
        self.pos += size;
        Ok(u64::from_be_bytes(bytes))
    }

    pub fn read_float(&mut self, size: u64) -> io::Result<f64> {
        let bytes = self.read_bytes(size)?;
        match size {
            4 => Ok(f32::from_be_bytes(bytes.try_into().unwrap()) as f64),
            8 => Ok(f64::from_be_bytes(bytes.try_into().unwrap())),
            0 => Ok(0.0),
            _ => Err(invalid("EBML float must be 4 or 8 bytes")),
        }
    }

    pub fn read_string(&mut self, size: u64) -> io::Result<String> {
        let bytes = self.read_bytes(size)?;
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }

    pub fn skip(&mut self, size: u64) -> io::Result<()> {
        if self.seekable {
            self.inner.seek_relative(size as i64)?;
        } else {
            let copied = io::copy(&mut (&mut self.inner).take(size), &mut io::sink())?;
            if copied != size {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        self.pos += size;
        Ok(())
    }

    /// Run a sparse read without consuming the packet cursor. Force a real seek
    /// on return even if a failed read left the logical position unchanged.
    pub fn probe_at<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> io::Result<T> {
        debug_assert!(self.seekable);
        let pos = self.pos;
        // Input::seek resets adaptive scans. Restore the cursor while still
        // in sparse mode, then put back the original scan state.
        self.with_sparse_reads(|r| {
            let result = read(r);
            r.restore(pos)?;
            Ok(result)
        })
    }

    /// Short metadata reads interleaved with large skips should not prefetch
    /// full payload buffers. Preserve any adaptive subtitle scan state.
    pub fn with_sparse_reads<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.inner.get_mut().refill, Refill::Sparse);
        let result = read(self);
        self.inner.get_mut().refill = saved;
        result
    }

    pub fn seek_to(&mut self, pos: u64) -> io::Result<()> {
        if pos == self.pos {
            return Ok(());
        }
        if !self.seekable {
            if pos > self.pos {
                return self.skip(pos - self.pos);
            }
            return Err(io::Error::new(io::ErrorKind::Unsupported, "source is not seekable"));
        }
        self.restore(pos)
    }

    /// A failed seek or partial read may leave the physical cursor elsewhere.
    pub fn restore(&mut self, pos: u64) -> io::Result<()> {
        self.inner.seek(SeekFrom::Start(pos))?;
        self.pos = pos;
        Ok(())
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Mem(Cursor<Vec<u8>>);
    impl Read for Mem {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.0.read(b)
        }
    }
    impl Seek for Mem {
        fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
            self.0.seek(p)
        }
    }
    impl MediaSource for Mem {
        fn byte_len(&self) -> Option<u64> {
            Some(self.0.get_ref().len() as u64)
        }
        fn is_seekable(&self) -> bool {
            true
        }
        fn is_live(&self) -> bool {
            false
        }
        fn description(&self) -> String {
            "memory".into()
        }
    }

    fn reader(bytes: &[u8]) -> EbmlReader {
        EbmlReader::new(Box::new(Mem(Cursor::new(bytes.to_vec()))), false)
    }

    #[test]
    fn scan_rechecks_latency_after_a_bounded_burst() {
        let mut scan = ScanWindow::default();
        let slow = Duration::from_millis(1);
        // One outlier per batch should never switch a hot file to streaming.
        for i in 0..96 {
            scan.observe(if i % 32 == 0 { slow } else { Duration::ZERO });
            assert_eq!(scan.size(), HEADER_READ);
        }
        for _ in 0..32 {
            scan.observe(slow);
        }
        for _ in 0..64 {
            assert_eq!(scan.size(), SCAN_AHEAD);
            scan.observe(slow);
        }
        assert_eq!(scan.size(), HEADER_READ);
    }

    #[test]
    fn preview_is_sparse_and_restores_an_active_scan() {
        let mut data = vec![0; 16 * SCAN_AHEAD];
        data[123] = 1;
        data[124] = 2;
        data[2 * SCAN_AHEAD] = 3;
        let mut r = EbmlReader::new(Box::new(Mem(Cursor::new(data))), true);
        r.seek_to(123).unwrap();
        r.set_sparse(true);
        let Refill::Scan(scan) = &mut r.inner.get_mut().refill else { panic!() };
        for _ in 0..32 {
            scan.observe(Duration::from_millis(1));
        }
        // scan_packet sets this again on every demux step.
        r.set_sparse(true);
        assert_eq!(r.read_u8().unwrap(), 1);
        assert_eq!(r.inner.buffer().len(), SCAN_AHEAD - 1);
        r.probe_at(|r| {
            r.seek_to((2 * SCAN_AHEAD) as u64).unwrap();
            assert_eq!(r.read_u8().unwrap(), 3);
            assert_eq!(r.inner.buffer().len(), HEADER_READ - 1);
        })
        .unwrap();
        assert_eq!(r.position(), 124);
        assert_eq!(r.read_u8().unwrap(), 2);
        assert_eq!(r.inner.buffer().len(), SCAN_AHEAD - 1);
        r.skip((2 * SCAN_AHEAD) as u64).unwrap();
        r.read_u8().unwrap();
        assert_eq!(r.inner.buffer().len(), HEADER_READ - 1);
        r.set_sparse(false);
        r.seek_to(0).unwrap();
        r.read_u8().unwrap();
        assert_eq!(r.inner.buffer().len(), READ_AHEAD - 1);
    }

    #[test]
    fn reads_header_with_known_and_unknown_size() {
        // TimestampScale (3-byte id) size 3, then Cluster with unknown size (0xFF).
        let mut r = reader(&[0x2A, 0xD7, 0xB1, 0x83, 0x0F, 0x42, 0x40, 0x1F, 0x43, 0xB6, 0x75, 0xFF]);
        let h = r.read_header().unwrap().unwrap();
        assert_eq!(h, Header { id: id::TIMESTAMP_SCALE, size: Some(3), data_start: 4 });
        assert_eq!(r.read_uint(3).unwrap(), 1_000_000);
        let h = r.read_header().unwrap().unwrap();
        assert_eq!((h.id, h.size), (id::CLUSTER, None));
        assert_eq!(r.read_header().unwrap(), None);
    }

    #[test]
    fn rejects_invalid_vint() {
        let mut r = reader(&[0x00, 0x00]);
        assert!(r.read_header().is_err());
    }
}
