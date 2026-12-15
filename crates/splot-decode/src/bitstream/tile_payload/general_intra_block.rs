// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! General intra block mode-info decode.

use splot_core::Error as CoreError;
use splot_core::headers::frame::ceil_log2;
use splot_core::symbol::SymbolDecoder;
use splot_core::tables::conversion::{ADJUSTED_TX_SIZE, MAX_TX_SIZE_RECT, SIZE_GROUP};
use splot_recon::{DpcmDirection, dpcm_direction};

use super::cdf::block_context::{
    IntraJointMode, IntraModeStateError, IntraYMode, MODE_INDEX_COUNT, ModeIndex, MrlSelection,
    SupportedChromaMode, reconstruct_y_mode_top_left, reconstruct_y_mode_with_neighbours,
    resolve_chroma_mode, uv_mode_ctx,
};
use super::cdf::block_read::BlockSymbolTraceReadError;
use super::cdf::{TileCdfSelector as S, TileCdfSubset};
use super::intra_joint_modes::{IntraNeighbours, LumaPalette, PALETTE_MAX_SIZE};
use super::mi_size_state::TileMiSizeState;
use super::{DecodeTileWorkUnit, partition_size::BlockSize};

pub const CHROMA_MODE_COUNT: u8 = 8;
const UV_INTRA_MODES_CFL_NOT_ALLOWED: u8 = 13;
const UV_CFL_PRED_MODE: u8 = 13;
pub const UV_MODE_IDX_BITS: u32 = 3;
pub const Y_SECOND_MODE_BITS: u32 = 4;
pub const FIRST_MODE_COUNT: usize = 13;
pub const SECOND_MODE_COUNT: usize = 16;
const DPCM_VERTICAL_UV_MODE: u8 = 1;
const DPCM_HORIZONTAL_UV_MODE: u8 = 2;
pub const DPCM_VERTICAL_JOINT_MODE: usize = 22;
pub const DPCM_HORIZONTAL_JOINT_MODE: usize = 50;
const FSC_MAX_SAMPLES: usize = 32;
const PALETTE_MIN_BLOCK_SIZE_INDEX: usize = 3;
const PALETTE_MAX_SAMPLES: usize = 64;
pub const INTER_FSC_MODE_CONTEXT: usize = 3;
const FSC_BSIZE_GROUPS: [usize; 29] = [
    0, 1, 1, 2, 3, 3, 4, 5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 6, 6, 3, 3, 4, 4, 6, 6, 4, 4, 6, 6,
];
pub const CFL_EXPLICIT: u8 = 0;
/// `cfl_index` value `CFL_DERIVED_ALPHA` (§ 6.19.7.25 Table 6.26).
pub const CFL_DERIVED_ALPHA: u8 = 1;
const CFL_MULTI: u8 = 2;
const CFL_SIGN_ZERO: u8 = 0;
const BLOCK_4X4: usize = 0;
const TX_4X4: usize = 0;

type Res<T> = Result<T, GeneralIntraBlockModeError>;
use GeneralIntraBlockModeError as E;

