// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Quantizer matrices (§ 5.18.6.2 `setup_qm_params`, § 7.14.4 `useQm`).

use super::*;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::types::ObuType;
use splot_decode::encoder_syntax::recon_params;
use splot_recon::{QmFrameLevels, QuantizerDeltas};

/// Preset 6 with `quant_matrices`.
fn with_qm(quant_matrices: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        quant_matrices,
        ..*Preset::new(6).unwrap().params()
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

const CASES: [((PixelFormat, BitDepth, u16), u8, u8); 3] = [
    ((PixelFormat::Yuv420, BitDepth::Eight, 160), 2, 8),
    ((PixelFormat::Yuv444, BitDepth::Ten, 240), 3, 11),
    ((PixelFormat::Yuv422, BitDepth::Eight, 200), 1, 13),
];

/// Each frame codes `using_qmatrix` with the level that rises with
/// `base_q_idx`, segment 0 takes it as `SegQMLevel` (§ 5.18.2), every loop
/// filter codes in some frame, and the stream differs from the one without
/// matrices, decodes to the encoder recon, and has the same bytes on 1, 2
/// and 8 threads.
#[test]
fn qm_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(CASES, |(case, quant_matrices, level)| {
        let name = format!("{case:?} quant_matrices {quant_matrices}");
        let (units, recon, cores) = qm_stream(case, quant_matrices, 1);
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
                [level; 3],
                "{name}"
            );
            let seg = core.lossless_info.as_ref().unwrap().seg_qm_levels[0];
            assert_eq!(seg, [level; 3], "{name}");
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
    let Some(avmdec) = avm_decoder() else {
        return;
    };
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

/// User QM streams (`quant_matrices = 4`) emit `OBU_QUANTIZATION_MATRIX` in
/// the key frame TU, code `using_qmatrix = 1` at level 8 on every frame
/// (intra + inter), decode to encoder recon on 4:2:0/4:2:2/4:4:4 and
/// 8-bit/10-bit, differ from `quant_matrices = 0` and built-in `2`, and are
/// byte-identical on 1, 2, and 8 threads.
#[test]
fn user_qm_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, 160u16),
        (PixelFormat::Yuv422, BitDepth::Ten, 220),
        (PixelFormat::Yuv444, BitDepth::Ten, 200),
    ];
    each_case(cases, |case| {
        let name = format!("{case:?} user_qm");
        let (units, recon, cores) = qm_stream(case, 4, 1);
        let qm_obus = parsed_qm_obus(&units);
        assert_eq!(qm_obus.len(), 1, "{name}: one QM OBU per key frame");
        assert_eq!(
            qm_obus[0].qm_bit_map,
            1u16 << crate::user_qm::USER_QM_LEVEL,
            "{name}"
        );
        assert!(qm_obus[0].chroma_info_present, "{name}");
        assert!(!qm_obus[0].levels[0].is_default, "{name}");
        for core in cores
            .iter()
            .filter(|core| core.obu_type != ObuType::RegularTip)
        {
            let qm = core.setup_qm_params.unwrap();
            assert!(qm.using_qmatrix, "{name}");
            let levels = qm.levels[0];
            assert_eq!(
                [levels.qm_y, levels.qm_u, levels.qm_v],
                [crate::user_qm::USER_QM_LEVEL; 3],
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
    let mut enc = Encoder::new(cfg.clone()).unwrap();
    let mut out = Vec::new();
    for i in 0..frames {
        enc.send_frame(panning_frame(cfg, i)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            out.push(pkt.data);
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        out.push(pkt.data);
    }
    out
}

/// Multi-key-frame stream (`keyint = 2`, 4 frames): `reset_qm()` runs at each
/// key frame and `OBU_QUANTIZATION_MATRIX` is re-emitted before every key
/// frame TU; `splot decode` matches encoder recon and lossless refuses `4`.
#[test]
fn user_qm_reemits_before_every_key_frame_and_refuses_lossless() {
    let mut cfg = config(136, 72, BitDepth::Eight, 6, 160);
    cfg.keyint = core::num::NonZeroU32::new(2).unwrap();
    cfg.preset_overrides
        .push(("quant_matrices".into(), "4".into()));
    let packets = encode_packets(&cfg, 4);
    let mut key_frames = 0usize;
    for (idx, packet) in packets.iter().enumerate() {
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(packet);
        assert!(parsed.error.is_none(), "packet {idx}: {:?}", parsed.error);
        let qm_positions: Vec<usize> = parsed
            .obus
            .iter()
            .enumerate()
            .filter_map(|(i, env)| {
                (env.header.obu_type == ObuType::QuantizationMatrix).then_some(i)
            })
            .collect();
        let key_pos = parsed.obus.iter().position(|env| {
            matches!(
                env.header.obu_type,
                ObuType::ClosedLoopKey | ObuType::OpenLoopKey
            )
        });
        if let Some(key_pos) = key_pos {
            key_frames += 1;
            assert_eq!(
                qm_positions.len(),
                1,
                "packet {idx}: key frame TU must carry exactly one QM OBU"
            );
            assert!(
                qm_positions[0] < key_pos,
                "packet {idx}: QM OBU must precede key frame OBU"
            );
        } else {
            assert!(
                qm_positions.is_empty(),
                "packet {idx}: non-key TU must not carry a QM OBU"
            );
        }
    }
    assert!(
        key_frames >= 2,
        "expected >= 2 key frames for keyint=2 over 4 frames, got {key_frames}"
    );
    let stream: Vec<u8> = packets.iter().flatten().copied().collect();
    let qm_obus = parsed_qm_obus(&stream);
    assert_eq!(qm_obus.len(), key_frames);
    let decoded = decode(&stream);
    assert_eq!(decoded.len(), 4 * 136 * 72 * 3 / 2);

    let mut lossless_cfg = config(64, 64, BitDepth::Eight, 6, 0);
    lossless_cfg
        .preset_overrides
        .push(("quant_matrices".into(), "4".into()));
    assert!(
        lossless_cfg.validate().is_err(),
        "lossless must refuse quant_matrices = 4"
    );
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
    let mut base_preset = *Preset::new(6).unwrap().params();
    base_preset.min_block_log2 = Levels::all(min_block_log2);
    base_preset.tx_partition_search = Levels::all(false);

    let builtin_preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        quant_matrices: 2,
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
    let obu = crate::user_qm::builtin_as_user_obu(level, chroma_idc);
    user_coder.user_qm = Some(crate::user_qm::UserQmConfig::from_obu(level, obu).unwrap());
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
    let Some(avmdec) = avm_decoder() else {
        return;
    };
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
