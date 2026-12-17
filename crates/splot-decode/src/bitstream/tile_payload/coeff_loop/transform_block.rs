// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Ordinary non-FSC transform-block coefficient decode (§ 5.20.7.27).

use splot_core::coefficient::LF_SIG_COEF_CONTEXTS_2D;
use splot_core::symbol::SymbolDecoder;
use splot_recon::{TransformClass, coefficient_scan_position};

use super::super::cdf::block_read::{BlockSymbolTraceReadError, read_row, row_at};
use super::super::cdf::coeff_context::{
    CHROMA_2D_PLANE_CONTEXT_OFFSET, HF_2D_CONTEXT_OFFSET, LF_2D_CONTEXT_CAP_AND_OFFSET,
    LF_SIG_COEF_CONTEXTS_2D_UV, MAX_BASE_BR_RANGE, SIG_OFFSETS, coeff_base_eob_ctx, dc_sign_ctx,
};
use super::super::cdf::{CoeffLevelRows, TileCdfSubset};
use super::super::coeff_state::{
    CoeffBlockLines, CoeffLevelWords, CoeffNonzeroList, LEVEL_STRIDE, LEVEL_WORDS_MASK,
    TileCoeffContextState, TileCoeffStateError,
};
use super::base_level_pass::{CoeffBaseDerivedLevelPassError, tx_class_index};
use super::ordinary_pass::{CoeffOrdinaryBranchError, CoeffOrdinaryPassError};
use super::quant_state::{
    CoeffQuantStateAccumulator, CoeffQuantStateConfig, NonZeroCoeffQuantState, next_tcq_state,
};
use super::read_quant::{CoeffReadQuantConfig, CoeffReadQuantState};
use super::sign_symbol::{
    CoeffSignSourceDeriveConfig, derive_coeff_sign_source, read_preflighted_nonzero_coeff_sign,
};
use super::{
    COEFF_BASE_RANGE, CoeffBaseSymbolReadError, CoeffLoopContextError, CoeffMaxLevelConfig,
    CoeffQuantPassError, CoeffScanEntry, LF_NUM_BASE_LEVELS, NUM_BASE_LEVELS,
    NonZeroCoeffBlockStart, TxGeometry, derive_coeff_max_level, visible_max_level,
};

const PHTHRESH: u32 = 4;
const Q0_BIT: u32 = 24;
const CTX_CLASS_SHIFT: u32 = 11;
const SCAN_DIMS: usize = 4;
const GRID_SCAN_LEN: usize = 3600;
const NONZERO_LIST: usize = 1024;

macro_rules! annotate {
    ($syms:expr, $key:expr, $fields:expr, $args:expr) => {
        #[cfg(feature = "block-evidence")]
        if $syms.observes_entropy() {
            $syms.annotate_entropy(splot_core::symbol::EntropySyntax::new($key, $fields, $args));
        }
    };
}

const SIG_GRID: [[usize; 5]; 3] = {
    let (mut out, mut class) = ([[0; 5]; 3], 0);
    while class < 3 {
        let mut k = 0;
        while k < 5 {
            let [row, col] = SIG_OFFSETS[class][k];
            out[class][k] = row as usize * LEVEL_STRIDE + col as usize;
            k += 1;
        }
        class += 1;
    }
    out
};

pub(super) static LEVEL_WORD: [u32; 32] = {
    let (mut out, mut level) = ([0; 32], 0u32);
    while level < 16 {
        let lo = if level < 3 { level } else { 3 };
        let hi = if level < 5 { level } else { 5 };
        out[level as usize] = lo | (hi << 8) | (level << 16);
        out[16 + level as usize] = out[level as usize] | ((level != 0) as u32) << Q0_BIT;
        level += 1;
    }
    out
};

const fn ctx_class(row: usize, col: usize) -> usize {
    let d = row + col;
    if d == 0 {
        0
    } else if d < 2 {
        1
    } else if d < 4 {
        2
    } else {
        (d >= 6) as usize + (d >= 8) as usize
    }
}

static CTX_2D: [[[u8; 32]; 4]; 2] = {
    let (mut out, mut class) = ([[[0; 32]; 4]; 2], 0);
    while class < 3 {
        let mut mag = 0;
        while mag < 32 {
            let half = (mag + 1) >> 1;
            let hf_h = if half < 4 { half } else { 4 };
            out[0][class][mag] = (2 * (hf_h + HF_2D_CONTEXT_OFFSET[class])) as u8;
            let (cap, off) = LF_2D_CONTEXT_CAP_AND_OFFSET[class];
            out[1][class][mag] = ((if half < cap { half } else { cap }) + off) as u8;
            mag += 1;
        }
        class += 1;
    }
    out
};

