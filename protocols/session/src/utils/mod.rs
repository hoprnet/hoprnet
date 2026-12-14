pub mod skip_queue;

#[cfg(test)]
pub mod test;

use std::{
    cmp::Ordering,
    sync::Arc,
    time::{Duration, Instant},
};

use ringbuffer::{AllocRingBuffer, RingBuffer};

use crate::{
    errors::SessionError,
    protocol::{FrameId, Segment, SeqIndicator, SeqNum},
};

#[derive(Clone)]
pub(crate) struct RingBufferProducer<T>(Arc<parking_lot::FairMutex<AllocRingBuffer<T>>>);

impl<T> std::fmt::Debug for RingBufferProducer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RingBufferProducer").finish()
    }
}

impl<T> RingBufferProducer<T> {
    /// Pushes `item` into the ring buffer, returning `true` if there was capacity and `false`
    /// if the buffer was already full and an existing entry was overwritten.
    pub fn push(&mut self, item: T) -> bool {
        let mut rb = self.0.lock();
        let had_capacity = !rb.is_full();
        rb.enqueue(item);
        had_capacity
    }
}

#[derive(Debug)]
pub(crate) struct RingBufferView<T>(Arc<parking_lot::FairMutex<AllocRingBuffer<T>>>);

impl<T> Clone for RingBufferView<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> RingBufferView<T> {
    pub fn for_each<F: FnMut(&T)>(&self, mut f: F) {
        self.0.lock().iter().for_each(&mut f);
    }
}

impl<T: Clone> RingBufferView<T> {
    pub fn find<F: FnMut(&T) -> bool>(&self, mut predicate: F) -> Vec<T> {
        self.0.lock().iter().filter(|item| predicate(item)).cloned().collect()
    }
}

pub(crate) fn searchable_ringbuffer<T: Send + 'static>(capacity: usize) -> (RingBufferProducer<T>, RingBufferView<T>) {
    let rb = Arc::new(parking_lot::FairMutex::new(AllocRingBuffer::new(capacity)));
    (RingBufferProducer(rb.clone()), RingBufferView(rb))
}

const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Computes the deadline of the `n`-th retry of an operation expected to take `duration`.
///
/// The backoff grows exponentially with `n` by `base` and is capped at [`MAX_BACKOFF`]. The product
/// is computed in seconds as `f64` and checked *before* it is converted back to a [`Duration`]:
/// `Duration::mul_f64` panics when the product overflows or is NaN, so no such value may reach the
/// conversion. A positive product that a `Duration` cannot represent — an overflowing power of a
/// valid base included — becomes [`MAX_BACKOFF`], so exponent growth saturates at the cap instead
/// of collapsing back to the base rate. A product that is NaN or negative (a degenerate base)
/// falls back to `duration` itself, so a degenerate configuration merely retries at the base rate
/// instead of panicking the retry loop.
pub(crate) fn next_deadline_with_backoff(n: usize, base: f64, duration: Duration) -> Instant {
    let exponent = n.min((i32::MAX / 2) as usize) as i32 + 1;
    let backoff_secs = duration.as_secs_f64() * base.powi(exponent);
    let backoff = if backoff_secs.is_nan() || backoff_secs < 0.0 {
        duration
    } else {
        Duration::try_from_secs_f64(backoff_secs).unwrap_or(MAX_BACKOFF)
    };
    Instant::now() + backoff.min(MAX_BACKOFF)
}

#[derive(Debug, Copy, Clone, Eq)]
pub(crate) struct RetriedFrameId {
    pub frame_id: FrameId,
    pub retry_count: usize,
    max_retries: usize,
    /// When the frame first entered the retry pipeline; carried across retries, so [`Self::age`]
    /// measures total time in flight rather than time since the last resend.
    first_sent: std::time::Instant,
}

impl RetriedFrameId {
    pub fn no_retries(frame_id: FrameId) -> Self {
        Self {
            frame_id,
            retry_count: 1,
            max_retries: 1,
            first_sent: std::time::Instant::now(),
        }
    }

    pub fn with_retries(frame_id: FrameId, max_retries: usize) -> Self {
        Self {
            frame_id,
            retry_count: 1,
            max_retries,
            first_sent: std::time::Instant::now(),
        }
    }

    pub fn next(self) -> Option<Self> {
        if self.retry_count < self.max_retries {
            Some(Self {
                frame_id: self.frame_id,
                retry_count: self.retry_count + 1,
                max_retries: self.max_retries,
                first_sent: self.first_sent,
            })
        } else {
            None
        }
    }

    /// How long ago this frame first entered the retry pipeline.
    pub fn age(&self) -> std::time::Duration {
        self.first_sent.elapsed()
    }
}

