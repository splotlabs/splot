// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compile-time layout of CDF rows in one contiguous `u16` store.

pub(super) const MIN_ROW_LEN: usize = 3;
pub(super) const MAX_ROW_LEN: usize = 9;
const ROW_LENS: usize = MAX_ROW_LEN - MIN_ROW_LEN + 1;
pub(super) type RowLenBounds = [usize; ROW_LENS + 1];

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) struct RowSpan { pub(super) offset: usize, pub(super) row_len: usize, pub(super) rows: usize }
}
impl RowSpan {
    crate_getters! { pub(super) const fn end(self) -> usize => self.offset + self.rows * self.row_len; }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CdfLayout<const E: usize> {
    pub(super) spans: [RowSpan; E],
    pub(super) bounds: RowLenBounds,
    pub(super) len: usize,
}

pub(super) const fn cdf_layout<const E: usize>(shapes: [(usize, usize); E]) -> CdfLayout<E> {
    const ZERO: RowSpan = RowSpan {
        offset: 0,
        row_len: 0,
        rows: 0,
    };
    let (mut spans, mut bounds) = ([ZERO; E], [0; ROW_LENS + 1]);
    let (mut offset, mut placed, mut row_len) = (0, 0, MIN_ROW_LEN);
    while row_len <= MAX_ROW_LEN {
        let mut el = 0;
        while el < E {
            let (len, rows) = shapes[el];
            if len == row_len {
                spans[el] = RowSpan {
                    offset,
                    row_len,
                    rows,
                };
                offset += rows * len;
                placed += 1;
            }
            el += 1;
        }
        bounds[row_len + 1 - MIN_ROW_LEN] = offset;
        row_len += 1;
    }
    assert!(placed == E, "a CDF row length has no symbol arity");
    CdfLayout {
        spans,
        bounds,
        len: offset,
    }
}

pub(super) const fn role_masks<const CHUNKS: usize>(bounds: &RowLenBounds) -> [[u16; CHUNKS]; 2] {
    let (mut count, mut end_m) = ([0u16; CHUNKS], [0u16; CHUNKS]);
    let (mut len, mut end, total) = (MIN_ROW_LEN, 0, bounds[ROW_LENS]);
    while end < total {
        while end == bounds[len + 1 - MIN_ROW_LEN] {
            len += 1;
        }
        end += len;
        let (c, e) = (end - 2, end - 1);
        count[c >> 4] |= 1u16 << (c & 15);
        end_m[e >> 4] |= 1u16 << (e & 15);
    }
    [count, end_m]
}

pub(super) const fn set_rows(store: &mut [u16], span: RowSpan, rows: &[u16]) {
    store
        .split_at_mut(span.offset)
        .1
        .split_at_mut(span.rows * span.row_len)
        .0
        .copy_from_slice(rows);
}

macro_rules! cdf_rows_type {
    ($len:tt;) => { [u16; $len] };
    ($len:tt; [$dim:expr] $([$rest:expr])*) => { [cdf_rows_type!($len; $([$rest])*); $dim] };
}
macro_rules! cdf_rows_flat {
    ($rows:expr;) => { $rows.as_slice() };
    ($rows:expr; [$dim:expr] $([$rest:expr])*) => { cdf_rows_flat!($rows; $([$rest])*).as_flattened() };
}
macro_rules! cdf_rows_view {
    ($flat:expr;) => { $flat.as_chunks_mut().0 };
    ($flat:expr; [$dim:expr] $([$rest:expr])*) => { cdf_rows_view!($flat; $([$rest])*).as_chunks_mut().0 };
}

macro_rules! cdf_rows {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident[$element:ident]($($arg:ident: $arg_ty:ty),*) {
            $($field:ident $([$dim:expr])*: $len:tt = $default:expr,)+
            ..
            $($sub_vis:vis $sub:ident: $sub_ty:ty = $sub_default:expr,)*
        }
    ) => {
        #[allow(non_camel_case_types, reason = "named as the accessors are")]
        #[derive(Clone, Copy)]
        enum $element { $($field),+ }
        impl $element {
            const COUNT: usize = [$(Self::$field),+].len();
            const LAYOUT: $crate::bitstream::tile_payload::cdf::layout::CdfLayout<{ $element::COUNT }> =
                $crate::bitstream::tile_payload::cdf::layout::cdf_layout([$(($len, 1 $(* $dim)*)),+]);
            const fn span(self) -> $crate::bitstream::tile_payload::cdf::layout::RowSpan { Self::LAYOUT.spans[self as usize] }
        }
        $(#[$meta])*
        #[repr(align(16))]
        $vis struct $name {
            pub(in crate::bitstream::tile_payload::cdf) store: [u16; $element::LAYOUT.len],
            $($sub_vis $sub: $sub_ty,)*
        }
        impl $name {
            const ROLE_MASKS: [[u16; $element::LAYOUT.len.div_ceil(16)]; 2] =
                $crate::bitstream::tile_payload::cdf::layout::role_masks(&$element::LAYOUT.bounds);
            pub(in crate::bitstream::tile_payload::cdf) fn average<const EDGE: bool, S: fearless_simd::Simd>(&mut self, simd: S, tile: &Self, index: u32, shift: u8) {
                $crate::bitstream::tile_payload::cdf::util::average::<EDGE, S>(simd, &mut self.store, &tile.store, [&Self::ROLE_MASKS[0], &Self::ROLE_MASKS[1]], index, shift);
                $(self.$sub.average::<EDGE, S>(simd, &tile.$sub, index, shift);)*
            }
            pub(in crate::bitstream::tile_payload::cdf) fn blend<S: fearless_simd::Simd>(&mut self, simd: S, primary: &Self, saved: &Self) {
                $crate::bitstream::tile_payload::cdf::util::blend_cdf_store(simd, &mut self.store, &primary.store, &saved.store, &Self::ROLE_MASKS[0]);
                $(self.$sub.blend(simd, &primary.$sub, &saved.$sub);)*
            }
            pub(in crate::bitstream::tile_payload::cdf) fn scale_counts_for_frame_end_update<S: fearless_simd::Simd>(&mut self, simd: S) {
                $crate::bitstream::tile_payload::cdf::util::scale_cdf_store(simd, &mut self.store, &Self::ROLE_MASKS[0]);
                $(self.$sub.scale_counts_for_frame_end_update(simd);)*
            }
            #[cfg(any(debug_assertions, fuzzing, test))]
            pub(crate) fn rows_valid(&self) -> bool {
                $crate::bitstream::tile_payload::cdf::util::cdf_store_valid(&self.store, &$element::LAYOUT.bounds) $(&& self.$sub.rows_valid())*
            }
            pub(crate) const fn from_defaults($($arg: $arg_ty),*) -> Self {
                let mut store = [0; $element::LAYOUT.len];
                $(
                    let rows: &cdf_rows_type!($len; $([$dim])*) = &$default;
                    $crate::bitstream::tile_payload::cdf::layout::set_rows(
                        &mut store, $element::$field.span(), cdf_rows_flat!(rows; $([$dim])*),
                    );
                )+
                Self { store, $($sub: $sub_default,)* }
            }
            $(
                #[inline]
                pub(crate) fn $field(&mut self) -> &mut cdf_rows_type!($len; $([$dim])*) {
                    const SPAN: $crate::bitstream::tile_payload::cdf::layout::RowSpan = $element::$field.span();
                    let flat = &mut self.store[SPAN.offset..SPAN.end()];
                    &mut cdf_rows_view!(flat; $([$dim])*)[0]
                }
            )+
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_groups_rows_by_length_in_declaration_order() {
        let layout = cdf_layout([(4, 2), (3, 5), (9, 1), (4, 1)]);
        assert_eq!(layout.spans.map(|s| s.offset), [15, 0, 27, 23]);
        assert_eq!(layout.bounds, [0, 15, 27, 27, 27, 27, 27, 36]);
        assert_eq!(layout.len, 36);
        let [count, end_m] = role_masks::<3>(&layout.bounds);
        let rows = [1, 4, 7, 10, 13, 17, 21, 25, 34];
        for i in 0..48 {
            assert_eq!((count[i >> 4] >> (i & 15)) & 1 != 0, rows.contains(&i));
            assert_eq!(
                (end_m[i >> 4] >> (i & 15)) & 1 != 0,
                i > 0 && rows.contains(&(i - 1))
            );
        }
        let mut store: [u16; 36] = core::array::from_fn(|entry| entry as u16);
        set_rows(&mut store, layout.spans[3], &[1, 2, 3, 4]);
        assert_eq!(store[23..27], [1, 2, 3, 4]);
    }
}
