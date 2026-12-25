use core::{
    cell::UnsafeCell,
    future::{Future, poll_fn},
    marker::PhantomPinned,
    mem::MaybeUninit,
    pin::Pin,
    ptr::{self, null},
    sync::atomic::{Ordering, fence},
    task::{Context, Poll, Waker},
};
#[doc(hidden)]
pub use critical_section;
use heapless::Deque;

use crate::waker_registration::CriticalSectionWakerRegistration as WakerRegistration;

/// Intrusive wait-queue node stored directly inside a pinned [`SendFuture`].
///
/// Every mutable field lives in an [`UnsafeCell`] and is accessed strictly
/// inside `critical_section::with` via shared `*const SendWaitNode` pointers,
/// avoiding `&mut` aliasing UB while linked into [`SendWaitQueue`].
struct SendWaitNode {
    waker: UnsafeCell<Option<Waker>>,
    slot: UnsafeCell<Option<u8>>,
    next: UnsafeCell<*const SendWaitNode>,
    prev: UnsafeCell<*const SendWaitNode>,
    in_list: UnsafeCell<bool>,
    _pin: PhantomPinned,
}

// SAFETY: A `SendWaitNode` is only moved before it is ever pinned/linked (while
// `next`/`prev` are null and `in_list == false`), and once linked all accesses
// are serialized by `critical_section::with`. `Waker` and `Option<u8>` are `Send`.
unsafe impl Send for SendWaitNode {}

impl SendWaitNode {
    const fn new() -> Self {
        Self {
            waker: UnsafeCell::new(None),
            slot: UnsafeCell::new(None),
            next: UnsafeCell::new(null()),
            prev: UnsafeCell::new(null()),
            in_list: UnsafeCell::new(false),
            _pin: PhantomPinned,
        }
    }
}

/// Critical-section-protected intrusive doubly-linked FIFO queue of waiting senders.
struct SendWaitQueue {
    head: UnsafeCell<*const SendWaitNode>,
    tail: UnsafeCell<*const SendWaitNode>,
}

impl SendWaitQueue {
    const fn new() -> Self {
        Self {
            head: UnsafeCell::new(null()),
            tail: UnsafeCell::new(null()),
        }
    }

    #[inline]
    unsafe fn is_empty(&self, _cs: critical_section::CriticalSection) -> bool {
        unsafe { (*self.head.get()).is_null() }
    }

    #[inline]
    unsafe fn clear(&self) {
        unsafe {
            *self.head.get() = null();
            *self.tail.get() = null();
        }
    }

    /// Pushes a pinned, unlinked `node` onto the back of the wait queue.
    #[inline]
    unsafe fn push(&self, _cs: critical_section::CriticalSection, node: *const SendWaitNode) {
        unsafe {
            debug_assert!(!*(*node).in_list.get());
            *(*node).next.get() = null();
            let tail = *self.tail.get();
            if tail.is_null() {
                *(*node).prev.get() = null();
                *self.head.get() = node;
                *self.tail.get() = node;
            } else {
                *(*node).prev.get() = tail;
                *(*tail).next.get() = node;
                *self.tail.get() = node;
            }
            *(*node).in_list.get() = true;
        }
    }

    /// Pops and returns the front waiter from the wait queue, if any.
    #[inline]
    unsafe fn pop(&self, _cs: critical_section::CriticalSection) -> Option<*const SendWaitNode> {
        unsafe {
            let head = *self.head.get();
            if head.is_null() {
                return None;
            }
            let next = *(*head).next.get();
            *self.head.get() = next;
            if next.is_null() {
                *self.tail.get() = null();
            } else {
                *(*next).prev.get() = null();
            }
            *(*head).next.get() = null();
            *(*head).prev.get() = null();
            *(*head).in_list.get() = false;
            Some(head)
        }
    }

