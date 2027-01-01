//! Matroska A_DTS, one big-endian DTS Core frame per packet.
use std::collections::VecDeque;

use super::audio::{AudioBuffer, AudioDecoder};
use super::delay::DelayTrim;
use crate::demux::{Codec, Packet, StreamInfo};
use crate::{Error, Result};
use oxideav_dts::{CoreStreamDecoder, parse_frame_header};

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
        let size = usize::from(header.frame_size_bytes);
        if size != bytes.len() {
            return Err(Error::Decode("expected one complete DTS Core frame".into()));
        }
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
