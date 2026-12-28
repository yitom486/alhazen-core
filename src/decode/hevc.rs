//! HEVC software fallback. Keep the container PTS attached through DPB reordering.
use super::h26x::{AccessUnits, MAX_LUMA_SAMPLES};
use super::planar::{pack_8bit, pack_16bit};
use super::{ColorInfo, DecodedFrame, PixelLayout, VideoDecoder, YuvFrame, YuvPlanes};
use crate::demux::{Packet, StreamInfo};
use crate::{Error, Result};
use rusty_h265::{Decoder, Frame, Plane};
use std::time::Duration;

pub(crate) struct HevcDecoder {
    decoder: Decoder,
    units: AccessUnits,
    color: ColorInfo,
    ten_bit: bool,
    discard_before: Duration,
}

fn fresh_decoder() -> Decoder {
    let mut decoder = Decoder::new();
    decoder.max_luma_samples = MAX_LUMA_SAMPLES;
    decoder
}

impl HevcDecoder {
    pub(crate) fn new(stream: &StreamInfo, ten_bit: bool) -> Result<Self> {
        let vui = stream
            .extradata
            .as_deref()
            .and_then(|data| crate::nal::vui_color(&stream.codec, data));
        Ok(Self {
            decoder: fresh_decoder(),
            units: AccessUnits::new(stream)?,
            color: ColorInfo::resolve(stream, vui, stream.height),
            ten_bit,
            discard_before: Duration::ZERO,
        })
    }
}

fn decode_error(error: rusty_h265::Error) -> Error {
    Error::Decode(format!("HEVC: {error}"))
}

impl VideoDecoder for HevcDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        let pts = i64::try_from(packet.pts.as_nanos())
            .map_err(|_| Error::Decode("HEVC timestamp out of range".into()))?;
        let bytes = self.units.annex_b(packet)?;
        if !bytes.is_empty() {
            self.decoder
                .push_annexb(bytes, Some(pts))
                .map_err(decode_error)?;
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<DecodedFrame>> {
        loop {
            let frame = match self.decoder.next_frame() {
                Ok(frame) => frame,
                Err(rusty_h265::Error::Again | rusty_h265::Error::Eof) => return Ok(None),
                Err(error) => return Err(decode_error(error)),
            };
            if frame.pts.is_some_and(|pts| pts >= 0 && (pts as u128) < self.discard_before.as_nanos()) {
                continue;
            }
            self.discard_before = Duration::ZERO;
            return convert(&frame, self.color, self.ten_bit).map(|yuv| Some(yuv.into()));
        }
    }

    fn send_eof(&mut self) {
        // The library's flush drains the last reordered pictures. A seek instead
        // discards the DPB and all queued pictures from the old generation.
        self.decoder.flush();
    }

    fn discard_output_before(&mut self, pts: Duration) {
        self.discard_before = pts;
    }

    fn flush(&mut self) {
        self.discard_before = Duration::ZERO;
        self.decoder = fresh_decoder();
        self.units.reset();
    }
}

struct Region<'a> {
    data: &'a [u16],
    stride: usize,
    width: usize,
    height: usize,
}

impl<'a> Region<'a> {
    fn crop(plane: &'a Plane, x: usize, y: usize, width: usize, height: usize) -> Result<Self> {
        if x > plane.width
            || width > plane.width - x
            || y > plane.height
            || height > plane.height - y
            || plane.stride < plane.width
            || plane.stride.checked_mul(plane.height) != Some(plane.data.len())
        {
            return Err(Error::Decode("invalid HEVC picture crop".into()));
        }
        Ok(Self {
            data: plane
                .data
                .get(y * plane.stride + x..)
                .ok_or_else(|| Error::Decode("invalid HEVC plane offset".into()))?,
            stride: plane.stride,
            width,
            height,
        })
    }
}

fn convert(frame: &Frame, color: ColorInfo, ten_bit: bool) -> Result<YuvFrame> {
    let pic = &frame.picture;
    let pts = frame
        .pts
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| Error::Decode("HEVC picture has no timestamp".into()))?;
    let depth = frame.bit_depth();
    if !(8..=12).contains(&depth) || (pic.chroma_format_idc != 0 && pic.bit_depth_chroma != depth) {
        return Err(Error::Unsupported("HEVC sample depth"));
    }
    let (left, top, width, height) = pic.crop;
    if width == 0 || height == 0 {
        return Err(Error::Decode("empty HEVC picture".into()));
    }
    let (layout, sub_x, sub_y) = match pic.chroma_format_idc {
        0 => (PixelLayout::I400, 1, 1),
        1 => (PixelLayout::I420, 2, 2),
        2 => (PixelLayout::I422, 2, 1),
        3 => (PixelLayout::I444, 1, 1),
        _ => return Err(Error::Unsupported("HEVC chroma format")),
    };
    let (cw, ch) = super::chroma_size(layout, width as u32, height as u32);
    let (cx, cy) = if cw == 0 {
        (0, 0)
    } else {
        (left / sub_x, top / sub_y)
    };
    let [y, u, v] = &pic.planes;
    let regions = [
        Region::crop(y, left, top, width, height)?,
        Region::crop(u, cx, cy, cw as usize, ch as usize)?,
        Region::crop(v, cx, cy, cw as usize, ch as usize)?,
    ];
    let wide = ten_bit && depth > 8;
    let planes = if wide {
        YuvPlanes::U16(regions.map(|p| pack_16bit(p.data, p.stride, p.width, p.height)))
    } else {
        YuvPlanes::U8(
            regions.map(|p| pack_8bit(p.data, p.stride, p.width, p.height, u32::from(depth))),
        )
    };
    Ok(YuvFrame {
        width: width as u32,
        height: height as u32,
        layout,
        planes,
        strides: [width, cw as usize, cw as usize],
        bit_depth: if wide { depth } else { 8 },
        color,
        pts: Duration::from_nanos(pts),
    })
}