    /// Unlinks `node` from the wait queue if it is currently linked.
    #[inline]
    unsafe fn remove(&self, _cs: critical_section::CriticalSection, node: *const SendWaitNode) {
        unsafe {
            if !*(*node).in_list.get() {
                return;
            }
            let prev = *(*node).prev.get();
            let next = *(*node).next.get();
            if prev.is_null() {
                *self.head.get() = next;
            } else {
                *(*prev).next.get() = next;
            }
            if next.is_null() {
                *self.tail.get() = prev;
            } else {
                *(*next).prev.get() = prev;
            }
            *(*node).prev.get() = null();
            *(*node).next.get() = null();
            *(*node).in_list.get() = false;
        }
    }
}

pub struct Channel<T, const N: usize> {
    freeq: UnsafeCell<Deque<u8, N>>,
    readyq: UnsafeCell<Deque<u8, N>>,
    receiver_waker: WakerRegistration,
    slots: [UnsafeCell<MaybeUninit<T>>; N],
    wait_queue: SendWaitQueue,
    receiver_dropped: UnsafeCell<bool>,
    num_senders: UnsafeCell<usize>,
}

unsafe impl<T: Send, const N: usize> Send for Channel<T, N> {}
unsafe impl<T: Send, const N: usize> Sync for Channel<T, N> {}

macro_rules! cs_access {
    ($name:ident, $type:ty) => {
        unsafe fn $name<F, R>(&self, _cs: critical_section::CriticalSection, f: F) -> R
        where
            F: FnOnce(&mut $type) -> R,
        {
            let v = self.$name.get();
            let v = unsafe { &mut *v };
            f(v)
        }
    };
}

impl<T, const N: usize> Channel<T, N> {
    const fn size_check() {
        assert!(N > 0, "Channel capacity must be at least 1");
        assert!(N < 256, "This queue supports a maximum of 255 entries");
    }

    pub const fn new() -> Self {
        const { Self::size_check() };
        Self {
            freeq: UnsafeCell::new(Deque::new()),
            readyq: UnsafeCell::new(Deque::new()),
            receiver_waker: WakerRegistration::new(),
            slots: [const { UnsafeCell::new(MaybeUninit::uninit()) }; N],
            wait_queue: SendWaitQueue::new(),
            receiver_dropped: UnsafeCell::new(false),
            num_senders: UnsafeCell::new(0),
        }
    }

    pub fn split(&mut self) -> (Sender<'_, T, N>, Receiver<'_, T, N>) {
        // Exclusive `&mut self` guarantees no live `Sender`, `Receiver`, or
        // `SendFuture` references this channel. Drain any leftover items from
        // a previous use and reset all queues and flags cleanly.
        let readyq = self.readyq.get_mut();
        while let Some(slot) = readyq.pop_front() {
            let ptr = unsafe { (*self.slots.get_unchecked(slot as usize).get()).as_mut_ptr() };
            unsafe { ptr::drop_in_place(ptr) };
        }

        let freeq = self.freeq.get_mut();
        freeq.clear();
        for idx in 0..N as u8 {
            debug_assert!(!freeq.is_full());
            unsafe { freeq.push_back_unchecked(idx) };
        }
        debug_assert!(freeq.is_full());

        unsafe { self.wait_queue.clear() };
        self.receiver_waker.clear();
        *self.receiver_dropped.get_mut() = false;
        *self.num_senders.get_mut() = 1;

        (Sender(self), Receiver(self))
    }

    cs_access!(freeq, Deque<u8, N>);
    cs_access!(readyq, Deque<u8, N>);
    cs_access!(receiver_dropped, bool);
    cs_access!(num_senders, usize);

    unsafe fn return_free_slot(&self, slot: u8) {
        let waker_to_wake = critical_section::with(|cs| unsafe {
            fence(Ordering::SeqCst);

            if !self.receiver_dropped(cs, |v| *v)
                && let Some(node) = self.wait_queue.pop(cs)
            {
                *(*node).slot.get() = Some(slot);
                return (*(*node).waker.get()).take();
            }

            self.freeq(cs, |freeq| {
                debug_assert!(!freeq.is_full());
                freeq.push_back_unchecked(slot);
            });
            None
        });

        if let Some(waker) = waker_to_wake {
            waker.wake();
        }
    }