pub(super) const fn scan_shape_offset(wi: usize, hi: usize) -> usize {
    let (w, h) = (4usize << wi, 4usize << hi);
    (w - 4) * 60 + w * (h - 4)
}

static GRID_SCANS: [[u32; GRID_SCAN_LEN]; 3] = {
    let classes = [
        TransformClass::TwoD,
        TransformClass::Horizontal,
        TransformClass::Vertical,
    ];
    let (mut out, mut class) = ([[0; GRID_SCAN_LEN]; 3], 0);
    while class < 3 {
        let mut wi = 0;
        while wi < SCAN_DIMS {
            let mut hi = 0;
            while hi < SCAN_DIMS {
                let (base, wl, mut c) = (scan_shape_offset(wi, hi), wi + 2, 0);
                while c < (4 << wi) * (4 << hi) {
                    let pos = coefficient_scan_position(wi, hi, classes[class], c) as usize;
                    let (row, col) = (pos >> wl, pos & ((1 << wl) - 1));
                    let grid = row * LEVEL_STRIDE + col;
                    out[class][base + c] = (grid
                        | (ctx_class(row, col) << CTX_CLASS_SHIFT)
                        | ((pos >> 2) << 13)
                        | (c << 22)) as u32;
                    c += 1;
                }
                hi += 1;
            }
            wi += 1;
        }
        class += 1;
    }
    out
};

static GRID_EXTENTS: [[u16; GRID_SCAN_LEN]; 3] = {
    let (mut out, mut class) = ([[0; GRID_SCAN_LEN]; 3], 0);
    while class < 3 {
        let mut wi = 0;
        while wi < SCAN_DIMS {
            let mut hi = 0;
            while hi < SCAN_DIMS {
                let (base, mut c, mut extent) = (scan_shape_offset(wi, hi), 0, 0);
                while c < (4 << wi) * (4 << hi) {
                    let pos = entry_pos(GRID_SCANS[class][base + c]) as u16;
                    if pos >= extent {
                        extent = pos + 1;
                    }
                    out[class][base + c] = extent;
                    c += 1;
                }
                hi += 1;
            }
            wi += 1;
        }
        class += 1;
    }
    out
};

#[expect(
    clippy::inline_always,
    reason = "measured: out of line it costs 30 instructions per block"
)]
#[inline(always)]
pub(crate) fn scan_extent(class: TransformClass, tx: &TxGeometry, eob: usize) -> usize {
    let len = usize::from(tx.width) * usize::from(tx.height);
    if eob == 0 || eob > len {
        return len;
    }
    GRID_EXTENTS[tx_class_index(class)]
        .get(usize::from(tx.scan_offset) + eob - 1)
        .map_or(len, |&extent| usize::from(extent))
}

pub(super) fn grid_scan(
    class: TransformClass,
    tx: &TxGeometry,
    eob: usize,
) -> Result<&'static [u32], CoeffOrdinaryPassError> {
    let len = usize::from(tx.width) * usize::from(tx.height);
    if eob == 0 {
        return Err(CoeffLoopContextError::InvalidScanWalkEob { eob }.into());
    }
    if eob > len {
        return Err(CoeffLoopContextError::ScanWalkEobOutOfRange { eob, scan_len: len }.into());
    }
    let start = usize::from(tx.scan_offset);
    Ok(GRID_SCANS[tx_class_index(class)]
        .get(start..start + eob)
        .unwrap_or_default())
}

fn half_capped(mag: u32, cap: usize) -> usize {
    (mag as usize).div_ceil(2).min(cap)
}

pub(crate) const fn lf_scan_end<const CLASS: usize, const LUMA: bool>(
    width: usize,
    height: usize,
) -> usize {
    let lines = if LUMA { 2 } else { 1 };
    match CLASS {
        0 if LUMA => 10,
        0 => 1,
        1 => lines * height,
        _ => lines * width,
    }
}

pub_structs! {
    #[derive(Clone, Copy)]
    pub(crate) struct CoeffTransformBlockInput<'l> {
        pub(crate) start: NonZeroCoeffBlockStart, pub(crate) plane: usize,
        pub(crate) tx_class: TransformClass, pub(crate) scan_order: bool,
        pub(crate) parity_hiding: bool, pub(crate) use_tcq: bool,
        pub(crate) lines: &'l CoeffBlockLines, pub(crate) lossless: bool,
    }
}

#[cfg(feature = "block-evidence")]
pub(crate) struct OrdinaryTransformCoefficients {
    pub(crate) quant_end: usize,
    pub(crate) dc_parity_hidden: bool,
}

#[cfg(not(feature = "block-evidence"))]
pub(crate) type OrdinaryTransformCoefficients = usize;

