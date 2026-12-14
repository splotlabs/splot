// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Worker-thread-count policy ([`ThreadCount`]).

use core::num::NonZeroUsize;

use crate::error::{ThreadCountParseError, impl_auto_or_count_policy};

/// How many worker threads a codec context should use.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ThreadCount {
    /// Resolve the worker count from the host at pool-creation time.
    #[default]
    Auto,
    /// Use exactly this many worker threads.
    Fixed(NonZeroUsize),
}

impl ThreadCount {
    /// Builds a [`ThreadCount`] from a raw count, mapping `0` to [`ThreadCount::Auto`].
    #[must_use]
    pub fn from_count_or_auto(count: usize) -> Self {
        NonZeroUsize::new(count).map_or(Self::Auto, Self::Fixed)
    }

    /// Resolves to a concrete non-zero worker count.
    #[must_use]
    pub fn resolve(self) -> NonZeroUsize {
        match self {
            Self::Auto => std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
            Self::Fixed(count) => count,
        }
    }
}

impl_auto_or_count_policy!(ThreadCount, ThreadCountParseError);

#[cfg(test)]
mod tests {
    use super::*;
    fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    #[test]
    fn parse_display_from_and_resolve() {
        assert!(
            ThreadCount::default() == ThreadCount::Auto
                && ThreadCount::Auto.to_string() == "auto"
                && ThreadCount::Fixed(nz(4)).to_string() == "4"
        );
        for s in ["auto", "AUTO", "Auto", "0"] {
            assert_eq!(s.parse::<ThreadCount>().unwrap(), ThreadCount::Auto);
        }
        assert_eq!(
            "8".parse::<ThreadCount>().unwrap(),
            ThreadCount::Fixed(nz(8))
        );
        for s in ["", "   "] {
            assert_eq!(
                s.parse::<ThreadCount>().unwrap_err(),
                ThreadCountParseError::Empty
            );
        }
        for s in ["-1", "x", "3.5"] {
            assert_eq!(
                s.parse::<ThreadCount>().unwrap_err(),
                ThreadCountParseError::Invalid {
                    input: s.to_owned()
                }
            );
        }
        assert!(
            ThreadCount::Fixed(nz(3)).resolve() == nz(3)
                && ThreadCount::Auto.resolve().get() >= 1
                && ThreadCount::from(0usize) == ThreadCount::Auto
                && ThreadCount::from(4usize) == ThreadCount::Fixed(nz(4))
        );
    }
}
