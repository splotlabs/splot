// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The rows the vector kernels of both sample sizes walk: each block's window rows and output rows validated once, then handed out as whole rows, so no load or store of a row checks its index.

#![expect(clippy::inline_always, reason = "measured strip-kernel row helpers")]

use super::block::Block;
use core::num::NonZeroU32;
use core::slice::{ChunksExact, ChunksExactMut};

#[inline(always)]
pub(super) fn span(stride: usize, n: usize) -> Option<(NonZeroU32, u16)> {
    let stride = NonZeroU32::new(u32::try_from(stride).ok()?)?;
    Some((stride, u16::try_from(n.wrapping_sub(1)).ok()?))
}

#[inline(always)]
pub(super) fn rows<T>(
    data: &[T],
    at: usize,
    (stride, n): (NonZeroU32, u16),
    len: usize,
) -> Option<(ChunksExact<'_, T>, &[T])> {
    let stride = stride.get() as usize;
    let span = usize::from(n) * stride;
    let (body, last) = data.get(at..)?.get(..span + len)?.split_at_checked(span)?;
    Some((body.chunks_exact(stride), last))
}

#[inline(always)]
pub(crate) fn rows_mut<T>(
    data: &mut [T],
    at: usize,
    stride: usize,
    len: usize,
    n: usize,
) -> Option<(ChunksExactMut<'_, T>, &mut [T])> {
    let (stride, n) = span(stride, n)?;
    let stride = stride.get() as usize;
    let span = usize::from(n) * stride;
    let (body, last) = data
        .get_mut(at..)?
        .get_mut(..span + len)?
        .split_at_mut_checked(span)?;
    (stride >= len).then(|| (body.chunks_exact_mut(stride), last))
}

#[inline(always)]
pub(super) fn store_pair<T: Copy, const N: usize>(a: &mut [T], b: &mut [T], lanes: [T; N]) {
    for (row, lanes) in [a, b].into_iter().zip(lanes.as_chunks::<4>().0) {
        if let Some(slot) = row.first_chunk_mut::<4>() {
            *slot = *lanes;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn store_8<T: Copy>(a: &mut [T], b: Option<&mut [T]>, values: [T; 8]) {
    match (b, a.first_chunk_mut::<8>()) {
        (Some(b), _) => store_pair(a, b, values),
        (None, Some(slot)) => *slot = values,
        (None, None) => {}
    }
}

pub(super) trait Out {
    const PUT: bool;
    const AVERAGE: bool = false;
    type Row<'r>
    where
        Self: 'r;
    type Rows<'r>: Iterator<Item = Self::Row<'r>>
    where
        Self: 'r;
    fn forward(&self) -> i32 {
        8
    }
    fn rows(&mut self, col: usize, len: usize, n: usize)
    -> Option<(Self::Rows<'_>, Self::Row<'_>)>;
}

#[cfg(target_arch = "x86_64")]
macro_rules! row_outs {
    ($trait:ident, $row:ident; $($out:ty => |$p:pat_param| $val:expr;)*) => {
        trait $trait: Out {
            fn row<'r>(row: Self::Row<'r>) -> $row<'r> where Self: 'r;
        }
        $(impl $trait for $out {
            #[inline(always)]
            fn row<'r>($p: Self::Row<'r>) -> $row<'r> where Self: 'r { $val }
        })*
    };
}
#[cfg(target_arch = "x86_64")]
pub(super) use row_outs;

pub(super) struct Strided<'a, T, const PUT: bool> {
    pub(super) output: &'a mut [T],
    pub(super) stride: usize,
}

pub(super) type Put<'a, T> = Strided<'a, T, true>;
pub(super) type Prep<'a, P> = Strided<'a, P, false>;

impl<T, const PUT: bool> Out for Strided<'_, T, PUT> {
    const PUT: bool = PUT;
    type Row<'r>
        = &'r mut [T]
    where
        Self: 'r;
    type Rows<'r>
        = ChunksExactMut<'r, T>
    where
        Self: 'r;
    #[inline(always)]
    fn rows(
        &mut self,
        col: usize,
        len: usize,
        n: usize,
    ) -> Option<(Self::Rows<'_>, Self::Row<'_>)> {
        rows_mut(self.output, col, self.stride, len, n)
    }
}

pub(super) struct Average<'a, P, T> {
    pub(super) pred0: &'a [P],
    pub(super) w: usize,
    pub(super) forward: i32,
    pub(super) output: &'a mut [T],
    pub(super) stride: usize,
}

impl<P, T> Out for Average<'_, P, T> {
    const PUT: bool = false;
    const AVERAGE: bool = true;
    type Row<'r>
        = (&'r [P], &'r mut [T])
    where
        Self: 'r;
    type Rows<'r>
        = core::iter::Zip<ChunksExact<'r, P>, ChunksExactMut<'r, T>>
    where
        Self: 'r;
    #[inline(always)]
    fn forward(&self) -> i32 {
        self.forward
    }
    #[inline(always)]
    fn rows(
        &mut self,
        col: usize,
        len: usize,
        n: usize,
    ) -> Option<(Self::Rows<'_>, Self::Row<'_>)> {
        let (first, first_last) = rows(self.pred0, col, span(self.w, n)?, len)?;
        let (output, last) = rows_mut(self.output, col, self.stride, len, n)?;
        Some((first.zip(output), (first_last, last)))
    }
}