pub_structs! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct GeneralIntraChromaToolConfig {
        enable_cfl_intra: bool, enable_mhccp: bool, chroma_subsampling_x: u32,
        chroma_subsampling_y: u32, enable_idtx_intra: bool, enable_mrls: bool,
        enable_dip: bool, allow_screen_content_tools: bool, lossless: bool,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct GeneralIntraChromaModeContext { cfl_allowed_in_sdp: bool, is_cfl_ctx: usize }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct GeneralIntraBlockModes {
        pub(crate) y_mode: IntraYMode, pub(crate) angle_delta_y: i8,
        pub chroma: Option<GeneralIntraChromaBlockMode>, pub intra_joint_mode: IntraJointMode,
        pub(crate) mrl: MrlSelection, pub(crate) fsc_mode: u8, pub(crate) use_dip: u8,
        pub(crate) dip_transpose: u8, pub(crate) dip_mode: u8, pub use_dpcm_y: u8,
        pub dpcm_mode_y: u8, pub(crate) palette_y: Option<LumaPalette>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct GeneralIntraLumaBlockMode {
        pub y_mode: IntraYMode, pub angle_delta_y: i8, pub intra_joint_mode: IntraJointMode,
        pub mrl: MrlSelection, pub fsc_mode: u8, pub use_dip: u8, pub dip_transpose: u8,
        pub dip_mode: u8, pub use_dpcm_y: u8, pub dpcm_mode_y: u8,
    }
}

pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum GeneralIntraChromaBlockMode {
        Prediction { mode: SupportedChromaMode, coeff_uv_mode: u8, dpcm: Option<DpcmDirection> },
        Cfl(CflParams),
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum CflMultiDirection { Direct = 0, Above = 1, Left = 2 }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum CflParams {
        Explicit { alpha_u: i8, alpha_v: i8 },
        DerivedAlpha,
        Multi { direction: CflMultiDirection },
    }
}

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub(crate) enum GeneralIntraBlockModeError {
        #[error("general intra mode-info symbol read failed for {reason}: {source}")]
        SymbolRead { reason: &'static str, source: BlockSymbolTraceReadError },
        #[error("general intra mode-info literal read failed for {reason}: {source}")]
        Literal { reason: &'static str, source: CoreError },
        #[error(transparent)]
        InvalidModeState(#[from] IntraModeStateError),
        #[error("general intra mode-info decoded out-of-range uv_mode {uv_mode}")]
        InvalidUvMode { uv_mode: u8 },
        #[error("general intra mode-info decoded out-of-range cfl_mh_dir {direction}")]
        InvalidCflMhDirection { direction: u8 },
    }
}

impl GeneralIntraChromaToolConfig {
    crate_getters! {
        #[must_use] pub(crate) const fn new(enable_cfl_intra: bool, enable_mhccp: bool) -> Self => Self {
            enable_cfl_intra, enable_mhccp, chroma_subsampling_x: 1, chroma_subsampling_y: 1,
            enable_idtx_intra: false, enable_mrls: false, enable_dip: false,
            allow_screen_content_tools: false, lossless: false,
        };
        #[must_use] pub(crate) const fn with_chroma_subsampling(self, sx: u32, sy: u32) -> Self =>
            Self { chroma_subsampling_x: if sx > 1 { 1 } else { sx }, chroma_subsampling_y: if sy > 1 { 1 } else { sy }, ..self };
        #[must_use] pub(crate) const fn with_enable_idtx_intra(self, v: bool) -> Self => Self { enable_idtx_intra: v, ..self };
        #[must_use] pub(crate) const fn with_enable_mrls(self, v: bool) -> Self => Self { enable_mrls: v, ..self };
        #[must_use] pub(crate) const fn with_enable_dip(self, v: bool) -> Self => Self { enable_dip: v, ..self };
        #[must_use] pub(crate) const fn with_allow_screen_content_tools(self, v: bool) -> Self => Self { allow_screen_content_tools: v, ..self };
        #[must_use] pub(crate) const fn disabled() -> Self => Self::new(false, false);
    }
    pub_getters! { "Sets lossless flag." #[must_use] const fn with_lossless(self, lossless: bool) -> Self => Self { lossless, ..self }; }
}

impl GeneralIntraChromaModeContext {
    crate_getters! {
        #[must_use] pub(crate) const fn shared_or_non_sdp(is_cfl_ctx: usize) -> Self => Self { cfl_allowed_in_sdp: true, is_cfl_ctx };
        #[must_use] pub(crate) const fn sdp_chroma_part(cfl_allowed_in_sdp: bool, is_cfl_ctx: usize) -> Self => Self { cfl_allowed_in_sdp, is_cfl_ctx };
    }
}

impl GeneralIntraChromaBlockMode {
    crate_getters! {
        const fn prediction(mode: SupportedChromaMode, coeff_uv_mode: u8, dpcm: Option<DpcmDirection>) -> Self => Self::Prediction { mode, coeff_uv_mode, dpcm };
        pub(crate) const fn coeff_uv_mode(self) -> usize => match self { Self::Prediction { coeff_uv_mode, .. } => coeff_uv_mode as usize, Self::Cfl(_) => UV_CFL_PRED_MODE as usize };
        pub(crate) const fn supported_chroma_mode(self) -> Option<SupportedChromaMode> => match self { Self::Prediction { mode, .. } => Some(mode), Self::Cfl(_) => None };
        pub(crate) fn uv_bits(self) -> u8 => match self.supported_chroma_mode() { Some(m) if m.is_smooth() => super::mi_size_state::UV_SMOOTH, Some(_) => 0, None => super::mi_size_state::UV_CFL };
    }
    pub_getters! {
        "Builds a DPCM chroma mode." const fn dpcm(dpcm_mode_uv: u8) -> Self => if dpcm_mode_uv == 0 {
            Self::prediction(SupportedChromaMode::Vertical, DPCM_VERTICAL_UV_MODE, Some(DpcmDirection::Vertical))
        } else {
            Self::prediction(SupportedChromaMode::Horizontal, DPCM_HORIZONTAL_UV_MODE, Some(DpcmDirection::Horizontal))
        };
    }
}

impl CflMultiDirection {
    pub_getters! { "Maps symbol to CfL multi direction." const fn from_symbol(v: u8) -> Option<Self> => match v { 0 => Some(Self::Direct), 1 => Some(Self::Above), 2 => Some(Self::Left), _ => None }; }
    crate_getters! { pub(crate) const fn value(self) -> u8 => self as u8; }
}

impl GeneralIntraLumaBlockMode {
    crate_getters! { #[must_use] pub(crate) const fn with_dip(self, use_dip: u8, dip_transpose: u8, dip_mode: u8) -> Self => Self { use_dip, dip_transpose, dip_mode, ..self }; }
}

impl GeneralIntraBlockModes {
    pub_getters! {
        "Luma-only block modes." const fn luma_only(l: GeneralIntraLumaBlockMode) -> Self => Self {
            y_mode: l.y_mode, angle_delta_y: l.angle_delta_y, chroma: None, intra_joint_mode: l.intra_joint_mode,
            mrl: l.mrl, fsc_mode: l.fsc_mode, use_dip: l.use_dip, dip_transpose: l.dip_transpose,
            dip_mode: l.dip_mode, use_dpcm_y: l.use_dpcm_y, dpcm_mode_y: l.dpcm_mode_y, palette_y: None,
        };
        "Combines luma, chroma, and optional palette."
        const fn from_luma_chroma_palette(l: GeneralIntraLumaBlockMode, c: GeneralIntraChromaBlockMode, palette_y: Option<LumaPalette>) -> Self =>
            Self { chroma: Some(c), palette_y, ..Self::luma_only(l) };
        "Sets luma palette." #[must_use] const fn with_palette_y(self, palette_y: Option<LumaPalette>) -> Self => Self { palette_y, ..self };
        "The `UVCfls` / `UVSmooth` bits of the chroma mode, 0 without one."
        fn uv_bits(&self) -> u8 => self.chroma.map_or(0, GeneralIntraChromaBlockMode::uv_bits);
        "Chroma coefficient mode index."
        const fn coeff_uv_mode(&self) -> usize => match self.chroma { Some(c) => c.coeff_uv_mode(), None => 0 };
    }
    crate_getters! {
        pub(crate) const fn chroma(&self) -> Option<GeneralIntraChromaBlockMode> => self.chroma;
        #[cfg(test)] pub(crate) fn supported_chroma_mode(&self) -> Option<SupportedChromaMode> => self.chroma.and_then(GeneralIntraChromaBlockMode::supported_chroma_mode);
        pub(crate) const fn uses_active_mrl(&self) -> bool => self.mrl.is_active();
        pub(crate) const fn uses_active_fsc(&self) -> bool => self.fsc_mode != 0;
        pub(crate) const fn uses_active_dip(&self) -> bool => self.use_dip != 0;
        pub(crate) const fn luma_dpcm_direction(&self) -> Option<DpcmDirection> => dpcm_direction(self.use_dpcm_y != 0, self.dpcm_mode_y == 0);
        pub(crate) const fn palette_y(&self) -> Option<LumaPalette> => self.palette_y;
    }
}

#[expect(clippy::too_many_arguments)]
fn decode_general_intra_luma_block_mode_with_fsc_context(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    tools: GeneralIntraChromaToolConfig,
    nbrs: IntraNeighbours,
    use_nbr_fsc: bool,
    bs: BlockSize,
    n4w: usize,
    n4h: usize,
) -> Res<GeneralIntraLumaBlockMode> {
    let cdfs = wu.cdf_mut().tile_cdfs_mut();
    let mut luma = decode_luma_y_mode(
        cdfs,
        symbols,
        tools.lossless,
        nbrs.y_mode_index_ctx(),
        nbrs.joint_modes(),
        n4w,
        n4h,
    )?;
    if allow_fsc_intra(tools, n4w, n4h) {
        let ctx = if use_nbr_fsc {
            nbrs.fsc_mode_ctx()
        } else {
            INTER_FSC_MODE_CONTEXT
        };
        luma.fsc_mode = read_symbol(
            cdfs,
            symbols,
            S::FscMode {
                ctx,
                bsize_group: fsc_bsize_group(bs),
            },
            "intra_fsc_mode",
        )?;
    }
    if tools.enable_mrls && luma.use_dpcm_y == 0 && luma.y_mode.is_directional() {
        let idx = read_symbol(
            cdfs,
            symbols,
            S::MrlIndex {
                ctx: nbrs.mrl_index_ctx(),
            },
            "intra_mrl_index",
        )?;
        if idx != 0 {
            let sec = read_symbol(
                cdfs,
                symbols,
                S::MrlSecIndex {
                    ctx: nbrs.mrl_sec_index_ctx(),
                },
                "intra_mrl_sec_index",
            )?;
            luma.mrl = MrlSelection::from_symbols(idx, Some(sec))?;
        }
    }
    Ok(luma)
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn decode_general_intra_block_modes_with_fsc_context(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    tools: GeneralIntraChromaToolConfig,
    edges: &TileMiSizeState,
    nbrs: IntraNeighbours,
    use_nbr_fsc: bool,
    is_cfl_ctx: usize,
    luma_bs: BlockSize,
    br: usize,
    bc: usize,
    n4w: usize,
    n4h: usize,
    chroma_geom: Option<(usize, usize)>,
    bit_depth: u32,
) -> Res<GeneralIntraBlockModes> {
    let luma = decode_general_intra_luma_block_mode_with_fsc_context(
        wu,
        symbols,
        tools,
        nbrs,
        use_nbr_fsc,
        luma_bs,
        n4w,
        n4h,
    )?;
    let chroma = match chroma_geom {
        Some((cw, ch)) => Some(decode_general_intra_chroma_block_mode(
            wu,
            symbols,
            tools,
            GeneralIntraChromaModeContext::shared_or_non_sdp(is_cfl_ctx),
            luma.y_mode,
            luma_bs,
            cw,
            ch,
        )?),
        None => None,
    };
    let palette_y = if palette_y_mode_allowed(tools, luma.y_mode, luma_bs.index(), n4w, n4h)
        && read_symbol(
            wu.cdf_mut().tile_cdfs_mut(),
            symbols,
            S::PaletteYMode,
            "intra_palette_y_mode",
        )? != 0
    {
        let raw = read_symbol(
            wu.cdf_mut().tile_cdfs_mut(),
            symbols,
            S::PaletteYSize,
            "intra_palette_y_size",
        )?;
        let colors =
            read_palette_colors_y(symbols, edges, br, bc, usize::from(raw) + 2, bit_depth)?;
        Some(LumaPalette::from_size_symbol(
            splot_core::symbol::Symbol::new(raw),
            colors,
        ))
    } else {
        None
    };
    let luma = if dip_mode_info_allowed(tools, luma.y_mode, palette_y, n4w, n4h) {
        let cdfs = wu.cdf_mut().tile_cdfs_mut();
        let use_dip = read_symbol(
            cdfs,
            symbols,
            S::UseDip {
                ctx: nbrs.use_dip_ctx(),
            },
            "intra_use_dip",
        )?;
        if use_dip != 0 {
            let dip_t = read_lit(symbols, 1, "intra_dip_transpose")? as u8;
            let dip_m = read_symbol(cdfs, symbols, S::DipMode, "intra_dip_mode")?;
            luma.with_dip(use_dip, dip_t, dip_m)
        } else {
            luma
        }
    } else {
        luma
    };
    Ok(GeneralIntraBlockModes {
        chroma,
        palette_y,
        ..GeneralIntraBlockModes::luma_only(luma)
    })
}

pub(crate) fn read_lossless_tx_size(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    bs: BlockSize,
    fsc: bool,
    allow: bool,
    is_inter: bool,
) -> Res<usize> {
    if bs.index() == BLOCK_4X4 || (!is_inter && !fsc) || !allow {
        return Ok(TX_4X4);
    }
    let sel = S::LosslessTxSize {
        size_group: lossless_tx_size_group(bs),
        is_inter: usize::from(is_inter),
    };
    Ok(
        if read_symbol(
            wu.cdf_mut().tile_cdfs_mut(),
            symbols,
            sel,
            "lossless_tx_size",
        )? != 0
        {
            lossless_max_tx_size(bs)
        } else {
            TX_4X4
        },
    )
}

fn read_palette_colors_y(
    symbols: &mut SymbolDecoder<'_>,
    edges: &TileMiSizeState,
    br: usize,
    bc: usize,
    size: usize,
    bd: u32,
) -> Res<[u16; PALETTE_MAX_SIZE]> {
    let ((cache, cache_len), mut colors, mut idx) = (
        edges.palette_cache(br, bc),
        [0u16; PALETTE_MAX_SIZE],
        0usize,
    );
    for &cached in cache.iter().take(cache_len) {
        if idx >= size {
            break;
        }
        if read_lit(symbols, 1, "intra_palette_color_cache")? != 0 {
            colors[idx] = cached;
            idx += 1;
        }
    }
    if idx < size {
        colors[idx] = read_lit(symbols, bd, "intra_palette_color")? as u16;
        idx += 1;
        if idx < size {
            let mut bits = bd.saturating_sub(3) + read_lit(symbols, 2, "intra_palette_extra_bits")?;
            let max_s = (1u32 << bd) - 1;
            let mut range = max_s.saturating_sub(u32::from(colors[idx - 1]));
            while idx < size {
                let (delta, prev) = (
                    read_lit(symbols, bits, "intra_palette_delta")? + 1,
                    u32::from(colors[idx - 1]),
                );
                let val = prev.saturating_add(delta).min(max_s);
                colors[idx] = val as u16;
                range = range.saturating_sub(val.saturating_sub(prev));
                bits = bits.min(ceil_log2(range));
                idx += 1;
            }
        }
    }
    colors[..size].sort_unstable();
    Ok(colors)
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn decode_general_intra_chroma_block_mode(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    tools: GeneralIntraChromaToolConfig,
    ctx: GeneralIntraChromaModeContext,
    y_mode: IntraYMode,
    bs: BlockSize,
    n4w: usize,
    n4h: usize,
) -> Res<GeneralIntraChromaBlockMode> {
    let cdfs = wu.cdf_mut().tile_cdfs_mut();
    if tools.lossless && read_symbol(cdfs, symbols, S::UseDpcmUv, "intra_use_dpcm_uv")? != 0 {
        return Ok(GeneralIntraChromaBlockMode::dpcm(read_symbol(
            cdfs,
            symbols,
            S::DpcmModeUv,
            "intra_dpcm_mode_uv",
        )?));
    }
    if ctx.cfl_allowed_in_sdp
        && (cfl_allowed_for_chroma_mode(tools, n4w, n4h)
            || mhccp_allowed_for_chroma_mode(tools, n4w, n4h))
        && read_symbol(
            cdfs,
            symbols,
            S::IsCfl {
                ctx: ctx.is_cfl_ctx,
            },
            "intra_is_cfl",
        )? != 0
    {
        return Ok(GeneralIntraChromaBlockMode::Cfl(read_cfl_alphas(
            wu, symbols, tools, bs, n4w, n4h,
        )?));
    }
    let base = read_symbol(
        cdfs,
        symbols,
        S::UvModeCflNotAllowed {
            ctx: uv_mode_ctx(y_mode),
        },
        "intra_uv_mode",
    )?;
    let uv_mode = if base == CHROMA_MODE_COUNT - 1 {
        base.saturating_add(read_lit(symbols, UV_MODE_IDX_BITS, "intra_uv_mode_idx")? as u8)
    } else {
        base
    };
    if uv_mode >= UV_INTRA_MODES_CFL_NOT_ALLOWED {
        return Err(E::InvalidUvMode { uv_mode });
    }
    let Some((coeff_uv, mode)) = resolve_chroma_mode(y_mode, uv_mode) else {
        return Err(E::InvalidUvMode { uv_mode });
    };
    Ok(GeneralIntraChromaBlockMode::prediction(
        mode, coeff_uv, None,
    ))
}

fn read_cfl_alphas(
    wu: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    tools: GeneralIntraChromaToolConfig,
    bs: BlockSize,
    n4w: usize,
    n4h: usize,
) -> Res<CflParams> {
    let cdfs = wu.cdf_mut().tile_cdfs_mut();
    let mhccp = if !tools.enable_cfl_intra {
        1
    } else if mhccp_allowed_for_chroma_mode(tools, n4w, n4h) {
        read_symbol(cdfs, symbols, S::CflMhccp, "intra_cfl_mhccp")?
    } else {
        0
    };
    let cfl_idx = if mhccp != 0 {
        CFL_MULTI
    } else {
        read_symbol(cdfs, symbols, S::CflIndex, "intra_cfl_index")?
    };
    if cfl_idx == CFL_MULTI {
        let mh_dir = read_symbol(
            cdfs,
            symbols,
            S::CflMhDir {
                size_group: cfl_mh_dir_size_group(bs),
            },
            "intra_cfl_mh_dir",
        )?;
        return Ok(CflParams::Multi {
            direction: CflMultiDirection::from_symbol(mh_dir)
                .ok_or(E::InvalidCflMhDirection { direction: mh_dir })?,
        });
    }
    if cfl_idx != CFL_EXPLICIT {
        return Ok(CflParams::DerivedAlpha);
    }
    let signs = read_symbol(cdfs, symbols, S::CflSign, "intra_cfl_alpha_signs")?;
    let (su, sv) = ((signs + 1) / 3, (signs + 1) % 3);
    let mut read_a = |sign, ctx, reason| -> Res<i8> {
        if sign == CFL_SIGN_ZERO {
            return Ok(0);
        }
        let mag = read_symbol(cdfs, symbols, S::CflAlpha { ctx }, reason)?.saturating_add(1) as i8;
        Ok(if sign == 1 { -mag } else { mag })
    };
    let alpha_u = read_a(
        su,
        if su != 0 { cfl_alpha_u_ctx(su, sv) } else { 0 },
        "intra_cfl_alpha_u",
    )?;
    let alpha_v = read_a(
        sv,
        if sv != 0 { cfl_alpha_v_ctx(su, sv) } else { 0 },
        "intra_cfl_alpha_v",
    )?;
    Ok(CflParams::Explicit { alpha_u, alpha_v })
}

fn decode_luma_y_mode(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    lossless: bool,
    mode_ctx: usize,
    nbr_joints: [IntraJointMode; 2],
    n4w: usize,
    n4h: usize,
) -> Res<GeneralIntraLumaBlockMode> {
    let base = |y_mode, angle_delta_y, intra_joint_mode, use_dpcm_y, dpcm_mode_y| {
        GeneralIntraLumaBlockMode {
            y_mode,
            angle_delta_y,
            intra_joint_mode,
            mrl: MrlSelection::Disabled,
            fsc_mode: 0,
            use_dip: 0,
            dip_transpose: 0,
            dip_mode: 0,
            use_dpcm_y,
            dpcm_mode_y,
        }
    };
    if lossless && read_symbol(cdfs, symbols, S::UseDpcmY, "intra_use_dpcm_y")? != 0 {
        let dpcm_y = read_symbol(cdfs, symbols, S::DpcmModeY, "intra_dpcm_mode_y")?;
        let (ym, jm) = if dpcm_y == 0 {
            (IntraYMode::Vertical, DPCM_VERTICAL_JOINT_MODE)
        } else {
            (IntraYMode::Horizontal, DPCM_HORIZONTAL_JOINT_MODE)
        };
        return Ok(base(ym, 0, IntraJointMode::try_new(jm)?, 1, dpcm_y));
    }
    let y_set = read_symbol(cdfs, symbols, S::YModeSet, "intra_y_mode_set")?;
    let mode_idx = if y_set != 0 {
        let sec = read_lit(symbols, Y_SECOND_MODE_BITS, "intra_y_second_mode")? as usize;
        FIRST_MODE_COUNT
            .saturating_add(usize::from(y_set.saturating_sub(1)).saturating_mul(SECOND_MODE_COUNT))
            .saturating_add(sec)
    } else {
        let idx = read_symbol(
            cdfs,
            symbols,
            S::YModeIndex { ctx: mode_ctx },
            "intra_y_mode_index",
        )?;
        if idx == MODE_INDEX_COUNT - 1 {
            usize::from(MODE_INDEX_COUNT - 1)
                + usize::from(read_symbol(
                    cdfs,
                    symbols,
                    S::YModeOffset { ctx: mode_ctx },
                    "intra_y_mode_offset",
                )?)
        } else {
            usize::from(idx)
        }
    };
    let mi = ModeIndex::try_new(mode_idx)?;
    let res = if mode_ctx == 0 {
        reconstruct_y_mode_top_left(mi)
    } else {
        reconstruct_y_mode_with_neighbours(mi, nbr_joints, n4w, n4h)
    }?;
    Ok(base(
        res.y_mode,
        res.angle_delta_y,
        res.intra_joint_mode,
        0,
        0,
    ))
}

crate_getters! {
    pub(crate) fn read_lossless_luma_tx_size(wu: &mut DecodeTileWorkUnit, symbols: &mut SymbolDecoder<'_>, bs: BlockSize, fsc: bool, allow: bool) -> Res<usize> => read_lossless_tx_size(wu, symbols, bs, fsc, allow, false);
    fn chroma_plane_dims(t: GeneralIntraChromaToolConfig, w: usize, h: usize) -> (usize, usize) => (((w * 4) >> t.chroma_subsampling_x).max(4), ((h * 4) >> t.chroma_subsampling_y).max(4));
    fn cfl_allowed_for_non_lossless(t: GeneralIntraChromaToolConfig, w: usize, h: usize) -> bool { let (cw, ch) = chroma_plane_dims(t, w, h); t.enable_cfl_intra && cw <= 64 && ch <= 64 }
    fn lossless_chroma_plane_is_4x4(t: GeneralIntraChromaToolConfig, w: usize, h: usize) -> bool => w != 0 && h != 0 && (w >> t.chroma_subsampling_x).max(1) == 1 && (h >> t.chroma_subsampling_y).max(1) == 1;
    fn read_lit(symbols: &mut SymbolDecoder<'_>, bits: u32, reason: &'static str) -> Res<u32> => symbols.read_literal(bits).map_err(|source| E::Literal { reason, source });
}

pub_getters! {
    "Whether CfL is allowed for this chroma block." fn cfl_allowed_for_chroma_mode(t: GeneralIntraChromaToolConfig, w: usize, h: usize) -> bool => if t.lossless { t.enable_cfl_intra && lossless_chroma_plane_is_4x4(t, w, h) } else { cfl_allowed_for_non_lossless(t, w, h) };
    "Whether MHCCP is allowed for this chroma block." fn mhccp_allowed_for_chroma_mode(t: GeneralIntraChromaToolConfig, w: usize, h: usize) -> bool => if t.lossless { t.enable_mhccp && lossless_chroma_plane_is_4x4(t, w, h) } else { let (cw, ch) = chroma_plane_dims(t, w, h); t.enable_mhccp && (cw > 4 || ch > 4) && cw <= 32 && ch <= 32 };
    "Whether intra FSC is allowed." fn allow_fsc_intra(t: GeneralIntraChromaToolConfig, w: usize, h: usize) -> bool => t.enable_idtx_intra && w.saturating_mul(4) <= FSC_MAX_SAMPLES && h.saturating_mul(4) <= FSC_MAX_SAMPLES;
    "Whether luma palette mode is allowed." fn palette_y_mode_allowed(t: GeneralIntraChromaToolConfig, ym: IntraYMode, bs: usize, w: usize, h: usize) -> bool => t.allow_screen_content_tools && ym == IntraYMode::Dc && bs >= PALETTE_MIN_BLOCK_SIZE_INDEX && w.saturating_mul(4) <= PALETTE_MAX_SAMPLES && h.saturating_mul(4) <= PALETTE_MAX_SAMPLES;
    "Whether DIP mode info is allowed." fn dip_mode_info_allowed(t: GeneralIntraChromaToolConfig, ym: IntraYMode, pal: Option<LumaPalette>, w: usize, h: usize) -> bool => t.enable_dip && ym == IntraYMode::Dc && pal.is_none() && w > 1 && h > 1 && w.saturating_mul(h) >= 8;
    "FSC block-size group." fn fsc_bsize_group(bs: BlockSize) -> usize => FSC_BSIZE_GROUPS[bs.index()];
    "Lossless tx-size group." fn lossless_tx_size_group(bs: BlockSize) -> usize => SIZE_GROUP[bs.index()] as usize;
    "Maximum lossless tx size." fn lossless_max_tx_size(bs: BlockSize) -> usize => ADJUSTED_TX_SIZE[MAX_TX_SIZE_RECT[bs.index()] as usize] as usize;
    "CfL MH direction size group." fn cfl_mh_dir_size_group(bs: BlockSize) -> usize => SIZE_GROUP[bs.index()] as usize;
    "CfL alpha U context." const fn cfl_alpha_u_ctx(su: u8, sv: u8) -> usize => ((su - 1) * 3 + sv) as usize;
    "CfL alpha V context." const fn cfl_alpha_v_ctx(su: u8, sv: u8) -> usize => ((sv - 1) * 3 + su) as usize;
}

#[expect(
    clippy::inline_always,
    reason = "constant selectors fold into a direct row read"
)]
#[inline(always)]
fn read_symbol(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    sel: S,
    reason: &'static str,
) -> Res<u8> {
    cdfs.read_block_symbol(sel, symbols)
        .map_err(|source| E::SymbolRead { reason, source })
}

#[cfg(test)]
#[path = "general_intra_block_tests.rs"]
mod tests;
