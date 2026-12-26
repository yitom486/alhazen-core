//! NVDEC pictures as DMA-BUF (`OutputPrefs::dmabuf`). NVDEC's own surfaces can't be exported,
//! so each picture is copied on the GPU into CUDA memory that was exported once, as linear
//! NV12/P010. The CPU never touches the picture.

use std::ffi::c_void;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use super::device::{Device, check};
use super::size::row_bytes;
use super::sys::*;
use crate::color::ColorInfo;
use crate::dmabuf::{DmaBufFrame, DmaBufPlane, fourcc};
use crate::{Error, Result};

/// Buffers at most: the frame queue (4) and the renderer (2) hold pictures, plus room to decode.
const MAX_BUFFERS: usize = 10;
/// Rows start at this alignment, as GPUs importing linear memory expect.
const PITCH_ALIGN: usize = 256;
/// Exported ranges must be page aligned; CUDA's large allocations are 2 MiB aligned.
const SIZE_ALIGN: usize = 2 << 20;

/// Bytes per row, luma rows (even), bit depth above 8.
type Layout = (usize, usize, bool);

struct Allocation {
    dev: &'static Device,
    ptr: CUdeviceptr,
    len: usize,
}

impl Drop for Allocation {
    fn drop(&mut self) {
        // The last frame can outlive the decoder and be dropped on another thread.
        // The primary context lives for the process, but must be current here.
        let _current = match self.dev.push() {
            Ok(current) => current,
            Err(e) => {
                log::warn!("NVDEC: cannot free {} DMA-BUF bytes without a context: {e}", self.len);
                return;
            }
        };
        // SAFETY: this owns the allocation from cuMemAlloc, and the pool and every
        // exported frame have closed their fds before the last reference drops.
        let result = unsafe { (self.dev.api().cuMemFree)(self.ptr) };
        if let Err(e) = check(result, "free DMA-BUF picture") {
            log::warn!("NVDEC: failed to free {} DMA-BUF bytes: {e}", self.len);
        } else {
            log::trace!("NVDEC: freed {} DMA-BUF bytes", self.len);
        }
    }
}

struct Buffer {
    // Close the exported handle before freeing its backing memory.
    fd: OwnedFd,
    memory: Allocation,
}

#[derive(Default)]
pub(super) struct Exporter {
    buffers: Vec<(Layout, Arc<Buffer>)>,
}

/// Only the pool can issue a new reference. A frame's clones share its one
/// reference until the last clone drops. A busy pool is temporary, not an error.
fn acquire<T>(pool: &mut Vec<(Layout, Arc<T>)>, layout: Layout, allocate: impl FnOnce() -> Result<T>) -> Result<Option<Arc<T>>> {
    for (key, buffer) in pool.iter_mut() {
        if *key == layout && Arc::get_mut(buffer).is_some() {
            return Ok(Some(Arc::clone(buffer)));
        }
    }
    pool.retain(|(key, b)| *key == layout || Arc::strong_count(b) > 1);
    if pool.len() >= MAX_BUFFERS {
        return Ok(None);
    }
    let buffer = Arc::new(allocate()?);
    pool.push((layout, Arc::clone(&buffer)));
    Ok(Some(buffer))
}

impl Drop for Exporter {
    fn drop(&mut self) {
        if log::log_enabled!(log::Level::Debug) {
            let total: usize = self.buffers.iter().map(|(_, b)| b.memory.len).sum();
            let held: usize = self.buffers.iter().filter(|(_, b)| Arc::strong_count(b) > 1).map(|(_, b)| b.memory.len).sum();
            log::debug!("NVDEC: dropping DMA-BUF pool of {total} bytes, {held} bytes still held by frames");
        }
    }
}

