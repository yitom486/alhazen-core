//! AC-3 and E-AC-3 via oxideav-ac3. Preserve the decoded WAVE channel order
//! and leave downmixing to the player's mixer.

use std::time::Duration;

use oxideav_core::{CodecId, CodecParameters, Decoder, Frame, SampleFormat, TimeBase};

use super::audio::{AudioBuffer, AudioDecoder};
use super::delay::DelayTrim;
use crate::demux::{Codec, Packet, StreamInfo};
use crate::{Error, Result};

pub struct Ac3AudioDecoder {
    inner: Box<dyn Decoder>,
    rate: u32,
    trim: DelayTrim,
}

fn decode_error(err: oxideav_core::Error) -> Error {
    Error::Decode(format!("AC-3: {err}"))
}

impl Ac3AudioDecoder {
    pub fn new(stream: &StreamInfo) -> Result<Self> {
        let codec = match stream.codec {
            Codec::Ac3 => "ac3",
            Codec::Eac3 => "eac3",
            _ => return Err(Error::Unsupported("expected AC-3 or E-AC-3")),
        };
        if stream.sample_rate == 0 {
            return Err(Error::Unsupported("missing AC-3 sample rate"));
        }
        let mut params = CodecParameters::audio(CodecId::new(codec));
        params.sample_rate = Some(stream.sample_rate);
        params.sample_format = Some(SampleFormat::F32);
        let inner = oxideav_ac3::decoder::make_decoder(&params).map_err(decode_error)?;
        Ok(Self {
            inner,
            rate: stream.sample_rate,
            trim: DelayTrim::new(stream.codec_delay).with_end(stream.end_trim),
        })
    }
}

impl AudioDecoder for Ac3AudioDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        // The decoder can hold a presentation period for look-ahead, or
        // return multiple periods from one packet. Carry the PTS through it.
        let mut input =
            oxideav_core::Packet::new(0, TimeBase::new(1, 1_000_000_000), packet.data.clone());
        input.pts = Some(
            i64::try_from(packet.pts.as_nanos())
                .map_err(|_| Error::Decode("AC-3 timestamp overflow".into()))?,
        );
        self.inner.send_packet(&input).map_err(decode_error)
    }

    fn receive_samples(&mut self) -> Result<Option<AudioBuffer>> {
        loop {
            let frame = match self.inner.receive_frame() {
                Ok(Frame::Audio(frame)) => frame,
                Ok(_) => return Err(Error::Decode("expected an AC-3 audio frame".into())),
                Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => return Ok(None),
                Err(e) => return Err(decode_error(e)),
            };
            // AudioFrame reports the number of samples per channel. Container
            // channel counts can be wrong (notably for MP4 sample entries).
            let [data] = frame.data.as_slice() else {
                return Err(Error::Decode("expected interleaved AC-3 samples".into()));
            };
            let (words, tail) = data.as_chunks::<4>();
            let frames = frame.samples as usize;
            if !tail.is_empty() || frames == 0 || !words.len().is_multiple_of(frames) {
                return Err(Error::Decode("malformed AC-3 samples".into()));
            }
            let channels = words.len() / frames;
            if !(1..=8).contains(&channels) {
                return Err(Error::Unsupported("AC-3 channel layout"));
            }
            let pts = Duration::from_nanos(frame.pts.unwrap_or(0).max(0) as u64);
            let samples = words.iter().map(|b| f32::from_le_bytes(*b)).collect();
            self.trim.on_packet(pts);
            if let Some(buffer) = self.trim.apply(samples, channels as u16, self.rate, pts) {
                return Ok(Some(buffer));
            }
        }
    }

    fn flush(&mut self) {
        // In oxideav, reset discards the overlap and look-ahead, whereas
        // flush releases buffered frames and marks end of input.
        let _ = self.inner.reset();
        self.trim.reset();
    }

    fn send_eof(&mut self) {
        let _ = self.inner.flush();
    }
}
