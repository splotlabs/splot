// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{Error, FramePlanInfo, FrameType, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pricing {
    Full,
    Spread,
    Reserve,
    Excess,
    Split,
}

impl Pricing {
    pub(super) fn trial() -> Result<Self> {
        Ok(match std::env::var("SPLOT_RND_NEXT_KEY").as_deref() {
            Ok("stock") | Err(_) => Self::Full,
            Ok("spread") => Self::Spread,
            Ok("reserve") => Self::Reserve,
            Ok("excess") => Self::Excess,
            Ok("split") => Self::Split,
            _ => {
                return Err(Error::Unsupported {
                    what: "unknown future-key price",
                });
            }
        })
    }

    pub(super) fn before_boundary(self, window: &[FramePlanInfo]) -> &[FramePlanInfo] {
        if self == Self::Split
            && let Some(n) = window
                .iter()
                .skip(1)
                .position(|f| f.frame_type == FrameType::Key)
        {
            &window[..=n]
        } else {
            window
        }
    }

    pub(super) fn quote(
        self,
        bits: u64,
        grant: impl FnOnce() -> u64,
        seen: u64,
        frames: u64,
    ) -> u64 {
        let share = |cost| (u128::from(cost) * u128::from(seen) / u128::from(frames)) as u64;
        match self {
            Self::Full | Self::Split => bits,
            Self::Spread => share(bits),
            Self::Reserve => grant(),
            Self::Excess => {
                let planned = grant();
                if bits >= planned {
                    planned + share(bits - planned)
                } else {
                    planned - share(planned - bits)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charge_a_visible_fraction_of_the_key_surprise_only_once() {
        for (price, expected) in [
            (Pricing::Full, 800),
            (Pricing::Spread, 200),
            (Pricing::Reserve, 400),
            (Pricing::Excess, 500),
        ] {
            assert_eq!(price.quote(800, || 400, 3, 12), expected);
        }
        let price = Pricing::Excess;
        assert_eq!(price.quote(0, || 400, 3, 12), 300);
        for bits in [0, 1, 7, 1 << 48, u64::MAX] {
            for grant in [0, 1, 200, u64::MAX] {
                let mut last = grant;
                for seen in 1..=58 {
                    let value = price.quote(bits, || grant, seen, 58);
                    assert!((bits.min(last)..=bits.max(last)).contains(&value));
                    last = value;
                }
                assert_eq!(last, bits);
            }
        }
    }
}
