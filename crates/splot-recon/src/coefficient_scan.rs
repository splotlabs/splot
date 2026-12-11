// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.7.30 `get_scan` coefficient scan order.

use crate::{ReconError, Result};

/// AV2 transform class (`03-symbols.md`): selects the § 5.20.7.30 scan pattern.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransformClass {
    /// `TX_CLASS_2D` (value 0): the anti-diagonal scan.
    TwoD,
    /// `TX_CLASS_HORIZ` (value 1): column-major (transpose) scan.
    Horizontal,
    /// `TX_CLASS_VERT` (value 2): row-major (raster) scan.
    Vertical,
}

const SCAN_TABLE_LEN: usize = 3600;

const MAX_SCAN_LEN: usize = 1024;

const VERTICAL_SCAN: [u16; MAX_SCAN_LEN] = build_vertical_scan();

const HORIZONTAL_SCAN: [u16; SCAN_TABLE_LEN] = build_horizontal_scan();

const TWO_D_SCAN: [u16; SCAN_TABLE_LEN] = build_two_d_scan();

const fn scan_offset(w: usize, h: usize) -> usize {
    60 * (w - 4) + w * (h - 4)
}

const fn build_vertical_scan() -> [u16; MAX_SCAN_LEN] {
    let mut out = [0u16; MAX_SCAN_LEN];
    let mut c = 0;
    while c < MAX_SCAN_LEN {
        out[c] = c as u16;
        c += 1;
    }
    out
}

#[expect(clippy::many_single_char_names)]
const fn build_horizontal_scan() -> [u16; SCAN_TABLE_LEN] {
    let mut out = [0u16; SCAN_TABLE_LEN];
    let mut wi = 0;
    while wi < 4 {
        let mut hi = 0;
        while hi < 4 {
            let (w, h) = (4 << wi, 4 << hi);
            let base = scan_offset(w, h);
            let mut c = 0;
            let mut x = 0;
            while x < w {
                let mut y = 0;
                while y < h {
                    out[base + c] = (y * w + x) as u16;
                    c += 1;
                    y += 1;
                }
                x += 1;
            }
            hi += 1;
        }
        wi += 1;
    }
    out
}

#[expect(clippy::many_single_char_names)]
const fn build_two_d_scan() -> [u16; SCAN_TABLE_LEN] {
    let mut out = [0u16; SCAN_TABLE_LEN];
    let mut wi = 0;
    while wi < 4 {
        let mut hi = 0;
        while hi < 4 {
            let (w, h) = (4 << wi, 4 << hi);
            let base = scan_offset(w, h);
            let (w, h) = (w as i32, h as i32);
            let len = (w * h) as usize;
            let (mut x, mut y) = (0i32, 0i32);
            let mut c = 0;
            while c < len {
                out[base + c] = (y * w + x) as u16;
                x += 1;
                y -= 1;
                if y < 0 || x >= w {
                    x += 1;
                    let span = if x < h - 1 - y { x } else { h - 1 - y };
                    x -= span;
                    y += span;
                }
                c += 1;
            }
            hi += 1;
        }
        wi += 1;
    }
    out
}

/// Position `c` of the `coefficient_scan_slice` scan of a `4 << wi` by `4 << hi` block, for tables derived at compile time; `wi`, `hi` above 3 and `c` past the block clamp to the last entry.
#[must_use]
pub const fn coefficient_scan_position(
    wi: usize,
    hi: usize,
    class: TransformClass,
    c: usize,
) -> u16 {
    let (wi, hi) = (if wi < 3 { wi } else { 3 }, if hi < 3 { hi } else { 3 });
    let (w, h) = (4 << wi, 4 << hi);
    let last = w * h - 1;
    let c = if c < last { c } else { last };
    match class {
        TransformClass::Vertical => c as u16,
        TransformClass::Horizontal => HORIZONTAL_SCAN[scan_offset(w, h) + c],
        TransformClass::TwoD => TWO_D_SCAN[scan_offset(w, h) + c],
    }
}

/// Returns the AV2 § 5.20.7.30 `get_scan(txSz, txClass)` coefficient scan order for a `w * h` transform block as a borrowed table (`05-syntax-structures.md` `#s-5-20-7-30`).
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn coefficient_scan_slice(w: usize, h: usize, class: TransformClass) -> Result<&'static [u16]> {
    let invalid = || ReconError::InvalidParameter {
        context: "InvalidScanShape",
    };
    if !matches!(w, 4 | 8 | 16 | 32) || !matches!(h, 4 | 8 | 16 | 32) {
        return Err(invalid());
    }
    let len = w * h;
    let (table, base) = match class {
        TransformClass::Vertical => (VERTICAL_SCAN.as_slice(), 0),
        TransformClass::Horizontal => (HORIZONTAL_SCAN.as_slice(), scan_offset(w, h)),
        TransformClass::TwoD => (TWO_D_SCAN.as_slice(), scan_offset(w, h)),
    };
    table.get(base..base + len).ok_or_else(invalid)
}