    unsafe fn read_slot(&self, slot: u8) -> T {
        let first_element = unsafe { self.slots.get_unchecked(slot as usize) }.get();
        let ptr = unsafe { &mut *first_element }.as_mut_ptr();
        unsafe { ptr::read(ptr) }
    }

    fn try_commit_slot(&self, idx: u8, val: T) -> Result<(), T> {
        unsafe {
            (*self.slots.get_unchecked(idx as usize).get()).write(val);
        }

        let committed = critical_section::with(|cs| unsafe {
            if self.receiver_dropped(cs, |v| *v) {
                let val = self.read_slot(idx);
                self.freeq(cs, |freeq| {
                    debug_assert!(!freeq.is_full());
                    freeq.push_back_unchecked(idx);
                });
                Err(val)
            } else {
                self.readyq(cs, |readyq| {
                    debug_assert!(!readyq.is_full());
                    readyq.push_back_unchecked(idx);
                });
                Ok(())
            }
        });

        if committed.is_ok() {
            fence(Ordering::SeqCst);
            self.receiver_waker.wake();
        }
        committed
    }
}

impl<T, const N: usize> Drop for Channel<T, N> {
    fn drop(&mut self) {
        let readyq = self.readyq.get_mut();
        while let Some(slot) = readyq.pop_front() {
            let ptr = unsafe { (*self.slots.get_unchecked(slot as usize).get()).as_mut_ptr() };
            unsafe { ptr::drop_in_place(ptr) };
        }
    }
}

impl<T, const N: usize> Default for Channel<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

// -------- Sender

pub struct NoReceiver<T>(pub T);

pub enum TrySendError<T> {
    NoReceiver(T),
    Full(T),
}

impl<T> core::fmt::Debug for NoReceiver<T>
where
    T: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "NoReceiver({:?})", self.0)
    }
}

impl<T> core::fmt::Debug for TrySendError<T>
where
    T: core::fmt::Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            TrySendError::NoReceiver(v) => write!(f, "NoReceiver({v:?})"),
            TrySendError::Full(v) => write!(f, "Full({v:?})"),
        }
    }
}

impl<T> PartialEq for TrySendError<T>
where
    T: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (TrySendError::NoReceiver(v1), TrySendError::NoReceiver(v2)) => v1.eq(v2),
            (TrySendError::Full(v1), TrySendError::Full(v2)) => v1.eq(v2),
            _ => false,
        }
    }
}

pub struct Sender<'a, T, const N: usize>(&'a Channel<T, N>);

struct SendFuture<'a, T, const N: usize> {
    channel: &'a Channel<T, N>,
    val: Option<T>,
    node: SendWaitNode,
}

impl<'a, T, const N: usize> SendFuture<'a, T, N> {
    fn new(channel: &'a Channel<T, N>, val: T) -> Self {
        Self {
            channel,
            val: Some(val),
            node: SendWaitNode::new(),
        }
    }
}