pub(crate) fn decode_ordinary_transform_block(
    state: &mut TileCoeffContextState,
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    mut input: CoeffTransformBlockInput<'_>,
    quant: &mut [i32],
) -> Result<OrdinaryTransformCoefficients, CoeffOrdinaryBranchError> {
    input.parity_hiding &= !input.lossless;
    input.use_tcq &= !input.lossless;
    Ok(decode_ordinary_pass(state, cdfs, symbols, &input, quant)?)
}

fn decode_ordinary_pass(
    state: &mut TileCoeffContextState,
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    input: &CoeffTransformBlockInput<'_>,
    quant: &mut [i32],
) -> Result<OrdinaryTransformCoefficients, CoeffOrdinaryPassError> {
    use TransformClass::{Horizontal, TwoD, Vertical};
    if input.parity_hiding && input.use_tcq {
        return Err(CoeffBaseDerivedLevelPassError::InconsistentParityAndTcq.into());
    }
    if (input.plane > 0 && (input.parity_hiding || input.use_tcq))
        || (input.use_tcq && input.tx_class != TwoD)
    {
        return Err(CoeffBaseDerivedLevelPassError::UnsupportedToolClass.into());
    }
    if input.lines.plane != input.plane {
        return Err(TileCoeffStateError::InvalidPlane {
            plane: input.lines.plane,
        }
        .into());
    }
    let coeff_count = input.start.coeff_count();
    if quant.len() > coeff_count {
        return Err(CoeffBaseDerivedLevelPassError::QuantLenExceedsBlock {
            quant_len: quant.len(),
            coeff_count,
        }
        .into());
    }
    let (tx, tx_class, luma) = (input.start.tx(), input.tx_class, input.plane == 0);
    let (width_log2, w, h) = (
        u32::from(tx.width_log2),
        usize::from(tx.width),
        usize::from(tx.height),
    );
    let scan = grid_scan(tx_class, tx, input.start.eob_read())?;
    let Some(&eob_entry) = scan.last() else {
        return Err(CoeffLoopContextError::InvalidScanWalkEob { eob: 0 }.into());
    };
    let lf_end = match (tx_class, luma) {
        (TwoD, true) => lf_scan_end::<0, true>(w, h),
        (TwoD, false) => lf_scan_end::<0, false>(w, h),
        (Horizontal, true) => lf_scan_end::<1, true>(w, h),
        (Horizontal, false) => lf_scan_end::<1, false>(w, h),
        (Vertical, true) => lf_scan_end::<2, true>(w, h),
        (Vertical, false) => lf_scan_end::<2, false>(w, h),
    }
    .max(1);
    let lines = input.lines;
    let (above_dc, left_dc, levels, nonzero) = state.dc_lines_and_levels(input.plane)?;
    let block = Block {
        scan,
        width_log2,
        scan_order: input.scan_order,
        size_ctx: usize::from(tx.size_ctx),
        eob_entry,
        eob_ctx: coeff_base_eob_ctx(scan.len() - 1, width_log2, h),
        lf_end,
        dc: CoeffSignSourceDeriveConfig {
            plane: input.plane,
            plane_type: usize::from(!luma),
            tx_class,
            is_hidden: false,
            sum_abs1: 0,
            above_dc,
            left_dc,
            x4: lines.x4,
            y4: lines.y4,
            w4: lines.w4,
            h4: lines.h4,
        },
        lossless: input.lossless,
    };
    macro_rules! go {
        ($c:literal, $l:literal, $t:literal, $p:literal) => {
            run::<$c, $l, $t, $p>(cdfs, symbols, (levels, nonzero, quant), &block)
        };
    }
    let result = match (tx_class, luma, input.use_tcq, input.parity_hiding) {
        (TwoD, true, true, _) => go!(0, true, true, false),
        (TwoD, true, false, true) => go!(0, true, false, true),
        (TwoD, true, false, false) => go!(0, true, false, false),
        (Horizontal, true, _, true) => go!(1, true, false, true),
        (Horizontal, true, _, false) => go!(1, true, false, false),
        (Vertical, true, _, true) => go!(2, true, false, true),
        (Vertical, true, _, false) => go!(2, true, false, false),
        (TwoD, false, ..) => go!(0, false, false, false),
        (Horizontal, false, ..) => go!(1, false, false, false),
        (Vertical, false, ..) => go!(2, false, false, false),
    };
    if result.is_err() {
        levels.fill(0);
    }
    let (qstate, quant_end, is_hidden) = result?;
    state.commit_block(lines, qstate.cul_level(), qstate.dc_category());
    #[cfg(feature = "block-evidence")]
    let quant_end = OrdinaryTransformCoefficients {
        quant_end,
        dc_parity_hidden: is_hidden,
    };
    #[cfg(not(feature = "block-evidence"))]
    let _ = is_hidden;
    Ok(quant_end)
}

