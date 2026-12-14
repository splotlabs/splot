// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::header_state::{
    assert_corrupt_bru_payload, assert_truncated_bru_payload, repack_frame_obu,
};
use super::*;
use splot_core::types::ObuType;
use splot_core::write::{BitWriter, write_annexb_obu};

macro_rules! vec_ivf {
    ($n:literal) => {
        include_bytes!(concat!(
            "../../../../../../tests/conformance/vectors/valid/",
            $n,
            ".ivf"
        ))
        .as_slice()
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const MULTITILE_FIXTURE: &[u8] = vec_ivf!("syn-bru-local-intrabc-multitile-8bit");

const LOCAL_INTRABC_FIXTURES: [(&str, &[u8], bool, bool, bool); 5] = [
    (
        "syn-bru-local-intrabc-8bit",
        vec_ivf!("syn-bru-local-intrabc-8bit"),
        false,
        false,
        false,
    ),
    (
        "syn-bru-local-intrabc-10bit",
        vec_ivf!("syn-bru-local-intrabc-10bit"),
        false,
        false,
        false,
    ),
    (
        "syn-bru-local-intrabc-multitile-8bit",
        MULTITILE_FIXTURE,
        false,
        false,
        true,
    ),
    (
        "syn-bru-local-intrabc-lr-8bit",
        vec_ivf!("syn-bru-local-intrabc-lr-8bit"),
        true,
        false,
        false,
    ),
    (
        "syn-bru-local-intrabc-gdf-8bit",
        vec_ivf!("syn-bru-local-intrabc-gdf-8bit"),
        false,
        true,
        false,
    ),
];

helpers! {
    fn assert_missing_bru_reference(fixture: &[u8], kind: &str) {
        let parsed = parse_ivf_fixture(fixture, kind);
        let mut header = parsed.header.expect("fixture has IVF header");
        header.frame_count = u32::try_from(parsed.frames.len() - 1).unwrap();
        let mut missing_ref = Vec::new();
        write_repacked_ivf_header(&mut missing_ref, &header);
        for (idx, frame) in parsed.frames.iter().enumerate().skip(1) {
            let mut writer = BitWriter::new();
            if idx == 1 {
                for seq in &parsed.frames[0].obus {
                    if matches!(seq.header.obu_type, ObuType::TemporalDelimiter | ObuType::SequenceHeader) {
                        write_annexb_obu(&mut writer, &seq.header, seq.payload).unwrap();
                    }
                }
            }
            for env in &frame.obus {
                if idx == 1 && env.header.obu_type == ObuType::TemporalDelimiter { continue; }
                write_annexb_obu(&mut writer, &env.header, env.payload).unwrap();
            }
            write_repacked_ivf_frame(&mut missing_ref, frame.frame.pts, &writer.into_bytes());
        }
        assert!(crate::pipeline::decode_frames_from_plan(&missing_ref, &DecodeOptions::default()).is_err(), "missing reference key frame for {kind} stream must fail closed");
    }
}

test_fns! {
    fn bru_gdf_vectors_exercise_partial_bru_gdf_modes_lr_and_reference_consumers() {
        use crate::bitstream::tile_payload::{BRU_ACTIVE, LrUnitRestorationType};
        for (name, bytes, first_idx, per_block, restored, mi_row, mi_col) in [
            ("syn-bru-gdf-block-8bit", vec_ivf!("syn-bru-gdf-block-8bit"), 4, true, false, 18, 20),
            ("syn-bru-gdf-block-10bit", vec_ivf!("syn-bru-gdf-block-10bit"), 4, true, false, 18, 20),
            ("syn-bru-gdf-multitile-8bit", vec_ivf!("syn-bru-gdf-multitile-8bit"), 3, true, false, 0, 16),
            ("syn-bru-gdf-lr-8bit", vec_ivf!("syn-bru-gdf-lr-8bit"), 4, true, true, 18, 4),
            ("syn-bru-gdf-frame-8bit", vec_ivf!("syn-bru-gdf-frame-8bit"), 4, false, false, 0, 16),
            ("syn-bru-gdf-frame-10bit", vec_ivf!("syn-bru-gdf-frame-10bit"), 4, false, false, 0, 16),
            ("syn-bru-gdf-lr-10bit", vec_ivf!("syn-bru-gdf-lr-10bit"), 3, false, true, 0, 8),
        ] {
            let (frames, audits) = crate::pipeline::collect_bru_lr_audit(bytes, &DecodeOptions::default())
                .unwrap_or_else(|err| panic!("{name}: BRU+GDF audit decode failed: {err}"));
            assert_eq!(frames.len(), audits.len(), "{name}: header/audit mismatch");
            let audit = &audits[first_idx];
            assert!(audit.use_bru && !audit.bru_inactive, "{name}: expected partial BRU");
            assert!(audit.superblock_modes.iter().any(|(_, _, m)| *m == Some(BRU_ACTIVE)), "{name}: missing active SB");
            assert!(audit.superblock_modes.iter().any(|(_, _, m)| m.is_some_and(|v| v != BRU_ACTIVE)), "{name}: missing non-active SB");
            assert!(audit.gdf_frame_enable, "{name}: expected GDF");
            assert_eq!((audit.gdf_per_block, audit.lr_uses_lr), (per_block, restored), "{name}: GDF/LR mode");
            if per_block { assert!((1..audit.gdf_total_units).contains(&audit.gdf_enabled_units), "{name}: expected mixed GDF units"); }
            if restored { assert!(audit.post_bru_blocks.iter().any(|b| b.restoration_type != LrUnitRestorationType::None), "{name}: missing active LR unit"); }
            let refreshed_mask = frames[first_idx].header.refresh_frame_flags.expect("BRU refresh flags");
            let slot = if first_idx == 3 { 1 } else { 2 };
            assert_eq!(refreshed_mask, 1 << slot, "{name} f{first_idx}: BRU slot refresh");
            let (consumer_idx, consumer) = (first_idx + 1, &frames[first_idx + 1]);
            assert!(audits[consumer_idx].superblock_modes.contains(&(mi_row / 16 * 16, mi_col / 16 * 16, Some(BRU_ACTIVE))), "{name} f{consumer_idx}: expected an active consumer superblock");
            let refs = &consumer.header.inter.as_ref().expect("consumer inter control").ref_frame_idx;
            let field = consumer.motion_field.as_ref().expect("consumer motion field");
            let producer_hint = frames[first_idx].header.display_order_hint().expect("BRU order hint");
            let mut matching_refs = refs.iter().enumerate().filter(|(i, _)| field.stored_ref_order_hint(*i) == Some(producer_hint));
            let (ref_index, &mapped_slot) = matching_refs.next().expect("producer reference");
            assert!(matching_refs.next().is_none(), "{name}: ambiguous producer order hint");
            assert_eq!(mapped_slot, slot, "{name}: expected the refreshed BRU slot");
            let cell = field.stored_cell(mi_row / 2, mi_col / 2).expect("consumer motion cell");
            assert!([cell[0], cell[3]].iter().any(|&i| usize::from(i) == ref_index), "{name} f{consumer_idx}: the active block at ({mi_row}, {mi_col}) must reference slot {slot} from f{first_idx}");
        }
    }

    fn bru_gdf_corrupt_truncated_and_missing_ref_fail_closed() {
        for fixture in [vec_ivf!("syn-bru-gdf-block-8bit"), vec_ivf!("syn-bru-gdf-block-10bit"), vec_ivf!("syn-bru-gdf-lr-8bit")] {
            assert_truncated_bru_payload(fixture, "BRU+GDF");
            assert_corrupt_bru_payload(fixture, "BRU+GDF");
            assert_missing_bru_reference(fixture, "BRU+GDF");
        }
    }

    fn bru_local_intrabc_vectors_exercise_mixed_bru_modes_same_frame_intrabc_lr_gdf_and_refs() {
        use crate::bitstream::tile_payload::{BRU_ACTIVE, BRU_INACTIVE};
        use crate::{DecodeContext, DecodeRuntimeConfig, ThreadCount};
        const BRU_SUPPORT: u8 = 1;
        for (name, bytes, expect_lr, expect_gdf, _) in LOCAL_INTRABC_FIXTURES {
            let (headers, audits) = crate::pipeline::collect_bru_lr_audit(bytes, &DecodeOptions::default())
                .unwrap_or_else(|err| panic!("{name}: BRU+local IntraBC audit decode failed: {err}"));
            assert_eq!(headers.len(), audits.len(), "{name}: header/audit mismatch");
            let Some(first_idx) = audits.iter().position(|a| {
                let has = |m| a.superblock_modes.iter().any(|&(_, _, v)| v == Some(m));
                a.use_bru && !a.bru_inactive && a.allow_intrabc && a.allow_local_intrabc && !a.allow_global_intrabc
                    && a.intrabc_block_count > 0 && has(BRU_INACTIVE) && has(BRU_SUPPORT) && has(BRU_ACTIVE)
                    && (!expect_lr || a.lr_uses_lr)
                    && (!expect_gdf || (a.gdf_frame_enable && a.gdf_per_block && a.gdf_enabled_units > 0 && a.gdf_enabled_units < a.gdf_total_units))
            }) else {
                panic!("{name}: expected partial BRU with mixed modes and local IntraBC (lr={expect_lr}, gdf={expect_gdf}). Audits={audits:#?}");
            };
            assert!(first_idx + 1 < headers.len(), "{name}: missing post-BRU consumer frame");
            let refreshed_mask = headers[first_idx].header.refresh_frame_flags.unwrap_or(0);
            assert_ne!(refreshed_mask, 0, "{name} f{first_idx}: expected reference refresh");
            let consumer_refs = &headers[first_idx + 1].header.inter.as_ref().expect("consumer inter control").ref_frame_idx;
            assert!(consumer_refs.iter().any(|&slot| (refreshed_mask & (1u32 << slot)) != 0), "{name} f{}: expected ref consumer to retain refreshed slot from f{first_idx}", first_idx + 1);
            let mut expected_raw = Vec::new();
            DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap()
                .decode_raw_bytes(bytes, DecodeOptions::default(), &mut expected_raw)
                .unwrap_or_else(|err| panic!("{name}: single-thread raw decode failed: {err}"));
            for threads in [3usize, 12] {
                let mut raw = Vec::new();
                DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(threads))).unwrap()
                    .decode_raw_bytes(bytes, DecodeOptions::default(), &mut raw)
                    .unwrap_or_else(|err| panic!("{name}: {threads}-thread raw decode failed: {err}"));
                assert_eq!(raw, expected_raw, "{name}: {threads}-thread parity mismatch");
            }
        }
    }

    fn bru_local_intrabc_invalid_vectors_and_truncated_streams_fail_closed() {
        use crate::bitstream::tile_payload::{BlockSize, DecodeBlockFrontier};
        use crate::filters::wienerns_lr::intrabc_mv_valid::{TileLocalIbcState, check_intrabc_block_vector};
        use crate::filters::wienerns_lr::intrabc_records::IntrabcInfo;
        use crate::prediction::inter::MotionVector;

        for (name, fixture, _, _, is_multitile) in LOCAL_INTRABC_FIXTURES {
            let truncated = repack_frame_obu(fixture, 3, |p| p[..p.len().saturating_sub(8)].to_vec());
            let err = crate::pipeline::decode_frames_from_plan(&truncated, &DecodeOptions::default()).err()
                .unwrap_or_else(|| panic!("{name}: truncated BRU+local IntraBC tile payload must fail"));
            let ok_err = if is_multitile {
                matches!(err, DecodeError::MalformedSource { .. } | DecodeError::UnsupportedFeature { .. })
            } else {
                matches!(err, DecodeError::MalformedSource { .. })
            };
            assert!(ok_err, "{name}: unexpected truncation error: {err}");
            assert_corrupt_bru_payload(fixture, name);
            assert_missing_bru_reference(fixture, name);
        }

        let (_, mut core) = fixture_sequence_and_key_core(MULTITILE_FIXTURE);
        (core.frame_is_intra, core.allow_intrabc, core.intrabc) = (Some(false), Some(true), None);
        let tile_info = core.tile_info.as_ref().expect("multitile tile_info");
        assert!(tile_info.mi_col_starts.len() >= 3);
        let (tile0_row_end, tile0_end, tile1_end) = (
            usize::try_from(tile_info.mi_row_starts[1]).unwrap(),
            usize::try_from(tile_info.mi_col_starts[1]).unwrap(),
            usize::try_from(tile_info.mi_col_starts[2]).unwrap(),
        );
        let mut tile0 = TileLocalIbcState::new(0..tile0_row_end, 0..tile0_end, 16, false).unwrap();
        tile0.begin_superblock(0, true);
        tile0.enter_leaf(0, 0, 16, 16, true);
        tile0.begin_superblock(0, false);
        tile0.enter_leaf(0, 16, 2, 2, false);

        let (b8x8, offset) = (BlockSize::new(BLOCK_8X8).unwrap(), ByteOffset::new(0x42));
        let check_vector = |local: Option<&TileLocalIbcState>, mi: (usize, usize), mv: (i32, i32)| {
            check_intrabc_block_vector(&core, &DecodeBlockFrontier::shared_leaf(mi.0, mi.1, b8x8), (2, 2), (16, false), IntrabcInfo { morph_pred: false, block_mv: MotionVector { row: mv.0, col: mv.1 } }, local, offset)
        };
        let assert_fail = |label: &str, result: Result<()>| match result {
            Err(DecodeError::MalformedSource { issue }) => assert_eq!((issue.spec_section(), issue.offset()), (Some("6.19.7.12"), Some(offset)), "{label}"),
            other => panic!("{label}: expected 6.19.7.12 MalformedSource, got {other:?}"),
        };
        assert!(check_vector(Some(&tile0), (0, 18), (0, -2 * 4 * 8)).is_ok(), "coded intra-SB source must succeed");
        for (label, local, mv) in [
            ("SB64 BRU_INACTIVE reset source must fail closed", Some(&tile0), (0, -18 * 4 * 8)),
            ("uncoded future block in current superblock must fail closed", Some(&tile0), (0, 2 * 4 * 8)),
            ("missing local state with allow_local_intrabc must fail closed", None, (0, -2 * 4 * 8)),
        ] {
            assert_fail(label, check_vector(local, (0, 18), mv));
        }
        let mut tile1 = TileLocalIbcState::new(0..tile0_row_end, tile0_end..tile1_end, 16, false).unwrap();
        tile1.begin_superblock(0, false);
        tile1.enter_leaf(0, tile0_end, 2, 2, false);
        assert_fail("cross-tile source across column boundary must fail closed", check_vector(Some(&tile1), (0, tile0_end), (0, -4 * 8)));
    }
}
