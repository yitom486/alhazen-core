//! Native H.264 decoding. Carry the packet PTS through picture assembly and B-frame reordering.

use std::collections::VecDeque;
use std::time::Duration;

use rust_h264::decoder::{ChromaFormat, Frame, OrderedDecoder};
use rust_h264::error::DecodeError;
use rust_h264::nal::{NalUnitType, SpsInfo, parse_annex_b, parse_sps_info};

use super::h26x::{AccessUnits, MAX_LUMA_SAMPLES};
use super::{
    ColorInfo, ColorMatrix, DecodedFrame, PixelLayout, VideoDecoder, YuvFrame, YuvPlanes,
    chroma_size,
};
use crate::demux::{Packet, StreamInfo};
use crate::{Error, Result};

// Largest decoded picture buffer allowed by Annex A, in 16x16 macroblocks.
const MAX_DPB_SAMPLES: u64 = 696_320 * 16 * 16;
const MAX_DPB_FRAMES: usize = 16;

#[derive(Clone, Copy)]
struct Picture {
    pts: Duration,
    color: ColorInfo,
}

pub(crate) struct H264Decoder {
    units: AccessUnits,
    decoder: Option<OrderedDecoder<Picture>>,
    ready: VecDeque<(Frame, Picture)>,
    ten_bit: bool,
    discard_before: Duration,
    matrix: Option<ColorMatrix>,
    full_range: Option<bool>,
    color: ColorInfo,
}

impl H264Decoder {
    pub(crate) fn new(stream: &StreamInfo, ten_bit: bool) -> Result<Self> {
        Ok(Self {
            units: AccessUnits::new(stream)?,
            decoder: None,
            ready: VecDeque::new(),
            ten_bit,
            discard_before: Duration::ZERO,
            matrix: stream.color_matrix.and_then(ColorMatrix::from_h273),
            full_range: stream.full_range,
            color: ColorInfo::sdr(ColorMatrix::guess_for_height(stream.height), false),
        })
    }
}

fn decode_error(error: DecodeError) -> Error {
    match error {
        DecodeError::Unsupported(reason) => Error::Unsupported(reason),
        _ => Error::Decode(format!("H.264: {error}")),
    }
}

// Inspect every in-band SPS before the first slice can allocate a coded picture. A tiny
// visible crop or container size must not hide an oversized reference buffer.
fn reorder_depth(sps: &SpsInfo) -> Result<usize> {
    let area = u64::from(sps.coded_width) * u64::from(sps.coded_height);
    if sps.width == 0 || sps.height == 0 || area == 0 || area > MAX_LUMA_SAMPLES {
        return Err(Error::Unsupported("H.264 coded picture dimensions"));
    }
    let capacity = (MAX_DPB_SAMPLES / area).min(MAX_DPB_FRAMES as u64) as u32;
    let reorder = sps
        .max_reorder_frames
        .unwrap_or(if sps.profile == 66 { 0 } else { capacity });
    if reorder > capacity || sps.reference_frames > capacity {
        return Err(Error::Unsupported("H.264 decoded picture buffer size"));
    }
    Ok(reorder as usize)
}

impl VideoDecoder for H264Decoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let nals = parse_annex_b(self.units.annex_b(packet)?);
        if nals.is_empty() {
            return Err(Error::Decode("H.264: no NAL units".into()));
        }
        for nal in nals {
            if nal.nal_unit_type == NalUnitType::Sps {
                let sps = parse_sps_info(&nal).map_err(decode_error)?;
                let depth = reorder_depth(&sps)?;
                self.decoder
                    .get_or_insert_with(|| OrderedDecoder::with_max_depth(depth));
                let matrix = self
                    .matrix
                    .or_else(|| ColorMatrix::from_h273(sps.matrix))
                    .unwrap_or_else(|| ColorMatrix::guess_for_height(sps.height));
                self.color = ColorInfo::sdr(matrix, self.full_range.unwrap_or(sps.full_range));
            }
            let Some(decoder) = &mut self.decoder else {
                // Access unit delimiters and SEI can precede the first parameter sets.
                if matches!(
                    nal.nal_unit_type,
                    NalUnitType::Slice | NalUnitType::SliceIdr | NalUnitType::Pps
                ) {
                    return Err(Error::Decode("H.264: missing SPS".into()));
                }
                continue;
            };
            let picture = Picture {
                pts: packet.pts,
                color: self.color,
            };
            let frames = decoder
                .decode_nal_with_meta(&nal, picture)
                .map_err(decode_error)?;
            // An IDR may release the entire reorder buffer plus the preceding picture.
            if self.ready.len() + frames.len() > MAX_DPB_FRAMES + 1 {
                return Err(Error::Decode("H.264: undrained picture queue".into()));
            }
            self.ready.extend(frames);
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        while let Some((frame, picture)) = self.ready.pop_front() {
            if picture.pts >= self.discard_before {
                self.discard_before = Duration::ZERO;
                return convert(frame, picture, self.ten_bit).map(|yuv| Some(yuv.into()));
            }
        }
        Ok(None)
    }

    fn send_eof(&mut self) {
        if let Some(mut decoder) = self.decoder.take() {
            self.ready.extend(decoder.flush_with_meta());
        }
    }

    fn discard_output_before(&mut self, pts: Duration) {
        self.discard_before = pts;
    }

    fn flush(&mut self) {
        self.discard_before = Duration::ZERO;
        self.decoder = None;
        self.ready.clear();
        self.units.reset();
    }
}

