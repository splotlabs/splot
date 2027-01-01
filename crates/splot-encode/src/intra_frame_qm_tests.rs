// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Quantizer matrices (§ 5.18.6.2 `setup_qm_params`, § 7.14.4 `useQm`).

use super::*;
use crate::encoder_syntax::recon_params;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::types::ObuType;
use splot_recon::{QmFrameLevels, QuantizerDeltas};

/// Preset 6 with `quant_matrices`.
fn with_qm(quant_matrices: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        quant_matrices,
        ..*crate::test_support::tool_row(6)
    }))
}

/// A mini-GOP stream of `chroma` at `bit_depth` and `qp` with
/// `quant_matrices` on `threads` threads: its units, the encoder recon and
/// the frame headers.
fn qm_stream(
    (chroma, bit_depth, qp): (PixelFormat, BitDepth, u16),
    quant_matrices: u8,
    threads: usize,
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>) {
    let mut config = config(136, 72, bit_depth, 6, qp);
    config.chroma = chroma;
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, with_qm(quant_matrices)).unwrap();
    let (units, recon, cores, _) =
        super::carry::planned_stream_of(&config, coder, panning_frame, qp);
    (units, recon, cores)
}

type QmCase = ((PixelFormat, BitDepth, u16), u8, (u8, u8));

const CASES: [QmCase; 3] = [
    ((PixelFormat::Yuv420, BitDepth::Eight, 160), 2, (8, 6)),
    ((PixelFormat::Yuv444, BitDepth::Ten, 234), 3, (11, 10)),
    ((PixelFormat::Yuv422, BitDepth::Eight, 180), 1, (13, 12)),
];

/// Each frame codes `using_qmatrix` with independent `(qm_y, qm_u, qm_v)`
/// levels, segment 0 takes them as `SegQMLevel` (§ 5.18.2), every loop
/// filter codes in some frame, and the stream differs from the one without
/// matrices, decodes to the encoder recon, and has the same bytes on 1 and 2
/// threads.
#[test]
fn qm_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(CASES, |(case, quant_matrices, (level_y, level_uv))| {
        let name = format!("{case:?} quant_matrices {quant_matrices}");
        let (units, recon, cores) = qm_stream(case, quant_matrices, 1);
        assert!(
            matches!(parsed_qm_obus(&units).as_slice(), [qm] if qm.qm_bit_map == 0 && qm.chroma_info_present),
            "{name}: expected one declaration of the default matrices"
        );
        let mut filters = [false; 5];
        for core in cores
            .iter()
            .filter(|core| core.obu_type != ObuType::RegularTip)
        {
            let qm = core.setup_qm_params.unwrap();
            assert!(qm.using_qmatrix, "{name}");
            let levels = qm.levels[0];
            assert_eq!(
                [levels.qm_y, levels.qm_u, levels.qm_v],
                [level_y, level_uv, level_uv],
                "{name}"
            );
            let seg = core.lossless_info.as_ref().unwrap().seg_qm_levels[0];
            assert_eq!(seg, [level_y, level_uv, level_uv], "{name}");
            let used = [
                core.deblocking_filter_params
                    .is_some_and(|df| df.apply_deblocking_filter.contains(&true)),
                core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable),
                core.lr_params.as_ref().is_some_and(|lr| lr.uses_lr),
                core.ccso_params
                    .as_ref()
                    .is_some_and(|ccso| ccso.ccso_frame_flag == Some(true)),
                core.gdf_params.is_some_and(|gdf| gdf.gdf_frame_enable),
            ];
            filters = core::array::from_fn(|i| filters[i] || used[i]);
        }
        assert!(cores.len() > 2, "{name}");
        assert_eq!(filters, [true; 5], "{name}: deblock, CDEF, LR, CCSO, GDF");
        assert_same_samples(&decode(&units), &recon, &name);
        assert!(qm_stream(case, 0, 1).0 != units, "{name}");
        {
            let threads = 2;
            assert!(
                qm_stream(case, quant_matrices, threads).0 == units,
                "{name}: {threads} threads"
            );
        }
    });
}

