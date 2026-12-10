// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Eight-bit § 7.20.3 luma Wiener NS filtering in byte lanes.

#[cfg(target_arch = "aarch64")]
use super::WIENER_NS_CONFIG_Y_PAIRS;
use super::{FlatChunks, LumaSubclassLayout, WIENER_NS_LUMA_COEFFS, WIENER_NS_LUMA_TAP_RADIUS};
use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
const UNITS: usize = 14;
#[cfg(target_arch = "x86_64")]
const LANES: usize = 32;
const MAX_CLASSES: usize = 16;
pub(crate) const STAGE_STRIDE: usize = 3 * 512 / 2 + 2 * WIENER_NS_LUMA_TAP_RADIUS;
const GROUP_ROWS: usize = 12;

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
enum Weight {
    Coeff(usize),
    UpperCenter,
    LowerCenter,
}

#[cfg(target_arch = "x86_64")]
use Weight::{Coeff, LowerCenter, UpperCenter};

#[cfg(target_arch = "x86_64")]
const UNIT_WEIGHTS: [[Weight; 2]; UNITS] = [
    [Coeff(6), Coeff(2)],
    [Coeff(8), Coeff(4)],
    [Coeff(0), Coeff(5)],
    [Coeff(13), Coeff(11)],
    [Coeff(1), UpperCenter],
    [Coeff(2), Coeff(6)],
    [Coeff(5), Coeff(0)],
    [Coeff(4), Coeff(8)],
    [Coeff(11), Coeff(13)],
    [LowerCenter, Coeff(1)],
    [Coeff(12), Coeff(10)],
    [Coeff(14), Coeff(15)],
    [Coeff(7), Coeff(9)],
    [Coeff(3), Coeff(3)],
];

#[cfg(target_arch = "x86_64")]
type UnitWeights = [[i8; 2]; UNITS];

#[cfg(target_arch = "x86_64")]
pub(super) fn unit_weights(coeffs: &[i16; WIENER_NS_LUMA_COEFFS]) -> Option<UnitWeights> {
    let coeffs = coeffs.map(i32::from);
    let (positive, negative) = coeffs
        .iter()
        .chain([&coeffs[3]])
        .fold((0, 0), |(p, n), &c| (p + c.max(0), n - c.min(0)));
    if positive.max(negative) > 128 {
        return None;
    }
    let upper = negative - positive;
    let lower = upper + 2 * coeffs[3];
    let mut weights = [[0i8; 2]; UNITS];
    for (slot, pair) in weights.iter_mut().zip(UNIT_WEIGHTS) {
        let values = pair.map(|weight| match weight {
            Coeff(j) => coeffs[j],
            UpperCenter => upper,
            LowerCenter => lower,
        });
        *slot = [i8::try_from(values[0]).ok()?, i8::try_from(values[1]).ok()?];
    }
    Some(weights)
}

#[cfg(target_arch = "x86_64")]
type ClassWeights = UnitWeights;
#[cfg(target_arch = "x86_64")]
use unit_weights as class_weights;
#[cfg(not(target_arch = "x86_64"))]
type ClassWeights = PairWeights;
#[cfg(not(target_arch = "x86_64"))]
use pair_weights as class_weights;

#[cfg(not(target_arch = "x86_64"))]
const PAIR_ORDER: [usize; WIENER_NS_LUMA_COEFFS] =
    [0, 6, 7, 8, 1, 9, 10, 11, 2, 3, 12, 13, 4, 5, 14, 15];

#[cfg(not(target_arch = "x86_64"))]
type PairWeights = [i16; WIENER_NS_LUMA_COEFFS + 1];

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn pair_weights(coeffs: &[i16; WIENER_NS_LUMA_COEFFS]) -> Option<PairWeights> {
    let mut weights = [0; WIENER_NS_LUMA_COEFFS + 1];
    for (slots, group) in weights.chunks_exact_mut(4).zip(PAIR_ORDER.chunks_exact(4)) {
        let (mut positive, mut negative) = (0, 0);
        for (slot, &j) in slots.iter_mut().zip(group) {
            *slot = coeffs[j];
            positive += i32::from(coeffs[j]).max(0);
            negative -= i32::from(coeffs[j]).min(0);
        }
        if positive.max(negative) > 64 {
            return None;
        }
    }
    let sum: i32 = coeffs.iter().map(|&c| i32::from(c)).sum();
    weights[WIENER_NS_LUMA_COEFFS] = i16::try_from(128 - 2 * sum).ok()?;
    Some(weights)
}

#[derive(Debug, Default)]
pub(super) struct EightBitLuma {
    staged: Vec<[u8; STAGE_STRIDE]>,
    classes: Vec<ClassWeights>,
    prepared: Vec<[i16; WIENER_NS_LUMA_COEFFS]>,
    #[cfg(target_arch = "x86_64")]
    tables: [[u8; 2 * MAX_CLASSES]; UNITS],
}

