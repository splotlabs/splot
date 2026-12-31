// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::block_chroma_subsampling;
use super::*;
use crate::bitstream::tile_payload::{
    GeneralIntraResidualError, encode_symbol_sequence, make_test_work_unit,
};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoderConfig};
use splot_core::tables::conversion::TX_HEIGHT;

const BLOCK_16X8: usize = 5;
const BLOCK_16X16: usize = 6;

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    fn tx_size_for(w: usize, h: usize) -> usize {
        TX_WIDTH.iter().zip(TX_HEIGHT.iter()).position(|(&tw, &th)| tw == w as i32 && th == h as i32).expect("tx size")
    }

    fn eof_err() -> splot_core::Error { splot_core::Error::UnexpectedEof { offset: ByteOffset::new(0), needed: 1 } }

    fn sym_dec(payload: &[u8]) -> SymbolDecoder<'_> {
        SymbolDecoder::with_base_and_config(payload, ByteOffset::new(0), SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled)).unwrap()
    }
}

test_fns! {
    fn residual_origins_errors_and_spec_boundaries() {
        use crate::bitstream::tile_payload::{GeneralIntraBlockModeErrorKind as Mk, GeneralIntraResidualErrorKind as Rk, TileCoeffStateErrorKind as Ck};
        let (last_mi, mut blocks) = ((1 << 14) - 1, Vec::new());
        push_inter_residual_block(&mut blocks, ReconPlaneId::Y, last_mi, last_mi, TX_4X4, LumaCoeffBlock::empty(DCT_DCT, false)).unwrap();
        assert_eq!((blocks[0].x, blocks[0].y), (65532, 65532));
        assert!(matches!(residual_allocation_error(), crate::DecodeError::Reconstruction { source } if matches!(&*source, splot_recon::ReconError::WorkspaceAllocationFailed { plane: ReconPlaneId::Y, context: "inter residual transform-block list" })));
        assert!(matches!(tx_shape(usize::MAX).unwrap_err(), crate::DecodeError::HeaderState { source } if *source == crate::DecodeHeaderStateError::InvalidInterResidualCoefficientState));

        let check_spec = |err: crate::DecodeError, off: u64, spec: &str| {
            assert!(matches!(err, crate::DecodeError::MalformedSource { issue } if issue.offset() == Some(ByteOffset::new(off)) && issue.spec_section() == Some(spec)));
        };
        check_spec(residual_plane_read_error(&Rk::PaletteSymbolRead { source: BlockSymbolTraceReadError::Symbol(eof_err()) }.into(), ByteOffset::new(19)), 19, SPEC_RESIDUAL);
        check_spec(residual_plane_read_error(&Rk::TransformTypeRead { source: BlockSymbolTraceReadError::Symbol(eof_err()) }.into(), ByteOffset::new(29)), 29, SPEC_TRANSFORM_TYPE);
        check_spec(residual_plane_read_error(&Rk::InvalidPt512EobExtra { eob_pt_extra: 3 }.into(), ByteOffset::new(37)), 37, "6.19.7.23");
        check_spec(residual_tx_size_read_error(&Mk::SymbolRead { reason: "lossless_tx_size", source: BlockSymbolTraceReadError::Symbol(eof_err()) }.into(), ByteOffset::new(23)), 23, SPEC_TX_SIZE);
        check_spec(residual_read_error(&Rk::OverlongGolombPrefix { index: 0 }.into(), SPEC_RESIDUAL, ByteOffset::new(41)), 41, "6.19.7.24");
        check_spec(residual_read_error(&Rk::QuantMagnitudeOutOfRange { index: 0, magnitude: 1 << 20 }.into(), SPEC_RESIDUAL, ByteOffset::new(42)), 42, "6.19.7.23");
        check_spec(residual_read_error(&Rk::CoeffRemainderLiteralRead { index: 0, syntax: "golomb_length", source: eof_err() }.into(), SPEC_RESIDUAL, ByteOffset::new(43)), 43, "5.20.7.28");

        let mut dec = SymbolDecoder::new(&[0x80]).unwrap();
        let cdf_err: GeneralIntraResidualError = Rk::PaletteSymbolRead { source: BlockSymbolTraceReadError::Symbol(dec.read_symbol_u16(&mut [0, 0, 0]).unwrap_err()) }.into();
        let dec_state: GeneralIntraResidualError = Rk::CoeffSignLiteralRead { source: SymbolDecoder::new(&[]).unwrap().finish().unwrap_err() }.into();
        for err in [&cdf_err, &dec_state] {
            assert!(matches!(residual_read_error(err, SPEC_RESIDUAL, ByteOffset::new(19)), crate::DecodeError::HeaderState { source } if *source == crate::DecodeHeaderStateError::InvalidInterResidualCoefficientEntropyState));
        }
        let fallback: GeneralIntraResidualError = Rk::TransformPartitionGeometry { table: "test", index: usize::MAX }.into();
        assert!(matches!(residual_read_error(&fallback, SPEC_RESIDUAL, ByteOffset::new(19)), crate::DecodeError::HeaderState { source } if *source == crate::DecodeHeaderStateError::InvalidInterResidualCoefficientState));
        let alloc_err: GeneralIntraResidualError = Rk::CoeffParseState(Ck::Allocation(Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err()).into()).into();
        assert!(matches!(residual_read_error(&alloc_err, SPEC_RESIDUAL, ByteOffset::new(19)), crate::DecodeError::Reconstruction { source } if matches!(&*source, splot_recon::ReconError::WorkspaceAllocationFailed { plane: ReconPlaneId::Y, context: "inter residual coefficient parse state" })));
    }

    fn tx_type_map_chroma_groups_and_plane_geometry() {
        let mut map = InterLumaTxTypeMap::new(9, 4, 8, 8).unwrap();
        map.update(9, 4, tx_size_for(8, 4), V_DCT).unwrap();
        assert_eq!(map.chroma_inter_tx_type(9, 4, 4, 2, (true, true), false), V_DCT);
        assert_eq!(map.chroma_inter_tx_type(9, 4, 5, 3, (true, true), false), DCT_DCT);
        assert_eq!(map.chroma_inter_tx_type(9, 4, 5, 3, (true, true), true), V_DCT);

        let mut m16 = InterLumaTxTypeMap::new(0, 0, 8, 8).unwrap();
        m16.update(0, 0, tx_size_for(32, 16), V_DCT).unwrap();
        assert_eq!([0, 4, 7].map(|c| usize::from(m16.values[m16.index(0, c).unwrap()])), [V_DCT, V_DCT, DCT_DCT]);
        let (cap, ptr) = (m16.values.capacity(), m16.values.as_ptr());
        m16.reset(4, 8, 4, 4).unwrap();
        assert_eq!(m16.chroma_inter_tx_type(4, 8, 4, 8, (false, false), false), DCT_DCT);
        m16.update(4, 8, TX_4X4, V_DCT).unwrap();
        assert_eq!(m16.chroma_inter_tx_type(4, 8, 4, 8, (false, false), false), V_DCT);
        assert_eq!((m16.values.capacity(), m16.values.as_ptr()), (cap, ptr));

        for (cx, cy, wc, hc, sx, sy, loss, exp) in [
            (0, 0, 1, 2, true, true, false, Some((0, 0))), (0, 1, 1, 2, true, true, false, None),
            (0, 0, 2, 2, true, true, false, Some((0, 0))), (1, 0, 2, 2, true, true, false, None),
            (0, 1, 2, 2, true, true, false, None), (1, 1, 2, 2, true, true, false, None),
            (0, 0, 1, 1, true, true, false, Some((0, 0))), (1, 1, 2, 2, false, false, false, Some((1, 1))),
            (0, 1, 1, 2, true, true, true, Some((0, 1))),
        ] {
            assert_eq!(chroma_parse_group_start(cx, cy, wc, hc, sx, sy, loss), exp);
        }
        for (fmt, exp) in [(ChromaFormatIdc::Yuv420, (1, 1)), (ChromaFormatIdc::Yuv422, (1, 0)), (ChromaFormatIdc::Yuv444, (0, 0)), (ChromaFormatIdc::Monochrome, (1, 1))] {
            assert_eq!(block_chroma_subsampling(fmt), exp);
        }
        for (sz, st, lim, exp) in [(8, 0, 18, 8), (32, 0, 64, 16), (16, 0, 14, 14), (32, 16, 18, 18), (32, 16, 16, 16)] {
            assert_eq!(luma_chunk_end(sz, st, lim), exp);
        }
        for (mi, sub, exp) in [(18, false, 18), (18, true, 9), (14, false, 14), (14, true, 7), (17, true, 9)] {
            assert_eq!(plane_end4(mi, sub), exp);
        }
    }

    fn lossless_selector_edge_chroma_and_failed_residual_rollback() {
        const FIXTURE: &[u8] = include_bytes!("../../../../../../tests/conformance/vectors/valid/syn-2frame-global-rotzoom-64x64-q80.ivf");
        let offset = ByteOffset::new(0);
        let size_group = usize::try_from(splot_core::tables::conversion::SIZE_GROUP[BLOCK_16X8]).unwrap();
        let payload = encode_symbol_sequence(&[(TileCdfSelector::LosslessTxSize { size_group, is_inter: 1 }, 1)]);
        let (mut wu, mut sym) = (make_test_work_unit(&payload, CdfUpdateMode::Disabled), sym_dec(&payload));
        let (sequence, mut core, _) = super::super::super::tests::parse_inter_core_for_validation(FIXTURE).unwrap();
        macro_rules! reader {
            ($wu:ident, $sym:ident, $ctx:ident, $map:expr, $blocks:ident, $arena:ident, $frontier:ident, $mi:expr, $lossless:expr) => {
                InterResidualReader {
                    work_unit: &mut $wu, symbols: &mut $sym, coeff_ctx: &mut $ctx, luma_tx_types: &mut $map, blocks: &mut $blocks, arena: &mut $arena,
                    core: &core, frontier: &$frontier, frame_mi: $mi, chroma: sequence.general.chroma_format_idc, segment_lossless: Some($lossless), tile_offset: offset,
                }
            };
        }
        let mut coeff_ctx = TileCoeffContextState::new_for_tile_chroma(0..16, 0..16, ChromaFormatIdc::Yuv420).unwrap();
        let (mut blocks, mut arena) = (Vec::new(), vec![7; 3]);
        let frontier = DecodeBlockFrontier::shared_leaf(0, 0, BlockSize::new(BLOCK_16X8).unwrap());
        assert_eq!(reader!(wu, sym, coeff_ctx, InterLumaTxTypeMap::default(), blocks, arena, frontier, (16, 16), true).read_tx_size(true).unwrap(), tx_size_for(16, 8));
        assert_eq!(sym.symbol_count(), 1);

        for (edge_payload, expect_eob_zero) in [(&[0xffu8; 16][..], true), (&[][..], false)] {
            let frontier = DecodeBlockFrontier::shared_leaf(12, 16, BlockSize::new(BLOCK_16X16).unwrap());
            let (mut wu, mut sym) = (make_test_work_unit(edge_payload, CdfUpdateMode::Disabled), sym_dec(edge_payload));
            let mut coeff_ctx = TileCoeffContextState::new_for_tile_chroma(0..14, 0..18, ChromaFormatIdc::Yuv420).unwrap();
            let (mut blocks, mut arena) = (Vec::new(), Vec::new());
            reader!(wu, sym, coeff_ctx, InterLumaTxTypeMap::new(12, 16, 4, 4).unwrap(), blocks, arena, frontier, (14, 18), true)
                .read_chroma_group(frontier.b_size, (0, 0), Some(TX_4X4)).unwrap();
            assert_eq!(blocks.iter().map(|b| (b.plane, b.x, b.y)).collect::<Vec<_>>(), [(ReconPlaneId::U, 32, 24), (ReconPlaneId::V, 32, 24)]);
            if expect_eob_zero { assert!(blocks.iter().all(|b| b.coeffs.eob == 0)); }
        }

        let bad = [0x12, 0x02, 0x00, 0x00, 0x52, 0xb1, 0xc4, 0x0c];
        let frontier = DecodeBlockFrontier::shared_leaf(0, 0, BlockSize::new(BLOCK_16X16).unwrap());
        let (mut wu, mut sym) = (make_test_work_unit(&bad, CdfUpdateMode::Disabled), sym_dec(&bad));
        let mut skip_ctx = coeff_ctx.clone();
        for plane in 0..3 {
            let lines = skip_ctx.block_lines(plane, [0, 0, 5, 5]).unwrap();
            skip_ctx.commit_block(&lines, 4, 2);
        }
        reset_inter_skip_coeff_contexts(&mut skip_ctx, &frontier, 4, 4, (1, 1)).unwrap();
        assert!(blocks.is_empty() && arena == [7; 3]);
        for (plane, expected) in [(0, [0, 0, 0, 0, 4]), (1, [0, 0, 4, 4, 4]), (2, [0, 0, 4, 4, 4])] {
            assert_eq!(skip_ctx.above_level(plane).unwrap()[..5], expected);
            assert_eq!(skip_ctx.left_level(plane).unwrap()[..5], expected);
        }
        assert!(reader!(wu, sym, coeff_ctx, InterLumaTxTypeMap::default(), blocks, arena, frontier, (16, 16), false).read().is_err());
        assert!(blocks.is_empty() && arena == [7; 3]);

        core.inter_tail.as_mut().unwrap().tx_mode = TxMode::Select;
        let [lossless_segment_0, lossy_segment_0] = [true, false].map(|flag| {
            core.lossless_info.as_mut().unwrap().lossless_array[0] = flag;
            let (mut wu, mut sym) = (make_test_work_unit(&[0xff; 16], CdfUpdateMode::Disabled), sym_dec(&[0xff; 16]));
            let mut coeff_ctx = TileCoeffContextState::new_for_tile_chroma(0..16, 0..16, ChromaFormatIdc::Yuv420).unwrap();
            let (mut blocks, mut arena) = (Vec::new(), Vec::new());
            reader!(wu, sym, coeff_ctx, InterLumaTxTypeMap::default(), blocks, arena, frontier, (16, 16), false).read().unwrap();
            (sym.symbol_count(), blocks.len())
        });
        assert_eq!(lossless_segment_0, lossy_segment_0, "a lossy block codes its transform partition whatever segment 0 is");
    }
}
