// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::super::cdf::FrameCdfSubset;
use super::super::super::coeff_state::DC_CATEGORY_SHIFT;
use super::*;
use crate::bitstream::tile_payload::symbol_decoder;
use splot_core::span::ByteOffset;
use splot_core::symbol::CdfUpdateMode;

static ABOVE_DC: [u8; 4] = [1 | 2 << DC_CATEGORY_SHIFT, 1 | 2 << DC_CATEGORY_SHIFT, 0, 0];
static LEFT_DC: [u8; 4] = [0; 4];

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }

fn cfg(
    tx_class: TransformClass,
    is_hidden: bool,
    sum_abs1: u32,
) -> CoeffSignSourceDeriveConfig<'static> {
    CoeffSignSourceDeriveConfig {
        plane: 0,
        plane_type: 0,
        tx_class,
        is_hidden,
        sum_abs1,
        above_dc: &ABOVE_DC,
        left_dc: &LEFT_DC,
        x4: 0,
        y4: 0,
        w4: 2,
        h4: 2,
    }
}

#[test]
fn derives_dc_axis_hidden_and_zero_sources() {
    use CoeffSignReadSource as R;
    use TransformClass as TC;
    let cdf = |group, ctx| {
        R::Cdf(CoeffDcSignSelector {
            plane_type: 0,
            group,
            ctx,
        })
    };
    let run = |si, r, c, lvl, conf| {
        derive_coeff_sign_source(CoeffScanEntry::new(si, r * 8 + c, r, c), lvl, conf)
    };
    eqs! {
        run(0, 0, 0, 0, cfg(TC::TwoD, true, 3)) => cdf(1, 2);
        run(2, 5, 0, 1, cfg(TC::Horizontal, false, 0)) => cdf(0, 0);
        run(2, 0, 5, 1, cfg(TC::Vertical, false, 0)) => cdf(0, 0);
        run(3, 1, 1, 0, cfg(TC::TwoD, false, 0)) => R::None;
    }
}
#[test]
fn reads_none_and_literal_sources_in_syntax_order() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut syms = symbol_decoder(&[0xff, 0x80], ByteOffset::new(0), CdfUpdateMode::Enabled);
    let before = syms.consumed_bits();
    let none = read_preflighted_nonzero_coeff_sign(&mut tile, &mut syms, CoeffSignReadSource::None)
        .unwrap();
    assert!(!none && syms.consumed_bits() == before);
    let lit =
        read_preflighted_nonzero_coeff_sign(&mut tile, &mut syms, CoeffSignReadSource::SignBit)
            .unwrap();
    let exp = symbol_decoder(&[0xff, 0x80], ByteOffset::new(0), CdfUpdateMode::Enabled)
        .read_literal(1)
        .unwrap()
        != 0;
    assert!(lit == exp && syms.consumed_bits() > before);
}