fn convert(frame: Frame, picture: Picture, ten_bit: bool) -> Result<YuvFrame> {
    let layout = match frame.chroma_format {
        ChromaFormat::Yuv420 => PixelLayout::I420,
        ChromaFormat::Yuv422 => PixelLayout::I422,
    };
    let (width, height) = (frame.width, frame.height);
    let (cw, ch) = chroma_size(layout, width, height);
    let bytes = frame.bytes_per_sample();
    let size = |w: u32, h: u32| (w as usize).checked_mul(h as usize)?.checked_mul(bytes);
    if size(width, height) != Some(frame.y.len())
        || size(cw, ch) != Some(frame.u.len())
        || frame.u.len() != frame.v.len()
    {
        return Err(Error::Decode("H.264: invalid plane dimensions".into()));
    }
    let planes = [frame.y, frame.u, frame.v];
    let (planes, bit_depth) = match frame.bit_depth {
        8 => (YuvPlanes::U8(planes), 8),
        10 if ten_bit => (
            YuvPlanes::U16(planes.map(|plane| samples(&plane).collect())),
            10,
        ),
        10 => (
            YuvPlanes::U8(planes.map(|plane| samples(&plane).map(|s| (s >> 2) as u8).collect())),
            8,
        ),
        _ => return Err(Error::Unsupported("H.264 bit depth")),
    };
    Ok(YuvFrame {
        width,
        height,
        layout,
        planes,
        bit_depth,
        strides: [width as usize, cw as usize, cw as usize],
        color: picture.color,
        pts: picture.pts,
    })
}

fn samples(plane: &[u8]) -> impl Iterator<Item = u16> {
    plane
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PTS: Duration = Duration::from_millis(37);

    fn picture() -> Picture {
        Picture {
            pts: PTS,
            color: ColorInfo::sdr(ColorMatrix::Bt709, true),
        }
    }

    fn high_422() -> Frame {
        Frame {
            width: 2,
            height: 2,
            y: vec![0, 0, 255, 0, 0, 1, 255, 3],
            u: vec![0, 2, 4, 2],
            v: vec![252, 1, 8, 2],
            pic_order_cnt: 4,
            bit_depth: 10,
            chroma_format: ChromaFormat::Yuv422,
        }
    }

    #[test]
    fn high_422_preserves_pts_and_little_endian_samples_or_narrows_once() {
        let wide = convert(high_422(), picture(), true).unwrap();
        assert_eq!(wide.pts, PTS);
        assert_eq!(wide.color, picture().color);
        assert_eq!(wide.layout, PixelLayout::I422);
        assert_eq!(wide.strides, [2, 1, 1]);
        assert_eq!(wide.bit_depth, 10);
        assert_eq!(
            wide.u16_planes().unwrap(),
            &[vec![0, 255, 256, 1023], vec![512, 516], vec![508, 520]]
        );
        let narrow = convert(high_422(), picture(), false).unwrap();
        assert_eq!(narrow.bit_depth, 8);
        assert_eq!(
            narrow.u8_planes().unwrap(),
            &[vec![0, 63, 64, 255], vec![128, 129], vec![127, 130]]
        );
    }

    #[test]
    fn invalid_chroma_length_cannot_reach_renderer() {
        let mut frame = high_422();
        frame.v.pop();
        assert!(convert(frame, picture(), true).is_err());
    }

    #[test]
    fn sps_limits_use_coded_size_before_cropping_and_reference_allocations() {
        // Baseline, one 16x16 macroblock and a single reference, no VUI.
        let nals = parse_annex_b(&[0, 0, 1, 0x67, 66, 0, 30, 0xf4, 0xf2]);
        let mut sps = parse_sps_info(&nals[0]).unwrap();
        assert_eq!(reorder_depth(&sps).unwrap(), 0);
        sps.coded_width = 8192;
        sps.coded_height = 4320;
        sps.max_reorder_frames = Some(2);
        assert_eq!(reorder_depth(&sps).unwrap(), 2);
        sps.reference_frames = 16;
        assert!(reorder_depth(&sps).is_err());
        sps.reference_frames = 1;
        sps.coded_height += 16;
        assert!(reorder_depth(&sps).is_err());
    }

    #[test]
    fn eight_bit_planes_pass_through_even_when_ten_bit_is_accepted() {
        let frame = Frame {
            width: 2,
            height: 2,
            y: vec![12, 13, 14, 15],
            u: vec![67],
            v: vec![72],
            pic_order_cnt: 2,
            chroma_format: ChromaFormat::Yuv420,
            bit_depth: 8,
        };
        let y = frame.y.as_ptr();
        let converted = convert(frame, picture(), true).unwrap();
        assert_eq!(converted.layout, PixelLayout::I420);
        assert_eq!(converted.bit_depth, 8);
        assert_eq!(converted.u8_planes().unwrap()[0].as_ptr(), y);
    }
}
