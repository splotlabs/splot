// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.3.1 `decode_partition` child-call expansion.

#![expect(
    clippy::inline_always,
    reason = "measured: the decoder walk recurses through each child push"
)]

use super::super::partition::PartitionType;
use super::super::partition_size::{BlockSize, h_partition_midsize};
use super::{
    BLOCK_8X32, BLOCK_32X8, ChromaRefGeometry, TilePartitionCall, TilePartitionFrameFacts,
    TilePartitionTraversalError, valid_subsize,
};

const MAX_CHILD_CALLS: usize = 4;

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TilePartitionChildCalls {
        calls: [TilePartitionCall; MAX_CHILD_CALLS],
        chroma_refs: [ChromaRefGeometry; MAX_CHILD_CALLS],
        len: usize,
    }
}
impl TilePartitionChildCalls {
    crate_getters! {
        fn new(fill: TilePartitionCall) -> Self => Self { calls: [fill; MAX_CHILD_CALLS], chroma_refs: [fill.own_chroma_ref(); MAX_CHILD_CALLS], len: 0 };
        pub fn as_slice(&self) -> &[TilePartitionCall] => &self.calls[..self.len];
        /// Inherited chroma reference block of each call in [`Self::as_slice`].
        pub fn chroma_refs(&self) -> &[ChromaRefGeometry] => &self.chroma_refs[..self.len];
    }
}

/// Sink for a partition's child calls in syntax order.
pub trait ChildCallSink {
    type Error: From<TilePartitionTraversalError>;
    fn push_call(
        &mut self,
        call: TilePartitionCall,
        chroma_ref: ChromaRefGeometry,
    ) -> Result<(), Self::Error>;
}

impl<
    E: From<TilePartitionTraversalError>,
    F: FnMut(TilePartitionCall, ChromaRefGeometry) -> Result<(), E>,
> ChildCallSink for F
{
    type Error = E;
    #[inline(always)]
    fn push_call(
        &mut self,
        call: TilePartitionCall,
        chroma_ref: ChromaRefGeometry,
    ) -> Result<(), E> {
        self(call, chroma_ref)
    }
}

impl ChildCallSink for TilePartitionChildCalls {
    type Error = TilePartitionTraversalError;
    fn push_call(
        &mut self,
        call: TilePartitionCall,
        chroma_ref: ChromaRefGeometry,
    ) -> Result<(), TilePartitionTraversalError> {
        let (Some(slot), Some(cslot)) = (
            self.calls.get_mut(self.len),
            self.chroma_refs.get_mut(self.len),
        ) else {
            return Err(super::TilePartitionTraversalErrorKind::TooManyChildCalls.into());
        };
        (*slot, *cslot, self.len) = (call, chroma_ref, self.len + 1);
        Ok(())
    }
}

struct ChildCallBuilder<'s, S: ChildCallSink> {
    calls: &'s mut S,
    template: TilePartitionCall,
    inherited_chroma_ref: ChromaRefGeometry,
    chroma_offset: bool,
}
impl<'s, S: ChildCallSink> ChildCallBuilder<'s, S> {
    #[inline(always)]
    fn new(
        calls: &'s mut S,
        call: TilePartitionCall,
        inherited_chroma_ref: ChromaRefGeometry,
        partition: PartitionType,
        sub_size: BlockSize,
        frame: &TilePartitionFrameFacts,
        chroma_offset: bool,
    ) -> Self {
        let sdp = super::extended_sdp_allowed_for_child(frame, call, partition, sub_size);
        let template = TilePartitionCall::child(
            call.r(),
            call.c(),
            call.b_size,
            Some(call.b_size),
            chroma_offset,
            call.has_chroma(),
            call.tree_type(),
            sdp,
            call.intra_region(),
        )
        .with_cfl_allowed_in_sdp(call.cfl_allowed_in_sdp());
        Self {
            calls,
            template,
            inherited_chroma_ref,
            chroma_offset,
        }
    }
    #[inline(always)]
    fn push(
        &mut self,
        row: usize,
        col: usize,
        b_size: BlockSize,
        hc: bool,
    ) -> Result<(), S::Error> {
        self.push_full(
            row,
            col,
            b_size,
            self.chroma_offset,
            hc,
            self.inherited_chroma_ref,
        )
    }
    #[inline(always)]
    fn push_full(
        &mut self,
        row: usize,
        col: usize,
        b_size: BlockSize,
        coff: bool,
        hc: bool,
        cref: ChromaRefGeometry,
    ) -> Result<(), S::Error> {
        self.calls
            .push_call(self.template.at_child(row, col, b_size, coff, hc), cref)
    }
}

