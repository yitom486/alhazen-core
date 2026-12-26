//! Optional, renderer-owned Linux frames. The callback must finish reading the mapped
//! surface before returning. Only an independently owned resource can enter the frame queue.
use crate::ColorInfo;
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

pub struct MappedPicture {
    pub(super) address: u64,
    pub pitch: usize,
    pub size: (u32, u32),
    pub bit_depth: u32,
    pub color: ColorInfo,
    pub pts: Duration,
}

impl MappedPicture {
    /// Read-only CUDA device address in the calling thread's current context.
    /// Never retain it or start work that can outlive this callback.
    pub fn device_address(&self) -> u64 {
        self.address
    }
}

type Resource = Arc<dyn Any + Send + Sync>;
pub(super) type Transfer = Box<dyn FnMut(&MappedPicture) -> Option<NativeFrame> + Send>;

/// Each decoder gets independent renderer state, including on reopen or stream change.
#[derive(Clone)]
pub struct NvdecOutput(Arc<dyn Fn() -> Transfer + Send + Sync>);

impl NvdecOutput {
    /// Returning None asks the decoder to copy out the same picture normally.
    pub fn new<F, T>(factory: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: FnMut(&MappedPicture) -> Option<T> + Send + 'static,
        T: Any + Send + Sync,
    {
        Self(Arc::new(move || {
            let mut transfer = factory();
            let mut failed = false;
            Box::new(move |picture| {
                // This runs inside the video parser's C callback. Never unwind into
                // the driver or retry a renderer whose state may be inconsistent.
                if failed {
                    return None;
                }
                let resource = match catch_unwind(AssertUnwindSafe(|| transfer(picture))) {
                    Ok(resource) => resource?,
                    Err(_) => {
                        failed = true;
                        return None;
                    }
                };
                Some(NativeFrame {
                    width: picture.size.0,
                    height: picture.size.1,
                    pts: picture.pts,
                    color: picture.color,
                    resource: Arc::new(resource),
                })
            })
        }))
    }

    pub(super) fn start(&self) -> Transfer {
        (self.0)()
    }
}

#[derive(Clone, Debug)]
pub struct NativeFrame {
    pub width: u32,
    pub height: u32,
    pub pts: Duration,
    pub color: ColorInfo,
    resource: Resource,
}

impl NativeFrame {
    pub fn resource<T: Any>(&self) -> Option<&T> {
        self.resource.downcast_ref()
    }

    pub fn same_picture(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.resource, &other.resource)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> MappedPicture {
        MappedPicture {
            address: 0,
            pitch: 512,
            size: (320, 240),
            bit_depth: 8,
            color: ColorInfo::sdr(crate::color::ColorMatrix::Bt709, false),
            pts: Duration::from_millis(500),
        }
    }

    #[test]
    fn renderer_panic_stays_inside_the_callback_and_disables_only_that_transfer() {
        let output = NvdecOutput::new(|| {
            let mut first = true;
            move |_| {
                assert!(!std::mem::take(&mut first));
                Some(())
            }
        });
        let mut transfer = output.start();
        assert!(transfer(&sample()).is_none());
        assert!(transfer(&sample()).is_none());
    }

    #[test]
    fn rejected_frames_do_not_poison_the_session_or_share_resources_across_decoders() {
        let picture = sample();
        let output = NvdecOutput::new(|| {
            let mut n = 0;
            move |_| {
                n += 1;
                (n > 1).then_some(n)
            }
        });
        let mut first = output.start();
        assert!(first(&picture).is_none());
        let frame = first(&picture).unwrap();
        assert_eq!(frame.resource::<i32>(), Some(&2));
        assert!(frame.same_picture(&frame.clone()));
        assert!(!frame.same_picture(&first(&picture).unwrap()));
        assert_eq!((frame.width, frame.height, frame.color, frame.pts), (320, 240, picture.color, picture.pts));
        assert!(output.start()(&picture).is_none());
    }
}
