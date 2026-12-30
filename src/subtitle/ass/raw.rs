//! Optional retention of the original Matroska renderer input.

use crate::demux::TimedPacket;

/// Budget for the additional raw data, independent of the text timeline.
/// Counts CodecPrivate and block payloads. The packet count also bounds the
/// overhead of empty or tiny samples. The defaults are 8 MiB and 50,000 packets.
#[derive(Clone, Copy, Debug)]
pub struct RawLimits {
    pub max_bytes: usize,
    pub max_packets: usize,
}

impl Default for RawLimits {
    fn default() -> Self {
        Self {
            max_bytes: 8 << 20,
            max_packets: 50_000,
        }
    }
}

/// Original input for an external ASS/SSA renderer. No text filtering, decoding
/// or timestamp inference. Packets stay in demux order, including drawings,
/// clears, duplicate ReadOrder values and samples without a known end.
#[derive(Debug)]
pub struct RawTrack {
    /// Missing and explicitly empty CodecPrivate are distinct.
    pub codec_private: Option<Vec<u8>>,
    pub packets: Vec<TimedPacket>,
}

/// The ordinary styled timeline plus an all-or-nothing raw copy.
pub struct Extraction {
    pub track: super::Track,
    /// None if either budget was exceeded, never a prefix of the input.
    pub raw: Option<RawTrack>,
}

pub(super) struct Capture {
    remaining: RawLimits,
    pub raw: Option<RawTrack>,
}

impl Capture {
    pub fn new(header: Option<&[u8]>, mut remaining: RawLimits) -> Self {
        let raw = remaining
            .max_bytes
            .checked_sub(header.map_or(0, <[u8]>::len))
            .map(|left| {
                remaining.max_bytes = left;
                RawTrack {
                    codec_private: header.map(<[u8]>::to_vec),
                    packets: Vec::new(),
                }
            });
        Self { remaining, raw }
    }

    pub fn push(&mut self, sample: TimedPacket) {
        let Some(raw) = &mut self.raw else { return };
        let size = sample.packet.data.len();
        if size > self.remaining.max_bytes || self.remaining.max_packets == 0 {
            self.raw = None;
            return;
        }
        self.remaining.max_bytes -= size;
        self.remaining.max_packets -= 1;
        raw.packets.push(sample);
    }
}
