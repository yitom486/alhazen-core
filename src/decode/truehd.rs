//! Experimental Matroska A_TRUEHD decoder. One FBA access unit per packet.
//! Presentation 0 is the mono/stereo mix. Never expose object channels to the mixer.
use super::audio::{AudioBuffer, AudioDecoder};
use super::delay::DelayTrim;
use crate::demux::{Codec, Packet, StreamInfo};
use crate::{Error, Result};
use ::truehd::process::stream::{StreamDecoder, StreamDecoderConfig};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};

pub struct TrueHdAudioDecoder {
    // The decoder is ~90 KiB. Avoid multiple by-value Result and registry
    // moves on Windows threads with a 1 MiB stack in unoptimized builds.
    decoder: Box<StreamDecoder>,
    synced: bool,
    skipped: usize,
    trim: DelayTrim,
    ready: VecDeque<AudioBuffer>,
}

impl TrueHdAudioDecoder {
    pub fn new(stream: &StreamInfo) -> Result<Self> {
        if stream.codec != Codec::TrueHd {
            return Err(Error::Unsupported("expected TrueHD"));
        }
        let config = StreamDecoderConfig::for_presentation(0)
            .map_err(|e| Error::Decode(format!("TrueHD presentation: {e}")))?;
        Ok(Self {
            decoder: Box::new(StreamDecoder::new(config)),
            synced: false,
            skipped: 0,
            trim: DelayTrim::new(stream.codec_delay).with_end(stream.end_trim),
            ready: VecDeque::new(),
        })
    }

    fn decode(&mut self, packet: &Packet) -> Result<()> {
        let data = &packet.data;
        let [hi, lo, _, _, a, b, c, d, ..] = data[..] else {
            return Err(Error::Decode("short TrueHD access unit".into()));
        };
        let words = u16::from_be_bytes([hi, lo]) & 0x0fff;
        if data.len() != usize::from(words) * 2 {
            return Err(Error::Decode("invalid TrueHD access unit length".into()));
        }
        match [a, b, c, d] {
            [0xf8, 0x72, 0x6f, 0xba] => {}
            [0xf8, 0x72, 0x6f, 0xbb] => return Err(Error::Unsupported("MLP")),
            _ if !self.synced => {
                // A seek can land between major syncs. Bound this wait so a
                // permanently invalid stream reaches normal error recovery.
                if self.skipped >= 128 {
                    return Err(Error::Decode("missing TrueHD major sync".into()));
                }
                self.skipped += 1;
                return Ok(());
            }
            _ => {}
        }
        let frames = catch_unwind(AssertUnwindSafe(|| self.decoder.push_bytes(data)))
            .map_err(|_| Error::Decode("TrueHD decoder panicked".into()))?
            .map_err(|e| Error::Decode(format!("TrueHD access unit: {e}")))?;
        let [frame] = frames.as_slice() else {
            return Err(Error::Decode("expected one TrueHD frame".into()));
        };
        let audio = frame
            .presentations
            .get(0)
            .ok_or(Error::Unsupported("missing TrueHD stereo presentation"))?
            .decoded;
        let channels = audio.channel_count;
        if !(1..=2).contains(&channels)
            || audio.sampling_frequency == 0
            || audio.sample_length == 0
            || audio.sample_length > audio.pcm_data.len()
        {
            return Err(Error::Decode("invalid TrueHD PCM format".into()));
        }
        self.synced = true;
        self.skipped = 0;
        let pcm = audio.pcm_data[..audio.sample_length]
            .iter()
            .flat_map(|row| row[..channels].iter().map(|&s| s as f32 / 8_388_608.0))
            .collect();
        self.trim.on_packet(packet.pts);
        self.ready.extend(self.trim.apply(
            pcm,
            channels as u16,
            audio.sampling_frequency,
            packet.pts,
        ));
        Ok(())
    }
}

impl AudioDecoder for TrueHdAudioDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let result = self.decode(packet);
        if result.is_err() {
            self.decoder.reset();
            self.synced = false;
        }
        result
    }

    fn receive_samples(&mut self) -> Result<Option<AudioBuffer>> {
        Ok(self.ready.pop_front())
    }

    fn flush(&mut self) {
        self.decoder.reset();
        self.synced = false;
        self.skipped = 0;
        self.ready.clear();
        self.trim.reset();
    }
}
