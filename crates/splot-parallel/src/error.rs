// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Error types for the splot parallel-runtime primitives.

/// An error returned when constructing or using a [`crate::WorkerPool`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParallelError {
    /// The underlying Rayon thread pool could not be built.
    #[error("failed to build the splot worker pool: {source}")]
    PoolBuild {
        /// The Rayon build error.
        #[from]
        source: rayon::ThreadPoolBuildError,
    },
    /// A dedicated row worker thread could not start.
    #[error("failed to start a splot row worker: {message}")]
    ThreadSpawn {
        /// The OS error text.
        message: String,
    },
}

/// The rejection reason from the shared `auto` / `0` / positive-integer grammar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AutoOrCountError {
    /// The input was empty after trimming.
    Empty,
    /// The trimmed input parsed as neither `auto` nor a `usize`.
    Invalid(String),
}

/// Parses the `auto` / `0` / positive-integer grammar shared by the policy
/// types, mapping `auto` onto the `0` alias their constructors already accept.
pub(crate) fn parse_auto_or_count(s: &str) -> Result<usize, AutoOrCountError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(AutoOrCountError::Empty);
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok(0);
    }
    trimmed
        .parse::<usize>()
        .map_err(|_| AutoOrCountError::Invalid(trimmed.to_owned()))
}

macro_rules! define_auto_or_count_parse_error {
    ($(#[$meta:meta])* $name:ident, $empty_msg:literal, $invalid_msg:literal) => {
        $(#[$meta])*
        #[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
        #[non_exhaustive]
        pub enum $name {
            /// The input was empty after trimming.
            #[error($empty_msg)]
            Empty,
            /// The input was neither `auto`, `0`, nor a non-negative integer.
            #[error($invalid_msg)]
            Invalid {
                /// The rejected input (trimmed).
                input: String,
            },
        }

        impl From<AutoOrCountError> for $name {
            fn from(error: AutoOrCountError) -> Self {
                match error {
                    AutoOrCountError::Empty => Self::Empty,
                    AutoOrCountError::Invalid(input) => Self::Invalid { input },
                }
            }
        }
    };
}

macro_rules! impl_auto_or_count_policy {
    ($name:ident, $err:ty) => {
        impl core::fmt::Display for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                match self {
                    Self::Auto => f.write_str("auto"),
                    Self::Fixed(value) => write!(f, "{value}"),
                }
            }
        }

        impl core::str::FromStr for $name {
            type Err = $err;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Ok(Self::from_count_or_auto(crate::error::parse_auto_or_count(
                    s,
                )?))
            }
        }

        impl From<core::num::NonZeroUsize> for $name {
            fn from(value: core::num::NonZeroUsize) -> Self {
                Self::Fixed(value)
            }
        }

        impl From<usize> for $name {
            fn from(value: usize) -> Self {
                Self::from_count_or_auto(value)
            }
        }
    };
}
pub(crate) use impl_auto_or_count_policy;

define_auto_or_count_parse_error!(
    /// An error returned when parsing a [`crate::ThreadCount`] from a string.
    ThreadCountParseError,
    "thread count must not be empty; use `auto` or a positive integer",
    "invalid thread count {input:?}: expected `auto`, `0` (alias for auto), or a positive integer"
);

define_auto_or_count_parse_error!(
    /// An error returned when parsing a [`crate::FrameDelay`] from a string.
    FrameDelayParseError,
    "frame delay must not be empty; use `auto` or a positive integer",
    "invalid frame delay {input:?}: expected `auto`, `0` (alias for auto), or a positive integer"
);
