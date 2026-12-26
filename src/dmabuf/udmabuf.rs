//! Opt-in Linux kernel test, independent of a particular video or graphics driver.

use super::*;
use crate::color::ColorMatrix;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};

/// Linux UDMABUF_CREATE takes a page-aligned range in a shrink-sealed memfd.
fn share(data: &[u8]) -> io::Result<OwnedFd> {
    #[repr(C)]
    struct Range {
        backing: u32,
        flags: u32,
        start: u64,
        bytes: u64,
    }
    let dev = File::options().read(true).write(true).open("/dev/udmabuf")?;
    // SAFETY: valid name and flags. On success the file owns the new descriptor.
    let raw = unsafe { libc::memfd_create(c"alhazen-test".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut backing = unsafe { File::from_raw_fd(raw) };
    backing.write_all(data)?;
    // SAFETY: the backing file remains open until the kernel has pinned its pages.
    if unsafe { libc::fcntl(raw, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let range = Range { backing: raw as u32, flags: 1 /* CLOEXEC */, start: 0, bytes: data.len() as u64 };
    let create = libc::_IOW::<Range>(b'u' as u32, 0x42);
    // SAFETY: the input matches the ioctl ABI. Success returns a fresh DMA-BUF fd.
    let fd = unsafe { libc::ioctl(dev.as_raw_fd(), create, &range) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Read our own immutable buffer, bracketing CPU access with DMA_BUF_IOCTL_SYNC.
fn read_back(fd: BorrowedFd<'_>, out: &mut [u8]) -> io::Result<()> {
    let sync = |flags: u64| loop {
        // SAFETY: DMA_BUF_IOCTL_SYNC reads one u64 of access flags.
        if unsafe { libc::ioctl(fd.as_raw_fd(), libc::_IOW::<u64>(b'b' as u32, 0), &flags) } == 0 {
            break Ok(());
        }
        let err = io::Error::last_os_error();
        if !matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
            break Err(err);
        }
    };
    // SAFETY: a read-only mapping of exactly the range created in share().
    let ptr = unsafe { libc::mmap(std::ptr::null_mut(), out.len(), libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
    if ptr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    let result = sync(1 /* START | READ */).and_then(|()| {
        // SAFETY: no writer remains. The mapping stays valid through the copy.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), out.len()) });
        sync(5 /* END | READ */)
    });
    // SAFETY: no references to the mapped bytes survive the copy.
    if unsafe { libc::munmap(ptr, out.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    result
}

#[test]
#[ignore = "requires read/write access to /dev/udmabuf"]
fn submitted_picture_outlives_the_producer() -> io::Result<()> {
    // SAFETY: sysconf only queries the host page size.
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
    for (format, stride) in [(fourcc::NV12, 1), (fourcc::P010, 2)] {
        let pitch: usize = 64 * stride;
        let mut bytes = vec![0; (52 * pitch).next_multiple_of(page)];
        let planes = [4, 4 + 34 * pitch].map(|offset| DmaBufPlane { object: 0, offset: offset as u32, pitch: pitch as u32 });
        // Odd width: the last column needs both members of the 25th chroma pair.
        for (plane, rows, samples) in [(planes[0], 33, 49), (planes[1], 17, 50)] {
            for row in 0..rows {
                for x in 0..samples {
                    let at = plane.offset as usize + row * pitch + x * stride;
                    let value = (row * 53 + x) as u16;
                    if stride == 1 {
                        bytes[at] = value as u8;
                    } else {
                        bytes[at..at + 2].copy_from_slice(&(value << 6).to_le_bytes());
                    }
                }
            }
        }
        let lease = Arc::new(());
        let objects = vec![(share(&bytes)?, bytes.len() as u32, 0, true)];
        let color = ColorInfo::sdr(ColorMatrix::Bt709, false);
        let pts = Duration::from_millis(120);
        let source = DmaBufFrame::new(49, 33, format, objects, planes.to_vec(), color, pts, Box::new(lease.clone()));
        let importer = DmaBufImporter::new(|frame| {
            let fd = frame.objects()[0].fd().try_clone_to_owned().unwrap();
            Some(Arc::new((frame.clone(), fd)))
        });
        let prepared = importer.prepare(source).unwrap();
        let submitted = prepared.imported::<Arc<(DmaBufFrame, OwnedFd)>>().unwrap().clone();
        drop(prepared);
        assert_eq!(Arc::strong_count(&lease), 2);
        std::thread::spawn(move || {
            let (frame, fd) = &*submitted;
            assert_eq!((frame.drm_format(), frame.pts()), (format, pts));
            let mut got = vec![0; frame.objects()[0].size as usize];
            read_back(fd.as_fd(), &mut got)?;
            assert!(got == bytes, "DMA-BUF contents changed after submission");
            Ok::<_, io::Error>(())
        }).join().unwrap()?;
        assert_eq!(Arc::strong_count(&lease), 1);
    }
    Ok(())
}
