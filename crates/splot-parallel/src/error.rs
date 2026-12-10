// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Error types for the splot parallel-runtime primitives.

/// An error returned when starting a worker thread or scheduler.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ParallelError {
    /// A worker thread could not start.
    #[error("failed to start a splot worker thread: {message}")]
    ThreadSpawn {
        /// The OS error text.
        message: String,
    },
}

/// An error returned when parsing a [`crate::ThreadCount`] from a string.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThreadCountParseError {
    /// The input was empty after trimming.
    #[error("thread count must not be empty; use `auto` or a positive integer")]
    Empty,
    /// The input was neither `auto`, `0`, nor a non-negative integer.
    #[error(
        "invalid thread count {input:?}: expected `auto`, `0` (alias for auto), or a positive integer"
    )]
    Invalid {
        /// The rejected input (trimmed).
        input: String,
    },
}

/// An error returned when parsing a [`crate::FrameDelay`] from a string.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameDelayParseError {
    /// The input was empty after trimming.
    #[error("frame delay must not be empty; use `auto` or a positive integer")]
    Empty,
    /// The input was neither `auto`, `0`, nor a non-negative integer.
    #[error(
        "invalid frame delay {input:?}: expected `auto`, `0` (alias for auto), or a positive integer"
    )]
    Invalid {
        /// The rejected input (trimmed).
        input: String,
    },
}

pub(crate) fn parse_auto_or_count<E>(
    s: &str,
    empty: E,
    invalid: impl FnOnce(String) -> E,
) -> Result<usize, E> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(empty);
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Ok(0);
    }
    trimmed
        .parse::<usize>()
        .map_err(|_| invalid(trimmed.to_owned()))
}

macro_rules! impl_auto_or_count_policy {
    ($name:ident, $err:ident) => {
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
                let count = crate::error::parse_auto_or_count(s, $err::Empty, |input| {
                    $err::Invalid { input }
                })?;
                Ok(Self::from_count_or_auto(count))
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
