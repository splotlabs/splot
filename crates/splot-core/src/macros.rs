// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Internal declarative macros for compact syntax models, errors, and parser wrappers.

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
                    #[doc = concat!("`", stringify!($field), "`.")]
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
                    #[doc = concat!("`", stringify!($var), "`.")]
                    $(#[$vmeta])*
                    $var
                    $( ( $($tup),* ) )?
                    $( { $( #[doc = concat!("`", stringify!($f), "`.")] $(#[$fmeta])* $f: $fty ),* } )?
                    $( = $disc )?,
                )*
            }
        )*
    };
}
macro_rules! error_enums {
    ($(
        $(#[$meta:meta])*
        pub enum $name:ident {
            $(
                #[error($($err:tt)+)]
                $var:ident $( { $( $f:ident : $fty:ty ),* $(,)? } )?
            ),* $(,)?
        }
    )*) => {
        $(
            $(#[$meta])*
            pub enum $name {
                $(
                    #[doc = concat!("`", stringify!($var), "`.")]
                    #[error($($err)+)]
                    $var $( { $( #[doc = concat!("`", stringify!($f), "`.")] $f: $fty ),* } )?,
                )*
            }
        )*
    };
}
macro_rules! noop_parsers {
    ($(
        $(#[$meta:meta])*
        $pub_fn:ident $(<$($lt:lifetime),+>)? ($($arg:ident : $ty:ty),* $(,)?) -> $ret:ty => $inner:ident;
    )*) => {
        $(
            $(#[$meta])*
            ///
            /// # Errors
            /// Returns an error if the bitstream ends early or is malformed.
            pub fn $pub_fn $(<$($lt),+>)? (
                reader: &mut crate::bitio::BitReader<'_>,
                $($arg: $ty),*
            ) -> crate::error::Result<$ret> {
                crate::syntax::SyntaxReader::with_noop(reader, |sr| $inner(sr $(, $arg)*))
            }
        )*
    };
}
macro_rules! sr_flags {
    ($sr:expr, $dst:ident; $($field:ident),+ $(,)?) => {
        $( $dst.$field = $sr.read_flag(stringify!($field))?; )+
    };
}
macro_rules! sr_flag_or {
    ($sr:expr, $dst:ident.$field:ident, $cond:expr, $reason:expr, $default:expr) => {
        $dst.$field = $sr.read_flag_or($cond, stringify!($field), $reason, $default)?;
    };
}
macro_rules! sr_u8 {
    ($sr:expr, $dst:ident.$field:ident, $bits:expr) => {
        $dst.$field = $sr.read_bits_u8(stringify!($field), $bits)?;
    };
}
macro_rules! enum_labels {
    ($(
        $(#[$meta:meta])*
        $ty:ident . $fn_name:ident {
            $( $pat:pat => $label:expr ),+ $(,)?
        }
    )*) => {
        $(
            impl $ty {
                $(#[$meta])*
                #[must_use]
                pub const fn $fn_name(self) -> &'static str {
                    match self { $( $pat => $label, )+ }
                }
            }
        )*
    };
}
macro_rules! sr_lets {
    (@name $v:ident) => { stringify!($v) };
    (@name $v:ident $name:literal) => { $name };
    ($sr:expr;) => {};
    ($sr:expr; flag $v:ident $(= $name:literal)?, $($rest:tt)*) => {
        let $v = $sr.read_flag(sr_lets!(@name $v $($name)?))?;
        sr_lets!($sr; $($rest)*);
    };
    ($sr:expr; u8($n:expr) $v:ident $(= $name:literal)?, $($rest:tt)*) => {
        let $v = $sr.read_bits_u8(sr_lets!(@name $v $($name)?), $n)?;
        sr_lets!($sr; $($rest)*);
    };
    ($sr:expr; u16($n:expr) $v:ident $(= $name:literal)?, $($rest:tt)*) => {
        let $v = $sr.read_bits(sr_lets!(@name $v $($name)?), $n)? as u16;
        sr_lets!($sr; $($rest)*);
    };
    ($sr:expr; bits($n:expr) $v:ident $(= $name:literal)?, $($rest:tt)*) => {
        let $v = $sr.read_bits(sr_lets!(@name $v $($name)?), $n)?;
        sr_lets!($sr; $($rest)*);
    };
    ($sr:expr; uvlc $v:ident $(= $name:literal)?, $($rest:tt)*) => {
        let $v = $sr.read_uvlc(sr_lets!(@name $v $($name)?))?;
        sr_lets!($sr; $($rest)*);
    };
}