impl EightBitLuma {
    pub(super) fn stage<'r, T: crate::ReconSample>(
        &mut self,
        backend: SimdBackend,
        rows: impl Fn(usize) -> Option<&'r [T]>,
        width: usize,
        height: usize,
    ) -> bool {
        let padded_width = width + 2 * WIENER_NS_LUMA_TAP_RADIUS;
        let padded_rows = height + 2 * WIENER_NS_LUMA_TAP_RADIUS;
        let len = padded_rows + GROUP_ROWS;
        if padded_width > STAGE_STRIDE
            || self
                .staged
                .try_reserve(len.saturating_sub(self.staged.len()))
                .is_err()
        {
            return false;
        }
        if self.staged.len() < len {
            self.staged.resize(len, [0; STAGE_STRIDE]);
        }
        if T::u8_slice(&[]).is_some() {
            return self
                .staged
                .iter_mut()
                .take(padded_rows)
                .enumerate()
                .all(|(index, staged)| {
                    rows(index)
                        .and_then(|row| row.get(..padded_width))
                        .and_then(T::u8_slice)
                        .is_some_and(|row| {
                            staged[..padded_width].copy_from_slice(row); // splot-copy-ok: fixed-stride byte-lane kernel rows
                            true
                        })
                });
        }
        splot_core::with_simd!(backend, simd => {
            self.staged[..padded_rows]
                .iter_mut()
                .enumerate()
                .all(|(index, staged)| {
                    rows(index)
                        .and_then(|row| row.get(..padded_width))
                        .and_then(T::u16_slice)
                        .is_some_and(|row| narrow_row_lanes(simd, &mut staged[..padded_width], row))
                })
        })
    }

    pub(super) fn prepare(
        &mut self,
        backend: SimdBackend,
        width: usize,
        coeffs_by_class: &[[i16; WIENER_NS_LUMA_COEFFS]],
        layout: LumaSubclassLayout<'_>,
    ) -> bool {
        if packed_token(backend).is_none()
            || width < MIN_WIDTH
            || coeffs_by_class.len() > MAX_CLASSES
            || matches!(layout, LumaSubclassLayout::Samples(_))
        {
            return false;
        }
        if self.prepared == coeffs_by_class {
            return !self.classes.is_empty();
        }
        self.prepared.clear();
        self.prepared.extend_from_slice(coeffs_by_class); // splot-copy-ok: weight-cache key, not samples
        self.classes.clear();
        for coeffs in coeffs_by_class {
            let Some(weights) = class_weights(coeffs) else {
                self.classes.clear();
                return false;
            };
            self.classes.push(weights);
        }
        #[cfg(target_arch = "x86_64")]
        {
            for (class, weights) in self.classes.iter().enumerate() {
                for (unit, pair) in weights.iter().enumerate() {
                    let [first, second] = pair.map(|w| w as u8);
                    self.tables[unit][2 * class] = first;
                    self.tables[unit][2 * class + 1] = second;
                }
            }
        }
        true
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn filter_cell_rows<O: ByteLaneOutput>(
        &self,
        backend: SimdBackend,
        output: &mut [O],
        output_stride: usize,
        (first, end, origin): (usize, usize, usize),
        width: usize,
        layout: LumaSubclassLayout<'_>,
        flat: &FlatChunks<WIENER_NS_LUMA_TAP_RADIUS>,
    ) -> usize {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if let Some(token) = packed_token(backend) {
            return packed_rows(
                token,
                self,
                output,
                output_stride,
                (first, end, origin),
                width,
                layout,
                flat,
            );
        }
        let _ = (
            backend,
            output,
            output_stride,
            first,
            end,
            origin,
            width,
            layout,
            flat,
        );
        0
    }
}

#[cfg(target_arch = "x86_64")]
const MIN_WIDTH: usize = LANES;
#[cfg(not(target_arch = "x86_64"))]
const MIN_WIDTH: usize = 16;

#[cfg(target_arch = "x86_64")]
type PackedToken = fearless_simd::Avx2;
#[cfg(target_arch = "aarch64")]
type PackedToken = fearless_simd::Neon;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
type PackedToken = core::convert::Infallible;

#[cfg(target_arch = "x86_64")]
use avx2::filter_cell_rows as packed_rows;
#[cfg(target_arch = "aarch64")]
use paired::filter_cell_rows as packed_rows;

fn packed_token(backend: SimdBackend) -> Option<PackedToken> {
    #[cfg(target_arch = "x86_64")]
    {
        backend.avx2_token()
    }
    #[cfg(target_arch = "aarch64")]
    {
        backend.neon_token()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = backend;
        None
    }
}

