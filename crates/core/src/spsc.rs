//! Lock-free single-producer single-consumer queue of fixed-size datagrams.
//!
//! The network thread receives straight into a slot (no copy) and the audio
//! thread drains it, so the real-time thread never blocks on a lock.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub const SLOT_BYTES: usize = 1500;

pub struct Datagram {
    pub len: usize,
    /// Local receive time (µs).
    pub arrival: u64,
    /// Free tag for the producer (e.g. a client slot index).
    pub tag: u32,
    pub data: [u8; SLOT_BYTES],
}

struct Inner {
    slots: Box<[UnsafeCell<Datagram>]>,
    head: AtomicUsize, // next slot to write (producer)
    tail: AtomicUsize, // next slot to read (consumer)
}

unsafe impl Sync for Inner {}
unsafe impl Send for Inner {}

pub struct Producer {
    q: Arc<Inner>,
}
pub struct Consumer {
    q: Arc<Inner>,
}

pub fn channel(capacity: usize) -> (Producer, Consumer) {
    let slots = (0..capacity)
        .map(|_| {
            UnsafeCell::new(Datagram {
                len: 0,
                arrival: 0,
                tag: 0,
                data: [0; SLOT_BYTES],
            })
        })
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let q = Arc::new(Inner {
        slots,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (Producer { q: q.clone() }, Consumer { q })
}

impl Producer {
    /// Gives the next free slot to fill, or `None` when the queue is full.
    /// Call `commit` after filling it.
    pub fn slot(&mut self) -> Option<&mut Datagram> {
        let head = self.q.head.load(Ordering::Relaxed);
        let tail = self.q.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= self.q.slots.len() {
            return None;
        }
        let i = head % self.q.slots.len();
        // SAFETY: only the producer touches slots in [tail+len .. head], and
        // the consumer never reads slot `head` before it is committed.
        Some(unsafe { &mut *self.q.slots[i].get() })
    }

    pub fn commit(&mut self) {
        let head = self.q.head.load(Ordering::Relaxed);
        self.q.head.store(head.wrapping_add(1), Ordering::Release);
    }
}

impl Consumer {
    /// Calls `f` for every queued datagram, oldest first.
    pub fn drain(&mut self, mut f: impl FnMut(&Datagram)) {
        let mut tail = self.q.tail.load(Ordering::Relaxed);
        let head = self.q.head.load(Ordering::Acquire);
        while tail != head {
            let i = tail % self.q.slots.len();
            // SAFETY: slot committed by the producer and not yet released.
            f(unsafe { &*self.q.slots[i].get() });
            tail = tail.wrapping_add(1);
            self.q.tail.store(tail, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_across_threads() {
        let (mut p, mut c) = channel(8);
        let t = std::thread::spawn(move || {
            let mut sent = 0u32;
            while sent < 10_000 {
                if let Some(s) = p.slot() {
                    s.tag = sent;
                    s.len = 4;
                    s.data[..4].copy_from_slice(&sent.to_le_bytes());
                    p.commit();
                    sent += 1;
                } else {
                    std::thread::yield_now();
                }
            }
        });
        let mut next = 0u32;
        while next < 10_000 {
            c.drain(|d| {
                assert_eq!(d.tag, next);
                assert_eq!(u32::from_le_bytes(d.data[..4].try_into().unwrap()), next);
                next += 1;
            });
        }
        t.join().unwrap();
    }

    #[test]
    fn full_queue_refuses() {
        let (mut p, _c) = channel(2);
        assert!(p.slot().is_some());
        p.commit();
        assert!(p.slot().is_some());
        p.commit();
        assert!(p.slot().is_none());
    }
}
