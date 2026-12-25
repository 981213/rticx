#![no_std]

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Fixed-capacity, lock-free single-producer single-consumer (SPSC) ring buffer.
///
/// One slot is reserved to distinguish full from empty, so a `Queue<T, DEPTH>`
/// stores up to `DEPTH - 1` items.
pub struct Queue<T, const DEPTH: usize> {
    buffer: [UnsafeCell<MaybeUninit<T>>; DEPTH],
    read_idx: AtomicUsize,
    write_idx: AtomicUsize,
}

// SAFETY: Shared references (`&Queue`) only expose `unsafe` producer/consumer
// constructors whose callers uphold single-producer / single-consumer
// exclusivity. Concurrent access between one producer and one consumer is
// synchronized via `Acquire`/`Release` operations on `read_idx` and `write_idx`,
// transferring ownership of `T: Send` values across execution contexts or cores.
unsafe impl<T: Send, const DEPTH: usize> Sync for Queue<T, DEPTH> {}

impl<T, const DEPTH: usize> Queue<T, DEPTH> {
    #[inline(always)]
    const fn next_idx(idx: usize) -> usize {
        let next = idx + 1;
        if next == DEPTH { 0 } else { next }
    }

    #[inline(always)]
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        const {
            assert!(DEPTH > 0, "Queue DEPTH must be greater than 0");
        }
        Queue {
            buffer: [const { UnsafeCell::new(MaybeUninit::uninit()) }; DEPTH],
            read_idx: AtomicUsize::new(0),
            write_idx: AtomicUsize::new(0),
        }
    }

    #[inline]
    unsafe fn enqueue_inner(&self, data: T) -> Result<(), T> {
        let w = self.write_idx.load(Ordering::Relaxed);
        let next_w = Self::next_idx(w);
        // Acquire pairs with the consumer's Release store to `read_idx`,
        // ensuring any prior read of `buffer[w]` happens-before this write.
        let r = self.read_idx.load(Ordering::Acquire);
        if next_w == r {
            return Err(data);
        }
        unsafe { (*self.buffer[w].get()).write(data) };
        // Release publishes the initialized slot before advancing `write_idx`.
        self.write_idx.store(next_w, Ordering::Release);
        Ok(())
    }

    #[inline]
    unsafe fn enqueue_unchecked_inner(&self, data: T) {
        let w = self.write_idx.load(Ordering::Relaxed);
        let next_w = Self::next_idx(w);
        // Pair with the consumer's Release store to `read_idx` before reusing
        // the slot on weakly-ordered multicore architectures.
        let _ = self.read_idx.load(Ordering::Acquire);
        unsafe { (*self.buffer[w].get()).write(data) };
        self.write_idx.store(next_w, Ordering::Release);
    }

    #[inline]
    unsafe fn dequeue_inner(&self) -> Option<T> {
        let r = self.read_idx.load(Ordering::Relaxed);
        // Acquire pairs with the producer's Release store to `write_idx`,
        // ensuring the producer's write to `buffer[r]` is visible.
        let w = self.write_idx.load(Ordering::Acquire);
        if r == w {
            return None;
        }
        let data = unsafe { (*self.buffer[r].get()).assume_init_read() };
        // Release ensures the read completes before the slot is returned to the producer.
        self.read_idx.store(Self::next_idx(r), Ordering::Release);
        Some(data)
    }

    #[inline]
    unsafe fn dequeue_unchecked_inner(&self) -> T {
        let r = self.read_idx.load(Ordering::Relaxed);
        // Pair with the producer's Release store to `write_idx` on weakly-ordered
        // multicore architectures before reading `buffer[r]`.
        let _ = self.write_idx.load(Ordering::Acquire);
        let data = unsafe { (*self.buffer[r].get()).assume_init_read() };
        self.read_idx.store(Self::next_idx(r), Ordering::Release);
        data
    }

    pub fn enqueue(&mut self, data: T) -> Result<(), T> {
        // SAFETY: `&mut self` guarantees exclusive producer access.
        unsafe { self.enqueue_inner(data) }
    }

    /// Adds an `item` to the end of the queue, without checking if it's full.
    ///
    /// # Safety
    ///
    /// The queue must not be full. If the queue is full this operation will
    /// overwrite an unread element (leaking it) and corrupt the ring buffer
    /// indices.
    pub unsafe fn enqueue_unchecked(&mut self, data: T) {
        unsafe { self.enqueue_unchecked_inner(data) }
    }

    pub fn dequeue(&mut self) -> Option<T> {
        // SAFETY: `&mut self` guarantees exclusive consumer access.
        unsafe { self.dequeue_inner() }
    }

    /// Returns the item in the front of the queue, without checking if there is
    /// something in the queue.
    ///
    /// # Safety
    ///
    /// The queue must not be empty; calling this on an empty queue reads
    /// uninitialized memory.
    pub unsafe fn dequeue_unchecked(&mut self) -> T {
        unsafe { self.dequeue_unchecked_inner() }
    }

    /// Splits a queue into exclusive producer and consumer endpoints.
    pub fn split(&mut self) -> (Producer<'_, T, DEPTH>, Consumer<'_, T, DEPTH>) {
        (Producer { q: self }, Consumer { q: self })
    }

    /// Creates a [`Producer`] handle from a shared reference to the queue.
    ///
    /// # Safety
    ///
    /// At most one [`Producer`] (or `&mut Queue` enqueue operation) may access
    /// this queue concurrently.
    #[inline]
    pub unsafe fn producer(&self) -> Producer<'_, T, DEPTH> {
        Producer { q: self }
    }

    /// Creates a [`Consumer`] handle from a shared reference to the queue.
    ///
    /// # Safety
    ///
    /// At most one [`Consumer`] (or `&mut Queue` dequeue operation) may access
    /// this queue concurrently.
    #[inline]
    pub unsafe fn consumer(&self) -> Consumer<'_, T, DEPTH> {
        Consumer { q: self }
    }
}