#[inline]
fn narrow_row_lanes<S: fearless_simd::Simd>(simd: S, staged: &mut [u8], row: &[u16]) -> bool {
    use fearless_simd::{prelude::*, u16x16};
    let len = staged.len().min(row.len());
    let (staged, row) = (&mut staged[..len], &row[..len]);
    let narrow = |lanes: &[u16; 32], out: &mut [u8; 32]| {
        let (low, high) = lanes.split_at(16);
        let (low, high) = (
            u16x16::from_slice(simd, low),
            u16x16::from_slice(simd, high),
        );
        low.narrow(high).store_array(out);
        low.max(high)
    };
    let Some(last) = len.checked_sub(32) else {
        let (mut lanes, mut bytes) = ([0; 32], [0; 32]);
        lanes[..len].copy_from_slice(row); // splot-copy-ok: zero-padded chunk of a row under 32 samples
        let peak = narrow(&lanes, &mut bytes);
        staged.copy_from_slice(&bytes[..len]); // splot-copy-ok: narrowed chunk into the staged row
        return peak.reduce_max() <= 255;
    };
    let mut peak = u16x16::splat(simd, 0);
    for chunk in 0..len.div_ceil(32) {
        let at = (32 * chunk).min(last);
        let (Some(lanes), Some(out)) = (
            row.get(at..).and_then(<[u16]>::first_chunk::<32>),
            staged.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<32>),
        ) else {
            return false;
        };
        peak = peak.max(narrow(lanes, out));
    }
    peak.reduce_max() <= 255
}

pub(crate) trait ByteLaneOutput: Copy {
    fn store16<S: fearless_simd::Simd>(
        simd: S,
        bytes: fearless_simd::u8x16<S>,
        output: &mut [Self; 16],
    );

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn store32<S: fearless_simd::Simd>(
        simd: S,
        bytes: fearless_simd::u8x32<S>,
        output: &mut [Self; 32],
    ) {
        let (b0, b1) = simd.split_u8x32(bytes);
        let (out0, out1) = output.split_at_mut(16);
        let (Some(out0), Some(out1)) = (out0.first_chunk_mut::<16>(), out1.first_chunk_mut::<16>())
        else {
            return;
        };
        Self::store16(simd, b0, out0);
        Self::store16(simd, b1, out1);
    }
}

