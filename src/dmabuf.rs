//! Linux: decoded pictures handed over as DMA-BUF file descriptors (`FrameFormat::DmaBuf`), for
//! renderers that import them into EGL, Vulkan or Wayland without copying the picture.

use std::any::Any;
use std::fmt;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use crate::color::ColorInfo;

/// DRM fourcc codes (`drm_fourcc.h`) of the layouts decoders hand out.
pub mod fourcc {
    /// 8-bit 4:2:0: a luma plane, then one of interleaved Cb/Cr.
    pub const NV12: u32 = u32::from_le_bytes(*b"NV12");
    /// 10-bit 4:2:0 in 16-bit samples (value in the high 10 bits), planes laid out as NV12's.
    pub const P010: u32 = u32::from_le_bytes(*b"P010");
}

/// One memory object of a picture: a DMA-BUF file descriptor and how its memory is laid out.
pub struct DmaBufObject {
    fd: OwnedFd,
    /// Size of the object in bytes (0 if the driver didn't say).
    pub size: u32,
    /// DRM format modifier (tiling); `0` is linear.
    pub modifier: u64,
    /// The producer initialized padding as well as pixels. Otherwise only the
    /// active samples may be read, not arbitrary bytes between planes or rows.
    pub padding_initialized: bool,
}

impl DmaBufObject {
    /// The file descriptor, valid while the frame lives. Duplicate it for importers that
    /// take ownership. A duplicate alone does not prevent reuse of the picture's memory.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// One plane of a picture: where it sits in which object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaBufPlane {
    /// Index into [`DmaBufFrame::objects`].
    pub object: usize,
    pub offset: u32,
    /// Bytes per row.
    pub pitch: u32,
}

struct Inner {
    width: u32,
    height: u32,
    drm_format: u32,
    objects: Vec<DmaBufObject>,
    planes: Vec<DmaBufPlane>,
    color: ColorInfo,
    pts: Duration,
    /// Keeps the decoder from decoding into this picture's memory while the frame lives.
    _lease: Box<dyn Any + Send + Sync>,
}

/// A decoded picture as DMA-BUF file descriptors. Cheap to clone; the decoder doesn't reuse the
/// picture's memory until every clone is dropped, so hold only the few frames you draw.
/// For asynchronous rendering, retain a clone until the GPU finishes reading the picture.
///
/// The picture is the top-left `width` x `height` of its planes, which may be larger.
#[derive(Clone)]
pub struct DmaBufFrame {
    inner: Arc<Inner>,
    imported: Option<Arc<dyn Any + Send + Sync>>,
}

type Import = dyn Fn(&DmaBufFrame) -> Option<Arc<dyn Any + Send + Sync>> + Send + Sync;

/// Prepare a renderer resource while the decoder can still copy the same picture.
/// The callback runs on the decoder thread. Returning `None` requests conventional
/// output for this decoder. Do not block on the presentation thread.
#[derive(Clone)]
pub struct DmaBufImporter(Arc<Import>);

impl DmaBufImporter {
    pub fn new<T: Any + Send + Sync>(import: impl Fn(&DmaBufFrame) -> Option<T> + Send + Sync + 'static) -> Self {
        Self(Arc::new(move |frame| import(frame).map(|value| Arc::new(value) as _)))
    }

    /// Try to import a picture before releasing its source surface. On rejection
    /// a decoder should copy the surface into its fallback output format.
    pub fn prepare(&self, mut frame: DmaBufFrame) -> Option<DmaBufFrame> {
        // A clone taken inside the callback shares the lease but not the imported
        // resource. The resource can thus keep the frame alive without a cycle.
        frame.imported = Some((self.0)(&frame)?);
        Some(frame)
    }
}

impl DmaBufFrame {
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(crate) fn new(
        width: u32,
        height: u32,
        drm_format: u32,
        objects: Vec<(OwnedFd, u32, u64, bool)>,
        planes: Vec<DmaBufPlane>,
        color: ColorInfo,
        pts: Duration,
        lease: Box<dyn Any + Send + Sync>,
    ) -> DmaBufFrame {
        let objects = objects.into_iter().map(|(fd, size, modifier, padding_initialized)| DmaBufObject { fd, size, modifier, padding_initialized }).collect();
        DmaBufFrame { inner: Arc::new(Inner { width, height, drm_format, objects, planes, color, pts, _lease: lease }), imported: None }
    }

    /// The resource attached by the renderer's [`DmaBufImporter`], if any.
    pub fn imported<T: Any>(&self) -> Option<&T> {
        self.imported.as_ref()?.downcast_ref()
    }

    pub fn width(&self) -> u32 {
        self.inner.width
    }
    pub fn height(&self) -> u32 {
        self.inner.height
    }
    /// The DRM fourcc of the whole picture: [`fourcc::NV12`] or [`fourcc::P010`].
    pub fn drm_format(&self) -> u32 {
        self.inner.drm_format
    }
    pub fn objects(&self) -> &[DmaBufObject] {
        &self.inner.objects
    }
    /// Luma first, then chroma.
    pub fn planes(&self) -> &[DmaBufPlane] {
        &self.inner.planes
    }
    /// Matrix, range, primaries and transfer (HDR when PQ/HLG) of the samples.
    pub fn color(&self) -> &ColorInfo {
        &self.inner.color
    }
    pub fn pts(&self) -> Duration {
        self.inner.pts
    }
}

impl fmt::Debug for DmaBufFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let i = &self.inner;
        f.debug_struct("DmaBufFrame")
            .field("width", &i.width)
            .field("height", &i.height)
            .field("drm_format", &String::from_utf8_lossy(&i.drm_format.to_le_bytes()))
            .field("modifiers", &i.objects.iter().map(|o| o.modifier).collect::<Vec<_>>())
            .field("planes", &i.planes)
            .field("pts", &i.pts)
            .finish()
    }
}

#[cfg(all(test, any(target_env = "gnu", target_env = "musl")))]
mod udmabuf;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorMatrix;

    fn picture(lease: Arc<()>) -> DmaBufFrame {
        let color = ColorInfo::sdr(ColorMatrix::Bt709, false);
        DmaBufFrame::new(48, 32, fourcc::NV12, vec![], vec![], color, Duration::ZERO, Box::new(lease))
    }

    #[test]
    fn import_can_retain_the_source_without_a_cycle() {
        let lease = Arc::new(());
        let importer = DmaBufImporter::new(|frame| Some(frame.clone()));
        let imported = importer.prepare(picture(lease.clone())).unwrap();
        let in_flight = imported.imported::<DmaBufFrame>().unwrap().clone();
        assert!(in_flight.imported::<DmaBufFrame>().is_none());
        drop(imported);
        assert_eq!(Arc::strong_count(&lease), 2);
        drop(in_flight);
        assert_eq!(Arc::strong_count(&lease), 1);
    }

    #[test]
    fn rejection_releases_the_picture_for_fallback() {
        let lease = Arc::new(());
        let importer = DmaBufImporter::new(|_| None::<()>);
        assert!(importer.prepare(picture(lease.clone())).is_none());
        assert_eq!(Arc::strong_count(&lease), 1);
    }
}