impl<T, const N: usize> Future for SendFuture<'_, T, N> {
    type Output = Result<(), NoReceiver<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: We never move `self.node` after pinning; `val` is only taken
        // when returning `Poll::Ready`.
        let this = unsafe { self.get_unchecked_mut() };
        let channel = this.channel;
        let node_ptr: *const SendWaitNode = &this.node;

        enum Action {
            Pending,
            Closed,
            Commit(u8),
        }

        let action = critical_section::with(|cs| unsafe {
            let in_list = *(*node_ptr).in_list.get();
            if channel.receiver_dropped(cs, |v| *v) {
                if in_list {
                    channel.wait_queue.remove(cs, node_ptr);
                    *(*node_ptr).waker.get() = None;
                }
                if let Some(slot) = (*(*node_ptr).slot.get()).take() {
                    channel.freeq(cs, |freeq| {
                        debug_assert!(!freeq.is_full());
                        freeq.push_back_unchecked(slot);
                    });
                }
                return Action::Closed;
            }

            if in_list {
                // Still queued: refresh waker in case this future is polled
                // under a new task/combinator context.
                let waker_slot = &mut *(*node_ptr).waker.get();
                match waker_slot {
                    Some(existing) if existing.will_wake(cx.waker()) => {}
                    _ => *waker_slot = Some(cx.waker().clone()),
                }
                return Action::Pending;
            }

            if let Some(slot) = (*(*node_ptr).slot.get()).take() {
                return Action::Commit(slot);
            }

            if !channel.wait_queue.is_empty(cs) || channel.freeq(cs, |q| q.is_empty()) {
                *(*node_ptr).waker.get() = Some(cx.waker().clone());
                channel.wait_queue.push(cs, node_ptr);
                return Action::Pending;
            }

            let slot = channel.freeq(cs, |freeq| {
                debug_assert!(!freeq.is_empty());
                freeq.pop_front_unchecked()
            });
            Action::Commit(slot)
        });

        match action {
            Action::Pending => Poll::Pending,
            Action::Closed => {
                let val = this.val.take().expect("SendFuture polled after completion");
                Poll::Ready(Err(NoReceiver(val)))
            }
            Action::Commit(idx) => {
                let val = this.val.take().expect("SendFuture polled after completion");
                match channel.try_commit_slot(idx, val) {
                    Ok(()) => Poll::Ready(Ok(())),
                    Err(val) => Poll::Ready(Err(NoReceiver(val))),
                }
            }
        }
    }
}

impl<T, const N: usize> Drop for SendFuture<'_, T, N> {
    fn drop(&mut self) {
        let orphaned_slot = critical_section::with(|cs| unsafe {
            let node_ptr: *const SendWaitNode = &self.node;
            if *(*node_ptr).in_list.get() {
                self.channel.wait_queue.remove(cs, node_ptr);
                *(*node_ptr).waker.get() = None;
            }
            (*(*node_ptr).slot.get()).take()
        });

        if let Some(slot) = orphaned_slot {
            unsafe { self.channel.return_free_slot(slot) };
        }
    }
}

impl<T, const N: usize> Sender<'_, T, N> {
    pub fn try_send(&mut self, val: T) -> Result<(), TrySendError<T>> {
        let free_slot = critical_section::with(|cs| unsafe {
            if self.0.receiver_dropped(cs, |v| *v) {
                return Err(false);
            }
            if !self.0.wait_queue.is_empty(cs) {
                return Err(true);
            }
            match self.0.freeq(cs, |q| q.pop_front()) {
                Some(idx) => Ok(idx),
                None => Err(true),
            }
        });

        let idx = match free_slot {
            Ok(idx) => idx,
            Err(false) => return Err(TrySendError::NoReceiver(val)),
            Err(true) => return Err(TrySendError::Full(val)),
        };

        self.0
            .try_commit_slot(idx, val)
            .map_err(TrySendError::NoReceiver)
    }

    pub async fn send(&mut self, val: T) -> Result<(), NoReceiver<T>> {
        SendFuture::new(self.0, val).await
    }

    pub fn is_closed(&self) -> bool {
        critical_section::with(|cs| unsafe { self.0.receiver_dropped(cs, |v| *v) })
    }

    pub fn is_full(&self) -> bool {
        critical_section::with(|cs| unsafe { self.0.freeq(cs, |v| v.is_empty()) })
    }

    pub fn is_empty(&self) -> bool {
        critical_section::with(|cs| unsafe { self.0.freeq(cs, |v| v.is_full()) })
    }
}

impl<T, const N: usize> Drop for Sender<'_, T, N> {
    fn drop(&mut self) {
        let num_senders = critical_section::with(|cs| unsafe {
            self.0.num_senders(cs, |s| {
                *s -= 1;
                *s
            })
        });

        if num_senders == 0 {
            self.0.receiver_waker.wake();
        }
    }
}