struct Block<'a> {
    scan: &'static [u32],
    width_log2: u32,
    size_ctx: usize,
    eob_entry: u32,
    eob_ctx: usize,
    lf_end: usize,
    dc: CoeffSignSourceDeriveConfig<'a>,
    lossless: bool,
    scan_order: bool,
}

#[inline(never)]
fn run<const CLASS: usize, const LUMA: bool, const TCQ: bool, const PH: bool>(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    (levels, nonzero, quant): (&mut CoeffLevelWords, &mut CoeffNonzeroList, &mut [i32]),
    block: &Block<'_>,
) -> Result<(NonZeroCoeffQuantState, usize, bool), CoeffOrdinaryPassError> {
    let scan = block.scan;
    let mut rows = cdfs
        .coeff_rows_mut()
        .level_rows(block.size_ctx)
        .map_err(|e| {
            CoeffBaseDerivedLevelPassError::from(CoeffBaseSymbolReadError::from(
                BlockSymbolTraceReadError::from(e),
            ))
        })?;
    let eob_level = read_eob_base::<LUMA>(
        symbols,
        &mut rows,
        block.eob_ctx,
        scan.len() - 1 < block.lf_end,
    ) + 1;
    let mut pass = LevelPass {
        symbols: symbols.clone(),
        levels: &mut *levels,
        width_log2: block.width_log2,
        plane: block.dc.plane,
        tcq: 0,
        tcq_q0: 0,
        ph: 0,
        nonzero: &mut *nonzero,
        nonzero_len: 0,
    };
    let dc_level = pass.levels_pass::<CLASS, LUMA, TCQ, PH>(
        &mut rows,
        scan,
        block.eob_entry,
        eob_level,
        block.lf_end,
    );
    let (mut owned, ph, nonzero_len, tcq_q0) =
        (pass.symbols, pass.ph, pass.nonzero_len, pass.tcq_q0);
    let nonzero = nonzero.get(..nonzero_len).unwrap_or_default();
    let is_hidden = PH && (ph >> 1) >= PHTHRESH;
    let dc_args = (
        dc_level,
        TCQ && tcq_q0 & 1 != 0,
        is_hidden,
        if PH { ph & 1 } else { 0 },
    );
    let result =
        sign_pass::<CLASS, LUMA, TCQ>((cdfs, &mut owned), (levels, quant), block, dc_args, nonzero);
    *symbols = owned;
    let (qstate, end) = result?;
    Ok((qstate, end, is_hidden))
}

#[expect(clippy::inline_always, reason = "measured: per-block symbol read")]
#[inline(always)]
fn read_eob_base<const LUMA: bool>(
    symbols: &mut SymbolDecoder<'_>,
    rows: &mut CoeffLevelRows<'_>,
    ctx: usize,
    lf: bool,
) -> u32 {
    #[cfg(feature = "block-evidence")]
    {
        let (key, fields, args) = match (LUMA, lf) {
            (true, true) => (
                "coeff_base_lf_eob",
                "tx_size_ctx,ctx",
                [rows.tx_size as u16, ctx as u16, 0],
            ),
            (true, false) => (
                "coeff_base_eob",
                "tx_size_ctx,ctx",
                [rows.tx_size as u16, ctx as u16, 0],
            ),
            (false, true) => ("coeff_base_lf_eob_uv", "ctx", [ctx as u16, 0, 0]),
            (false, false) => ("coeff_base_eob_uv", "ctx", [ctx as u16, 0, 0]),
        };
        annotate!(symbols, key, fields, args);
    }
    match (LUMA, lf) {
        (true, true) => symbols.read_trusted(row_at(rows.base_lf_eob(), ctx)),
        (true, false) => symbols.read_trusted(row_at(rows.base_eob(), ctx)),
        (false, true) => symbols.read_trusted(row_at(rows.cdf.coeff_base_lf_eob_uv(), ctx)),
        (false, false) => symbols.read_trusted(row_at(rows.cdf.coeff_base_eob_uv(), ctx)),
    }
}

#[expect(clippy::inline_always, reason = "measured: per-coefficient index")]
#[inline(always)]
pub(super) const fn entry_grid(entry: u32) -> usize {
    entry as usize & LEVEL_WORDS_MASK
}

#[inline]
pub(super) const fn entry_pos(entry: u32) -> usize {
    (((entry >> 11) & 0x3fc) | (entry & 3)) as usize
}

const fn ctx_class_of(entry: u32) -> usize {
    (entry >> CTX_CLASS_SHIFT) as usize & 3
}

struct LevelPass<'a, 'r> {
    symbols: SymbolDecoder<'a>,
    levels: &'r mut CoeffLevelWords,
    width_log2: u32,
    plane: usize,
    tcq: usize,
    tcq_q0: usize,
    ph: u32,
    nonzero: &'r mut CoeffNonzeroList,
    nonzero_len: usize,
}

