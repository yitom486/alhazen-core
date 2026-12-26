//! One access unit per demuxed packet, with fresh parameter sets after a seek.
use crate::demux::{Codec, Packet, StreamInfo};
use crate::nal::{AnnexB, ParamSetFormat};
use crate::{Error, Result};

pub(super) const MAX_LUMA_SAMPLES: u64 = 8192 * 4320;

pub(super) struct AccessUnits {
    converter: Option<AnnexB>,
    prefix: Vec<u8>,
    data: Vec<u8>,
    first: bool,
}

fn start_code(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0, 0, 1]) || bytes.starts_with(&[0, 0, 0, 1])
}

impl AccessUnits {
    pub(super) fn new(stream: &StreamInfo) -> Result<Self> {
        let format = match stream.codec {
            Codec::H264 => ParamSetFormat::Avcc,
            Codec::Hevc => ParamSetFormat::Hvcc,
            _ => return Err(Error::Unsupported("H.26x codec")),
        };
        let setup = stream.extradata.as_deref().unwrap_or_default();
        let (converter, prefix) = if setup.is_empty() || start_code(setup) {
            (None, setup.to_vec())
        } else {
            let record = AnnexB::from_config(format, setup)
                .ok_or_else(|| Error::Decode(format!("invalid {format:?} configuration")))?;
            (Some(record), Vec::new())
        };
        Ok(Self {
            converter,
            prefix,
            data: Vec::new(),
            first: true,
        })
    }

    pub(super) fn reset(&mut self) {
        self.first = true;
        self.data.clear();
    }

    pub(super) fn annex_b(&mut self, packet: &Packet) -> Result<&[u8]> {
        self.data.clear();
        if packet.data.is_empty() {
            return Ok(&[]);
        }
        if let Some(converter) = &self.converter {
            converter.convert(&packet.data, self.first || packet.keyframe, &mut self.data)?;
        } else {
            if !start_code(&packet.data) {
                return Err(Error::Decode("expected Annex B access unit".into()));
            }
            if self.first || packet.keyframe {
                self.data.extend_from_slice(&self.prefix);
            }
            self.data.extend_from_slice(&packet.data);
        }
        self.first = false;
        Ok(&self.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::StreamKind;
    use std::time::Duration;

    fn packet(data: &[u8]) -> Packet {
        Packet {
            stream: 1,
            pts: Duration::ZERO,
            keyframe: false,
            data: data.to_vec(),
            generation: 0,
        }
    }

    #[test]
    fn first_packet_after_seek_restores_setup_even_without_keyframe_flag() {
        let mut stream = StreamInfo::new(1, StreamKind::Video, Codec::H264);
        stream.extradata = Some(vec![1, 0, 0, 0, 0xff, 0xe1, 0, 1, 0x67, 0]);
        let mut units = AccessUnits::new(&stream).unwrap();
        let slice = packet(&[0, 0, 0, 1, 0x65]);
        let with_header = [0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x65];
        assert!(units.annex_b(&packet(&[0, 0, 0, 8, 1])).is_err());
        assert_eq!(units.annex_b(&slice).unwrap(), with_header);
        assert_eq!(units.annex_b(&slice).unwrap(), &slice.data);
        units.reset();
        assert_eq!(units.annex_b(&slice).unwrap(), with_header);
    }

    #[test]
    fn reject_missing_or_corrupt_framing() {
        let mut stream = StreamInfo::new(1, StreamKind::Video, Codec::Hevc);
        let mut units = AccessUnits::new(&stream).unwrap();
        assert!(units.annex_b(&packet(&[2, 0, 1])).is_err());
        assert_eq!(
            units.annex_b(&packet(&[0, 0, 1, 64, 1])).unwrap(),
            [0, 0, 1, 64, 1]
        );
        stream.extradata = Some(vec![1, 2, 3]);
        assert!(AccessUnits::new(&stream).is_err());
    }
}