impl<T, const N: usize> Clone for Sender<'_, T, N> {
    fn clone(&self) -> Self {
        critical_section::with(|cs| unsafe {
            self.0.num_senders(cs, |v| *v += 1);
        });
        Self(self.0)
    }
}

impl<T, const N: usize> core::fmt::Debug for Sender<'_, T, N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Sender")
    }
}

// -------- Receiver

pub struct Receiver<'a, T, const N: usize>(&'a Channel<T, N>);

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ReceiveError {
    NoSender,
    Empty,
}

impl<T, const N: usize> Receiver<'_, T, N> {
    pub fn try_recv(&mut self) -> Result<T, ReceiveError> {
        let ready_slot =
            critical_section::with(|cs| unsafe { self.0.readyq(cs, |q| q.pop_front()) });

        if let Some(rs) = ready_slot {
            let r = unsafe { self.0.read_slot(rs) };
            unsafe { self.0.return_free_slot(rs) };
            Ok(r)
        } else if self.is_closed() {
            Err(ReceiveError::NoSender)
        } else {
            Err(ReceiveError::Empty)
        }
    }

    pub async fn recv(&mut self) -> Result<T, ReceiveError> {
        poll_fn(|cx| {
            self.0.receiver_waker.register(cx.waker());

            match self.try_recv() {
                Ok(val) => Poll::Ready(Ok(val)),
                Err(ReceiveError::NoSender) => Poll::Ready(Err(ReceiveError::NoSender)),
                _ => Poll::Pending,
            }
        })
        .await
    }

    pub fn is_closed(&self) -> bool {
        critical_section::with(|cs| unsafe { self.0.num_senders(cs, |v| *v == 0) })
    }

    pub fn is_full(&self) -> bool {
        critical_section::with(|cs| unsafe { self.0.readyq(cs, |v| v.is_full()) })
    }

    pub fn is_empty(&self) -> bool {
        critical_section::with(|cs| unsafe { self.0.readyq(cs, |v| v.is_empty()) })
    }
}

impl<T, const N: usize> Drop for Receiver<'_, T, N> {
    fn drop(&mut self) {
        critical_section::with(|cs| unsafe {
            self.0.receiver_dropped(cs, |v| *v = true);
        });

        loop {
            let slot = critical_section::with(|cs| unsafe { self.0.readyq(cs, |q| q.pop_front()) });
            let Some(slot) = slot else { break };
            let val = unsafe { self.0.read_slot(slot) };
            critical_section::with(|cs| unsafe {
                self.0.freeq(cs, |q| {
                    debug_assert!(!q.is_full());
                    q.push_back_unchecked(slot);
                });
            });
            drop(val);
        }

        loop {
            let waker = critical_section::with(|cs| unsafe {
                self.0
                    .wait_queue
                    .pop(cs)
                    .and_then(|node| (*(*node).waker.get()).take())
            });
            let Some(waker) = waker else { break };
            waker.wake();
        }
    }
}