impl LevelPass<'_, '_> {
    fn sum(&self, grid: usize, offsets: &[usize]) -> u32 {
        offsets
            .iter()
            .map(|&off| self.levels[(grid & LEVEL_WORDS_MASK) + (off & 0xff)])
            .sum()
    }

    fn br_ctx_from_word_sum<const LUMA: bool>(sum: u32, lf_bump: bool) -> usize {
        let mag = (sum >> 8) & 0xff;
        if !LUMA {
            half_capped(mag, 3)
        } else {
            half_capped(mag, MAX_BASE_BR_RANGE as usize) + if lf_bump { 7 } else { 0 }
        }
    }

    fn read_range<const LUMA: bool, const LF: bool>(
        &mut self,
        rows: &mut CoeffLevelRows<'_>,
        ctx: usize,
    ) -> u32 {
        annotate!(
            self.symbols,
            match (LUMA, LF) {
                (false, _) => "coeff_br_uv",
                (true, true) => "coeff_br_lf",
                (true, false) => "coeff_br",
            },
            "ctx",
            [ctx as u16, 0, 0]
        );
        let row = match (LUMA, LF) {
            (false, _) => row_at(rows.cdf.coeff_br_uv(), ctx),
            (true, true) => row_at(rows.cdf.coeff_br_lf(), ctx),
            (true, false) => row_at(rows.cdf.coeff_br(), ctx),
        };
        self.symbols.read_trusted(row)
    }

    fn add_eob_range<const CLASS: usize, const LUMA: bool, const LF: bool>(
        &mut self,
        rows: &mut CoeffLevelRows<'_>,
        is_dc: bool,
        level: u32,
    ) -> u32 {
        let base_levels = if LF {
            LF_NUM_BASE_LEVELS
        } else {
            NUM_BASE_LEVELS
        };
        if level <= base_levels || (LF && !LUMA) {
            return level;
        }
        let ctx = if LF && (!is_dc || CLASS != 0) { 7 } else { 0 };
        level + self.read_range::<LUMA, LF>(rows, ctx)
    }

