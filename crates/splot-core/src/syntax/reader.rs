// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Internal zero-cost wrapper pairing a [`BitReader`] with a [`SyntaxObserver`].

use crate::bitio::BitReader;
use crate::error::{ByteAlignmentErrorKind, Error, Result};
use crate::span::{BitOffset, BitSpan, ByteOffset};
use crate::syntax::{
    ScopeKind, SyntaxDescriptor, SyntaxErrorRef, SyntaxFieldAbsent, SyntaxFieldRead,
    SyntaxObserver, SyntaxValue,
};

pub(crate) struct SyntaxReader<'r, 'a, O: SyntaxObserver + ?Sized> {
    reader: &'r mut BitReader<'a>,
    origin_abs_bit: u64,
    observer: &'r mut O,
}

impl<'a> SyntaxReader<'_, 'a, crate::syntax::NoopObserver> {
    #[inline]
    pub(crate) fn with_noop<R>(
        reader: &mut BitReader<'a>,
        f: impl FnOnce(&mut SyntaxReader<'_, 'a, crate::syntax::NoopObserver>) -> R,
    ) -> R {
        let mut noop = crate::syntax::NoopObserver;
        let mut sr = SyntaxReader::new(reader, &mut noop);
        f(&mut sr)
    }
}

impl<'r, 'a, O: SyntaxObserver + ?Sized> SyntaxReader<'r, 'a, O> {
    #[inline]
    pub(crate) fn new(reader: &'r mut BitReader<'a>, observer: &'r mut O) -> Self {
        let origin_abs_bit = reader.abs_bit_offset();
        Self {
            reader,
            origin_abs_bit,
            observer,
        }
    }

    #[inline]
    pub(crate) fn with_origin(
        reader: &'r mut BitReader<'a>,
        origin_abs_bit: u64,
        observer: &'r mut O,
    ) -> Self {
        Self {
            reader,
            origin_abs_bit,
            observer,
        }
    }

    #[inline]
    pub(crate) const fn rel_bit(&self) -> u64 {
        self.reader
            .abs_bit_offset()
            .saturating_sub(self.origin_abs_bit)
    }

