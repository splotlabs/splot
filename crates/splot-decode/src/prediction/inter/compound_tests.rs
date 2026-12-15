// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::tile_payload::{
    FrameCdfSubset, TileCdfSelector as S, TileCdfSubset, symbol_decoder,
};
use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoder};

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    fn default_input() -> CompoundParseInput {
        CompoundParseInput { num_total_refs: 2, num_same_ref_compound: 0, ref_counts: 0, ref_distance_nonnegative: [true; MAX_REFS_PER_FRAME] }
    }

    fn read_avg(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, input: CompoundParseInput, is_joint_ctx: usize) -> Result<CompoundBlockSyntax> {
        let pair = read_compound_reference_pair(cdfs, symbols, input)?;
        Ok(read_compound_mode_syntax(cdfs, symbols, pair, 0, is_joint_ctx))
    }

    fn encode_stream(syms: &[(S, u8)]) -> (TileCdfSubset, Vec<u8>) {
        let (mut tile, mut enc) = (FrameCdfSubset::from_defaults().tile_copy(), SymbolEncoder::new());
        for &(sel, val) in syms { tile.with_row_mut(sel, |row| enc.write_symbol_u16(row, Symbol::new(val))).unwrap().unwrap(); }
        (tile, enc.finish().unwrap().into_bytes())
    }

    fn roundtrip<T>(syms: &[(S, u8)], check_cdfs: &[S], f: impl FnOnce(&mut TileCdfSubset, &mut SymbolDecoder<'_>) -> T) -> T {
        let (mut enc_tile, bytes) = encode_stream(syms);
        let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
        let out = f(&mut dec_tile, &mut symbols);
        symbols.exit_symbol().unwrap();
        for &sel in check_cdfs {
            assert_eq!(enc_tile.with_row_mut(sel, |r| r.to_vec()).unwrap(), dec_tile.with_row_mut(sel, |r| r.to_vec()).unwrap());
        }
        out
    }
}

