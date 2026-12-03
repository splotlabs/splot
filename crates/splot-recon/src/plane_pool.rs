// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Spare storage for the frame-sized plane buffers of one decode.
//!
//! A scheduled frame holds two workspaces at once: the reconstruction target and
//! the frame its frontier seals, deblocks and filters in place. Neither can be
//! handed on by its creator: above a frame-pipelining
//! depth of one the last owner is whichever filter job finishes last, which is
//! not known until it does, so a refcounted owner is what the pipeline needs.
//!
//! One pool serves one decode, so concurrent decodes neither compete for each
//! other's spares nor thrash them against a different frame size.

use std::sync::Mutex;

use crate::{PlaneBuf, plane_buf};
/// Spare buffers held per sample depth.
///
/// One workspace is three buffers and a frame in flight holds up to three
/// workspaces. Sixteen workspaces cover a ten-worker pipeline, so retired
/// buffers are kept instead of freed and allocated again; peak RSS is unchanged
/// because the spares never exceed the peak in flight.
const MAX_SPARE_BUFFERS: usize = 48;

/// Buffers below this are tile- or test-sized rather than frame-sized, and
/// pooling them would only crowd out the ones worth keeping.
const MIN_POOLED_SAMPLES: usize = 1 << 14;

/// The plane storage one decode's retired workspaces leave for its next ones.
#[derive(Default)]
pub struct PlanePool {
    eight: Mutex<Vec<PlaneBuf<u8>>>,
    ten: Mutex<Vec<PlaneBuf<u16>>>,
}

impl core::fmt::Debug for PlanePool {
    /// Names the pool without locking it or printing a frame of samples.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("PlanePool")
    }
}

impl PlanePool {
    /// Takes a spare buffer holding at least `samples`, or an empty one.
    ///
    /// A spare that is already `samples` long is worth much more than one that
    /// is merely large enough: the caller's `resize` then writes nothing. See
    /// [`Self::recycle`]. If a full pool misses, release its smallest buffers.
    /// The larger spares can still serve other planes of the new frame.
    pub(crate) fn take<T: PooledPlaneSamples>(&self, samples: usize) -> PlaneBuf<T> {
        let Ok(mut spares) = T::spares(self).lock() else {
            return plane_buf();
        };
        if let Some(index) = spares
            .iter()
            .position(|spare| spare.len() == samples)
            .or_else(|| spares.iter().position(|spare| spare.capacity() >= samples))
        {
            return spares.swap_remove(index);
        }
        if spares.len() == MAX_SPARE_BUFFERS
            && let Some(smallest) = spares.iter().map(PlaneBuf::capacity).min()
        {
            let retired: Vec<_> = spares
                .extract_if(.., |spare| spare.capacity() == smallest)
                .collect();
            drop(spares);
            drop(retired);
        }
        plane_buf()
    }

    /// Offers `buffer` back, keeping it only while there is room.
    ///
    /// The samples stay in place rather than being cleared. A workspace writes
    /// every sample it later reads -- that is what makes the retiring hand-off
    /// this pool serves alongside sound -- so clearing here would only add a
    /// multi-megabyte `resize` fill to the next frame that takes the buffer.
    pub(crate) fn recycle<T: PooledPlaneSamples>(&self, buffer: PlaneBuf<T>) {
        if buffer.capacity() < MIN_POOLED_SAMPLES {
            return;
        }
        if let Ok(mut spares) = T::spares(self).lock()
            && spares.len() < MAX_SPARE_BUFFERS
        {
            spares.push(buffer);
        }
    }
}

/// Selects the pool half holding this sample depth's spares.
///
/// Rust has neither generic fields nor generic statics, and [`crate::ReconSample`]
/// is sealed over exactly `u8` and `u16`, so this closed two-way dispatch is the
/// whole of the mechanism.
#[doc(hidden)]
pub trait PooledPlaneSamples: Sized {
    fn spares(pool: &PlanePool) -> &Mutex<Vec<PlaneBuf<Self>>>;
}

impl PooledPlaneSamples for u8 {
    fn spares(pool: &PlanePool) -> &Mutex<Vec<PlaneBuf<Self>>> {
        &pool.eight
    }
}

impl PooledPlaneSamples for u16 {
    fn spares(pool: &PlanePool) -> &Mutex<Vec<PlaneBuf<Self>>> {
        &pool.ten
    }
}

#[cfg(test)]
mod tests {
    use super::{MIN_POOLED_SAMPLES, PlanePool};

    fn frame_sized() -> crate::PlaneBuf<u16> {
        crate::plane_buf::plane_buf_from(&vec![0; MIN_POOLED_SAMPLES])
    }

    #[test]
    fn a_spare_returns_to_the_decode_that_retired_it() {
        let pool = PlanePool::default();
        pool.recycle(frame_sized());
        assert_eq!(
            pool.take::<u16>(MIN_POOLED_SAMPLES).len(),
            MIN_POOLED_SAMPLES
        );
    }

    #[test]
    fn concurrent_decodes_do_not_take_each_other_s_spares() {
        let decoding = PlanePool::default();
        let other_decode = PlanePool::default();
        decoding.recycle(frame_sized());

        assert!(
            other_decode.take::<u16>(MIN_POOLED_SAMPLES).is_empty(),
            "a second decode must not be served from the first one's spares"
        );
        assert_eq!(
            decoding.take::<u16>(MIN_POOLED_SAMPLES).len(),
            MIN_POOLED_SAMPLES,
            "and the first decode still has its own"
        );
    }

    #[test]
    fn a_full_pool_keeps_a_larger_plane_after_a_miss() {
        let pool = PlanePool::default();
        let medium_samples = 2 * MIN_POOLED_SAMPLES;
        let mut medium = frame_sized();
        medium.resize(medium_samples, 0);
        let medium_address = medium.as_ptr();
        pool.recycle(medium);
        for _ in 1..super::MAX_SPARE_BUFFERS {
            pool.recycle(frame_sized());
        }
        let samples = 3 * MIN_POOLED_SAMPLES;
        let mut larger = pool.take::<u16>(samples);
        larger.resize(samples, 0);
        let address = larger.as_ptr();
        pool.recycle(larger);
        assert_eq!(pool.take::<u16>(samples).as_ptr(), address);
        assert_eq!(pool.take::<u16>(medium_samples).as_ptr(), medium_address);
    }

    #[test]
    fn the_two_sample_depths_do_not_share_storage() {
        let pool = PlanePool::default();
        pool.recycle(frame_sized());
        assert!(pool.take::<u8>(MIN_POOLED_SAMPLES).is_empty());
    }

    #[test]
    fn a_spare_of_the_wanted_length_is_preferred_over_a_merely_large_one() {
        let pool = PlanePool::default();
        let mut oversized = frame_sized();
        oversized.resize(MIN_POOLED_SAMPLES * 2, 0);
        pool.recycle(oversized);
        pool.recycle(frame_sized());

        assert_eq!(
            pool.take::<u16>(MIN_POOLED_SAMPLES).len(),
            MIN_POOLED_SAMPLES
        );
    }
}
