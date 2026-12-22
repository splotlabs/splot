// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.7.30 `get_scan` coefficient scan order.

use crate::Result;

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
const VERTICAL_SCAN: [u16; MAX_SCAN_LEN] = {
    let mut out = [0u16; MAX_SCAN_LEN];
    let mut idx = 0;
    while idx < MAX_SCAN_LEN {
        out[idx] = idx as u16;
        idx += 1;
    }
    out
};
const HORIZONTAL_SCAN: [u16; SCAN_TABLE_LEN] = build_scan(false);
const TWO_D_SCAN: [u16; SCAN_TABLE_LEN] = build_scan(true);

const fn scan_offset(w: usize, h: usize) -> usize {
    60 * (w - 4) + w * (h - 4)
}

#[expect(
    clippy::many_single_char_names,
    reason = "the size, position and index"
)]
const fn build_scan(two_d: bool) -> [u16; SCAN_TABLE_LEN] {
    let mut out = [0u16; SCAN_TABLE_LEN];
    let mut idx = 0;
    while idx < 16 {
        let (w, h) = (4 << (idx / 4), 4 << (idx % 4));
        let (base, len) = (scan_offset(w, h), w * h);
        let (mut x, mut y, mut c) = (0i32, 0i32, 0usize);
        while c < len {
            out[base + c] = if two_d {
                let pos = (y * w as i32 + x) as u16;
                x += 1;
                y -= 1;
                if y < 0 || x >= w as i32 {
                    x += 1;
                    let span = if x < h as i32 - 1 - y {
                        x
                    } else {
                        h as i32 - 1 - y
                    };
                    x -= span;
                    y += span;
                }
                pos
            } else {
                ((c % h) * w + c / h) as u16
            };
            c += 1;
        }
        idx += 1;
    }
    out
}

/// Position `c` of the `coefficient_scan_slice` scan of a `(4 << wi) x (4 << hi)` block.
#[must_use]
pub const fn coefficient_scan_position(
    wi: usize,
    hi: usize,
    class: TransformClass,
    c: usize,
) -> u16 {
    let (w, h) = (
        4 << if wi < 3 { wi } else { 3 },
        4 << if hi < 3 { hi } else { 3 },
    );
    let last = w * h - 1;
    let pos = if c < last { c } else { last };
    match class {
        TransformClass::Vertical => pos as u16,
        TransformClass::Horizontal => HORIZONTAL_SCAN[scan_offset(w, h) + pos],
        TransformClass::TwoD => TWO_D_SCAN[scan_offset(w, h) + pos],
    }
}

/// Returns the AV2 § 5.20.7.30 coefficient scan order for a `w * h` transform block.
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn coefficient_scan_slice(w: usize, h: usize, class: TransformClass) -> Result<&'static [u16]> {
    let invalid = || crate::error::param_err("InvalidScanShape");
    if !matches!(w, 4 | 8 | 16 | 32) || !matches!(h, 4 | 8 | 16 | 32) {
        return Err(invalid());
    }
    let (table, base) = match class {
        TransformClass::Vertical => (VERTICAL_SCAN.as_slice(), 0),
        TransformClass::Horizontal => (HORIZONTAL_SCAN.as_slice(), scan_offset(w, h)),
        TransformClass::TwoD => (TWO_D_SCAN.as_slice(), scan_offset(w, h)),
    };
    table.get(base..base + w * h).ok_or_else(invalid)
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
        return Err(crate::ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    out.copy_from_slice(scan); // splot-copy-ok: fill caller-owned scan storage
    Ok(())
}

/// Returns the AV2 § 8.3.2 transform class for `plane_tx_type`.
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
    use crate::ReconError;
    use TransformClass::{Horizontal as H, TwoD as D2, Vertical as V};

    const _CONST_CLASS_CHECK: () = assert!(matches!(tx_class(10), V));

    #[expect(
        clippy::many_single_char_names,
        reason = "the size, position and index"
    )]
    fn reference_scan(w: usize, h: usize, class: TransformClass) -> Vec<u16> {
        let mut out = vec![0u16; w * h];
        match class {
            V => out
                .iter_mut()
                .enumerate()
                .for_each(|(c, slot)| *slot = c as u16),
            H => {
                for x in 0..w {
                    for y in 0..h {
                        out[x * h + y] = (y * w + x) as u16;
                    }
                }
            }
            D2 => {
                let (wi, hi, mut x, mut y) = (w as i32, h as i32, 0i32, 0i32);
                for slot in &mut out {
                    *slot = (y * wi + x) as u16;
                    (x, y) = (x + 1, y - 1);
                    if y < 0 || x >= wi {
                        x += 1;
                        let s = x.min(hi - 1 - y);
                        (x, y) = (x - s, y + s);
                    }
                }
            }
        }
        out
    }

    #[test]
    fn scans_permutations_tx_class_and_errors() {
        assert_eq!(
            coefficient_scan_slice(4, 4, D2).unwrap(),
            &[0, 4, 1, 8, 5, 2, 12, 9, 6, 3, 13, 10, 7, 14, 11, 15]
        );
        assert_eq!(
            coefficient_scan_slice(4, 4, H).unwrap(),
            &[0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15]
        );
        for w in [4usize, 8, 16, 32] {
            for h in [4usize, 8, 16, 32] {
                for class in [D2, H, V] {
                    let table = coefficient_scan_slice(w, h, class).unwrap();
                    let mut out = vec![0u16; w * h];
                    coefficient_scan_order(w, h, class, &mut out).unwrap();
                    assert_eq!(table, out.as_slice());
                    assert_eq!(table, reference_scan(w, h, class).as_slice());
                    let mut seen = vec![false; w * h];
                    for &p in table {
                        assert!(!seen[usize::from(p)]);
                        seen[usize::from(p)] = true;
                    }
                }
            }
        }
        assert!(matches!(
            coefficient_scan_order(5, 4, D2, &mut [0; 20]),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            coefficient_scan_order(4, 4, D2, &mut [0; 15]),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            coefficient_scan_slice(4, 64, V),
            Err(ReconError::InvalidParameter { .. })
        ));
        for t in [0usize, 5, 9, 10, 11, 12, 13, 14, 15, 16, usize::MAX] {
            let want = match t {
                10 | 12 | 14 => V,
                11 | 13 | 15 => H,
                _ => D2,
            };
            assert_eq!(tx_class(t), want);
        }
    }
}
