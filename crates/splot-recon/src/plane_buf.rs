// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Plane sample storage aligned to `PLANE_ALIGNMENT` bytes for zero-copy SIMD access.
#![allow(
    unsafe_code,
    reason = "views the aligned byte blocks as the sample slice they hold"
)]
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::ReconSample;
use core::{
    fmt,
    mem::MaybeUninit,
    ops::{Deref, DerefMut},
    ptr::NonNull,
};
use std::{collections::TryReserveError, marker::PhantomData, sync::Arc};

/// The byte alignment of every plane buffer's first sample and row stride.
pub const PLANE_ALIGNMENT: usize = 64;

#[must_use]
pub(crate) const fn plane_stride<T>(width: usize) -> Option<usize> {
    width.checked_next_multiple_of(PLANE_ALIGNMENT / size_of::<T>())
}

#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Block([MaybeUninit<u8>; PLANE_ALIGNMENT]);

/// Owned plane sample storage aligned to `PLANE_ALIGNMENT` bytes.
pub struct PlaneBuf<T> {
    blocks: Vec<Block>,
    len: usize,
    samples: PhantomData<T>,
}
impl<T> PlaneBuf<T> {
    crate::pub_getters! {
        "The number of samples held." #[must_use] const fn len(&self) -> usize => self.len;
        "Whether the buffer holds no sample." #[must_use] const fn is_empty(&self) -> bool => self.len == 0;
        "The number of samples the buffer holds without reallocating."
        #[must_use] const fn capacity(&self) -> usize => match size_of::<T>() { 0 => usize::MAX, sz => self.blocks.capacity() * (PLANE_ALIGNMENT / sz) };
    }
}
impl<T: ReconSample> PlaneBuf<T> {
    const SAMPLES_PER_BLOCK: usize = {
        assert!(
            size_of::<T>() > 0
                && PLANE_ALIGNMENT.is_multiple_of(size_of::<T>())
                && align_of::<T>() <= PLANE_ALIGNMENT
        );
        PLANE_ALIGNMENT / size_of::<T>()
    };
    const fn blocks_for(samples: usize) -> usize {
        samples.div_ceil(Self::SAMPLES_PER_BLOCK)
    }
    fn extra_blocks(&self, add: usize) -> usize {
        Self::blocks_for(self.len.saturating_add(add)).saturating_sub(self.blocks.len())
    }
    /// Whether an empty buffer now holds `len` zero samples in storage the allocator zeroed.
    fn try_zeroed(&mut self, len: usize, val: T) -> bool {
        let blocks = Self::blocks_for(len);
        if self.blocks.capacity() != 0 || val.to_u16() != 0 || blocks == 0 {
            return false;
        }
        let Ok(layout) = core::alloc::Layout::array::<Block>(blocks) else {
            return false;
        };
        unsafe {
            let ptr = std::alloc::alloc_zeroed(layout); // SAFETY: `blocks` is not zero, so the layout has a size.
            if ptr.is_null() {
                return false;
            }
            #[expect(clippy::cast_ptr_alignment, reason = "allocated with this alignment")]
            let raw = core::ptr::slice_from_raw_parts_mut(ptr.cast::<Block>(), blocks); // SAFETY: ptr came from alloc_zeroed(layout); splot-copy-ok: adopt zeroed allocation
            self.blocks = Box::from_raw(raw).into_vec();
        }
        self.len = len;
        true
    }
    /// Backs `add` samples after the held ones; the caller writes them before it raises `len`.
    fn grow(&mut self, add: usize) -> &mut [MaybeUninit<T>] {
        self.reserve_exact(add);
        let blocks = self.blocks.len() + self.extra_blocks(add);
        unsafe {
            self.blocks.set_len(blocks); // SAFETY: reserve_exact backs these blocks, and a block may stay uninitialized.
            let tail = self.blocks.as_mut_ptr().cast::<MaybeUninit<T>>();
            core::slice::from_raw_parts_mut(tail.add(self.len), add) // SAFETY: the blocks hold `len + add` samples.
        }
    }
    crate::pub_getters! {
        "The held samples." #[must_use] fn as_slice(&self) -> &[T] => self;
        "Reserves room for `additional` more samples." fn reserve_exact(&mut self, additional: usize) => self.blocks.reserve_exact(self.extra_blocks(additional));
        "Reserves room for `additional` more samples, reporting allocation failure." fn try_reserve_exact(&mut self, additional: usize) -> Result<(), TryReserveError> => self.blocks.try_reserve_exact(self.extra_blocks(additional));
        "Empties the buffer; capacity is kept." const fn clear(&mut self) => self.len = 0;
        "Shortens the buffer to `len` samples; capacity is kept." fn truncate(&mut self, len: usize) => self.len = self.len.min(len);
        "Resizes to `len` samples, filling new ones with `value`, reporting allocation failure."
        fn try_resize(&mut self, len: usize, value: T) -> Result<(), TryReserveError> => { if len > self.len && !self.try_zeroed(len, value) { self.try_reserve_exact(len - self.len)?; } self.resize(len, value); Ok(()) };
        "Resizes to `len` samples, filling new ones with `value`."
        fn resize(&mut self, len: usize, value: T) => { if len > self.len && !self.try_zeroed(len, value) { self.grow(len - self.len).fill(MaybeUninit::new(value)); } self.len = len; };
        "Appends a copy of `samples`."
        fn append_samples(&mut self, samples: &[T]) => { self.grow(samples.len()).write_copy_of_slice(samples); self.len += samples.len(); };
    }
}
macro_rules! impl_slice_deref {
    ($name:ident, $bound:path, |$s:ident| $d:expr, |$sm:ident| $dm:expr) => {
        impl<T: $bound> Deref for $name<T> { type Target = [T]; #[inline] fn deref(&$s) -> &[T] { $d } }
        impl<T: $bound> DerefMut for $name<T> { #[inline] fn deref_mut(&mut $sm) -> &mut [T] { $dm } }
    };
}
impl_slice_deref!(
    PlaneBuf,
    ReconSample,
    |self| unsafe { core::slice::from_raw_parts(self.blocks.as_ptr().cast::<T>(), self.len) }, // SAFETY: resize and append initialize each new sample before increasing the length of the aligned slice.
    |self| unsafe {
        core::slice::from_raw_parts_mut(self.blocks.as_mut_ptr().cast::<T>(), self.len)
    }  // SAFETY: as in `deref`, through the unique borrow of the blocks.
);
impl<T> Default for PlaneBuf<T> {
    fn default() -> Self {
        plane_buf()
    }
}
impl<T: ReconSample + fmt::Debug> fmt::Debug for PlaneBuf<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}
impl<T: ReconSample + PartialEq> PartialEq for PlaneBuf<T> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
impl<T: ReconSample + Eq> Eq for PlaneBuf<T> {}

/// An empty plane buffer; it allocates nothing.
#[must_use]
pub const fn plane_buf<T>() -> PlaneBuf<T> {
    PlaneBuf {
        blocks: Vec::new(),
        len: 0,
        samples: PhantomData,
    }
}
#[must_use]
pub(crate) fn plane_buf_from<T: ReconSample>(samples: &[T]) -> PlaneBuf<T> {
    let mut buf = plane_buf();
    buf.append_samples(samples);
    buf
}

/// Full-width plane rows lent exclusively by another owner's allocation; see `Self::lend`.
pub struct LentRows<T: 'static> {
    samples: NonNull<T>,
    len: usize,
    _lender: Option<Arc<dyn Send + Sync>>,
}
unsafe impl<T: Send + 'static> Send for LentRows<T> {} // SAFETY: the rows are reached only through `&self` / `&mut self`, as with an owned `&mut [T]`.
unsafe impl<T: Sync + 'static> Sync for LentRows<T> {} // SAFETY: a shared value gives only shared access to the rows, as a shared `&mut [T]` does.
impl<T: Copy> LentRows<T> {
    #[must_use]
    /// Lends `len` samples from `samples` while this value lives.
    /// # Safety
    /// The samples must be initialized and inside an allocation `lender` keeps alive.
    /// Safety: nothing else reads or writes them until then.
    pub unsafe fn lend(samples: NonNull<T>, len: usize, lender: Arc<dyn Send + Sync>) -> Self {
        Self {
            samples,
            len,
            _lender: Some(lender),
        }
    }
}
impl_slice_deref!(
    LentRows,
    Copy,
    |self| unsafe { core::slice::from_raw_parts(self.samples.as_ptr(), self.len) }, // SAFETY: `lend`'s caller keeps the `len` samples live and exclusive to this value, as `PlaneSamples` does for its own rows, and `&self` shares them.
    |self| unsafe { core::slice::from_raw_parts_mut(self.samples.as_ptr(), self.len) } // SAFETY: `lend`'s caller keeps the `len` samples live and exclusive to this value, as `PlaneSamples` does for its own rows, and `&mut self` is unique.
);
impl<T> fmt::Debug for LentRows<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LentRows({})", self.len)
    }
}