#[derive(Clone, Copy)]
enum ChildAxis {
    Row,
    Col,
}
impl ChildAxis {
    crate_getters! {
        const fn offset(self, call: TilePartitionCall, scale: usize, step: usize) -> (usize, usize) => match self { Self::Row => (call.r() + scale * step, call.c()), Self::Col => (call.r(), call.c() + scale * step) };
    }
}

#[inline(always)]
fn push_two_way<S: ChildCallSink>(
    ch: &mut ChildCallBuilder<'_, S>,
    call: TilePartitionCall,
    sub: BlockSize,
    axis: ChildAxis,
    step: usize,
    hc_before: bool,
) -> Result<(), S::Error> {
    ch.push(call.r(), call.c(), sub, hc_before)?;
    let (row, col) = axis.offset(call, 1, step);
    ch.push(row, col, sub, call.has_chroma())
}

#[inline(always)]
fn push_three_way<S: ChildCallSink, const HORZ: bool>(
    ch: &mut ChildCallBuilder<'_, S>,
    call: TilePartitionCall,
    sub: BlockSize,
    frame: &TilePartitionFrameFacts,
    (hw, hh, coff, hc_before): (usize, usize, bool, bool),
) -> Result<(), S::Error> {
    use PartitionType as P;
    let (part, split_part) = if HORZ {
        (P::Horz3, P::Horz)
    } else {
        (P::Vert3, P::Vert)
    };
    let middle = h_partition_midsize(call.b_size).ok_or_else(|| {
        TilePartitionTraversalError::from(
            super::TilePartitionTraversalErrorKind::InvalidPartitionSubsize {
                partition: part,
                b_size: call.b_size.index(),
            },
        )
    })?;
    let (mc_block, mc_sub) = if HORZ {
        (BLOCK_8X32, frame.subsampling_x)
    } else {
        (BLOCK_32X8, frame.subsampling_y)
    };
    let mid_hc = call.b_size.index() == mc_block && call.has_chroma() && mc_sub;
    let (mr, mc) = if HORZ {
        (call.r() + (hh >> 1), call.c())
    } else {
        (call.r(), call.c() + (hw >> 1))
    };
    let mid_cref = if mid_hc {
        ChromaRefGeometry::new(mr, mc, valid_subsize(split_part, call.b_size)?)
    } else {
        ch.inherited_chroma_ref
    };
    let (m2r, m2c) = if HORZ { (mr, mc + hw) } else { (mr + hh, mc) };
    let (er, ec) = if HORZ {
        (call.r() + 3 * (hh >> 1), call.c())
    } else {
        (call.r(), call.c() + 3 * (hw >> 1))
    };
    ch.push(call.r(), call.c(), sub, hc_before)?;
    ch.push_full(
        mr,
        mc,
        middle,
        coff || mid_hc,
        hc_before && !mid_hc,
        mid_cref,
    )?;
    ch.push_full(m2r, m2c, middle, coff || mid_hc, hc_before, mid_cref)?;
    ch.push(er, ec, sub, call.has_chroma())
}