test_fns! {
    fn compound_average_syntax_and_modes_roundtrip() {
        let near_syms = [(S::IsJoint { ctx: 1 }, 0), (S::CompoundModeNonJoint { ctx: 0 }, COMPOUND_MODE_NEAR_NEARMV)];
        let syntax = roundtrip(&near_syms, &[S::IsJoint { ctx: 1 }, S::CompoundModeNonJoint { ctx: 0 }], |d, s| read_avg(d, s, default_input(), 1).unwrap());
        assert_eq!(syntax, CompoundBlockSyntax { y_mode: CompoundMode::NearNear, use_optflow: false, ref_frame0: 0, ref_frame1: 1, mv0: MotionVector::ZERO, mv1: MotionVector::ZERO });

        for (mode, y_mode) in [(COMPOUND_MODE_NEAR_NEWMV, CompoundMode::NearNew), (COMPOUND_MODE_NEW_NEARMV, CompoundMode::NewNear), (COMPOUND_MODE_NEW_NEWMV, CompoundMode::NewNew)] {
            let syn = roundtrip(&[(S::IsJoint { ctx: 1 }, 0), (S::CompoundModeNonJoint { ctx: 0 }, mode)], &[], |d, s| read_avg(d, s, default_input(), 1).unwrap());
            assert_eq!(syn.y_mode, y_mode);
        }

        let syn0 = roundtrip(&[(S::IsJoint { ctx: 0 }, 0), (S::CompoundModeNonJoint { ctx: 0 }, COMPOUND_MODE_NEAR_NEARMV)], &[S::IsJoint { ctx: 0 }, S::CompoundModeNonJoint { ctx: 0 }], |d, s| read_avg(d, s, default_input(), 0).unwrap());
        assert_eq!(syn0.y_mode, CompoundMode::NearNear);

        let cr0 = S::CompRef0 { ctx: 1, ref_idx: 0 };
        let cr1_0 = S::CompRef1 { ctx: 1, bit_type: 0, ref_idx: 0 };
        let cr1_1 = S::CompRef1 { ctx: 1, bit_type: 0, ref_idx: 1 };
        let mut inp = CompoundParseInput { num_same_ref_compound: 2, ..default_input() };
        let syn_sr = roundtrip(&[(cr0, 1), (cr1_0, 0), (S::IsJoint { ctx: 1 }, 0), (S::CompoundModeNonJoint { ctx: 0 }, COMPOUND_MODE_NEAR_NEARMV)], &[cr0, cr1_0], |d, s| read_avg(d, s, inp, 1).unwrap());
        assert_eq!((syn_sr.ref_frame0, syn_sr.ref_frame1), (0, 1));

        inp.num_total_refs = 3;
        let pair = roundtrip(&[(cr0, 1), (cr1_0, 0), (cr1_1, 1)], &[cr0, cr1_0, cr1_1], |d, s| read_compound_reference_pair(d, s, inp).unwrap());
        assert_eq!(pair, (0, 1));

        inp.num_total_refs = 1;
        let same_sel = S::CompoundModeSameRefs { ctx: 0 };
        let syn_same = roundtrip(&[(same_sel, COMPOUND_MODE_NEAR_NEARMV)], &[same_sel], |d, s| read_avg(d, s, inp, 1).unwrap());
        assert_eq!((syn_same.ref_frame0, syn_same.ref_frame1), (0, 0));

        let syn_joint = roundtrip(&[(S::IsJoint { ctx: 1 }, 1)], &[], |d, s| read_avg(d, s, default_input(), 1).unwrap());
        assert_eq!((syn_joint.y_mode, syn_joint.ref_frame0, syn_joint.ref_frame1), (CompoundMode::JointNew, 0, 1));

        let (_, bytes) = encode_stream(&near_syms);
        let mut dec_tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut symbols = symbol_decoder(&bytes, ByteOffset::new(0), CdfUpdateMode::Enabled);
        let before = symbols.symbol_count();
        assert!(read_avg(&mut dec_tile, &mut symbols, default_input(), 1).is_ok());
        assert!(symbols.symbol_count() > before);
    }

    fn compound_mode_metadata_and_predicates() {
        for (mode, opfl, expected) in [
            (CompoundMode::NearNew, false, Some(0)), (CompoundMode::NearNew, true, Some(2)),
            (CompoundMode::NewNear, false, Some(1)), (CompoundMode::NewNear, true, Some(3)),
            (CompoundMode::JointNew, false, Some(5)), (CompoundMode::JointNew, true, Some(6)),
            (CompoundMode::NewNew, false, Some(7)), (CompoundMode::NewNew, true, Some(8)),
            (CompoundMode::NearNear, true, None), (CompoundMode::GlobalGlobal, true, None),
        ] {
            assert_eq!(mode.use_amvd_index(opfl), expected);
        }
        for (mode, second_drl, l0, l1) in [
            (CompoundMode::NearNear, true, false, false), (CompoundMode::NearNew, true, false, true),
            (CompoundMode::NewNear, false, true, false), (CompoundMode::GlobalGlobal, false, false, false),
            (CompoundMode::JointNew, false, true, false), (CompoundMode::NewNew, false, true, true),
        ] {
            assert_eq!((mode.has_second_drl(), mode.list0_is_newmv(), mode.list1_is_newmv()), (second_drl, l0, l1), "{mode:?}");
        }
    }

    fn same_reference_compound_mode_mapping_is_complete() {
        let sel = S::CompoundModeSameRefs { ctx: 0 };
        for (sym, expected) in [(COMPOUND_MODE_NEAR_NEARMV, CompoundMode::NearNear), (COMPOUND_MODE_NEAR_NEWMV, CompoundMode::NearNew), (COMPOUND_MODE_SAME_REF_GLOBAL_GLOBALMV, CompoundMode::GlobalGlobal), (3, CompoundMode::NewNew)] {
            let syn = roundtrip(&[(sel, sym)], &[sel], |d, s| read_compound_mode_syntax(d, s, (0, 0), 0, 0));
            assert_eq!((syn.y_mode, [syn.ref_frame0, syn.ref_frame1], [syn.mv0, syn.mv1], syn.use_optflow), (expected, [0, 0], [MotionVector::ZERO; 2], false), "symbol {sym}");
        }
    }

    fn compound_average_reads_global_global_mode() {
        let syn = roundtrip(&[(S::IsJoint { ctx: 1 }, 0), (S::CompoundModeNonJoint { ctx: 0 }, 3)], &[], |d, s| read_avg(d, s, default_input(), 1).unwrap());
        assert_eq!((syn.y_mode, [syn.mv0, syn.mv1]), (CompoundMode::GlobalGlobal, [MotionVector::ZERO; 2]));
    }
}
