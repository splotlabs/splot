// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 `seq_profile_idc` / `multistream_profile_idc` profile value model (Annex A.2 Table A.1).

use super::ChromaFormatIdc;
pub_enums! {
    /// AV2 profile named by `seq_profile_idc` / `multistream_profile_idc` (Annex A.2 Table A.1).
    #[derive(Debug, Clone, Copy)]
    pub enum ProfileIdc {
        /// Value 0: 4:2:0, interoperability point 0.
        Main420Ip0,
        /// Value 1: 4:2:0, interoperability point 1.
        Main420Ip1,
        /// Value 2: 4:2:0, interoperability point 2.
        Main420Ip2,
        /// Value 3: 4:2:2, interoperability point 1.
        Main422Ip1,
        /// Value 4: 4:4:4, interoperability point 1.
        Main444Ip1,
        /// Values 5 to 30.
        Reserved(u8),
        /// Value 31: no defined profile fits, and other syntax elements give the limits (Annex A).
        Configurable,
    }
}
impl ProfileIdc {
    /// Creates a profile id from the 5-bit `seq_profile_idc` field.
    pub const fn from_bits(value: u8) -> Self {
        match value & 0x1F {
            0 => Self::Main420Ip0,
            1 => Self::Main420Ip1,
            2 => Self::Main420Ip2,
            3 => Self::Main422Ip1,
            4 => Self::Main444Ip1,
            31 => Self::Configurable,
            other => Self::Reserved(other),
        }
    }
    /// Returns the raw `seq_profile_idc` value.
    pub const fn get(self) -> u8 {
        match self {
            Self::Main420Ip0 => 0,
            Self::Main420Ip1 => 1,
            Self::Main420Ip2 => 2,
            Self::Main422Ip1 => 3,
            Self::Main444Ip1 => 4,
            Self::Reserved(v) => v,
            Self::Configurable => 31,
        }
    }
    /// Returns `true` for reserved profiles (`5..=30`).
    pub const fn is_reserved(self) -> bool {
        matches!(self.get(), 5..=30)
    }
    /// Returns `true` for the Configurable profile (`31`).
    pub const fn is_configurable(self) -> bool {
        self.get() == 31
    }
    /// Returns `true` when `chroma` is allowed by this profile (Table A.1).
    pub const fn allows_chroma(self, chroma: ChromaFormatIdc) -> bool {
        use ChromaFormatIdc as C;
        match self.get() {
            0..=2 => matches!(chroma, C::Monochrome | C::Yuv420),
            3 => matches!(chroma, C::Monochrome | C::Yuv420 | C::Yuv422),
            4 => matches!(chroma, C::Monochrome | C::Yuv420 | C::Yuv444),
            31 => true,
            _ => false,
        }
    }
    /// Returns `BitrateProfileFactor` (Table A.2) in thousandths.
    pub const fn bitrate_factor_milli(self) -> Option<u32> {
        match self.get() {
            0..=2 => Some(1000),
            3 => Some(1667),
            4 => Some(2500),
            _ => None,
        }
    }
}
impl PartialEq for ProfileIdc {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}
impl Eq for ProfileIdc {}
impl PartialOrd for ProfileIdc {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ProfileIdc {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.get().cmp(&other.get())
    }
}
impl core::hash::Hash for ProfileIdc {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.get().hash(state);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ChromaFormatIdc as C;
    const ALL: [C; 4] = [C::Monochrome, C::Yuv420, C::Yuv422, C::Yuv444];
    #[test]
    fn profile_table_a1_a2() {
        let factor = |v| ProfileIdc::from_bits(v).bitrate_factor_milli();
        assert_eq!(
            [0, 1, 2, 3, 4].map(factor),
            [1000, 1000, 1000, 1667, 2500].map(Some)
        );
        assert_eq!([5, 30, 31].map(factor), [None; 3]);
        for v in 0..=31 {
            let p = ProfileIdc::from_bits(v);
            let got: Vec<_> = ALL.into_iter().filter(|&c| p.allows_chroma(c)).collect();
            let exp: &[C] = match v {
                0..=2 => &ALL[..2],
                3 => &ALL[..3],
                4 => &[C::Monochrome, C::Yuv420, C::Yuv444],
                31 => &ALL,
                _ => &[],
            };
            assert_eq!(got, exp, "seq_profile_idc {v}");
        }
    }
}
