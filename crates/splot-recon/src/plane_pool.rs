// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Spare storage for the frame-sized plane buffers of one decode.

use crate::{PlaneBuf, plane_buf};
use std::sync::Mutex;

/// The plane storage one decode's retired workspaces leave for its next ones.
#[derive(Default)]
pub struct PlanePool {
    eight: Mutex<Vec<PlaneBuf<u8>>>,
    ten: Mutex<Vec<PlaneBuf<u16>>>,
    grain: Mutex<Vec<crate::film_grain::FilmGrainScratch>>,
}
impl core::fmt::Debug for PlanePool {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PlanePool")
    }
}
impl PlanePool {
    pub(crate) fn take<T: PooledPlaneSamples>(&self, n: usize) -> PlaneBuf<T> {
        let Ok(mut sp) = T::spares(self).lock() else {
            return plane_buf();
        };
        if let Some(i) = sp
            .iter()
            .position(|s| s.len() == n)
            .or_else(|| sp.iter().position(|s| s.capacity() >= n))
        {
            return sp.swap_remove(i);
        }
        sp.pop().unwrap_or_else(plane_buf)
    }
    pub(crate) fn recycle<T: PooledPlaneSamples>(&self, buf: PlaneBuf<T>) {
        if buf.capacity() != 0
            && let Ok(mut sp) = T::spares(self).lock()
        {
            sp.push(buf);
        }
    }
    pub(crate) fn take_grain(&self) -> crate::film_grain::FilmGrainScratch {
        self.grain
            .lock()
            .ok()
            .and_then(|mut s| s.pop())
            .unwrap_or_default()
    }
    pub(crate) fn recycle_grain(&self, s: crate::film_grain::FilmGrainScratch) {
        if let Ok(mut sp) = self.grain.lock() {
            sp.push(s);
        }
    }
}

/// Selects the pool half holding this sample depth's spares.
#[doc(hidden)]
pub trait PooledPlaneSamples: Sized {
    fn spares(pool: &PlanePool) -> &Mutex<Vec<PlaneBuf<Self>>>;
}
macro_rules! impl_pooled {
    ($($t:ty => $f:ident),+) => { $(impl PooledPlaneSamples for $t { fn spares(pool: &PlanePool) -> &Mutex<Vec<PlaneBuf<Self>>> { &pool.$f } })+ };
}
impl_pooled!(u8 => eight, u16 => ten);

#[cfg(test)]
mod tests {
    use super::PlanePool;
    const TEST_SAMPLES: usize = 1 << 14;
    fn frame_sized() -> crate::PlaneBuf<u16> {
        crate::plane_buf::plane_buf_from(&vec![0; TEST_SAMPLES])
    }

    #[test]
    fn pool_recycles_isolates_depths_and_prefers_matching_len() {
        let (pool, other) = (PlanePool::default(), PlanePool::default());
        pool.recycle(frame_sized());
        assert!(
            other.take::<u16>(TEST_SAMPLES).is_empty() && pool.take::<u8>(TEST_SAMPLES).is_empty()
        );
        assert_eq!(pool.take::<u16>(TEST_SAMPLES).len(), TEST_SAMPLES);
        let mut med = frame_sized();
        med.resize(2 * TEST_SAMPLES, 0);
        let med_ptr = med.as_ptr();
        pool.recycle(med);
        for _ in 1..64 {
            pool.recycle(frame_sized());
        }
        let mut big = pool.take::<u16>(3 * TEST_SAMPLES);
        big.resize(3 * TEST_SAMPLES, 0);
        let big_ptr = big.as_ptr();
        pool.recycle(big);
        assert_eq!(
            (
                pool.take::<u16>(3 * TEST_SAMPLES).as_ptr(),
                pool.take::<u16>(2 * TEST_SAMPLES).as_ptr()
            ),
            (big_ptr, med_ptr)
        );
        for _ in 0..62 {
            assert_eq!(pool.take::<u16>(TEST_SAMPLES).len(), TEST_SAMPLES);
        }
        assert!(pool.take::<u16>(TEST_SAMPLES).is_empty());
        let mut over = frame_sized();
        over.resize(TEST_SAMPLES * 2, 0);
        pool.recycle(over);
        pool.recycle(frame_sized());
        assert_eq!(pool.take::<u16>(TEST_SAMPLES).len(), TEST_SAMPLES);
    }
}
