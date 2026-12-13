// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Spare storage for the frame-sized plane buffers of one decode.

use std::sync::Mutex;

use crate::{PlaneBuf, plane_buf};
/// The plane storage one decode's retired workspaces leave for its next ones.
#[derive(Default)]
pub struct PlanePool {
    eight: Mutex<Vec<PlaneBuf<u8>>>,
    ten: Mutex<Vec<PlaneBuf<u16>>>,
    grain: Mutex<Vec<crate::film_grain::FilmGrainScratch>>,
}

impl core::fmt::Debug for PlanePool {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("PlanePool")
    }
}

impl PlanePool {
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
        spares.pop().unwrap_or_else(plane_buf)
    }

    pub(crate) fn recycle<T: PooledPlaneSamples>(&self, buffer: PlaneBuf<T>) {
        if buffer.capacity() == 0 {
            return;
        }
        if let Ok(mut spares) = T::spares(self).lock() {
            spares.push(buffer);
        }
    }

    pub(crate) fn take_grain(&self) -> crate::film_grain::FilmGrainScratch {
        self.grain
            .lock()
            .ok()
            .and_then(|mut spares| spares.pop())
            .unwrap_or_default()
    }

    pub(crate) fn recycle_grain(&self, scratch: crate::film_grain::FilmGrainScratch) {
        if let Ok(mut spares) = self.grain.lock() {
            spares.push(scratch);
        }
    }
}

/// Selects the pool half holding this sample depth's spares.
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
    use super::PlanePool;
    const TEST_SAMPLES: usize = 1 << 14;

    fn frame_sized() -> crate::PlaneBuf<u16> {
        crate::plane_buf::plane_buf_from(&vec![0; TEST_SAMPLES])
    }

    #[test]
    fn a_spare_returns_to_the_decode_that_retired_it() {
        let pool = PlanePool::default();
        pool.recycle(frame_sized());
        assert_eq!(pool.take::<u16>(TEST_SAMPLES).len(), TEST_SAMPLES);
    }

    #[test]
    fn concurrent_decodes_do_not_take_each_other_s_spares() {
        let decoding = PlanePool::default();
        let other_decode = PlanePool::default();
        decoding.recycle(frame_sized());

        assert!(
            other_decode.take::<u16>(TEST_SAMPLES).is_empty(),
            "a second decode must not be served from the first one's spares"
        );
        assert_eq!(
            decoding.take::<u16>(TEST_SAMPLES).len(),
            TEST_SAMPLES,
            "and the first decode still has its own"
        );
    }

    #[test]
    fn a_burst_reuses_small_and_large_planes_after_a_miss() {
        let pool = PlanePool::default();
        let medium_samples = 2 * TEST_SAMPLES;
        let mut medium = frame_sized();
        medium.resize(medium_samples, 0);
        let medium_address = medium.as_ptr();
        pool.recycle(medium);
        for _ in 1..64 {
            pool.recycle(frame_sized());
        }
        let samples = 3 * TEST_SAMPLES;
        let mut larger = pool.take::<u16>(samples);
        larger.resize(samples, 0);
        let address = larger.as_ptr();
        pool.recycle(larger);
        assert_eq!(pool.take::<u16>(samples).as_ptr(), address);
        assert_eq!(pool.take::<u16>(medium_samples).as_ptr(), medium_address);
        for _ in 0..62 {
            assert_eq!(pool.take::<u16>(TEST_SAMPLES).len(), TEST_SAMPLES);
        }
        assert!(pool.take::<u16>(TEST_SAMPLES).is_empty());
    }

    #[test]
    fn the_two_sample_depths_do_not_share_storage() {
        let pool = PlanePool::default();
        pool.recycle(frame_sized());
        assert!(pool.take::<u8>(TEST_SAMPLES).is_empty());
    }

    #[test]
    fn a_spare_of_the_wanted_length_is_preferred_over_a_merely_large_one() {
        let pool = PlanePool::default();
        let mut oversized = frame_sized();
        oversized.resize(TEST_SAMPLES * 2, 0);
        pool.recycle(oversized);
        pool.recycle(frame_sized());

        assert_eq!(pool.take::<u16>(TEST_SAMPLES).len(), TEST_SAMPLES);
    }
}