/// The facade resolves `segLvl` as the decoder does (§ 7.14.4): blocks of at
/// most 8x8 take `SegQMLevel` of segment 0, larger blocks `qm_*[0]`, and
/// types from IDTX on and level 15 take no matrix.
#[test]
fn facade_resolves_the_matrix_level_of_each_block() {
    let qm = QmFrameLevels {
        levels_gt8: [2, 3, 4],
        levels_le8: [[9, 10, 11]; 16],
    };
    let level = |plane, log2: (u32, u32), tx_type, qm| {
        let (params, _) = recon_params(
            90,
            plane,
            log2,
            (tx_type, false, false),
            (BitDepth::Eight, Some(qm), QuantizerDeltas::default()),
        )
        .unwrap();
        params.qm.map(|qm| qm.seg_level)
    };
    assert_eq!(level(PlaneId::Y, (3, 3), TxType::DctDct, qm), Some(9));
    assert_eq!(level(PlaneId::U, (2, 3), TxType::DctDct, qm), Some(10));
    assert_eq!(level(PlaneId::V, (3, 2), TxType::DctDct, qm), Some(11));
    assert_eq!(level(PlaneId::Y, (2, 4), TxType::DctDct, qm), Some(2));
    assert_eq!(level(PlaneId::U, (4, 4), TxType::DctDct, qm), Some(3));
    assert_eq!(level(PlaneId::V, (5, 5), TxType::DctDct, qm), Some(4));
    assert_eq!(level(PlaneId::Y, (3, 3), TxType::Idtx, qm), None);
    let flat = QmFrameLevels {
        levels_gt8: [15; 3],
        levels_le8: [[15; 3]; 16],
    };
    assert_eq!(level(PlaneId::Y, (3, 3), TxType::DctDct, flat), None);
    assert_eq!(level(PlaneId::Y, (4, 4), TxType::DctDct, flat), None);
}

/// The level map rises with `base_q_idx` over each band and stays in it.
#[test]
fn qm_level_rises_with_qindex_inside_its_band() {
    for (value, band) in [(1, 10..=14), (2, 5..=9), (3, 0..=14)] {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let max = u32::from(crate::rate_control::max_qindex(bit_depth));
            let levels: Vec<u8> = (1..=max)
                .map(|q| crate::tx_choice::qm_level(with_qm(value), q, bit_depth).unwrap())
                .collect();
            assert!(levels.windows(2).all(|w| w[0] <= w[1]));
            assert_eq!(levels.first(), Some(band.start()));
            assert_eq!(levels.last(), Some(band.end()));
        }
    }
    assert_eq!(
        crate::tx_choice::qm_level(with_qm(0), 100, BitDepth::Eight),
        None
    );
}

/// AVM decodes quantizer-matrix streams like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_qm_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for (case, quant_matrices, _) in CASES {
        let (units, recon, _) = qm_stream(case, quant_matrices, 1);
        let avm = avm_decode(&avmdec, &[units], (136, 72), case.1, "qm");
        assert!(avm == recon, "{case:?}: AVM output differs");
    }
}

/// Parses every `OBU_QUANTIZATION_MATRIX` payload inside an Annex B byte stream.
fn parsed_qm_obus(stream: &[u8]) -> Vec<splot_core::headers::quantizer_matrix::QuantizerMatrixObu> {
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::quantizer_matrix::parse_quantizer_matrix;
    use splot_core::obu::finish_obu_payload;
    use splot_core::span::ByteOffset;

    let parsed = parse_annex_b_obus_partial(stream);
    assert!(
        parsed.error.is_none(),
        "Annex B parse error: {:?}",
        parsed.error
    );
    parsed
        .obus
        .iter()
        .filter(|env| env.header.obu_type == ObuType::QuantizationMatrix)
        .map(|env| {
            let mut reader = BitReader::new(env.payload, ByteOffset::new(0));
            let qm = parse_quantizer_matrix(&mut reader).unwrap();
            finish_obu_payload(&mut reader, env.payload, false).unwrap();
            qm
        })
        .collect()
}

