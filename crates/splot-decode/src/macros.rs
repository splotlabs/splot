// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Internal declarative macros for compact data models, enums, and documented accessors.

macro_rules! pub_structs {
    ($(
        $(#[$meta:meta])*
        $vis:vis struct $name:ident $(<$($lt:lifetime),+ $(,)?>)? {
            $( $(#[$fmeta:meta])* $fvis:vis $field:ident : $ty:ty ),* $(,)?
        }
    )*) => {
        $(
            $(#[$meta])*
            $vis struct $name $(<$($lt),+>)? {
                $(
                    $(#[$fmeta])*
                    $fvis $field: $ty,
                )*
            }
        )*
    };
}

macro_rules! pub_enums {
    ($(
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$vmeta:meta])*
                $var:ident
                $( ( $($tup:ty),* $(,)? ) )?
                $( { $( $(#[$fmeta:meta])* $f:ident : $fty:ty ),* $(,)? } )?
                $( = $disc:expr )?
            ),* $(,)?
        }
    )*) => {
        $(
            $(#[$meta])*
            $vis enum $name {
                $(
                    $(#[$vmeta])*
                    $var
                    $( ( $($tup),* ) )?
                    $( { $( $(#[$fmeta])* $f: $fty ),* } )?
                    $( = $disc )?,
                )*
            }
        )*
    };
}

macro_rules! pub_getters {
    () => {};
    ($doc:literal $(#[$m:meta])* const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub const fn $n($($a)*) -> $t { $b }
        pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub fn $n($($a)*) -> $t { $b }
        pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub fn $n($($a)*) $b
        pub_getters! { $($r)* }
    };
    ($doc:literal $(#[$m:meta])* fn $n:ident($($a:tt)*) => $b:expr; $($r:tt)*) => {
        #[doc = $doc] #[inline] $(#[$m])* pub fn $n($($a)*) { $b; }
        pub_getters! { $($r)* }
    };
}

macro_rules! debug_as_display {
    ($($t:ty),+ $(,)?) => { $(impl core::fmt::Debug for $t { fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result { core::fmt::Display::fmt(self, f) } })+ };
}