#[inline(always)]
fn push_four_way<S: ChildCallSink>(
    ch: &mut ChildCallBuilder<'_, S>,
    call: TilePartitionCall,
    sub: BlockSize,
    axis: ChildAxis,
    a_layout: bool,
    step: usize,
    hc_before: bool,
) -> Result<(), S::Error> {
    let split = match axis {
        ChildAxis::Row => PartitionType::Horz,
        ChildAxis::Col => PartitionType::Vert,
    };
    let big = valid_subsize(split, call.b_size)?;
    let med = valid_subsize(split, big)?;
    let (second, third, s3) = if a_layout {
        (med, big, 3)
    } else {
        (big, med, 5)
    };
    ch.push(call.r(), call.c(), sub, hc_before)?;
    let (r1, c1) = axis.offset(call, 1, step);
    ch.push(r1, c1, second, hc_before)?;
    let (r2, c2) = axis.offset(call, s3, step);
    ch.push(r2, c2, third, hc_before)?;
    let (r3, c3) = axis.offset(call, 7, step);
    ch.push(r3, c3, sub, call.has_chroma())
}

/// `call`'s child calls; `chroma_ref` is `call`'s own chroma reference block.
pub fn child_calls(
    call: TilePartitionCall,
    chroma_ref: ChromaRefGeometry,
    partition: PartitionType,
    sub_size: BlockSize,
    frame: &TilePartitionFrameFacts,
    chroma_offset: bool,
) -> Result<TilePartitionChildCalls, TilePartitionTraversalError> {
    let mut calls = TilePartitionChildCalls::new(call);
    child_calls_into(
        &mut calls,
        call,
        chroma_ref,
        partition,
        sub_size,
        frame,
        chroma_offset,
    )?;
    Ok(calls)
}

/// Pushes `call`'s § 5.20.3.1 child calls onto `sink` in syntax order.
#[inline(always)]
pub(crate) fn child_calls_into<S: ChildCallSink>(
    sink: &mut S,
    call: TilePartitionCall,
    chroma_ref: ChromaRefGeometry,
    partition: PartitionType,
    sub_size: BlockSize,
    frame: &TilePartitionFrameFacts,
    chroma_offset: bool,
) -> Result<(), S::Error> {
    use {ChildAxis as A, PartitionType as P};
    let (w4, h4) = (call.b_size.num_4x4_wide(), call.b_size.num_4x4_high());
    let (hw, hh, hc_before) = (w4 >> 1, h4 >> 1, call.has_chroma() && !chroma_offset);
    let mut ch = ChildCallBuilder::new(
        sink,
        call,
        chroma_ref,
        partition,
        sub_size,
        frame,
        chroma_offset,
    );
    match partition {
        P::None => Ok(()),
        P::Horz => push_two_way(&mut ch, call, sub_size, A::Row, hh, hc_before),
        P::Vert => push_two_way(&mut ch, call, sub_size, A::Col, hw, hc_before),
        P::Split => {
            let (row, col, hc, cref) = (
                call.r(),
                call.c(),
                call.has_chroma(),
                ch.inherited_chroma_ref,
            );
            ch.push_full(row, col, sub_size, false, hc, cref)?;
            ch.push_full(row, col + hw, sub_size, false, hc, cref)?;
            ch.push_full(row + hh, col, sub_size, false, hc, cref)?;
            ch.push_full(row + hh, col + hw, sub_size, false, hc, cref)
        }
        P::Horz3 => push_three_way::<S, true>(
            &mut ch,
            call,
            sub_size,
            frame,
            (hw, hh, chroma_offset, hc_before),
        ),
        P::Vert3 => push_three_way::<S, false>(
            &mut ch,
            call,
            sub_size,
            frame,
            (hw, hh, chroma_offset, hc_before),
        ),
        P::Horz4A | P::Horz4B => push_four_way(
            &mut ch,
            call,
            sub_size,
            A::Row,
            partition == P::Horz4A,
            h4 >> 3,
            hc_before,
        ),
        P::Vert4A | P::Vert4B => push_four_way(
            &mut ch,
            call,
            sub_size,
            A::Col,
            partition == P::Vert4A,
            w4 >> 3,
            hc_before,
        ),
    }
}