/// User QM streams (`quant_matrices = 4`) emit the 5-level `10..=14`
/// `OBU_QUANTIZATION_MATRIX` (`0x7C00`) in the key frame TU, code
/// `using_qmatrix = 1` with independent `(qm_y, qm_u, qm_v)` levels on every
/// frame (intra + inter), decode to encoder recon on 4:2:0/4:2:2/4:4:4 and
/// 8-bit/10-bit, differ from `quant_matrices = 0` and built-in `2`, and are
/// byte-identical on 1, 2, and 8 threads.
#[test]
fn user_qm_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, 160u16, 13u8, 11u8),
        (PixelFormat::Yuv422, BitDepth::Ten, 220, 13, 12),
        (PixelFormat::Yuv444, BitDepth::Ten, 200, 13, 12),
    ];
    each_case(cases, |(chroma, bit_depth, qp, exp_y, exp_uv)| {
        let case = (chroma, bit_depth, qp);
        let name = format!("{case:?} user_qm");
        let (units, recon, cores) = qm_stream(case, 4, 1);
        let qm_obus = parsed_qm_obus(&units);
        assert_eq!(qm_obus.len(), 1, "{name}: one QM OBU per key frame");
        assert_eq!(
            qm_obus[0].qm_bit_map,
            crate::user_qm::USER_QM_BIT_MAP,
            "{name}"
        );
        assert!(qm_obus[0].chroma_info_present, "{name}");
        assert_eq!(
            qm_obus[0]
                .levels
                .iter()
                .map(|l| l.level)
                .collect::<Vec<_>>(),
            crate::user_qm::USER_QM_LEVELS,
            "{name}"
        );
        assert!(qm_obus[0].levels.iter().all(|l| !l.is_default), "{name}");
        for core in cores
            .iter()
            .filter(|core| core.obu_type != ObuType::RegularTip)
        {
            let qm = core.setup_qm_params.unwrap();
            assert!(qm.using_qmatrix, "{name}");
            let levels = qm.levels[0];
            assert_eq!(
                [levels.qm_y, levels.qm_u, levels.qm_v],
                [exp_y, exp_uv, exp_uv],
                "{name}"
            );
        }
        assert!(cores.len() > 2, "{name}");
        assert_same_samples(&decode(&units), &recon, &name);
        assert!(qm_stream(case, 0, 1).0 != units, "{name}: differs from off");
        assert!(
            qm_stream(case, 2, 1).0 != units,
            "{name}: differs from built-in level 8"
        );
        for threads in [2usize, 8] {
            assert!(
                qm_stream(case, 4, threads).0 == units,
                "{name}: {threads} threads"
            );
        }
    });
}

fn encode_packets(cfg: &Config, frames: u32) -> Vec<Vec<u8>> {
    crate::test_support::encode_units(cfg, (0..frames).map(|i| panning_frame(cfg, i)))
}

#[test]
fn qm_reemits_before_every_key_frame_and_refuses_lossless() {
    for mode in ["1", "2", "3", "4"] {
        let mut cfg = config(136, 72, BitDepth::Eight, 6, 160);
        cfg.keyint = core::num::NonZeroU32::new(2).unwrap();
        cfg.preset_overrides
            .push(("quant_matrices".into(), mode.into()));
        let packets = encode_packets(&cfg, 4);
        let mut key_frames = 0;
        for (idx, packet) in packets.iter().enumerate() {
            let parsed = splot_core::annexb::parse_annex_b_obus_partial(packet);
            assert!(parsed.error.is_none(), "packet {idx}: {:?}", parsed.error);
            let mut matrices = parsed
                .obus
                .iter()
                .enumerate()
                .filter(|(_, env)| env.header.obu_type == ObuType::QuantizationMatrix);
            if let Some(key) = parsed.obus.iter().position(|env| {
                matches!(
                    env.header.obu_type,
                    ObuType::ClosedLoopKey | ObuType::OpenLoopKey
                )
            }) {
                key_frames += 1;
                assert!(
                    matrices.next().is_some_and(|(pos, _)| pos < key),
                    "mode {mode}, packet {idx}: expected a matrix before the key frame"
                );
            }
            assert!(
                matrices.next().is_none(),
                "mode {mode}, packet {idx}: unexpected matrix"
            );
        }
        assert!(key_frames >= 2, "mode {mode}: {key_frames} key frames");
        let stream = packets.concat();
        assert_eq!(parsed_qm_obus(&stream).len(), key_frames);
        assert_eq!(decode(&stream).len(), 4 * 136 * 72 * 3 / 2);

        let mut lossless = config(64, 64, BitDepth::Eight, 6, 0);
        lossless.preset_overrides = cfg.preset_overrides;
        assert!(
            lossless.validate().is_err(),
            "lossless accepted quant_matrices = {mode}"
        );
    }
}