impl ByteLaneOutput for u8 {
    #[inline]
    fn store16<S: fearless_simd::Simd>(
        _simd: S,
        bytes: fearless_simd::u8x16<S>,
        output: &mut [Self; 16],
    ) {
        use fearless_simd::SimdBase;
        bytes.store_array(output);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn store32<S: fearless_simd::Simd>(
        _simd: S,
        bytes: fearless_simd::u8x32<S>,
        output: &mut [Self; 32],
    ) {
        use fearless_simd::SimdBase;
        bytes.store_array(output);
    }
}

impl ByteLaneOutput for u16 {
    #[inline]
    fn store16<S: fearless_simd::Simd>(
        _simd: S,
        bytes: fearless_simd::u8x16<S>,
        output: &mut [Self; 16],
    ) {
        use fearless_simd::{SimdBase, SimdWiden};
        let (low, high) = bytes.widen();
        let (out_lo, out_hi) = output.split_at_mut(8);
        low.store_slice(out_lo);
        high.store_slice(out_hi);
    }
}

#[cfg(test)]
mod tests {
    use super::super::WIENER_NS_CONFIG_Y_PAIRS;
    use super::*;
    use crate::test_backend;

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_wiener_luma_packed_rows() {
        use super::super::{
            CELL_REACH, LUMA_WINDOW_ROWS, LumaTaps, WienerNsLumaFilter, WienerNsLumaScratch,
            filter_luma_cell_groups, prepare_luma_padded, tests::reference_luma,
        };
        use crate::BitDepth;
        use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
        use crate::lr_madd::{
            Classes,
            row_fixture::{Rows, checked_word_rows},
        };
        use crate::restoration_test_pattern::pattern_plane;

        const W: usize = 32;
        const H: usize = 4;
        const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
        const STRIDE: usize = W + 3;
        const PAD: usize = W + 2 * R;
        const GUARD: u8 = 0xa5;
        const LABEL: &str = "recon/wiener-ns-luma/8bit/32x4/packed-cells";
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let (implementation, source) = if cfg!(target_arch = "x86_64") {
            (
                "wiener.ns.luma.packed.avx2",
                KernelSource::NativeSimd("avx2"),
            )
        } else {
            (
                "wiener.ns.luma.paired.neon",
                KernelSource::GenericSimd("neon"),
            )
        };
        let depth = BitDepth::Eight;
        let samples = pattern_plane::<u8>(PAD, H + 2 * R, depth, 3, 0x9e37_79b9_7f4a_7c15);
        let rows: [&[u8]; H + 2 * R] = core::array::from_fn(|i| &samples[i * PAD..(i + 1) * PAD]);
        let coeffs = [[1; WIENER_NS_LUMA_COEFFS], [-2; WIENER_NS_LUMA_COEFFS]];
        let cells = [0, 1, 0, 1, 0, 1, 0, 1];
        let by_sample: [usize; W * H] = core::array::from_fn(|i| usize::from(cells[i % W / 4]));
        let layout = LumaSubclassLayout::Cells {
            values: &cells,
            cols: cells.len(),
        };
        let mut flat = FlatChunks::new();
        flat.update(backend, &rows, 0, W);
        assert!(!flat.any());

        let filter = WienerNsLumaFilter {
            width: W,
            height: H,
            output_stride: STRIDE,
            bit_depth: depth,
            coeffs_by_class: &coeffs,
            subclasses: Some(&by_sample),
        };
        let mut prepared = WienerNsLumaScratch::default();
        let context = prepare_luma_padded(
            backend,
            H * STRIDE,
            &filter,
            (&rows, 0),
            layout,
            &mut prepared,
        )
        .unwrap();
        let mut expected = [GUARD; H * STRIDE + 2];
        reference_luma(&mut expected[1..], &filter, &rows);
        let hash = fingerprint(
            samples
                .iter()
                .copied()
                .chain(cells)
                .chain(coeffs.into_iter().flatten().flat_map(i16::to_le_bytes)),
        );
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"storage_bits":8,"width":{W},"height":{H},"source_stride":{PAD},"tap_radius":{R},"destination_stride":{STRIDE},"destination_offset":1,"guard":{GUARD},"pixels_per_call":{},"timed_work":"prepared-rows"}}"#,
            W * H,
        );
        let fixture = Fixture {
            workload_id: LABEL,
            descriptor: &desc,
            input_fingerprint: hash,
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation,
            source,
            production_dispatch: false,
        };
        if let Some(token) = packed_token(backend) {
            assert!(context.eight_bit);
            checked_case(
                LABEL,
                &fixture,
                &mut [GUARD; H * STRIDE + 2],
                |out| {
                    packed_rows(
                        token,
                        &prepared.eight_bit,
                        &mut out[1..],
                        STRIDE,
                        (0, H, 0),
                        W,
                        layout,
                        &flat,
                    )
                },
                |out, width| {
                    assert_eq!(width, W);
                    assert_eq!(*out, expected);
                },
            );
        }
        let grouped_desc = desc.replace("prepared-rows", "group-and-filter-rows");
        checked_word_rows::<LumaTaps, LUMA_WINDOW_ROWS, CELL_REACH, { H * STRIDE + 2 }>(
            backend,
            "wiener.ns.luma",
            || Rows {
                window: &rows,
                classes: Classes::Cells {
                    cells: &cells,
                    table: &prepared.prepared_classes,
                },
                width: W,
                height: H,
                stride: STRIDE,
                max_sample: context.max_sample,
            },
            &fixture,
            &grouped_desc,
            &expected,
            |out| {
                filter_luma_cell_groups(
                    backend,
                    &mut out[1..],
                    STRIDE,
                    &rows,
                    (0, H, 0),
                    (0, W),
                    &prepared.prepared_classes,
                    layout,
                    (context.max_sample, &flat),
                )
                .unwrap()
                    == W
            },
        );
    }

    /// Rows of every width 1..=64, in range and with one sample above 255
    /// at each position, narrow like the per-sample `as u8` oracle.
    #[test]
    fn narrow_row_matches_the_sample_oracle() {
        for len in 1..=64 {
            let row: Vec<u16> = (0..len)
                .map(|i| [255, 0, (i * 37 % 256) as u16][i % 3])
                .collect();
            for spike in [None].into_iter().chain((0..len).map(Some)) {
                let mut row = row.clone();
                if let Some(at) = spike {
                    row[at] = 256 + at as u16;
                }
                let mut staged = vec![7u8; len + 1];
                let fits = baseline_simd!(simd => narrow_row_lanes(simd, &mut staged[..len], &row));
                assert_eq!(fits, spike.is_none(), "{len} {spike:?}");
                if spike.is_none() {
                    let want: Vec<u8> = row.iter().map(|&sample| sample as u8).collect();
                    assert_eq!(&staged[..len], &want[..], "{len}");
                }
                assert_eq!(staged[len], 7, "{len}");
            }
        }
    }

    /// Every vector the kernel fills holds the § 7.20.3 sum of its class,
    /// for random and extreme classes, cell maps, samples, and widths. On
    /// aarch64 every class prepares and every whole vector is filled.
    #[test]
    fn kernel_vectors_match_the_scalar_sum() {
        const MIN: [i16; WIENER_NS_LUMA_COEFFS] = [
            -24, -24, -14, -14, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8,
        ];
        const K: [u32; WIENER_NS_LUMA_COEFFS] = [6, 6, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % limit
        };
        let r = WIENER_NS_LUMA_TAP_RADIUS;
        let mut luma = EightBitLuma::default();
        let mut filled = 0;
        for case in 0..60 {
            let width = [16, 32, 48, 64, 80, 40, 128][case % 7];
            let height = 1 + next(12) as usize;
            let coeffs: Vec<[i16; WIENER_NS_LUMA_COEFFS]> = if case == 1 {
                (0..16)
                    .map(|class| [39, 39, 17, 0, class, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
                    .collect()
            } else {
                (0..=next(16))
                    .map(|_| {
                        let style = next(4);
                        core::array::from_fn(|j| {
                            let span = 1u64 << K[j];
                            MIN[j] + [0, span - 1, next(span), next(span)][style as usize] as i16
                        })
                    })
                    .collect()
            };
            let rows: Vec<Vec<u16>> = (0..height + 2 * r)
                .map(|_| {
                    let style = next(3);
                    (0..width + 2 * r)
                        .map(|_| match style {
                            0 => [0, 255][next(2) as usize],
                            _ => next(256) as u16,
                        })
                        .collect()
                })
                .collect();
            let cols = width / 4;
            let values: Vec<u8> = (0..cols * height.div_ceil(4))
                .map(|_| next(coeffs.len() as u64) as u8)
                .collect();
            let layout = if case % 2 == 0 {
                LumaSubclassLayout::Uniform
            } else {
                LumaSubclassLayout::Cells {
                    values: &values,
                    cols,
                }
            };
            assert!(luma.stage(
                test_backend(),
                |index| rows.get(index).map(Vec::as_slice),
                width,
                height
            ));
            let prepared = luma.prepare(test_backend(), width, &coeffs, layout);
            #[cfg(target_arch = "aarch64")]
            assert!(prepared, "case {case}");
            if case == 1 && packed_token(test_backend()).is_some() {
                assert!(prepared);
            }
            if !prepared {
                continue;
            }
            let mut output = vec![0u8; width * height];
            for first in (0..height).step_by(4) {
                let end = (first + 4).min(height);
                let done = luma.filter_cell_rows(
                    test_backend(),
                    &mut output[first * width..],
                    width,
                    (first, end, first),
                    width,
                    layout,
                    &FlatChunks::new(),
                );
                #[cfg(target_arch = "aarch64")]
                assert_eq!(done, width / 16 * 16, "case {case}");
                if case == 1 {
                    assert_eq!(done, width);
                }
                filled += done;
                for y in first..end {
                    for x in 0..done {
                        let class = match layout {
                            LumaSubclassLayout::Cells { values, cols } => {
                                usize::from(values[(y / 4) * cols + x / 4])
                            }
                            _ => 0,
                        };
                        let c = &coeffs[class];
                        let at = |dy: isize, dx: isize| {
                            i32::from(
                                rows[r.wrapping_add_signed(dy) + y][r.wrapping_add_signed(dx) + x],
                            )
                        };
                        let sum: i32 = c.iter().map(|&c| i32::from(c)).sum();
                        let mut total = (128 - 2 * sum) * at(0, 0) + 64;
                        for &(dy, dx, j) in &WIENER_NS_CONFIG_Y_PAIRS {
                            total += i32::from(c[j]) * (at(dy, dx) + at(-dy, -dx));
                        }
                        let expected = (total >> 7).clamp(0, 255) as u8;
                        assert_eq!(output[y * width + x], expected, "case {case} ({x}, {y})");
                    }
                }
            }
        }
        #[cfg(target_arch = "aarch64")]
        assert!(filled > 0);
        let _ = filled;
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use core::arch::x86_64::*;

    use fearless_simd::{Avx2, SimdBase, SimdInto, u8x32};

    use super::{
        ByteLaneOutput, EightBitLuma, FlatChunks, GROUP_ROWS, LANES, LumaSubclassLayout,
        STAGE_STRIDE, UNITS, UnitWeights, WIENER_NS_LUMA_TAP_RADIUS,
    };

    const PAIR_UNITS: usize = 10;
    const REACH: usize = LANES + 2 * WIENER_NS_LUMA_TAP_RADIUS;
    const INTERLEAVED: usize = UNITS - PAIR_UNITS;
    type Row = [u8; STAGE_STRIDE];

    #[derive(Clone, Copy)]
    struct Weights {
        pairs: [__m256i; PAIR_UNITS],
        low: [__m256i; INTERLEAVED],
        high: [__m256i; INTERLEAVED],
    }

    #[inline]
    fn at<const O: usize>(row: &Row, x: usize) -> &[u8; LANES] {
        row.get(x + O..)
            .and_then(<[u8]>::first_chunk::<LANES>)
            .unwrap_or(&[0; LANES])
    }

    fearless_simd::kernel!(
        #[inline]
        fn uniform_weights(t: Avx2, weights: &UnitWeights) -> Weights {
            let _ = t;
            let splat =
                |pair: [i8; 2]| _mm256_set1_epi16(i16::from_le_bytes(pair.map(|w| w as u8)));
            let interleaved: [__m256i; INTERLEAVED] =
                core::array::from_fn(|unit| splat(weights[PAIR_UNITS + unit]));
            Weights {
                pairs: core::array::from_fn(|unit| splat(weights[unit])),
                low: interleaved,
                high: interleaved,
            }
        }
    );

    fearless_simd::kernel!(
        #[inline]
        fn mixed_weights(t: Avx2, tables: &[[u8; 32]; UNITS], cells: &[u8; 8]) -> Weights {
            let classes = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(i64::from_le_bytes(*cells)));
            let patterns = [
                classes,
                _mm256_shuffle_epi32::<0x50>(classes),
                _mm256_shuffle_epi32::<0xfa>(classes),
            ];
            let selectors = patterns.map(|pattern| {
                let odd = _mm256_and_si256(pattern, _mm256_set1_epi32(1));
                let high = _mm256_sub_epi32(_mm256_setzero_si256(), odd);
                let offset = _mm256_and_si256(high, _mm256_set1_epi8(2));
                let bytes = _mm256_setr_epi32(
                    0x0100_0100,
                    0x0504_0504,
                    0x0908_0908,
                    0x0d0c_0d0c,
                    0x0100_0100,
                    0x0504_0504,
                    0x0908_0908,
                    0x0d0c_0d0c,
                );
                (
                    _mm256_srli_epi32::<1>(pattern),
                    _mm256_or_si256(bytes, offset),
                )
            });
            let weights = |unit: usize, set: usize| {
                let table: __m256i = u8x32::load_array_ref(t, &tables[unit]).into();
                let (dwords, bytes) = selectors[set];
                _mm256_shuffle_epi8(_mm256_permutevar8x32_epi32(table, dwords), bytes)
            };
            Weights {
                pairs: core::array::from_fn(|unit| weights(unit, 0)),
                low: core::array::from_fn(|unit| weights(PAIR_UNITS + unit, 1)),
                high: core::array::from_fn(|unit| weights(PAIR_UNITS + unit, 2)),
            }
        }
    );

    fearless_simd::kernel!(
        #[inline]
        fn filter_row(t: Avx2, rows: &[Row; 9], x: usize, w: &Weights) -> __m256i {
            let x = x.min(STAGE_STRIDE - REACH);
            macro_rules! ld {
                ($row:literal, $col:literal) => {
                    __m256i::from(u8x32::load_array_ref(t, at::<$col>(&rows[$row], x)))
                };
            }
            let madd = |bytes: __m256i, weights: __m256i| _mm256_maddubs_epi16(bytes, weights);
            let add = |a: __m256i, b: __m256i| _mm256_add_epi16(a, b);
            let interleaved = |a: __m256i, b: __m256i, unit: usize| {
                (
                    madd(_mm256_unpacklo_epi8(a, b), w.low[unit]),
                    madd(_mm256_unpackhi_epi8(a, b), w.high[unit]),
                )
            };
            let finish = |bias: i16, even: __m256i, odd: __m256i, parts: &[(__m256i, __m256i)]| {
                let (mut low, mut high) = (
                    add(_mm256_set1_epi16(bias), _mm256_unpacklo_epi16(even, odd)),
                    add(_mm256_set1_epi16(bias), _mm256_unpackhi_epi16(even, odd)),
                );
                for &(l, h) in parts {
                    low = add(low, l);
                    high = add(high, h);
                }
                (low, high)
            };

            let even = add(
                add(madd(ld!(2, 3), w.pairs[0]), madd(ld!(3, 2), w.pairs[1])),
                add(madd(ld!(3, 4), w.pairs[2]), madd(ld!(4, 0), w.pairs[3])),
            );
            let even = add(even, madd(ld!(4, 3), w.pairs[4]));
            let odd = add(
                add(madd(ld!(2, 4), w.pairs[0]), madd(ld!(3, 3), w.pairs[1])),
                add(madd(ld!(3, 5), w.pairs[2]), madd(ld!(4, 1), w.pairs[3])),
            );
            let odd = add(odd, madd(ld!(4, 4), w.pairs[4]));
            let upper = finish(
                (0x8000u16 + 64) as i16,
                even,
                odd,
                &[
                    interleaved(ld!(0, 4), ld!(1, 4), 0),
                    interleaved(ld!(1, 1), ld!(1, 7), 1),
                    interleaved(ld!(2, 5), ld!(3, 6), 2),
                    interleaved(ld!(4, 2), ld!(4, 6), 3),
                ],
            );

            let even = add(
                add(madd(ld!(6, 4), w.pairs[5]), madd(ld!(5, 3), w.pairs[6])),
                add(madd(ld!(5, 5), w.pairs[7]), madd(ld!(4, 7), w.pairs[8])),
            );
            let even = add(even, madd(ld!(4, 4), w.pairs[9]));
            let odd = add(
                add(madd(ld!(6, 5), w.pairs[5]), madd(ld!(5, 4), w.pairs[6])),
                add(madd(ld!(5, 6), w.pairs[7]), madd(ld!(4, 8), w.pairs[8])),
            );
            let odd = add(odd, madd(ld!(4, 5), w.pairs[9]));
            let lower = finish(
                i16::MAX,
                even,
                odd,
                &[
                    interleaved(ld!(8, 4), ld!(7, 4), 0),
                    interleaved(ld!(7, 7), ld!(7, 1), 1),
                    interleaved(ld!(6, 3), ld!(5, 2), 2),
                ],
            );

            let center = ld!(4, 4);
            let zero = _mm256_setzero_si256();
            let bias = _mm256_set1_epi16(i16::MIN);
            let value = |upper: __m256i, lower: __m256i, center: __m256i| {
                let average = _mm256_avg_epu16(upper, lower);
                add(
                    _mm256_srai_epi16::<6>(_mm256_xor_si256(average, bias)),
                    center,
                )
            };
            _mm256_packus_epi16(
                value(upper.0, lower.0, _mm256_unpacklo_epi8(center, zero)),
                value(upper.1, lower.1, _mm256_unpackhi_epi8(center, zero)),
            )
        }
    );

    #[expect(clippy::too_many_arguments)]
    pub(super) fn filter_cell_rows<O: ByteLaneOutput>(
        t: Avx2,
        luma: &EightBitLuma,
        output: &mut [O],
        output_stride: usize,
        (first, end, origin): (usize, usize, usize),
        width: usize,
        layout: LumaSubclassLayout<'_>,
        flat: &FlatChunks<WIENER_NS_LUMA_TAP_RADIUS>,
    ) -> usize {
        let Some(group) = luma
            .staged
            .get(first..)
            .and_then(<[Row]>::first_chunk::<GROUP_ROWS>)
        else {
            return 0;
        };
        let mut x = 0;
        while x + LANES <= width && x + REACH <= STAGE_STRIDE {
            if let Some(value) = flat.chunk_value(x / LANES) {
                let value = u8::try_from(value).unwrap_or(u8::MAX);
                for r in first..end {
                    let Some(target) = output
                        .get_mut((r - origin) * output_stride + x..)
                        .and_then(<[O]>::first_chunk_mut::<LANES>)
                    else {
                        return x;
                    };
                    O::store32(t, u8x32::splat(t, value), target);
                }
                x += LANES;
                continue;
            }
            let weights = match layout {
                LumaSubclassLayout::Uniform => match luma.classes.first() {
                    Some(class) => uniform_weights(t, class),
                    None => break,
                },
                LumaSubclassLayout::Cells { values, cols } => {
                    let Some(cells) = values
                        .get((first / 4) * cols + x / 4..)
                        .and_then(<[u8]>::first_chunk::<8>)
                    else {
                        break;
                    };
                    if *cells == [cells[0]; 8] {
                        let Some(class) = luma.classes.get(usize::from(cells[0])) else {
                            break;
                        };
                        uniform_weights(t, class)
                    } else {
                        mixed_weights(t, &luma.tables, cells)
                    }
                }
                LumaSubclassLayout::Samples(_) => break,
            };
            for r in first..end {
                let Some(rows) = group.get(r - first..).and_then(<[Row]>::first_chunk::<9>) else {
                    return x;
                };
                let Some(target) = output
                    .get_mut((r - origin) * output_stride + x..)
                    .and_then(<[O]>::first_chunk_mut::<LANES>)
                else {
                    return x;
                };
                let bytes: u8x32<Avx2> = filter_row(t, rows, x, &weights).simd_into(t);
                O::store32(t, bytes, target);
            }
            x += LANES;
        }
        x
    }
}

#[cfg(target_arch = "aarch64")]
mod paired {
    use fearless_simd::{Simd, i16x8, i32x4, prelude::*, u8x16};

    use super::{
        ByteLaneOutput, EightBitLuma, FlatChunks, GROUP_ROWS, LumaSubclassLayout, PAIR_ORDER,
        PairWeights, STAGE_STRIDE, WIENER_NS_CONFIG_Y_PAIRS, WIENER_NS_LUMA_COEFFS,
        WIENER_NS_LUMA_TAP_RADIUS,
    };

    const LANES: usize = 16;
    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    const REACH: usize = LANES + 2 * R;
    const SLOTS: usize = WIENER_NS_LUMA_COEFFS + 1;
    type Row = [u8; STAGE_STRIDE];

    #[allow(
        clippy::inline_always,
        reason = "the row kernel must inline into its row loop"
    )]
    #[inline(always)]
    fn filter_row<S: Simd>(
        simd: S,
        rows: &[Row; 9],
        x: usize,
        weight: &impl Fn(usize, usize) -> i16x8<S>,
    ) -> u8x16<S> {
        let x = x.min(STAGE_STRIDE - REACH);
        let window: [&[u8; REACH]; 9] = rows.each_ref().map(|row| {
            row.get(x..)
                .and_then(<[u8]>::first_chunk::<REACH>)
                .unwrap_or(&[0; REACH])
        });
        let load = |dy: isize, dx: isize| {
            let row = window[R.wrapping_add_signed(dy)];
            u8x16::load_array_ref(
                simd,
                row[R.wrapping_add_signed(dx)..]
                    .first_chunk::<LANES>()
                    .unwrap_or(&[0; LANES]),
            )
        };
        let mut groups = [i16x8::splat(simd, 0); 8];
        // A literal slot makes every tap offset a constant.
        macro_rules! pairs {
            ($($slot:literal)*) => {$({
                const TAP: (isize, isize, usize) = WIENER_NS_CONFIG_Y_PAIRS[PAIR_ORDER[$slot]];
                let (low, high) = load(TAP.0, TAP.1).widening_add(load(-TAP.0, -TAP.1));
                groups[$slot / 4 * 2] += low.bitcast::<i16x8<S>>() * weight($slot, 0);
                groups[$slot / 4 * 2 + 1] += high.bitcast::<i16x8<S>>() * weight($slot, 1);
            })*};
        }
        pairs!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
        let (center_low, center_high) = load(0, 0).widen();
        let half = |half: usize, center: i16x8<S>| {
            let (g0, g1) = groups[half].widening_add(groups[2 + half]);
            let (g2, g3) = groups[4 + half].widening_add(groups[6 + half]);
            let (m0, m1) = center.widening_mul(weight(WIENER_NS_LUMA_COEFFS, half));
            let round = i32x4::splat(simd, 64);
            let value = simd
                .saturating_narrow_i32x4((g0 + g2 + m0 + round) >> 7, (g1 + g3 + m1 + round) >> 7)
                .max(i16x8::splat(simd, 0));
            value.bitcast()
        };
        simd.saturating_narrow_u16x8(
            half(0, center_low.bitcast()),
            half(1, center_high.bitcast()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn filter_cell_rows<S: Simd, O: ByteLaneOutput>(
        simd: S,
        luma: &EightBitLuma,
        output: &mut [O],
        output_stride: usize,
        (first, end, origin): (usize, usize, usize),
        width: usize,
        layout: LumaSubclassLayout<'_>,
        flat: &FlatChunks<WIENER_NS_LUMA_TAP_RADIUS>,
    ) -> usize {
        let Some(group) = luma
            .staged
            .get(first..)
            .and_then(<[Row]>::first_chunk::<GROUP_ROWS>)
        else {
            return 0;
        };
        let rows = (first, end, origin);
        let mut x = 0;
        while x + LANES <= width && x + REACH <= STAGE_STRIDE {
            if let Some(value) = flat.chunk_value(x / 32) {
                let value = u8::try_from(value).unwrap_or(u8::MAX);
                for r in first..end {
                    let Some(target) = output
                        .get_mut((r - origin) * output_stride + x..)
                        .and_then(<[O]>::first_chunk_mut::<LANES>)
                    else {
                        return x;
                    };
                    O::store16(simd, u8x16::splat(simd, value), target);
                }
                x += LANES;
                continue;
            }
            let cells: [Option<&PairWeights>; 4] = match layout {
                LumaSubclassLayout::Uniform => [luma.classes.first(); 4],
                LumaSubclassLayout::Cells { values, cols } => {
                    let Some(cells) = values
                        .get((first / 4) * cols + x / 4..)
                        .and_then(<[u8]>::first_chunk::<4>)
                    else {
                        break;
                    };
                    cells.map(|class| luma.classes.get(usize::from(class)))
                }
                LumaSubclassLayout::Samples(_) => break,
            };
            let [Some(c0), Some(c1), Some(c2), Some(c3)] = cells else {
                break;
            };
            let uniform = core::ptr::eq(c0, c1) && core::ptr::eq(c1, c2) && core::ptr::eq(c2, c3);
            let done = if uniform {
                let weight = |slot: usize, _| i16x8::splat(simd, c0[slot]);
                filter_rows(simd, group, (output, output_stride), rows, x, &weight)
            } else {
                let cells = [c0, c1, c2, c3];
                let mixed: [[[i16; 8]; 2]; SLOTS] = core::array::from_fn(|slot| {
                    core::array::from_fn(|half| {
                        core::array::from_fn(|lane| cells[2 * half + lane / 4][slot])
                    })
                });
                let weight =
                    |slot: usize, half: usize| i16x8::load_array_ref(simd, &mixed[slot][half]);
                filter_rows(simd, group, (output, output_stride), rows, x, &weight)
            };
            if !done {
                return x;
            }
            x += LANES;
        }
        x
    }

    #[allow(
        clippy::inline_always,
        reason = "the weights must stay in registers across the rows"
    )]
    #[inline(always)]
    fn filter_rows<S: Simd, O: ByteLaneOutput>(
        simd: S,
        group: &[Row; GROUP_ROWS],
        (output, output_stride): (&mut [O], usize),
        (first, end, origin): (usize, usize, usize),
        x: usize,
        weight: &impl Fn(usize, usize) -> i16x8<S>,
    ) -> bool {
        let weights: [[i16x8<S>; 2]; SLOTS] =
            core::array::from_fn(|slot| [weight(slot, 0), weight(slot, 1)]);
        let weight = |slot: usize, half: usize| weights[slot][half];
        for r in first..end {
            let (Some(rows), Some(target)) = (
                group.get(r - first..).and_then(<[Row]>::first_chunk::<9>),
                output
                    .get_mut((r - origin) * output_stride + x..)
                    .and_then(<[O]>::first_chunk_mut::<LANES>),
            ) else {
                return false;
            };
            O::store16(simd, filter_row(simd, rows, x, &weight), target);
        }
        true
    }
}