impl Exporter {
    /// The mapped picture (`pitch`, NV12 or P016, chroma after the even luma rows) copied into a
    /// free exported buffer and handed out as a frame of `size`.
    #[allow(clippy::too_many_arguments)]
    pub fn export(
        &mut self,
        dev: &'static Device,
        src: CUdeviceptr,
        pitch: usize,
        size: (u32, u32),
        deep: bool,
        color: ColorInfo,
        pts: Duration,
    ) -> Result<Option<DmaBufFrame>> {
        let api = dev.api();
        let synchronize = api.cuStreamSynchronize.ok_or(Error::Unsupported("DMA-BUF copy synchronization"))?;
        let bps = if deep { 2 } else { 1 };
        let (w, h) = (size.0 as usize, size.1 as usize);
        let luma_rows = (h + 1) & !1;
        let (y_row, uv_row) = row_bytes(w, bps);
        if pitch < uv_row {
            return Err(Error::Decode("NVDEC: source pitch too small for chroma".into()));
        }
        let layout = (uv_row.next_multiple_of(PITCH_ALIGN), luma_rows, deep);
        let Some(buffer) = acquire(&mut self.buffers, layout, || Buffer::allocate(dev, layout))? else {
            log::trace!("NVDEC: all {MAX_BUFFERS} DMA-BUF pictures held, copying this picture");
            return Ok(None);
        };
        let (out_pitch, rows, _) = layout;
        let copy = |from: CUdeviceptr, to: CUdeviceptr, width: usize, rows: usize| -> Result<()> {
            // SAFETY: a C struct of numbers; zero is a valid value for all of it.
            let mut m: CUDA_MEMCPY2D = unsafe { std::mem::zeroed() };
            m.srcMemoryType = CU_MEMORYTYPE_DEVICE;
            m.srcDevice = from;
            m.srcPitch = pitch;
            m.dstMemoryType = CU_MEMORYTYPE_DEVICE;
            m.dstDevice = to;
            m.dstPitch = out_pitch;
            m.WidthInBytes = width;
            m.Height = rows;
            // SAFETY: the source is the mapped picture (pitch × rows); the destination our buffer,
            // sized for `rows` rows of `out_pitch` at that offset.
            check(unsafe { (api.cuMemcpy2D)(&m) }, "copy picture for DMA-BUF")
        };
        copy(src, buffer.memory.ptr, y_row, h)?;
        let chroma = out_pitch * rows;
        let copied = copy(src + (pitch * luma_rows) as CUdeviceptr, buffer.memory.ptr + chroma as CUdeviceptr, uv_row, h.div_ceil(2));
        // Device-to-device copies may still be in flight. Finish the default stream
        // before unmapping the source or handing the fd to a non-CUDA consumer.
        // SAFETY: context current; null selects the stream used by cuMemcpy2D_v2.
        let ready = unsafe { synchronize(std::ptr::null_mut()) };
        copied?;
        check(ready, "finish DMA-BUF copies")?;
        let fd = buffer.fd.try_clone().map_err(|e| Error::Decode(format!("NVDEC: duplicating a DMA-BUF fd: {e}")))?;
        let planes = vec![DmaBufPlane { object: 0, offset: 0, pitch: out_pitch as u32 }, DmaBufPlane { object: 0, offset: chroma as u32, pitch: out_pitch as u32 }];
        let format = if deep { fourcc::P010 } else { fourcc::NV12 };
        let objects = vec![(fd, buffer.memory.len as u32, 0, true)];
        Ok(Some(DmaBufFrame::new(size.0, size.1, format, objects, planes, color, pts, Box::new(buffer))))
    }
}