/// Mandatory built-in-as-user self-check: writing the AV2 § 9.4 built-in
/// default `8x8`, `8x4`, and `4x8` matrices of level `L` as user-defined
/// matrices in `OBU_QUANTIZATION_MATRIX` produces decoded pixels byte-for-byte
/// identical to the Part-1 built-in level `L` stream (on streams with no 4x4
/// transform blocks, where § 7.14.4 `useUserQm` subsamples 8x8 rather than
/// reading the distinct built-in 4x4 table).
fn builtin_as_user_pair(
    chroma: PixelFormat,
    bit_depth: BitDepth,
    min_block_log2: u8,
) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let qp = 160u16;
    let mut cfg = config(128, 64, bit_depth, 6, qp);
    cfg.chroma = chroma;
    let mut base_preset = *crate::test_support::tool_row(6);
    base_preset.min_block_log2 = Levels::all(min_block_log2);
    base_preset.tx_partition_search = Levels::all(false);

    let builtin_preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        quant_matrices: 1,
        ..base_preset
    }));
    let level = crate::tx_choice::qm_level(builtin_preset, u32::from(qp), bit_depth).unwrap();
    let builtin_coder = IntraFrameCoder::with_preset(&cfg, builtin_preset).unwrap();
    let (builtin_units, builtin_recon, builtin_cores, _) =
        super::carry::planned_stream_of(&cfg, builtin_coder, panning_frame, qp);
    for core in builtin_cores
        .iter()
        .filter(|core| core.obu_type != ObuType::RegularTip)
    {
        assert_eq!(core.setup_qm_params.unwrap().levels[0].qm_y, level);
    }

    let user_preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        quant_matrices: 4,
        ..base_preset
    }));
    let mut user_coder = IntraFrameCoder::with_preset(&cfg, user_preset).unwrap();
    let chroma_idc = match chroma {
        PixelFormat::Yuv420 => ChromaFormatIdc::Yuv420,
        PixelFormat::Yuv422 => ChromaFormatIdc::Yuv422,
        PixelFormat::Yuv444 => ChromaFormatIdc::Yuv444,
        PixelFormat::Monochrome => ChromaFormatIdc::Monochrome,
    };
    let obu = crate::user_qm::builtin_as_user_obu(&crate::user_qm::USER_QM_LEVELS, chroma_idc);
    let user_qm = crate::user_qm::UserQmConfig::from_obu(level, obu).unwrap();
    user_coder.user_qm = Some(std::sync::Arc::new(user_qm));
    let (user_units, user_recon, _, _) =
        super::carry::planned_stream_of(&cfg, user_coder, panning_frame, qp);
    assert_eq!(parsed_qm_obus(&user_units).len(), 1);
    (builtin_units, builtin_recon, user_units, user_recon)
}

#[test]
fn builtin_as_user_qm_matches_part1_builtin_stream_byte_for_byte() {
    for (chroma, bit_depth, min_block_log2) in [
        (PixelFormat::Yuv444, BitDepth::Eight, 3u8),
        (PixelFormat::Yuv420, BitDepth::Eight, 4u8),
        (PixelFormat::Yuv422, BitDepth::Ten, 4u8),
    ] {
        let (builtin_units, builtin_recon, user_units, user_recon) =
            builtin_as_user_pair(chroma, bit_depth, min_block_log2);
        assert!(
            user_recon == builtin_recon,
            "{chroma:?}: encoder recon differs from built-in level 8"
        );
        let decoded_builtin = decode(&builtin_units);
        let decoded_user = decode(&user_units);
        assert!(
            decoded_user == decoded_builtin,
            "{chroma:?}: decoded pixels differ from built-in level 8"
        );
        assert_same_samples(&decoded_user, &user_recon, "builtin-as-user");
    }
}