    fn uv_ctx<const CLASS: usize>(&self, mag: u32) -> usize {
        half_capped(mag, 3)
            + if CLASS != 0 {
                LF_SIG_COEF_CONTEXTS_2D_UV
            } else {
                CHROMA_2D_PLANE_CONTEXT_OFFSET[self.plane.min(2)]
            }
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: per-coefficient symbol read"
    )]
    #[inline(always)]
    fn read_lf_level<const CLASS: usize, const LUMA: bool, const DC: bool, const TCQ: bool>(
        &mut self,
        rows: &mut CoeffLevelRows<'_>,
        entry: u32,
    ) -> u32 {
        let (grid, pos) = (entry_grid(entry), entry_pos(entry));
        let offsets = &SIG_GRID[CLASS];
        if !LUMA {
            let count = if CLASS == 0 { 3 } else { 2 };
            let mag = (self.sum(grid, &offsets[..count]) >> 8) & 0xff;
            let ctx = self.uv_ctx::<CLASS>(mag);
            annotate!(self.symbols, "coeff_base_lf_uv", "ctx", [ctx as u16, 0, 0]);
            return self
                .symbols
                .read_trusted(row_at(rows.cdf.coeff_base_lf_uv(), ctx));
        }
        let (mag, range_sum) = if CLASS == 0 {
            let near = self.sum(grid, &offsets[..3]);
            let far = self.sum(grid, &offsets[3..]);
            (((near + far) >> 8) & 0xff, near)
        } else {
            let near = self.sum(grid, &offsets[..2]);
            let third = self.sum(grid, &offsets[2..3]);
            let far = self.sum(grid, &offsets[3..]);
            (((near >> 8) & 0xff) + ((third + far) & 0xff), near + third)
        };
        let ctx = if CLASS == 0 {
            if DC {
                let (cap, off) = LF_2D_CONTEXT_CAP_AND_OFFSET[0];
                half_capped(mag, cap) + off
            } else {
                usize::from(CTX_2D[1][ctx_class_of(entry)][mag as usize & 31]) & 31
            }
        } else {
            let line = if CLASS == 1 {
                pos & ((1usize << self.width_log2) - 1)
            } else {
                pos >> self.width_log2
            };
            if DC || line == 0 {
                LF_SIG_COEF_CONTEXTS_2D + half_capped(mag, 6)
            } else {
                LF_SIG_COEF_CONTEXTS_2D + 7 + half_capped(mag, 4)
            }
        };
        let q0 = if TCQ { self.tcq_q0 & 1 } else { 0 };
        annotate!(
            self.symbols,
            "coeff_base_lf",
            "tx_size_ctx,ctx,tcq_ctx",
            [rows.tx_size as u16, ctx as u16, q0 as u16]
        );
        let level = self
            .symbols
            .read_trusted(&mut row_at(rows.base_lf(), ctx)[q0]);
        if level <= LF_NUM_BASE_LEVELS {
            return level;
        }
        let ctx = Self::br_ctx_from_word_sum::<LUMA>(range_sum, !DC || CLASS != 0);
        level + self.read_range::<LUMA, true>(rows, ctx)
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: per-coefficient symbol read"
    )]
    #[inline(always)]
    fn read_hf_level<const CLASS: usize, const LUMA: bool, const TCQ: bool>(
        &mut self,
        rows: &mut CoeffLevelRows<'_>,
        entry: u32,
    ) -> u32 {
        let grid = entry_grid(entry);
        let count = if LUMA || CLASS == 0 { 3 } else { 2 };
        let offsets = &SIG_GRID[CLASS];
        let near = self.sum(grid, &offsets[..count]);
        let far = if LUMA {
            self.sum(grid, &offsets[count..])
        } else {
            0
        };
        let mag = (near + far) & 0xff;
        let level = if !LUMA {
            let ctx = self.uv_ctx::<CLASS>(mag);
            annotate!(self.symbols, "coeff_base_uv", "ctx", [ctx as u16, 0, 0]);
            self.symbols
                .read_trusted(row_at(rows.cdf.coeff_base_uv(), ctx))
        } else {
            let q0 = if TCQ { self.tcq_q0 & 1 } else { 0 };
            let row = if CLASS == 0 {
                let first = usize::from(CTX_2D[0][ctx_class_of(entry)][mag as usize & 31]);
                let row_idx = (first | q0) & 31;
                annotate!(
                    self.symbols,
                    "coeff_base",
                    "tx_size_ctx,ctx,tcq_ctx",
                    [rows.tx_size as u16, (row_idx >> 1) as u16, q0 as u16]
                );
                &mut rows.base().as_flattened_mut()[row_idx]
            } else {
                let ctx = half_capped(mag, 4) + 15;
                annotate!(
                    self.symbols,
                    "coeff_base",
                    "tx_size_ctx,ctx,tcq_ctx",
                    [rows.tx_size as u16, ctx as u16, q0 as u16]
                );
                &mut row_at(rows.base(), ctx)[q0]
            };
            self.symbols.read_trusted(row)
        };
        if level <= NUM_BASE_LEVELS {
            return level;
        }
        let ctx = Self::br_ctx_from_word_sum::<LUMA>(near, false);
        level + self.read_range::<LUMA, false>(rows, ctx)
    }

    #[expect(clippy::inline_always, reason = "measured: per-coefficient update")]
    #[inline(always)]
    fn finish<const TCQ: bool, const PH: bool>(&mut self, entry: u32, level: u32) {
        let nonzero = level != 0;
        let q0 = if TCQ { self.tcq_q0 & 1 } else { 0 };
        self.levels[entry_grid(entry)] = LEVEL_WORD[(q0 << 4) | (level as usize & 15)];
        self.nonzero[self.nonzero_len & (NONZERO_LIST - 1)] = entry;
        self.nonzero_len += usize::from(nonzero);
        if TCQ {
            self.tcq_q0 = (self.tcq >> 2) & 1;
            self.tcq = next_tcq_state(self.tcq, level);
        }
        if PH {
            let clipped = level.min(NUM_BASE_LEVELS + COEFF_BASE_RANGE + 1);
            self.ph = (self.ph ^ (clipped & 1)) + (u32::from(level != 0) << 1);
        }
    }

    #[inline(never)]
    fn hf_pass<const CLASS: usize, const LUMA: bool, const TCQ: bool, const PH: bool>(
        &mut self,
        mut rows: CoeffLevelRows<'_>,
        hf: &[u32],
    ) {
        for &entry in hf.iter().rev() {
            let level = self.read_hf_level::<CLASS, LUMA, TCQ>(&mut rows, entry);
            self.finish::<TCQ, PH>(entry, level);
        }
    }

    #[allow(clippy::inline_always, reason = "measured: one loop per tool set")]
    #[cfg_attr(target_arch = "x86_64", inline(never))]
    #[cfg_attr(not(target_arch = "x86_64"), inline(always))]
    fn lf_pass<const CLASS: usize, const LUMA: bool, const TCQ: bool, const PH: bool>(
        &mut self,
        mut rows: CoeffLevelRows<'_>,
        lf: &[u32],
    ) {
        for &entry in lf.iter().rev() {
            let level = self.read_lf_level::<CLASS, LUMA, false, TCQ>(&mut rows, entry);
            self.finish::<TCQ, PH>(entry, level);
        }
    }

    #[expect(clippy::inline_always, reason = "measured: one loop per tool set")]
    #[inline(always)]
    fn levels_pass<const CLASS: usize, const LUMA: bool, const TCQ: bool, const PH: bool>(
        &mut self,
        rows: &mut CoeffLevelRows<'_>,
        scan: &[u32],
        eob_entry: u32,
        eob_level: u32,
        lf_end: usize,
    ) -> u32 {
        let eob_index = scan.len() - 1;
        let eob_level = if eob_index < lf_end {
            self.add_eob_range::<CLASS, LUMA, true>(rows, eob_index == 0, eob_level)
        } else {
            self.add_eob_range::<CLASS, LUMA, false>(rows, false, eob_level)
        };
        if eob_index == 0 {
            return eob_level;
        }
        self.finish::<TCQ, PH>(eob_entry, eob_level);
        if lf_end < eob_index {
            self.hf_pass::<CLASS, LUMA, TCQ, PH>(rows.reborrow(), &scan[lf_end..eob_index]);
        }
        let end = lf_end.min(eob_index);
        if end > 1 {
            self.lf_pass::<CLASS, LUMA, TCQ, PH>(rows.reborrow(), &scan[1..end]);
        }
        if PH && (self.ph >> 1) >= PHTHRESH {
            let count = if LUMA {
                5
            } else if CLASS == 0 {
                3
            } else {
                2
            };
            let mag = self.sum(entry_grid(scan[0]), &SIG_GRID[CLASS][..count]) & 0xff;
            self.symbols
                .read_trusted(row_at(rows.cdf.coeff_base_ph(), half_capped(mag, 4)))
        } else {
            self.read_lf_level::<CLASS, LUMA, true, TCQ>(rows, scan[0])
        }
    }
}