#[inline(always)]
pub(super) fn strips<T, X: Copy, Y, O: Out, const V: usize>(
    block: &Block<'_, T>,
    out: &mut O,
    (n, reach): (usize, usize),
    zero: X,
    line: impl Fn(&[T]) -> Option<X>,
    vertical: impl Fn(usize, &[X; 8], X) -> Y,
    mut emit: impl FnMut(O::Row<'_>, Y),
) {
    let period = 2 * V;
    let Some((stride, rows)) = span(block.stride, block.h) else {
        return;
    };
    let stride = stride.get() as usize;
    let (head, body) = ((period.max(1) - 1) * stride, usize::from(rows) * stride);
    if stride < reach {
        return;
    }
    for col in (0..block.w).step_by(n).map(|col| col.min(block.w - n)) {
        let Some((head, source)) = block
            .source
            .get(block.origin + col..)
            .and_then(|strip| strip.get(..head + body + reach)?.split_at_checked(head))
        else {
            return;
        };
        let Some((source, last)) = source.split_at_checked(body) else {
            return;
        };
        let source = source.chunks_exact(stride);
        let Some((targets, target)) = out.rows(col, n, block.h) else {
            return;
        };
        if V == 0 {
            for (row, target) in source.zip(targets) {
                let Some(values) = line(row) else { return };
                emit(target, vertical(0, &[zero; 8], values));
            }
            if let Some(values) = line(last) {
                emit(target, vertical(0, &[zero; 8], values));
            }
            continue;
        }
        let mut head = head.chunks_exact(stride);
        let mut ring = [zero; 8];
        unroll!(k < period - 1, [0 1 2 3 4 5 6] => {
            let Some(values) = head.next().and_then(&line) else { return };
            ring[k] = values;
        });
        let (mut rows, mut final_row) = (source.zip(targets), Some((last, target)));
        while let Some((row, next_target)) = rows.next().or_else(|| final_row.take()) {
            let Some(next) = line(row) else { return };
            emit(next_target, vertical(0, &ring, next));
            ring = core::array::from_fn(|k| if k + 2 < period { ring[k + 1] } else { next });
        }
    }
}

#[inline(always)]
pub(super) fn pairs<T, X: Copy, Y, O: Out, const V: usize>(
    block: &Block<'_, T>,
    out: &mut O,
    reach: usize,
    zero: X,
    line: impl Fn(&[T], &[T]) -> Option<X>,
    vertical: impl Fn(&[X; 4], X) -> Y,
    mut emit: impl FnMut(O::Row<'_>, O::Row<'_>, Y),
) {
    let Some(span) = span(2 * block.stride, block.h / 2 + V) else {
        return;
    };
    let stride = block.stride;
    let tail = if V == 0 { stride + reach } else { reach };
    let Some((mut source, last)) = rows(block.source, block.origin, span, tail) else {
        return;
    };
    if stride < reach {
        return;
    }
    let last = (
        last,
        if V == 0 {
            last.get(stride..)
        } else {
            Some(last)
        },
    );
    let Some((mut targets, target)) = out.rows(0, 4, block.h) else {
        return;
    };
    let mut pair = || match source.next() {
        Some(rows) => line(rows, rows.get(stride..)?),
        None => line(last.0, last.1?),
    };
    let (mut ring, mut target) = ([zero; 4], Some(target));
    unroll!(k < V, [0 1 2 3] => {
        let Some(values) = pair() else { return };
        ring[k] = values;
    });
    while let (Some(a), Some(b)) = (targets.next(), targets.next().or_else(|| target.take())) {
        let Some(next) = pair() else { return };
        emit(a, b, vertical(&ring, next));
        ring = core::array::from_fn(|k| if k + 1 < V { ring[k + 1] } else { next });
    }
}

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{__m256i, _mm256_setzero_si256};

#[cfg(target_arch = "x86_64")]
macro_rules! by_taps {
    ($n:expr, |$k:ident| $body:expr) => {
        match $n {
            1 => {
                const $k: usize = 1;
                $body
            }
            2 => {
                const $k: usize = 2;
                $body
            }
            3 => {
                const $k: usize = 3;
                $body
            }
            _ => {
                const $k: usize = 4;
                $body
            }
        }
    };
}
#[cfg(target_arch = "x86_64")]
pub(super) use by_taps;

#[cfg(target_arch = "x86_64")]
thread_local! {
    static AVX2_STAGE: core::cell::RefCell<Vec<__m256i>> = const { core::cell::RefCell::new(Vec::new()) };
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn with_avx2_stage<R>(len: usize, f: impl FnOnce(&mut [__m256i]) -> R) -> R {
    AVX2_STAGE.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < len {
            buf.resize(len, _mm256_setzero_si256());
        }
        f(&mut buf[..len])
    })
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(super) fn drive_v<O: Out, const W: usize, const N: usize, const V: usize, const OFF: usize>(
    stage: &[__m256i],
    (col, h): (usize, usize),
    out: &mut O,
    mut ring: [__m256i; N],
    mut step: impl FnMut(&mut [__m256i; N], O::Row<'_>, __m256i, bool),
) {
    let head_len = 2 * V - OFF;
    let (Some((head, tail)), Some((targets, last))) =
        (stage.split_at_checked(head_len), out.rows(col, W, h))
    else {
        return;
    };
    let Some((&last_next, body)) = tail.split_last() else {
        return;
    };
    for (slot, &val) in ring.iter_mut().zip(head) {
        *slot = val;
    }
    for (&next, row) in body.iter().zip(targets) {
        step(&mut ring, row, next, true);
    }
    step(&mut ring, last, last_next, false);
}