impl PartialEq<Self> for RetriedFrameId {
    fn eq(&self, other: &Self) -> bool {
        self.frame_id.eq(&other.frame_id)
    }
}

impl PartialOrd<Self> for RetriedFrameId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RetriedFrameId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.frame_id.cmp(&other.frame_id)
    }
}

/// Helper function to segment `data` into segments of a given ` max_segment_size ` length.
/// All segments are tagged with the same `frame_id` and output into the given ` segments ` buffer.
pub fn segment_into<T: AsRef<[u8]>, E: Extend<Segment>>(
    data: T,
    max_segment_size: usize,
    frame_id: FrameId,
    segments: &mut E,
) -> crate::errors::Result<()> {
    if frame_id == 0 {
        return Err(SessionError::InvalidFrameId);
    }

    if max_segment_size == 0 {
        return Err(SessionError::IncorrectMessageLength);
    }

    let data = data.as_ref();

    let num_chunks = data.len().div_ceil(max_segment_size);
    if num_chunks > SeqNum::MAX as usize {
        return Err(SessionError::DataTooLong);
    }

    let chunks = data.chunks(max_segment_size);

    let seq_len = SeqIndicator::try_from(chunks.len() as SeqNum)?;
    segments.extend(chunks.enumerate().map(|(idx, data)| Segment {
        frame_id,
        seq_flags: seq_len,
        seq_idx: idx as u8,
        data: data.into(),
    }));

    Ok(())
}

/// Convenience wrapper for [`segment_into`] that allocates its own output buffer and returns it.
#[allow(unused)]
pub fn segment<T: AsRef<[u8]>>(data: T, max_segment_size: usize, frame_id: u32) -> crate::errors::Result<Vec<Segment>> {
    let mut out = Vec::with_capacity(data.as_ref().len().div_ceil(max_segment_size));
    segment_into(data, max_segment_size, frame_id, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use hex_literal::hex;

    use super::*;

    #[test]
    fn ring_buffer_producer_push_returns_false_when_overwriting() {
        let (mut tx, _rx) = searchable_ringbuffer::<u32>(2);
        assert!(tx.push(1));
        assert!(tx.push(2));
        assert!(!tx.push(3)); // buffer was full; oldest entry overwritten
    }

    #[test]
    fn segment_should_split_data_correctly() -> anyhow::Result<()> {
        let data = hex!("deadbeefcafebabe");

        let segments = segment(data, 3, 1)?;
        assert_eq!(3, segments.len());

        assert_eq!(hex!("deadbe"), segments[0].data.as_ref());
        assert_eq!(0, segments[0].seq_idx);
        assert_eq!(3, segments[0].seq_flags.seq_len());
        assert_eq!(1, segments[0].frame_id);

        assert_eq!(hex!("efcafe"), segments[1].data.as_ref());
        assert_eq!(1, segments[1].seq_idx);
        assert_eq!(3, segments[1].seq_flags.seq_len());
        assert_eq!(1, segments[1].frame_id);

        assert_eq!(hex!("babe"), segments[2].data.as_ref());
        assert_eq!(2, segments[2].seq_idx);
        assert_eq!(3, segments[2].seq_flags.seq_len());
        assert_eq!(1, segments[2].frame_id);

        Ok(())
    }

    #[test]
    fn next_deadline_with_backoff_must_not_panic_on_huge_or_degenerate_bases() {
        let duration = Duration::from_millis(200);

        // Growth a `Duration` cannot represent must cap at `MAX_BACKOFF`: a product that is finite
        // but too large (1.2^261 * 200 ms), and one that overflows `f64` into +infinity — a huge
        // base, or a valid base raised to a huge power.
        for (n, base) in [(260usize, 1.2f64), (2, 1e300), (1023, 2.0), (1, f64::INFINITY)] {
            let before = Instant::now();
            let capped = next_deadline_with_backoff(n, base, duration);
            let after = Instant::now();
            // Saturated at `MAX_BACKOFF`: the deadline is `MAX_BACKOFF` after the instant the call
            // observed, which lies between the two observations. The base-rate fallback the helper
            // used before this fix (about `duration`) fails this without any timing tolerance.
            assert!(
                capped >= before + MAX_BACKOFF && capped <= after + MAX_BACKOFF,
                "n={n}, base={base}: expected saturation at {MAX_BACKOFF:?}, got {:?}",
                capped.saturating_duration_since(before)
            );
        }

        // A degenerate base produces no meaningful product (NaN, or a negative one) and falls back
        // to the base duration instead of panicking.
        for (n, base) in [(1usize, f64::NAN), (0, -1.0)] {
            let at = next_deadline_with_backoff(n, base, duration);
            let waited = at.saturating_duration_since(Instant::now());
            assert!(
                waited <= duration,
                "a degenerate base must fall back to {duration:?}, got {waited:?}"
            );
        }
    }
}