impl Buffer {
    fn allocate(dev: &'static Device, layout: Layout) -> Result<Self> {
        let api = dev.api();
        let export = api.cuMemGetHandleForAddressRange.ok_or(Error::Unsupported("DMA-BUF export (CUDA older than 11.7)"))?;
        let clear = api.cuMemsetD8.ok_or(Error::Unsupported("DMA-BUF initialization"))?;
        let (out_pitch, rows, _) = layout;
        let len = (out_pitch * (rows + rows / 2)).next_multiple_of(SIZE_ALIGN);
        let mut ptr = 0;
        // SAFETY: out-pointer valid; context current (the caller's).
        check(unsafe { (api.cuMemAlloc)(&mut ptr, len) }, "allocate a DMA-BUF picture")?;
        let memory = Allocation { dev, ptr, len };
        log::trace!("NVDEC: allocated {len} DMA-BUF bytes");
        // SAFETY: clear the whole new allocation once, including pitch and page
        // padding. Both plane copies follow this operation on the default stream.
        check(unsafe { clear(ptr, 0, len) }, "initialize DMA-BUF picture")?;
        let mut fd: std::ffi::c_int = -1;
        // SAFETY: the whole allocation, 2 MiB aligned, exported as a new file descriptor.
        check(unsafe { export((&raw mut fd).cast::<c_void>(), ptr, len, CU_MEM_RANGE_HANDLE_TYPE_DMA_BUF_FD, 0) }, "export as DMA-BUF")?;
        if fd < 0 {
            return Err(Error::Decode("NVDEC: no DMA-BUF fd".into()));
        }
        // SAFETY: a new fd the driver opened for us.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Buffer { fd, memory })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorMatrix;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NV12: Layout = (256, 32, false);

    struct Counted(Arc<AtomicUsize>);

    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn last_frame_can_outlive_the_pool_on_another_thread() {
        let frees = Arc::new(AtomicUsize::new(0));
        let mut pool = Vec::new();
        let lease = acquire(&mut pool, NV12, || Ok(Counted(frees.clone()))).unwrap().unwrap();
        let color = ColorInfo::sdr(ColorMatrix::Bt709, false);
        let frame = DmaBufFrame::new(48, 32, fourcc::NV12, vec![], vec![], color, Duration::ZERO, Box::new(lease));
        let last = frame.clone();
        drop(pool);
        drop(frame);
        assert_eq!(frees.load(Ordering::Relaxed), 0);
        std::thread::spawn(move || drop(last)).join().unwrap();
        assert_eq!(frees.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn full_pool_recovers_without_allocating_or_reusing_a_held_picture() {
        let mut pool = Vec::new();
        let mut held = Vec::new();
        for i in 0..MAX_BUFFERS {
            let picture = acquire(&mut pool, NV12, || Ok(i)).unwrap().unwrap();
            assert_eq!(*picture, i);
            held.push(picture);
        }
        let last = held.pop().unwrap();
        let clone = last.clone();
        drop(last);
        assert!(acquire(&mut pool, NV12, || panic!("pool full")).unwrap().is_none());
        drop(clone);
        let reused = acquire(&mut pool, NV12, || panic!("expected reuse")).unwrap().unwrap();
        assert_eq!(*reused, MAX_BUFFERS - 1);
    }

    #[test]
    fn layout_changes_only_evict_idle_pictures() {
        let mut pool = Vec::new();
        let first = acquire(&mut pool, NV12, || Ok(1)).unwrap().unwrap();
        drop(acquire(&mut pool, NV12, || Ok(2)).unwrap());
        let deep = (256, 32, true);
        let second = acquire(&mut pool, deep, || Ok(3)).unwrap().unwrap();
        assert_eq!(pool.len(), 2);
        assert_eq!((*first, *second), (1, 3));
        drop(first);
        let resized = acquire(&mut pool, (512, 64, true), || Ok(4)).unwrap().unwrap();
        assert_eq!(pool.len(), 2);
        assert_eq!((*second, *resized), (3, 4));
    }

    #[test]
    fn allocation_error_is_not_pool_pressure() {
        let mut pool = Vec::new();
        let result = acquire::<()>(&mut pool, NV12, || Err(Error::Unsupported("export")));
        assert!(matches!(result, Err(Error::Unsupported("export"))));
        assert!(pool.is_empty());
    }
}
