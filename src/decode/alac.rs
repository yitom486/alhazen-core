//! Apple Lossless packets. The container is parsed by Alhazen, never by alac's optional MP4 reader.
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::audio::{AudioBuffer, AudioDecoder};
use super::delay::DelayTrim;
use crate::demux::{Codec, Packet, StreamInfo};
use crate::{Error, Result};

pub struct AlacAudioDecoder {
    decoder: alac::Decoder,
    scratch: Vec<i32>,
    order: &'static [usize],
    trim: DelayTrim,
    ready: VecDeque<AudioBuffer>,
}

// The 24-byte ALACSpecificConfig may be wrapped in historical frma/alac atoms.
fn config(mut bytes: &[u8]) -> Option<&[u8]> {
    for atom in [b"frma", b"alac"] {
        if bytes.get(4..8)? == atom {
            bytes = bytes.get(12..)?;
        }
    }
    (bytes.len() >= 24).then_some(bytes)
}

// Apple ALACMagicCookieDescription, Channel Layout Tags. Use Apple's conventional
// order when the muxer omits chan. The mixer cannot describe 4.0 (Cs) or 7.1-wide.
fn wave_order(channels: u8, layout: &[u8]) -> Result<&'static [usize]> {
    let (id, order): (u32, &[usize]) = match channels {
        1 => (100, &[0]),
        2 => (101, &[0, 1]),
        3 => (113, &[1, 2, 0]),
        5 => (120, &[1, 2, 0, 3, 4]),
        6 => (124, &[1, 2, 0, 5, 3, 4]),
        7 => (142, &[1, 2, 0, 6, 5, 3, 4]),
        _ => return Err(Error::Unsupported("ALAC channel layout")),
    };
    if !layout.is_empty() {
        let tag = ((id << 16) | u32::from(channels)).to_be_bytes();
        if layout.len() < 24 || &layout[4..8] != b"chan" || layout[12..16] != tag {
            return Err(Error::Unsupported("ALAC channel tag"));
        }
    }
    Ok(order)
}

impl AlacAudioDecoder {
    pub fn new(stream: &StreamInfo) -> Result<Self> {
        if stream.codec != Codec::Alac {
            return Err(Error::Unsupported("expected ALAC"));
        }
        let data = stream
            .extradata
            .as_deref()
            .and_then(config)
            .ok_or_else(|| Error::Decode("missing ALAC configuration".into()))?;
        let info =
            alac::StreamInfo::from_cookie(&data[..24]).map_err(|e| Error::Decode(e.to_string()))?;
        // Validate before alac multiplies the frame length by the channel
        // count or allocates its two internal prediction buffers.
        if data[4] != 0
            || !matches!(info.bit_depth(), 16 | 20 | 24 | 32)
            || !(1..=65_536).contains(&info.max_frames_per_packet())
            || !(1..=768_000).contains(&info.sample_rate())
            || !(8..=16).contains(&data[8])
        {
            return Err(Error::Unsupported("ALAC configuration"));
        }
        let order = wave_order(info.channels(), &data[24..])?;
        Ok(Self {
            scratch: vec![0; info.max_samples_per_packet() as usize],
            decoder: alac::Decoder::new(info),
            order,
            trim: DelayTrim::new(stream.codec_delay).with_end(stream.end_trim),
            ready: VecDeque::new(),
        })
    }
}

impl AudioDecoder for AlacAudioDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        // alac 0.5 asserts on some invalid predictor fields. Keep that failure
        // local to this packet. ALAC packets have no inter-packet predictors.
        let len = catch_unwind(AssertUnwindSafe(|| {
            self.decoder
                .decode_packet(&packet.data, &mut self.scratch)
                .map(|pcm| pcm.len())
        }))
        .map_err(|_| Error::Decode("invalid ALAC predictor".into()))?
        .map_err(|e| Error::Decode(format!("ALAC: {e}")))?;
        if len == 0 {
            return Err(Error::Decode("empty ALAC frame".into()));
        }
        let mut pcm = Vec::with_capacity(len);
        // The crate returns signed i32 left-aligned at every source bit depth.
        for frame in self.scratch[..len].chunks_exact(self.order.len()) {
            pcm.extend(
                self.order
                    .iter()
                    .map(|&i| frame[i] as f32 / 2_147_483_648.0),
            );
        }
        let rate = self.decoder.stream_info().sample_rate();
        self.trim.on_packet(packet.pts);
        self.ready.extend(
            self.trim
                .apply(pcm, self.order.len() as u16, rate, packet.pts),
        );
        Ok(())
    }

    fn receive_samples(&mut self) -> Result<Option<AudioBuffer>> {
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) {
        self.ready.clear();
        self.trim.reset();
    }
}
