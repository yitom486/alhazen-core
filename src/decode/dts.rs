//! Matroska A_DTS, one big-endian Core frame followed by optional DTS-HD substreams.
use std::collections::VecDeque;

use super::audio::{AudioBuffer, AudioDecoder};
use super::delay::DelayTrim;
use crate::demux::{Codec, Packet, StreamInfo};
use crate::{Error, Result};
use oxideav_dts::{CoreStreamDecoder, dts_crc16, parse_frame_header};

pub struct DtsAudioDecoder {
    // The QMF synthesis filter and ADPCM history span consecutive frames.
    inner: Option<CoreStreamDecoder>,
    trim: DelayTrim,
    ready: VecDeque<AudioBuffer>,
}

// DTS Table 5-4 transmission order -> mixer WAVE order. The LFE plane
// follows the primaries. Only expose layouts the mixer can represent.
fn layout(amode: u8, lfe: bool) -> Result<&'static [usize]> {
    match (amode, lfe) {
        (0, false) => Ok(&[0]),
        (1 | 2 | 4, false) => Ok(&[0, 1]),
        (5, false) => Ok(&[1, 2, 0]),
        (8, false) => Ok(&[0, 1, 2, 3]),
        (9, false) => Ok(&[1, 2, 0, 3, 4]),
        (9, true) => Ok(&[1, 2, 0, 5, 3, 4]),
        _ => Err(Error::Unsupported("DTS Core channel layout")),
    }
}

// ETSI TS 102 114 §7.4. Follow declared boundaries only: scanning for a sync
// word could accept a second Core packet or an alias in an opaque HD asset.
// The legacy decoder never sees extension data, even when a frame is corrupt.
fn core_bytes(packet: &[u8], size: usize) -> Result<&[u8]> {
    let (core, mut tail) = packet
        .split_at_checked(size)
        .ok_or_else(|| Error::Decode("truncated DTS Core frame".into()))?;
    let mut previous_size = size;
    let mut seen = 0u8;
    while !tail.is_empty() {
        // The system layer pads each substream to the next DWORD with null bytes.
        let padding = previous_size.next_multiple_of(4) - previous_size;
        let Some(ext) = tail.strip_prefix(&[0u8; 3][..padding]) else {
            return Err(Error::Decode("invalid DTS-HD alignment".into()));
        };
        let [0x64, 0x58, 0x20, 0x25, _, flags, a, b, c, d, ..] = *ext else {
            return Err(Error::Decode("expected a DTS-HD extension header".into()));
        };
        // Two bits of substream index, one size flag, then two lengths
        // stored minus one. Left-align the 24 or 32 significant size bits.
        let bit = 1u8 << (flags >> 6);
        if seen & bit != 0 {
            return Err(Error::Decode("repeated DTS-HD substream".into()));
        }
        seen |= bit;
        let sizes = (u32::from_be_bytes([flags, a, b, c]) << 3) | u32::from(d >> 5);
        let (header_size, frame_size, min_header) = if flags & 0x20 == 0 {
            ((sizes >> 24) + 1, ((sizes >> 8) & 0xffff) + 1, 11)
        } else {
            ((sizes >> 20) + 1, (sizes & 0xfffff) + 1, 12)
        };
        let (header_size, frame_size) = (header_size as usize, frame_size as usize);
        // Include the two CRC bytes. Never allocate from an untrusted length.
        if header_size < min_header || header_size >= frame_size || frame_size > ext.len() {
            return Err(Error::Decode("invalid DTS-HD extension size".into()));
        }
        // CRC covers nExtSSIndex through ByteAlign, excluding UserDefinedBits.
        // Including the stored big-endian CRC in the calculation gives zero.
        if dts_crc16(&ext[5..header_size]) != 0 {
            return Err(Error::Decode("invalid DTS-HD extension header CRC".into()));
        }
        tail = &ext[frame_size..];
        previous_size = frame_size;
    }
    Ok(core)
}

impl DtsAudioDecoder {
    pub fn new(stream: &StreamInfo) -> Result<Self> {
        if stream.codec != Codec::Dts {
            return Err(Error::Unsupported("expected DTS"));
        }
        Ok(Self {
            inner: None,
            trim: DelayTrim::new(stream.codec_delay).with_end(stream.end_trim),
            ready: VecDeque::new(),
        })
    }
}

impl AudioDecoder for DtsAudioDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let bytes = &packet.data;
        if !bytes.starts_with(&[0x7f, 0xfe, 0x80, 0x01]) {
            return Err(Error::Unsupported("expected big-endian DTS Core"));
        }
        let header =
            parse_frame_header(bytes).map_err(|e| Error::Decode(format!("DTS header: {e}")))?;
        let bytes = core_bytes(bytes, usize::from(header.frame_size_bytes))?;
        let rate = header
            .sample_rate_hz()
            .ok_or(Error::Unsupported("DTS sample rate"))?;
        let lfe = header.lfe.is_present();
        let order = layout(header.amode, lfe)?;
        let primary = order.len() - usize::from(lfe);
        let mut stream = self
            .inner
            .take()
            .filter(|s| s.channel_count() == primary)
            .unwrap_or_else(|| CoreStreamDecoder::new(primary));
        let mut planes = stream
            .decode_frame(bytes, &header)
            .map_err(|e| Error::Decode(format!("DTS frame: {e}")))?;
        if lfe {
            planes.push(stream.take_last_lfe_pcm());
        }
        let frames = planes.first().map_or(0, Vec::len);
        if frames == 0 || planes.len() != order.len() || planes.iter().any(|p| p.len() != frames) {
            return Err(Error::Decode("invalid DTS Core planes".into()));
        }
        self.inner = Some(stream);
        let mut pcm = vec![0.0; frames * order.len()];
        for (out, &ch) in order.iter().enumerate() {
            for (frame, &sample) in pcm.chunks_exact_mut(order.len()).zip(&planes[ch]) {
                frame[out] = sample as f32 / 2_147_483_648.0;
            }
        }
        self.trim.on_packet(packet.pts);
        self.ready
            .extend(self.trim.apply(pcm, order.len() as u16, rate, packet.pts));
        Ok(())
    }

    fn receive_samples(&mut self) -> Result<Option<AudioBuffer>> {
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) {
        self.ready.clear();
        self.inner = None;
        self.trim.reset();
    }
}