impl<T, const N: usize> core::fmt::Debug for Receiver<'_, T, N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Receiver")
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use core::pin::pin;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use core::task::{RawWaker, RawWakerVTable};
    use std::sync::Arc;

    fn counting_waker(counter: &Arc<AtomicUsize>) -> Waker {
        static VTABLE: RawWakerVTable = RawWakerVTable::new(
            |p| unsafe {
                Arc::increment_strong_count(p as *const AtomicUsize);
                RawWaker::new(p, &VTABLE)
            },
            |p| unsafe {
                let arc = Arc::from_raw(p as *const AtomicUsize);
                arc.fetch_add(1, Ordering::SeqCst);
            },
            |p| unsafe {
                let cnt = &*(p as *const AtomicUsize);
                cnt.fetch_add(1, Ordering::SeqCst);
            },
            |p| unsafe {
                drop(Arc::from_raw(p as *const AtomicUsize));
            },
        );
        let raw = Arc::into_raw(Arc::clone(counter)) as *const ();
        unsafe { Waker::from_raw(RawWaker::new(raw, &VTABLE)) }
    }

    #[test]
    fn send_updates_waker_on_repoll() {
        let mut ch = Channel::<u32, 1>::new();
        let (mut tx, mut rx) = ch.split();
        assert_eq!(tx.try_send(1), Ok(()));

        let w1_count = Arc::new(AtomicUsize::new(0));
        let w2_count = Arc::new(AtomicUsize::new(0));
        let w1 = counting_waker(&w1_count);
        let w2 = counting_waker(&w2_count);

        let mut fut = pin!(tx.send(2));
        // First poll registers w1.
        assert!(fut.as_mut().poll(&mut Context::from_waker(&w1)).is_pending());
        // Second poll with w2 must replace w1 so w2 gets woken.
        assert!(fut.as_mut().poll(&mut Context::from_waker(&w2)).is_pending());

        assert_eq!(rx.try_recv(), Ok(1));
        assert_eq!(w1_count.load(Ordering::SeqCst), 0);
        assert_eq!(w2_count.load(Ordering::SeqCst), 1);

        assert!(fut.as_mut().poll(&mut Context::from_waker(&w2)).is_ready());
        assert_eq!(rx.try_recv(), Ok(2));
    }

    #[test]
    fn cancelled_send_after_slot_handoff_forwards_slot_to_next_waiter() {
        let mut ch = Channel::<u32, 1>::new();
        let (mut tx1, mut rx) = ch.split();
        let mut tx2 = tx1.clone();
        assert_eq!(tx1.try_send(10), Ok(()));

        let w1_count = Arc::new(AtomicUsize::new(0));
        let w2_count = Arc::new(AtomicUsize::new(0));
        let w1 = counting_waker(&w1_count);
        let w2 = counting_waker(&w2_count);

        let mut fut2 = pin!(tx2.send(30));
        {
            let mut fut1 = pin!(tx1.send(20));
            assert!(fut1.as_mut().poll(&mut Context::from_waker(&w1)).is_pending());
            assert!(fut2.as_mut().poll(&mut Context::from_waker(&w2)).is_pending());

            // Receiver frees the slot -> handed to fut1.
            assert_eq!(rx.try_recv(), Ok(10));
            assert_eq!(w1_count.load(Ordering::SeqCst), 1);
            assert_eq!(w2_count.load(Ordering::SeqCst), 0);
            // fut1 is dropped here without polling! Its slot must be forwarded to fut2.
        }

        assert_eq!(w2_count.load(Ordering::SeqCst), 1);
        assert!(fut2.as_mut().poll(&mut Context::from_waker(&w2)).is_ready());
        assert_eq!(rx.try_recv(), Ok(30));
    }

    #[test]
    fn cancelled_send_while_queued_unlinks_cleanly() {
        let mut ch = Channel::<u32, 1>::new();
        let (mut tx1, mut rx) = ch.split();
        let mut tx2 = tx1.clone();
        assert_eq!(tx1.try_send(1), Ok(()));

        let w = counting_waker(&Arc::new(AtomicUsize::new(0)));
        let mut cx = Context::from_waker(&w);

        {
            let mut fut1 = pin!(tx1.send(2));
            assert!(fut1.as_mut().poll(&mut cx).is_pending());
        }
        // After fut1 is cancelled, try_send should see an empty wait queue once slot frees.
        assert_eq!(rx.try_recv(), Ok(1));
        assert_eq!(tx2.try_send(3), Ok(()));
        assert_eq!(rx.try_recv(), Ok(3));
    }

    #[test]
    fn receiver_drop_wakes_waiters_and_drops_buffered_values() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        #[derive(Debug)]
        struct DropCount(u32);
        impl Drop for DropCount {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::SeqCst);
            }
        }

        DROPS.store(0, Ordering::SeqCst);
        let mut ch = Channel::<DropCount, 2>::new();
        let (mut tx, rx) = ch.split();
        assert!(tx.try_send(DropCount(1)).is_ok());
        assert!(tx.try_send(DropCount(2)).is_ok());

        let w_count = Arc::new(AtomicUsize::new(0));
        let w = counting_waker(&w_count);
        {
            let mut fut = pin!(tx.send(DropCount(3)));
            assert!(fut.as_mut().poll(&mut Context::from_waker(&w)).is_pending());

            drop(rx);
            assert_eq!(DROPS.load(Ordering::SeqCst), 2);
            assert_eq!(w_count.load(Ordering::SeqCst), 1);

            match fut.as_mut().poll(&mut Context::from_waker(&w)) {
                Poll::Ready(Err(NoReceiver(v))) => assert_eq!(v.0, 3),
                _ => panic!("expected NoReceiver(3)"),
            }
        }
        assert_eq!(DROPS.load(Ordering::SeqCst), 3);
        assert!(matches!(
            tx.try_send(DropCount(4)),
            Err(TrySendError::NoReceiver(_))
        ));
        assert_eq!(DROPS.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn channel_resplit_resets_closed_state_and_drains_readyq() {
        let mut ch = Channel::<u32, 2>::new();
        {
            let (mut tx, rx) = ch.split();
            assert_eq!(tx.try_send(1), Ok(()));
            drop(rx);
            assert!(tx.is_closed());
        }
        {
            let (mut tx, mut rx) = ch.split();
            assert!(!tx.is_closed());
            assert_eq!(tx.try_send(42), Ok(()));
            assert_eq!(rx.try_recv(), Ok(42));
        }
    }

    #[test]
    fn channel_drop_drops_unread_items() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        struct CountDrop;
        impl Drop for CountDrop {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::SeqCst);
            }
        }

        DROPS.store(0, Ordering::SeqCst);
        {
            let mut ch = Channel::<CountDrop, 2>::new();
            let (mut tx, rx) = ch.split();
            assert!(tx.try_send(CountDrop).is_ok());
            core::mem::forget(rx);
            drop(tx);
        }
        assert_eq!(DROPS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn concurrent_send_recv_and_cancellation() {
        let ch = Channel::<usize, 4>::new();
        let mut ch = ch;
        let (tx, mut rx) = ch.split();
        let tx_clone = tx.clone();

        std::thread::scope(|s| {
            let p1 = s.spawn(move || {
                let mut tx = tx;
                for i in 0..2000usize {
                    let mut fut = pin!(tx.send(i));
                    let w = counting_waker(&Arc::new(AtomicUsize::new(0)));
                    let mut cx = Context::from_waker(&w);
                    loop {
                        if let Poll::Ready(res) = fut.as_mut().poll(&mut cx) {
                            assert!(res.is_ok());
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
            });

            let p2 = s.spawn(move || {
                let mut tx = tx_clone;
                let w = counting_waker(&Arc::new(AtomicUsize::new(0)));
                let mut cx = Context::from_waker(&w);
                // Exercise repeated cancellation under contention.
                for i in 0..500usize {
                    let mut fut = pin!(tx.send(10_000 + i));
                    let _ = fut.as_mut().poll(&mut cx);
                    // Drop fut immediately whether Pending or Ready.
                }
            });

            let c = s.spawn(move || {
                let mut received_p1 = 0usize;
                loop {
                    match rx.try_recv() {
                        Ok(v) if v < 2000 => received_p1 += 1,
                        Ok(_) => {}
                        Err(ReceiveError::Empty) => std::thread::yield_now(),
                        Err(ReceiveError::NoSender) => break,
                    }
                }
                assert_eq!(received_p1, 2000);
            });

            p1.join().unwrap();
            p2.join().unwrap();
            c.join().unwrap();
        });
    }
}