/// AVM decodes user-QM streams (`quant_matrices = 4`, multi-key-frame,
/// 4:2:0 8-bit, 4:2:2 10-bit, 4:4:4 10-bit) and the built-in-as-user
/// self-check stream byte-for-byte like `splot decode` and encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_user_qm_streams_like_splot() {
    let avmdec = required_avm_decoder();
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, 160u16),
        (PixelFormat::Yuv422, BitDepth::Ten, 220),
        (PixelFormat::Yuv444, BitDepth::Ten, 200),
    ];
    for case in cases {
        let (units, recon, _) = qm_stream(case, 4, 1);
        let avm = avm_decode(&avmdec, &[units], (136, 72), case.1, "user-qm");
        assert!(avm == recon, "{case:?}: AVM output differs from recon");
    }

    let mut cfg = config(136, 72, BitDepth::Eight, 6, 160);
    cfg.keyint = core::num::NonZeroU32::new(2).unwrap();
    cfg.preset_overrides
        .push(("quant_matrices".into(), "4".into()));
    let units = encode_packets(&cfg, 4);
    let flat: Vec<u8> = units.iter().flatten().copied().collect();
    let splot_out = decode(&flat);
    let avm_multi = avm_decode(&avmdec, &units, (136, 72), BitDepth::Eight, "user-qm-multi");
    assert!(
        avm_multi == splot_out,
        "multi-key-frame: AVM output differs from splot decode"
    );

    let (builtin_units, builtin_recon, user_units, user_recon) =
        builtin_as_user_pair(PixelFormat::Yuv444, BitDepth::Eight, 3);
    let avm_builtin = avm_decode(
        &avmdec,
        &[builtin_units],
        (128, 64),
        BitDepth::Eight,
        "user-qm-selfcheck-builtin",
    );
    let avm_user = avm_decode(
        &avmdec,
        &[user_units],
        (128, 64),
        BitDepth::Eight,
        "user-qm-selfcheck-user",
    );
    assert!(avm_user == avm_builtin, "self-check: AVM user != built-in");
    assert!(avm_user == user_recon, "self-check: AVM user != recon");
    assert!(
        avm_builtin == builtin_recon,
        "self-check: AVM built-in != recon"
    );
}

#[test]
fn frame_qm_levels_adapts_by_frame_kind_chroma_tune_and_screen_guard() {
    use crate::preset::FrameKind;
    use splot_core::headers::quantizer_matrix::FundamentalQmTransform;

    let mut xpsnr = *crate::test_support::tool_row(6);
    xpsnr.quant_matrices = 4;
    xpsnr.xpsnr_aq = 50;
    let user = crate::user_qm::UserQmConfig::for_preset(&xpsnr, ChromaFormatIdc::Yuv420)
        .unwrap()
        .unwrap();
    assert_eq!(user.available_mask(), crate::user_qm::USER_QM_BIT_MAP);
    let key_low = crate::tx_choice::frame_qm_levels(
        &xpsnr,
        20,
        BitDepth::Eight,
        FrameKind::Key,
        ChromaFormatIdc::Yuv420,
        Some(&user),
    )
    .unwrap();
    let leaf_low = crate::tx_choice::frame_qm_levels(
        &xpsnr,
        20,
        BitDepth::Eight,
        FrameKind::Leaf,
        ChromaFormatIdc::Yuv420,
        Some(&user),
    )
    .unwrap();
    assert_eq!(key_low.qm_y, 11);
    assert_eq!(leaf_low.qm_y, 10);
    assert_eq!((leaf_low.qm_u, leaf_low.qm_v), (10, 10));

    let mono = crate::tx_choice::frame_qm_levels(
        &xpsnr,
        160,
        BitDepth::Eight,
        FrameKind::Mid,
        ChromaFormatIdc::Monochrome,
        None,
    )
    .unwrap();
    assert_eq!((mono.qm_y, mono.qm_u, mono.qm_v), (13, 0, 0));

    let mut psnr = xpsnr;
    psnr.xpsnr_aq = 0;
    psnr.qm_rdo_alpha = 75;
    assert!(psnr.is_psnr_qm());
    assert_eq!(psnr.active_qm_rdo_alpha(), 0);
    let mut psnr_builtin = psnr;
    psnr_builtin.quant_matrices = 1;
    assert_eq!(
        crate::tx_choice::frame_qm_levels(
            &psnr_builtin,
            200,
            BitDepth::Eight,
            FrameKind::Mid,
            ChromaFormatIdc::Yuv420,
            None,
        )
        .unwrap()
        .qm_y,
        15
    );
    psnr_builtin.segmentation = 2;
    assert_eq!(
        crate::tx_choice::frame_qm_levels(
            &psnr_builtin,
            200,
            BitDepth::Eight,
            FrameKind::Mid,
            ChromaFormatIdc::Yuv420,
            None,
        )
        .unwrap()
        .qm_y,
        14
    );

    let mut fsc_on = xpsnr;
    fsc_on.fsc = true;
    assert!(
        crate::user_qm::UserQmConfig::for_preset(&fsc_on, ChromaFormatIdc::Yuv420)
            .unwrap()
            .is_some()
    );
    let mut pal = xpsnr;
    pal.palette = true;
    let mut int_mv = xpsnr;
    int_mv.integer_mv = true;
    for screen in [pal, int_mv] {
        assert!(
            crate::user_qm::UserQmConfig::for_preset(&screen, ChromaFormatIdc::Yuv420)
                .unwrap()
                .is_none()
        );
        assert!(
            crate::tx_choice::frame_qm_levels(
                &screen,
                120,
                BitDepth::Eight,
                FrameKind::Key,
                ChromaFormatIdc::Yuv420,
                None,
            )
            .is_none()
        );
    }

    let xpsnr_qm =
        crate::user_qm::UserQmConfig::default_for_tuning(ChromaFormatIdc::Yuv420, false).unwrap();
    let psnr_qm =
        crate::user_qm::UserQmConfig::default_for_tuning(ChromaFormatIdc::Yuv420, true).unwrap();
    let obu_x = &parsed_qm_obus(
        &xpsnr_qm
            .encode_obu(
                ChromaFormatIdc::Yuv420,
                crate::headers::ObuLayerScope::default(),
            )
            .unwrap(),
    )[0];
    let obu_p = &parsed_qm_obus(
        &psnr_qm
            .encode_obu(
                ChromaFormatIdc::Yuv420,
                crate::headers::ObuLayerScope::default(),
            )
            .unwrap(),
    )[0];
    assert_eq!(obu_x.levels.len(), 5);
    assert_ne!(obu_x.levels[0].matrices, obu_p.levels[0].matrices);
    let xm = obu_x.levels[0].matrices.as_ref().unwrap();
    let tx8 = &xm[0];
    assert_eq!(tx8.transform, FundamentalQmTransform::Tx8x8);
    let y8 = &tx8.planes[0].values;
    assert!(y8.iter().all(|&w| (30..=128).contains(&w)));
    for r in 0..8 {
        for c in 0..8 {
            assert_eq!(y8[r * 8 + c], y8[c * 8 + r]);
        }
    }
    let uv84 = &xm[1].planes[1].values;
    let uv48 = &xm[2].planes[1].values;
    for r in 0..4 {
        for c in 0..8 {
            assert_eq!(uv84[r * 8 + c], uv48[c * 4 + r]);
        }
    }
}

