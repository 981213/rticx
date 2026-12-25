use core::cell::UnsafeCell;
use core::task::Waker;

pub struct CriticalSectionWakerRegistration {
    waker: UnsafeCell<Option<Waker>>,
}

unsafe impl Send for CriticalSectionWakerRegistration {}
unsafe impl Sync for CriticalSectionWakerRegistration {}

impl CriticalSectionWakerRegistration {
    pub const fn new() -> Self {
        Self {
            waker: UnsafeCell::new(None),
        }
    }

    pub fn register(&self, new_waker: &Waker) {
        let old_waker = critical_section::with(|_| {
            let self_waker = unsafe { &mut *self.waker.get() };

            match self_waker {
                Some(w2) if w2.will_wake(new_waker) => None,
                _ => self_waker.replace(new_waker.clone()),
            }
        });
        if let Some(old_waker) = old_waker {
            old_waker.wake();
        }
    }

    pub fn wake(&self) {
        let waker = critical_section::with(|_| {
            let self_waker = unsafe { &mut *self.waker.get() };
            self_waker.take()
        });
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub fn clear(&self) {
        critical_section::with(|_| {
            let self_waker = unsafe { &mut *self.waker.get() };
            *self_waker = None;
        });
    }
}
