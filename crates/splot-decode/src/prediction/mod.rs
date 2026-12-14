// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decode-side prediction selection and prediction helper orchestration.

macro_rules! pred_structs {
    ($($(#[$meta:meta])* $vis:vis struct $name:ident $([$($g:tt)*])? {
        $( $(#[$fmeta:meta])* $fvis:vis $field:ident : $ty:ty ),* $(,)?
    })*) => {
        $($(#[$meta])* $vis struct $name $(<$($g)*>)? {
            $( $(#[$fmeta])* $fvis $field: $ty, )*
        })*
    };
}

macro_rules! pred_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) -> $t $b
        pred_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        pred_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b
        pred_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        pred_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $b
        pred_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) { $b; }
        pred_fns! { $($r)* }
    };
}

pub mod chroma;
pub mod inter;
pub mod intra_edge;

pub_enums! {
    /// Failure to construct a tile-local grid from validated geometry.
    #[derive(Clone, Copy, Debug)]
    pub enum TileGridConstructionError { EmptyDimensions, ReversedDimensions, AreaOverflow, Allocation }
}

pred_fns! {
    pub(crate) fn tile_grid_dimensions(mi_rows: &core::ops::Range<usize>, mi_cols: &core::ops::Range<usize>) -> Result<(usize, usize, usize), TileGridConstructionError> => {
        let rows = mi_rows.end.checked_sub(mi_rows.start).ok_or(TileGridConstructionError::ReversedDimensions)?;
        let cols = mi_cols.end.checked_sub(mi_cols.start).ok_or(TileGridConstructionError::ReversedDimensions)?;
        if rows == 0 || cols == 0 { return Err(TileGridConstructionError::EmptyDimensions); }
        Ok((rows, cols, rows.checked_mul(cols).ok_or(TileGridConstructionError::AreaOverflow)?))
    };
}
