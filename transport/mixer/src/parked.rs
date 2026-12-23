//! Wakers of senders parked on the capacity bound, shared by both mixer engines.

use std::{collections::HashMap, task::Waker};

/// Wakers of senders parked on the capacity bound, at most one per sender.
///
/// A sender is identified by an id that is unique within its channel. Re-polling a parked sender
/// replaces its entry in place, and a sender that goes away removes its entry, so the list is
/// bounded by the number of live senders however often they are polled while the channel is full.
#[derive(Default)]
pub(crate) struct ParkedSenders {
    wakers: HashMap<u64, Waker>,
}

impl ParkedSenders {
    /// Register `waker` for the sender `id`, replacing the waker it registered before, if any.
    pub(crate) fn park(&mut self, id: u64, waker: &Waker) {
        match self.wakers.get_mut(&id) {
            Some(existing) => existing.clone_from(waker),
            None => {
                self.wakers.insert(id, waker.clone());
            }
        }
    }

    /// Remove the entry of the sender `id`, if it has one.
    pub(crate) fn unpark(&mut self, id: u64) {
        // A sender woken by `wake_all` still has its `parked` flag set and calls this on its next
        // ready poll, when the map is usually empty. `HashMap::remove` hashes the key even then.
        if self.wakers.is_empty() {
            return;
        }
        self.wakers.remove(&id);
    }

    /// Wake every parked sender and clear the list. A no-op when it is empty.
    pub(crate) fn wake_all(&mut self) {
        // Keep this guard. The uniform channel's receiver calls `wake_all` for every item it yields,
        // and draining an empty `HashMap` is not free: without the guard the uniform channel
        // benchmarks were about 5% slower.
        if self.wakers.is_empty() {
            return;
        }
        for (_, waker) in self.wakers.drain() {
            waker.wake();
        }
    }

    /// Number of parked senders.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.wakers.len()
    }
}

/// A waker that counts how often it is woken, for the engines' parking tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::Waker,
    };

    use futures::task::ArcWake;

    pub(crate) struct WakeCounter(AtomicUsize);

    impl WakeCounter {
        pub(crate) fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl ArcWake for WakeCounter {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn counting_waker() -> (Arc<WakeCounter>, Waker) {
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = futures::task::waker(counter.clone());
        (counter, waker)
    }
}