    #[inline]
    pub(crate) fn reader(&self) -> &BitReader<'a> {
        self.reader
    }

    #[inline]
    pub(crate) fn reader_mut(&mut self) -> &mut BitReader<'a> {
        self.reader
    }

    #[inline]
    pub(crate) fn observer_mut(&mut self) -> &mut O {
        self.observer
    }

    #[inline]
    pub(crate) const fn byte_offset(&self) -> ByteOffset {
        self.reader.byte_offset()
    }

    #[inline]
    pub(crate) const fn bit_offset(&self) -> BitOffset {
        self.reader.bit_offset()
    }

    #[inline]
    pub(crate) const fn is_byte_aligned(&self) -> bool {
        self.reader.is_byte_aligned()
    }

    #[inline]
    pub(crate) fn remaining_bits(&self) -> u64 {
        self.reader.remaining_bits()
    }

    #[inline]
    pub(crate) fn consumed_bits(&self) -> u64 {
        self.reader.consumed_bits()
    }

    #[inline]
    fn in_scope<T>(
        &mut self,
        scope: ScopeKind,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        if self.observer.is_noop() {
            return f(self);
        }
        self.observer.enter_scope(scope);
        let result = f(self);
        self.observer.exit_scope();
        result
    }

    #[inline]
    pub(crate) fn in_struct<T>(
        &mut self,
        name: &'static str,
        spec_section: Option<&'static str>,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.in_scope(ScopeKind::Structure { name, spec_section }, f)
    }

    #[inline]
    pub(crate) fn in_loop_item<T>(
        &mut self,
        name: &'static str,
        index: usize,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.in_scope(ScopeKind::LoopItem { name, index }, f)
    }

    #[inline]
    pub(crate) const fn pos(&self) -> (u64, ByteOffset, BitOffset) {
        (self.rel_bit(), self.byte_offset(), self.bit_offset())
    }

    #[inline]
    pub(crate) fn fail<T>(
        &mut self,
        bit_offset: u64,
        field: Option<&'static str>,
        error: Error,
    ) -> Result<T> {
        self.observer.on_error(SyntaxErrorRef {
            bit_offset,
            field,
            error: &error,
        });
        Err(error)
    }

    #[inline]
    pub(crate) fn fail_at<T>(
        &mut self,
        (bit_offset, offset, bit): (u64, ByteOffset, BitOffset),
        field: Option<&'static str>,
        make: impl FnOnce(ByteOffset, BitOffset) -> Error,
    ) -> Result<T> {
        self.fail(bit_offset, field, make(offset, bit))
    }

    #[inline]
    pub(crate) fn fail_here<T>(&mut self, field: Option<&'static str>, error: Error) -> Result<T> {
        self.fail(self.rel_bit(), field, error)
    }

    #[inline]
    fn emit_absent(
        &mut self,
        name: &'static str,
        condition: &'static str,
        inferred: Option<SyntaxValue>,
    ) {
        self.observer.on_field_absent(SyntaxFieldAbsent {
            name,
            condition,
            inferred,
        });
    }

    #[inline]
    pub(crate) fn inferred_bool(
        &mut self,
        name: &'static str,
        condition: &'static str,
        value: bool,
    ) {
        self.emit_absent(name, condition, Some(SyntaxValue::Bool(value)));
    }

    #[inline]
    pub(crate) fn inferred_u64(&mut self, name: &'static str, condition: &'static str, value: u64) {
        self.emit_absent(name, condition, Some(SyntaxValue::Unsigned(value)));
    }

    #[inline]
    pub(crate) fn inferred_i64(&mut self, name: &'static str, condition: &'static str, value: i64) {
        self.emit_absent(name, condition, Some(SyntaxValue::Signed(value)));
    }

    #[inline]
    pub(crate) fn absent(&mut self, name: &'static str, condition: &'static str) {
        self.emit_absent(name, condition, None);
    }

    #[inline]
    pub(crate) fn inferred_bools(
        &mut self,
        condition: &'static str,
        fields: &[(&'static str, bool)],
    ) {
        if !self.observer.is_noop() {
            for &(name, value) in fields {
                self.inferred_bool(name, condition, value);
            }
        }
    }

    #[inline]
    pub(crate) fn inferred_u64s(
        &mut self,
        condition: &'static str,
        fields: &[(&'static str, u64)],
    ) {
        if !self.observer.is_noop() {
            for &(name, value) in fields {
                self.inferred_u64(name, condition, value);
            }
        }
    }

    #[inline]
    pub(crate) fn absents(&mut self, condition: &'static str, fields: &[&'static str]) {
        if !self.observer.is_noop() {
            for &name in fields {
                self.absent(name, condition);
            }
        }
    }

    #[inline]
    pub(crate) fn read_flag_or(
        &mut self,
        present: bool,
        name: &'static str,
        reason: &'static str,
        default: bool,
    ) -> Result<bool> {
        if present {
            self.read_flag(name)
        } else {
            self.inferred_bool(name, reason, default);
            Ok(default)
        }
    }

    #[inline]
    pub(crate) fn read_bits_u8_or(
        &mut self,
        present: bool,
        name: &'static str,
        n: u32,
        reason: &'static str,
        default: u8,
    ) -> Result<u8> {
        if present {
            self.read_bits_u8(name, n)
        } else {
            self.inferred_u64(name, reason, u64::from(default));
            Ok(default)
        }
    }

    #[inline]
    pub(crate) fn emit_read(
        &mut self,
        name: &'static str,
        descriptor: SyntaxDescriptor,
        value: SyntaxValue,
        start_bit: u64,
    ) {
        let end_bit = self.rel_bit();
        self.observer.on_field_read(SyntaxFieldRead {
            name,
            descriptor,
            value,
            span: BitSpan::new(start_bit, end_bit.saturating_sub(start_bit)),
        });
    }

    #[inline]
    fn read_elem<T: Copy + Into<SyntaxValue>>(
        &mut self,
        name: &'static str,
        descriptor: SyntaxDescriptor,
        read: impl FnOnce(&mut BitReader<'a>) -> Result<T>,
    ) -> Result<T> {
        if self.observer.is_noop() {
            return read(self.reader);
        }
        let start = self.rel_bit();
        match read(self.reader) {
            Ok(value) => {
                self.emit_read(name, descriptor, value.into(), start);
                Ok(value)
            }
            Err(error) => self.fail(start, Some(name), error),
        }
    }

    #[inline]
    pub(crate) fn read_flag(&mut self, name: &'static str) -> Result<bool> {
        self.read_elem(name, SyntaxDescriptor::F(1), BitReader::read_flag)
    }

    #[inline]
    pub(crate) fn read_bit(&mut self, name: &'static str) -> Result<u8> {
        self.read_elem(name, SyntaxDescriptor::F(1), BitReader::read_bit)
    }

    #[inline]
    pub(crate) fn read_bits(&mut self, name: &'static str, n: u32) -> Result<u32> {
        self.read_elem(name, SyntaxDescriptor::F(n), |r| r.read_bits(n))
    }

    #[inline]
    pub(crate) fn read_bits_u8(&mut self, name: &'static str, n: u32) -> Result<u8> {
        self.read_elem(name, SyntaxDescriptor::F(n), |r| r.read_bits_u8(n))
    }

    #[inline]
    pub(crate) fn read_su(&mut self, name: &'static str, n: u32) -> Result<i32> {
        self.read_elem(name, SyntaxDescriptor::Su(n), |r| r.read_su(n))
    }

    #[inline]
    pub(crate) fn read_uvlc(&mut self, name: &'static str) -> Result<u32> {
        self.read_elem(name, SyntaxDescriptor::Uvlc, BitReader::read_uvlc)
    }

    #[inline]
    pub(crate) fn read_svlc(&mut self, name: &'static str) -> Result<i32> {
        self.read_elem(name, SyntaxDescriptor::Svlc, BitReader::read_svlc)
    }

    #[inline]
    pub(crate) fn read_leb128(&mut self, name: &'static str) -> Result<u32> {
        self.read_elem(name, SyntaxDescriptor::Leb128, BitReader::read_leb128)
    }

    #[inline]
    pub(crate) fn read_ns(&mut self, name: &'static str, n: u32) -> Result<u32> {
        self.read_elem(name, SyntaxDescriptor::Ns(n), |r| r.read_ns(n))
    }

    #[inline]
    pub(crate) fn read_checked_uvlc<T>(
        &mut self,
        name: &'static str,
        map: impl FnOnce(u32) -> Option<T>,
        err: impl FnOnce(ByteOffset, BitOffset) -> Error,
    ) -> Result<T> {
        let pos = self.pos();
        let raw = self.read_uvlc(name)?;
        match map(raw) {
            Some(v) => Ok(v),
            None => self.fail_at(pos, Some(name), err),
        }
    }

    #[inline]
    pub(crate) fn read_opt_bits_u8(
        &mut self,
        present: bool,
        name: &'static str,
        n: u32,
        reason: &'static str,
    ) -> Result<Option<u8>> {
        if present {
            Ok(Some(self.read_bits_u8(name, n)?))
        } else {
            self.absent(name, reason);
            Ok(None)
        }
    }

    #[inline]
    pub(crate) fn read_opt_bits(
        &mut self,
        present: bool,
        name: &'static str,
        n: u32,
        reason: &'static str,
    ) -> Result<Option<u32>> {
        if present {
            Ok(Some(self.read_bits(name, n)?))
        } else {
            self.absent(name, reason);
            Ok(None)
        }
    }

    #[inline]
    pub(crate) fn read_if<T>(
        &mut self,
        present: bool,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<Option<T>> {
        if present {
            Ok(Some(f(self)?))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn read_loop_vec<T>(
        &mut self,
        item: &'static str,
        count: usize,
        mut f: impl FnMut(&mut Self, usize) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            out.push(self.in_loop_item(item, i, |sr| f(sr, i))?);
        }
        Ok(out)
    }

    pub(crate) fn read_mask_vec<T>(
        &mut self,
        item: &'static str,
        mask: u32,
        limit: u8,
        mut f: impl FnMut(&mut Self, u8) -> Result<T>,
    ) -> Result<Vec<T>> {
        let cap = (u64::from(mask) & ((1u64 << limit) - 1)).count_ones() as usize;
        let mut out = Vec::with_capacity(cap);
        for bit in 0..limit {
            if mask & (1u32 << bit) != 0 {
                out.push(self.in_loop_item(item, usize::from(bit), |sr| f(sr, bit))?);
            }
        }
        Ok(out)
    }

    pub(crate) fn read_rgb_u8(
        &mut self,
        present: bool,
        reason: &'static str,
        names: [&'static str; 3],
    ) -> Result<Option<(u8, u8, u8)>> {
        if present {
            Ok(Some((
                self.read_bits_u8(names[0], 8)?,
                self.read_bits_u8(names[1], 8)?,
                self.read_bits_u8(names[2], 8)?,
            )))
        } else {
            self.absents(reason, &names);
            Ok(None)
        }
    }

    pub(crate) fn read_tu(&mut self, name: &'static str, mx: u32) -> Result<u32> {
        self.read_elem(name, SyntaxDescriptor::Tu(mx), |r| {
            for idx in 0..mx {
                if r.read_bit()? == 0 {
                    return Ok(idx);
                }
            }
            Ok(mx)
        })
    }

    #[inline]
    pub(crate) fn read_subexp(
        &mut self,
        name: &'static str,
        read: impl FnOnce(&mut BitReader<'a>) -> Result<i32>,
    ) -> Result<i32> {
        self.read_elem(name, SyntaxDescriptor::Subexp, read)
    }

    pub(crate) fn with_sub_bytes<T>(
        &mut self,
        n: usize,
        field: &'static str,
        f: impl FnOnce(&mut SyntaxReader<'_, 'a, O>) -> Result<T>,
    ) -> Result<T> {
        let origin = self.origin_abs_bit;
        let mut sub_reader = self.take_bytes_sub(n, field)?;
        let mut sub = SyntaxReader::with_origin(&mut sub_reader, origin, self.observer);
        f(&mut sub)
    }

    #[inline]
    pub(crate) fn read_rg(&mut self, name: &'static str, n: u32) -> Result<u32> {
        self.read_elem(name, SyntaxDescriptor::Rg(n), |r| r.read_rg(n))
    }

    #[inline]
    pub(crate) fn take_bytes_sub(
        &mut self,
        n: usize,
        field: &'static str,
    ) -> Result<BitReader<'a>> {
        let start = self.rel_bit();
        match self.reader.take_bytes(n) {
            Ok(sub) => Ok(sub),
            Err(error) => self.fail(start, Some(field), error),
        }
    }
    pub(crate) fn read_raw_bytes(
        &mut self,
        name: &'static str,
        n: usize,
        consume: impl FnMut(usize, u8),
    ) -> Result<()> {
        let start = self.rel_bit();
        if let Err(error) = self.reader.read_raw_bytes(n, consume) {
            return self.fail(self.rel_bit(), Some(name), error);
        }
        self.observer.on_field_read(SyntaxFieldRead {
            name,
            descriptor: SyntaxDescriptor::Bytes(n),
            value: SyntaxValue::Bytes { len: n },
            span: BitSpan::new(start, (n as u64).saturating_mul(8)),
        });
        Ok(())
    }
    pub(crate) fn byte_align_zero(&mut self) -> Result<()> {
        if self.observer.is_noop() {
            return self.reader.byte_align_zero();
        }
        if self.is_byte_aligned() {
            return Ok(());
        }
        self.in_struct("byte_alignment", Some("5.2.4"), |sr| {
            while !sr.is_byte_aligned() {
                let pos = sr.pos();
                if sr.read_flag("zero_bit")? {
                    return sr.fail_at(pos, Some("zero_bit"), |offset, bit_offset| {
                        Error::InvalidByteAlignment {
                            offset,
                            bit_offset,
                            kind: ByteAlignmentErrorKind::ZeroBitNotZero,
                        }
                    });
                }
            }
            Ok(())
        })
    }
}