#[cold]
fn read_ac_remainder(
    symbols: &mut SymbolDecoder<'_>,
    rq: &mut CoeffReadQuantState,
    qs: &CoeffQuantStateAccumulator,
    (index, pos, level, tcq_q0): (usize, usize, u32, bool),
) -> Result<(u32, u32), CoeffOrdinaryPassError> {
    let read = rq
        .read_remainder(symbols, index, pos, level)
        .map_err(CoeffQuantPassError::from)?;
    let mag = qs
        .quant_magnitude(index, read, tcq_q0)
        .map_err(CoeffQuantPassError::from)?;
    Ok((read, mag))
}

#[cold]
fn finish_hidden_dc(
    (cdfs, symbols): (&mut TileCdfSubset, &mut SymbolDecoder<'_>),
    (rq, qs): (&mut CoeffReadQuantState, &mut CoeffQuantStateAccumulator),
    cfg: CoeffSignSourceDeriveConfig<'_>,
    (index, pos, wl, col_mask, level, dc_q0): (usize, usize, u32, usize, u32, bool),
) -> Result<i32, CoeffOrdinaryPassError> {
    let entry = CoeffScanEntry::new(0, pos, pos >> wl, pos & col_mask);
    let max_level = derive_coeff_max_level(
        entry,
        CoeffMaxLevelConfig {
            plane: cfg.plane,
            tx_class: cfg.tx_class,
            is_hidden: true,
        },
    );
    let sign = read_preflighted_nonzero_coeff_sign(
        cdfs,
        symbols,
        derive_coeff_sign_source(entry, level, cfg),
    )?;
    let read = rq
        .read_one(symbols, index, pos, level, max_level)
        .map_err(CoeffQuantPassError::from)?;
    qs.set_tcq_q0(dc_q0);
    Ok(qs
        .apply_entry(index, entry, sign, read)
        .map_err(CoeffQuantPassError::from)?)
}

#[expect(clippy::inline_always, reason = "measured: one loop per tool set")]
#[inline(always)]
fn sign_pass<const CLASS: usize, const LUMA: bool, const TCQ: bool>(
    (cdfs, symbols): (&mut TileCdfSubset, &mut SymbolDecoder<'_>),
    (levels, quant): (&mut CoeffLevelWords, &mut [i32]),
    block: &Block<'_>,
    (dc_level, dc_q0, is_hidden, sum_abs1): (u32, bool, bool, u32),
    nonzero: &[u32],
) -> Result<(NonZeroCoeffQuantState, usize), CoeffOrdinaryPassError> {
    let tx_class = [
        TransformClass::TwoD,
        TransformClass::Horizontal,
        TransformClass::Vertical,
    ][CLASS];
    let plane = if LUMA { 0 } else { block.dc.plane.max(1) };
    let (scan, wl) = (block.scan, block.width_log2);
    let (eob, col_mask) = (scan.len(), (1usize << wl) - 1);
    let mut read_quant = CoeffReadQuantState::new(CoeffReadQuantConfig {
        is_hidden,
        allow_tcq: TCQ,
        hr_level_avg: 0,
    });
    let quant_state = CoeffQuantStateAccumulator::new(CoeffQuantStateConfig {
        is_hidden,
        sum_abs1,
        use_tcq: TCQ,
        lossless: block.lossless,
    });
    let sign_config = CoeffSignSourceDeriveConfig {
        plane,
        tx_class,
        is_hidden,
        sum_abs1,
        ..block.dc
    };
    let (max_hf, max_lf) = (
        visible_max_level(false, plane),
        visible_max_level(true, plane),
    );
    let (mut end, mut run, mut level_sum) = (0, symbols.bypass_run(), 0u32);
    let lf_end = block.lf_end.min(eob);
    let scan_order = LUMA && block.scan_order;
    for &scan_entry in nonzero {
        let scan_index = (scan_entry >> 22) as usize;
        let max_level = if scan_index < lf_end { max_lf } else { max_hf };
        let grid = entry_grid(scan_entry);
        let word = levels[grid];
        levels[grid] = 0;
        let pos = entry_pos(scan_entry);
        let (level, tcq_q0) = ((word >> 16) & 0xff, word >> Q0_BIT != 0);
        let axis_cdf = LUMA
            && match CLASS {
                1 => (pos & col_mask) == 0,
                2 => (pos >> wl) == 0,
                _ => false,
            };
        let sign = if axis_cdf {
            let entry = CoeffScanEntry::new(scan_index, pos, pos >> wl, pos & col_mask);
            let source = derive_coeff_sign_source(entry, level, sign_config);
            symbols.end_bypass_run(run);
            let sign = read_preflighted_nonzero_coeff_sign(cdfs, symbols, source)?;
            run = symbols.bypass_run();
            sign
        } else {
            annotate!(symbols, "coeff_sign", "", [0; 3]);
            symbols.read_bool_in(&mut run)
        };
        let magnitude = if level + u32::from(TCQ) < max_level {
            level_sum += level;
            if TCQ {
                2 * level - u32::from(tcq_q0)
            } else {
                level
            }
        } else {
            let index = eob - scan_index - 1;
            symbols.end_bypass_run(run);
            let (read, mag) = read_ac_remainder(
                symbols,
                &mut read_quant,
                &quant_state,
                (index, pos, level, tcq_q0),
            )?;
            run = symbols.bypass_run();
            level_sum += read;
            mag
        } as i32;
        let output = if scan_order { scan_index } else { pos };
        if let Some(slot) = quant.get_mut(output) {
            *slot = if sign { -magnitude } else { magnitude };
            end = end.max(output + 1);
        }
    }
    symbols.end_bypass_run(run);
    let mut quant_state = quant_state.with_cul_level(level_sum);

    let pos = entry_pos(scan[0]);
    let dc_output = if scan_order { 0 } else { pos };
    let level = dc_level;
    if !is_hidden && level != 0 {
        let sign = if LUMA {
            let dc = &block.dc;
            let ctx = dc_sign_ctx(dc.above_dc, dc.left_dc, dc.x4, dc.y4, dc.w4, dc.h4);
            annotate!(symbols, "dc_sign", "ctx", [ctx as u16, 0, 0]);
            read_row(
                symbols,
                row_at(&mut cdfs.coeff_rows_mut().dc_sign()[0][0], ctx),
            ) != 0
        } else {
            annotate!(symbols, "coeff_sign", "", [0; 3]);
            symbols.read_bool_trusted()
        };
        let index = eob - 1;
        let dc_quant = if level + u32::from(TCQ) < max_lf {
            level
        } else {
            read_quant
                .read_remainder(symbols, index, pos, level)
                .map_err(CoeffQuantPassError::from)?
        };
        quant_state.set_dc_sign(sign);
        quant_state.add_level(dc_quant);
        let mag = quant_state
            .quant_magnitude(index, dc_quant, dc_q0)
            .map_err(CoeffQuantPassError::from)? as i32;
        if let Some(slot) = quant.get_mut(dc_output) {
            *slot = if sign { -mag } else { mag };
            end = end.max(dc_output + 1);
        }
    } else if is_hidden {
        let signed_quant = finish_hidden_dc(
            (cdfs, symbols),
            (&mut read_quant, &mut quant_state),
            sign_config,
            (eob - 1, pos, wl, col_mask, level, dc_q0),
        )?;
        if let Some(slot) = quant.get_mut(dc_output) {
            *slot = signed_quant;
            if signed_quant != 0 {
                end = end.max(dc_output + 1);
            }
        }
    }
    Ok((NonZeroCoeffQuantState::from_accumulator(quant_state), end))
}

#[cfg(test)]
#[path = "transform_block_tests.rs"]
mod tests;