impl<T, const DEPTH: usize> Drop for Queue<T, DEPTH> {
    fn drop(&mut self) {
        while self.dequeue().is_some() {}
    }
}

pub struct Producer<'a, T, const DEPTH: usize> {
    q: &'a Queue<T, DEPTH>,
}

impl<'a, T, const DEPTH: usize> Producer<'a, T, DEPTH> {
    pub fn enqueue(&mut self, data: T) -> Result<(), T> {
        // SAFETY: Creating `Producer` guarantees exclusive producer access.
        unsafe { self.q.enqueue_inner(data) }
    }

    /// Adds an `item` to the end of the queue, without checking if it's full.
    ///
    /// # Safety
    ///
    /// The queue must not be full. If the queue is full this operation will
    /// overwrite an unread element (leaking it) and corrupt the ring buffer
    /// indices.
    pub unsafe fn enqueue_unchecked(&mut self, data: T) {
        unsafe { self.q.enqueue_unchecked_inner(data) }
    }
}

pub struct Consumer<'a, T, const DEPTH: usize> {
    q: &'a Queue<T, DEPTH>,
}

impl<'a, T, const DEPTH: usize> Consumer<'a, T, DEPTH> {
    pub fn dequeue(&mut self) -> Option<T> {
        // SAFETY: Creating `Consumer` guarantees exclusive consumer access.
        unsafe { self.q.dequeue_inner() }
    }

    /// Returns the item in the front of the queue, without checking if there is
    /// something in the queue.
    ///
    /// # Safety
    ///
    /// The queue must not be empty; calling this on an empty queue reads
    /// uninitialized memory.
    pub unsafe fn dequeue_unchecked(&mut self) -> T {
        unsafe { self.q.dequeue_unchecked_inner() }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use crate::Queue;
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn test_queue1() {
        let mut q: Queue<u32, 3> = Queue::new();
        assert!(q.enqueue(1).is_ok());
        assert!(q.enqueue(2).is_ok());
        assert!(q.enqueue(3).is_err()); // In a ring buffer implementation with a read/write index, one element is always unused
        assert_eq!(q.dequeue(), Some(1));
        assert_eq!(q.dequeue(), Some(2));
        assert_eq!(q.dequeue(), None);
        assert!(q.enqueue(4).is_ok());
        assert!(q.enqueue(5).is_ok());
        assert!(q.enqueue(6).is_err());
        assert_eq!(q.dequeue(), Some(4));
        assert_eq!(q.dequeue(), Some(5));
        assert!(q.enqueue(7).is_ok());
        assert_eq!(q.dequeue(), Some(7));
        assert_eq!(q.dequeue(), None);
        assert!(q.enqueue(8).is_ok());
        assert!(q.enqueue(9).is_ok());
        assert_eq!(q.dequeue(), Some(8));
        assert_eq!(q.dequeue(), Some(9));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn test_queue2() {
        let mut q: Queue<u32, 3> = Queue::new();
        let (mut p, mut c) = q.split();
        assert!(p.enqueue(1).is_ok());
        assert!(p.enqueue(2).is_ok());
        assert!(p.enqueue(3).is_err()); // In a ring buffer implementation with a read/write index, one element is always unused
        assert_eq!(c.dequeue(), Some(1));
        assert_eq!(c.dequeue(), Some(2));
        assert_eq!(c.dequeue(), None);
        assert!(p.enqueue(4).is_ok());
        assert!(p.enqueue(5).is_ok());
        assert!(p.enqueue(6).is_err());
        assert_eq!(c.dequeue(), Some(4));
        assert_eq!(c.dequeue(), Some(5));
        assert!(p.enqueue(7).is_ok());
        assert_eq!(c.dequeue(), Some(7));
        assert_eq!(c.dequeue(), None);
        assert!(p.enqueue(8).is_ok());
        assert!(p.enqueue(9).is_ok());
        assert_eq!(q.dequeue(), Some(8));
        assert_eq!(q.dequeue(), Some(9));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn concurrent_spsc_non_power_of_two_depth() {
        static Q: Queue<usize, 5> = Queue::new();
        const N: usize = 50_000;

        std::thread::scope(|s| {
            let producer = s.spawn(|| {
                let mut p = unsafe { Q.producer() };
                for i in 0..N {
                    while p.enqueue(i).is_err() {
                        std::hint::spin_loop();
                    }
                }
            });

            let consumer = s.spawn(|| {
                let mut c = unsafe { Q.consumer() };
                for expected in 0..N {
                    loop {
                        if let Some(val) = c.dequeue() {
                            assert_eq!(val, expected);
                            break;
                        }
                        std::hint::spin_loop();
                    }
                }
            });

            producer.join().unwrap();
            consumer.join().unwrap();
        });
    }

    #[test]
    fn drop_drains_remaining_items() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        struct CountDrop;
        impl Drop for CountDrop {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }

        DROPS.store(0, Ordering::Relaxed);
        {
            let mut q: Queue<CountDrop, 4> = Queue::new();
            assert!(q.enqueue(CountDrop).is_ok());
            assert!(q.enqueue(CountDrop).is_ok());
            assert!(q.dequeue().is_some());
            assert_eq!(DROPS.load(Ordering::Relaxed), 1);
            assert!(q.enqueue(CountDrop).is_ok());
        }
        assert_eq!(DROPS.load(Ordering::Relaxed), 3);
    }
}
