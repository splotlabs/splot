// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-pipelining-depth policy ([`FrameDelay`]).

use core::num::NonZeroUsize;

use crate::error::{FrameDelayParseError, impl_auto_or_count_policy};

/// How many frames a pipelined decoder may keep in flight at once.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum FrameDelay {
    /// Resolve the pipelining depth from the worker-thread count.
    #[default]
    Auto,
    /// Keep at most this many frames in flight.
    Fixed(NonZeroUsize),
}

impl FrameDelay {
    /// Builds a [`FrameDelay`] from a raw count, mapping `0` to [`FrameDelay::Auto`].
    #[must_use]
    pub fn from_count_or_auto(count: usize) -> Self {
        NonZeroUsize::new(count).map_or(Self::Auto, Self::Fixed)
    }

    /// Resolves to a concrete non-zero pipelining depth for a pool of `threads` workers.
    #[must_use]
    pub fn resolve(self, threads: NonZeroUsize) -> NonZeroUsize {
        match self {
            Self::Auto => threads,
            Self::Fixed(depth) => depth,
        }
    }
}

impl_auto_or_count_policy!(FrameDelay, FrameDelayParseError);

#[cfg(test)]
mod tests {
    use super::*;
    fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    #[test]
    fn parse_display_from_and_resolve() {
        assert!(
            FrameDelay::default() == FrameDelay::Auto
                && FrameDelay::Auto.to_string() == "auto"
                && FrameDelay::Fixed(nz(4)).to_string() == "4"
        );
        for s in ["auto", "AUTO", "Auto", "0", "  auto  "] {
            assert_eq!(s.parse::<FrameDelay>().unwrap(), FrameDelay::Auto);
        }
        assert!(
            matches!(("1".parse(), "7".parse()), (Ok(FrameDelay::Fixed(a)), Ok(FrameDelay::Fixed(b))) if a == nz(1) && b == nz(7))
        );
        for s in ["", "   "] {
            assert_eq!(
                s.parse::<FrameDelay>().unwrap_err(),
                FrameDelayParseError::Empty
            );
        }
        for s in ["-1", "x", "3.5"] {
            assert_eq!(
                s.parse::<FrameDelay>().unwrap_err(),
                FrameDelayParseError::Invalid {
                    input: s.to_owned()
                }
            );
        }
        for d in [FrameDelay::Auto, FrameDelay::Fixed(nz(3))] {
            assert_eq!(d.to_string().parse::<FrameDelay>().unwrap(), d);
        }
        for t in 1..=10 {
            assert_eq!(FrameDelay::Auto.resolve(nz(t)), nz(t));
        }
        for (d, t) in [(4, 10), (64, 10), (3, 2), (1, 2), (1, 1)] {
            assert_eq!(FrameDelay::Fixed(nz(d)).resolve(nz(t)), nz(d));
        }
        assert!(
            FrameDelay::from_count_or_auto(0) == FrameDelay::Auto
                && FrameDelay::from(0usize) == FrameDelay::Auto
                && FrameDelay::from(4usize) == FrameDelay::Fixed(nz(4))
                && FrameDelay::from(nz(4)) == FrameDelay::Fixed(nz(4))
        );
    }
}