/// Coded rows and the buffer that holds them.
///
/// `rows` points into `owned`, or into a lender's allocation while `owned` has none. Every
/// method that may move the blocks of `owned` or reach them directly replaces `rows` before it returns.
pub(crate) struct PlaneSamples<T: 'static> {
    rows: LentRows<T>,
    owned: PlaneBuf<T>,
}
impl<T> fmt::Debug for PlaneSamples<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PlaneSamples({})", self.rows.len)
    }
}
impl<T: ReconSample> PlaneSamples<T> {
    fn coded_rows(owned: &mut PlaneBuf<T>, origin: usize, len: usize) -> LentRows<T> {
        LentRows {
            samples: NonNull::from(&mut owned[origin..origin + len]).cast::<T>(),
            len,
            _lender: None,
        }
    }
    pub(crate) fn owned(owned: PlaneBuf<T>) -> Self {
        let len = owned.len();
        Self::owned_coded(owned, 0, len)
    }
    pub(crate) fn owned_coded(mut owned: PlaneBuf<T>, origin: usize, len: usize) -> Self {
        let rows = Self::coded_rows(&mut owned, origin, len);
        Self { rows, owned }
    }
    #[inline]
    pub(crate) fn backing_len(&self) -> usize {
        if self.owned.capacity() == 0 {
            self.rows.len()
        } else {
            self.owned.len()
        }
    }
    pub(crate) fn with_backing_mut<R>(
        &mut self,
        origin: usize,
        len: usize,
        f: impl FnOnce(&mut [T]) -> R,
    ) -> R {
        if self.owned.capacity() == 0 {
            return f(&mut self.rows);
        }
        let res = f(&mut self.owned);
        self.rows = Self::coded_rows(&mut self.owned, origin, len);
        res
    }
    /// The backing from `lead` on, with its length; the coded rows become `len` samples from
    /// `origin` in it. `None` when they do not fit.
    pub(crate) fn backing_mut_for_publication(
        &mut self,
        lead: usize,
        origin: usize,
        len: usize,
    ) -> Option<(NonNull<T>, usize)> {
        let borrowed = self.owned.capacity() == 0;
        let total = self
            .backing_len()
            .checked_sub(if borrowed { 0 } else { lead })?;
        if origin.checked_add(len)? > total {
            return None;
        }
        let slice = if borrowed {
            &mut self.rows[..]
        } else {
            &mut self.owned[lead..]
        };
        let base = NonNull::from(slice).cast::<T>();
        self.rows.samples = NonNull::new(base.as_ptr().wrapping_add(origin))?;
        self.rows.len = len;
        Some((base, total))
    }
    pub(crate) fn lent(rows: LentRows<T>) -> Self {
        Self {
            rows,
            owned: plane_buf(),
        }
    }
    pub(crate) fn lent_addr(&self) -> Option<usize> {
        (self.owned.capacity() == 0 && !self.rows.is_empty()).then(|| self.rows.as_ptr().addr())
    }
    pub(crate) fn take(&mut self) -> PlaneBuf<T> {
        let Self { rows, owned } = core::mem::replace(self, Self::owned(plane_buf()));
        drop(rows);
        owned
    }
}
impl_slice_deref!(PlaneSamples, Copy, |self| &self.rows, |self| &mut self.rows);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plane_buffers_align_resize_and_hand_back_storage() {
        fn check_zero<T: ReconSample + fmt::Debug + PartialEq>(fill: T) {
            let mut s = plane_buf();
            s.resize(PLANE_ALIGNMENT, fill);
            s.truncate(7);
            s.resize(3 * PLANE_ALIGNMENT, T::default());
            assert_eq!(&s[..7], &[fill; 7]);
            assert!(s[7..].iter().all(|&x| x == T::default()));
        }
        for len in [1usize, 63, 4096, 1 << 20] {
            let (mut b8, mut b16) = (plane_buf::<u8>(), plane_buf::<u16>());
            b8.resize(len, 0);
            b16.resize(len, 0);
            b16.resize(len * 3, 0);
            assert_eq!(
                (
                    b8.as_ptr() as usize % PLANE_ALIGNMENT,
                    b16.as_ptr() as usize % PLANE_ALIGNMENT
                ),
                (0, 0)
            );
        }
        assert_eq!(plane_buf_from(&[1u8, 2, 3]).as_slice(), &[1, 2, 3]);
        check_zero(73u8);
        check_zero(733u16);
        let mut buf: PlaneBuf<u16> = plane_buf();
        buf.resize(130, 3);
        let addr = buf.as_ptr().addr();
        let mut s = PlaneSamples::owned(buf);
        (s[0], s[129]) = (7, 9);
        assert_eq!(s.lent_addr(), None);
        let back = s.take();
        assert_eq!(
            (back.as_ptr().addr(), back[0], back[1], back[129]),
            (addr, 7, 3, 9)
        );
        assert!(s.is_empty() && s.take().is_empty());
        let mut again = PlaneSamples::owned(back);
        again[1] = 5;
        let back = again.take();
        assert_eq!((back.as_ptr().addr(), &back[..2]), (addr, &[7, 5][..]));
        let filled = || {
            let mut b = plane_buf::<u8>();
            b.resize(64, 1);
            PlaneSamples::owned(b)
        };
        let mut s = filled();
        s[63] = 2;
        drop(s);
        for plane_first in [true, false] {
            let mut s = filled();
            s[63] = 2;
            let back = s.take();
            if plane_first {
                drop(s);
                assert_eq!(back[63], 2);
                drop(back);
            } else {
                assert_eq!(back[63], 2);
                drop(back);
                assert!(s.is_empty());
                drop(s);
            }
        }
        drop(PlaneSamples::<u16>::owned(plane_buf()));
        let mut empty = PlaneSamples::<u16>::owned(plane_buf());
        assert!(empty.take().is_empty() && empty.lent_addr().is_none());
        let mut ten: PlaneBuf<u16> = plane_buf();
        ten.resize(5, 7);
        ten.truncate(2);
        ten.resize(40, 9);
        ten.append_samples(&[1, 2]);
        let mut want = vec![7u16, 7];
        want.resize(40, 9);
        want.extend_from_slice(&[1, 2]); // splot-copy-ok: test expected vec
        assert_eq!(ten.as_slice(), want.as_slice());
        assert!(
            ten.capacity() >= 42 && ten.try_reserve_exact(1000).is_ok() && ten.capacity() >= 1042
        );
    }
}