#[test]
fn user_qm_monochrome_and_psnr_alpha_streams_decode_to_recon() {
    let mut mono_cfg = config(136, 72, BitDepth::Eight, 6, 160);
    mono_cfg.chroma = PixelFormat::Monochrome;
    let mut preset = *crate::test_support::tool_row(6);
    preset.quant_matrices = 4;
    preset.qm_rdo_alpha = 75;
    let mono_preset: &'static PresetParams = Box::leak(Box::new(preset));
    let mono_coder = IntraFrameCoder::with_preset(&mono_cfg, mono_preset).unwrap();
    let (mono_units, mono_recon, mono_cores, _) =
        super::carry::planned_stream_of(&mono_cfg, mono_coder, panning_frame, 160);
    let qm_obus = parsed_qm_obus(&mono_units);
    assert_eq!(qm_obus.len(), 1);
    assert!(!qm_obus[0].chroma_info_present);
    for core in mono_cores
        .iter()
        .filter(|core| core.obu_type != ObuType::RegularTip)
    {
        let lv = core.setup_qm_params.unwrap().levels[0];
        assert_eq!((lv.qm_u, lv.qm_v), (0, 0));
    }
    assert_same_samples(&decode(&mono_units), &mono_recon, "user_qm monochrome");

    let mut yuv_cfg = config(136, 72, BitDepth::Eight, 6, 160);
    yuv_cfg.threads = splot_parallel::ThreadCount::from(2);
    let coder_2t = IntraFrameCoder::with_preset(&yuv_cfg, mono_preset).unwrap();
    let (units_2t, recon_2t, _, _) =
        super::carry::planned_stream_of(&yuv_cfg, coder_2t, panning_frame, 160);
    assert_same_samples(&decode(&units_2t), &recon_2t, "user_qm alpha=75");

    let mut psnr_preset = preset;
    psnr_preset.qm_tuning = 2;
    let psnr_static: &'static PresetParams = Box::leak(Box::new(psnr_preset));
    let psnr_coder = IntraFrameCoder::with_preset(&yuv_cfg, psnr_static).unwrap();
    let (psnr_units, psnr_recon, _, _) =
        super::carry::planned_stream_of(&yuv_cfg, psnr_coder, panning_frame, 160);
    assert_same_samples(&decode(&psnr_units), &psnr_recon, "user_qm psnr");
    assert!(psnr_units != units_2t);
}
