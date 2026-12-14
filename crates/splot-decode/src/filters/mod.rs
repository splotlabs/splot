// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Loop-filter and restoration orchestration.

macro_rules! gen_structs {
    ($($(#[$meta:meta])* $vis:vis struct $name:ident $([$($g:tt)*])? {
        $($(#[$fmeta:meta])* $fvis:vis $field:ident : $ty:ty),* $(,)?
    })*) => {
        $($(#[$meta])* $vis struct $name $(<$($g)*>)? { $($(#[$fmeta])* $fvis $field: $ty,)* })*
    };
}

macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) -> $t $b
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) $b
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) { $b; }
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $b
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) { $b; }
        def_fns! { $($r)* }
    };
}

pub mod bru;
pub mod ccso;
pub mod cdef;
pub mod deblock;
pub mod gdf;
pub(crate) mod lossless;
pub mod wienerns_lr;