#[cfg(test)]
pub(crate) fn coefficient_scan_order(
    w: usize,
    h: usize,
    class: TransformClass,
    out: &mut [u16],
) -> Result<()> {
    let scan = coefficient_scan_slice(w, h, class)?;
    if out.len() != scan.len() {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    out.copy_from_slice(scan); // splot-copy-ok: fill caller-owned scan storage
    Ok(())
}

/// Returns the AV2 § 8.3.2 `get_tx_class(txType)` transform class for a `PlaneTxType` (`08-parsing-process.md` `#s-8-3-2`): the vertical-only transforms map to `TransformClass::Vertical`, the horizontal-only transforms to `TransformClass::Horizontal`, and every other transform (including all 2D and identity transforms) to `TransformClass::TwoD`.
#[must_use]
pub const fn tx_class(plane_tx_type: usize) -> TransformClass {
    match plane_tx_type {
        10 | 12 | 14 => TransformClass::Vertical,
        11 | 13 | 15 => TransformClass::Horizontal,
        _ => TransformClass::TwoD,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const _CONST_CLASS_CHECK: () = assert!(matches!(tx_class(10), TransformClass::Vertical));

    fn scan(w: usize, h: usize, class: TransformClass) -> Vec<u16> {
        let mut out = vec![0u16; w * h];
        coefficient_scan_order(w, h, class, &mut out).unwrap();
        out
    }

    fn assert_is_permutation(order: &[u16], n: usize) {
        let mut seen = vec![false; n];
        for &p in order {
            let p = usize::from(p);
            assert!(p < n, "position {p} out of range for {n}");
            assert!(!seen[p], "position {p} repeated");
            seen[p] = true;
        }
        assert!(seen.iter().all(|&s| s), "not all positions covered");
    }

    #[test]
    fn two_d_4x4_matches_the_spec_anti_diagonal_scan() {
        let expected: [u16; 16] = [0, 4, 1, 8, 5, 2, 12, 9, 6, 3, 13, 10, 7, 14, 11, 15];
        assert_eq!(scan(4, 4, TransformClass::TwoD).as_slice(), &expected);
    }

    #[test]
    fn vertical_scan_is_row_major_identity() {
        let order = scan(8, 4, TransformClass::Vertical);
        for (c, &p) in order.iter().enumerate() {
            assert_eq!(usize::from(p), c, "vertical scan slot {c}");
        }
    }

    #[test]
    fn horizontal_scan_is_column_major_transpose() {
        let expected: [u16; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];
        assert_eq!(scan(4, 4, TransformClass::Horizontal).as_slice(), &expected);
    }

    #[test]
    fn every_shape_and_class_is_a_valid_permutation() {
        for &w in &[4usize, 8, 16, 32] {
            for &h in &[4usize, 8, 16, 32] {
                for class in [
                    TransformClass::TwoD,
                    TransformClass::Horizontal,
                    TransformClass::Vertical,
                ] {
                    assert_is_permutation(&scan(w, h, class), w * h);
                }
            }
        }
    }

    #[test]
    fn rejects_invalid_shape_and_length() {
        let mut out = [0u16; 20];
        assert!(matches!(
            coefficient_scan_order(5, 4, TransformClass::TwoD, &mut out),
            Err(ReconError::InvalidParameter { .. })
        ));
        let mut short = [0u16; 15];
        assert!(matches!(
            coefficient_scan_order(4, 4, TransformClass::TwoD, &mut short),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }

    /// The § 5.20.7.30 walk written straight from the spec text, independent of
    /// the compile-time tables it checks.
    #[expect(clippy::many_single_char_names)]
    fn reference_scan(w: usize, h: usize, class: TransformClass) -> Vec<u16> {
        let mut out = vec![0u16; w * h];
        match class {
            TransformClass::Vertical => {
                for (c, slot) in out.iter_mut().enumerate() {
                    *slot = c as u16;
                }
            }
            TransformClass::Horizontal => {
                let mut c = 0;
                for x in 0..w {
                    for y in 0..h {
                        out[c] = (y * w + x) as u16;
                        c += 1;
                    }
                }
            }
            TransformClass::TwoD => {
                let (wi, hi) = (w as i32, h as i32);
                let (mut x, mut y) = (0i32, 0i32);
                for slot in &mut out {
                    *slot = (y * wi + x) as u16;
                    x += 1;
                    y -= 1;
                    if y < 0 || x >= wi {
                        x += 1;
                        let s = x.min(hi - 1 - y);
                        x -= s;
                        y += s;
                    }
                }
            }
        }
        out
    }

    #[test]
    fn compile_time_tables_match_the_spec_walk_for_every_shape_and_class() {
        for &w in &[4usize, 8, 16, 32] {
            for &h in &[4usize, 8, 16, 32] {
                for class in [
                    TransformClass::TwoD,
                    TransformClass::Horizontal,
                    TransformClass::Vertical,
                ] {
                    let table = coefficient_scan_slice(w, h, class).unwrap();
                    assert_eq!(table.len(), w * h, "{w}x{h} {class:?} length");
                    assert_eq!(
                        table,
                        reference_scan(w, h, class).as_slice(),
                        "{w}x{h} {class:?} scan"
                    );
                }
            }
        }
    }

    #[test]
    fn scan_slice_rejects_an_invalid_shape() {
        assert!(matches!(
            coefficient_scan_slice(5, 4, TransformClass::TwoD),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            coefficient_scan_slice(4, 64, TransformClass::Vertical),
            Err(ReconError::InvalidParameter { .. })
        ));
    }

    #[test]
    fn tx_class_maps_every_plane_tx_type() {
        for t in [10usize, 12, 14] {
            assert_eq!(tx_class(t), TransformClass::Vertical, "txType {t}");
        }
        for t in [11usize, 13, 15] {
            assert_eq!(tx_class(t), TransformClass::Horizontal, "txType {t}");
        }
        for t in 0..=9usize {
            assert_eq!(tx_class(t), TransformClass::TwoD, "txType {t}");
        }
        assert_eq!(tx_class(16), TransformClass::TwoD);
        assert_eq!(tx_class(usize::MAX), TransformClass::TwoD);
    }
}
