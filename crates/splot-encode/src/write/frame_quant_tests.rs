// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::write::test_bits::reader_at_zero;

use splot_core::headers::frame::{
    QmSetLevels, parse_delta_q_params, parse_lossless_info, parse_quantization_params,
    parse_segmentation_params, parse_setup_qm_params, read_delta_q,
};
use splot_core::headers::sequence::BitDepthIdc;

use crate::write::test_bits::Bits;
use crate::write::test_support::base_seq;
fn quant_params(base_q_idx: u32) -> QuantizationParams {
    QuantizationParams {
        base_q_idx,
        delta_q_y_dc: 0,
        delta_q_u_dc: 0,
        delta_q_u_ac: 0,
        delta_q_v_dc: 0,
        delta_q_v_ac: 0,
        diff_uv_delta: false,
    }
}
fn qm_disabled() -> SetupQmParams {
    SetupQmParams {
        using_qmatrix: false,
        pic_qm_num_minus_1: 0,
        levels: [QmSetLevels::default(); MAX_PIC_QM_NUM],
    }
}
#[test]
fn read_delta_q_full_domain_and_rejects() {
    for value in DELTA_Q_MIN..=DELTA_Q_MAX {
        let mut w = BitWriter::new();
        write_read_delta_q(&mut w, value).unwrap();
        assert_eq!(w.bit_len(), if value == 0 { 1 } else { 8 });
        assert_eq!(
            read_delta_q(&mut reader_at_zero(&w.into_bytes())).unwrap(),
            value
        );
    }
    for bad in [64, -65, i32::MAX, i32::MIN] {
        let mut w = BitWriter::new();
        assert_eq!(
            write_read_delta_q(&mut w, bad).unwrap_err(),
            WriteError::ValueOutOfRange {
                descriptor: "su",
                value: i64::from(bad)
            }
        );
        assert_eq!(w.bit_len(), 0);
    }
}
#[test]
fn quantization_params_round_trip_and_rejects() {
    let roundtrip = |bits: Bits, seq: &SequenceHeader, tip: bool| {
        let data = bits.into_bytes();
        let mut rd = reader_at_zero(&data);
        let params = parse_quantization_params(&mut rd, seq, tip).unwrap();
        let mut w = BitWriter::new();
        write_quantization_params(&mut w, &params, seq, tip).unwrap();
        assert_eq!(w.bit_len(), rd.consumed_bits());
        assert_eq!(
            parse_quantization_params(&mut reader_at_zero(&w.into_bytes()), seq, tip).unwrap(),
            params
        );
    };
    let mut b = Bits::default();
    b.f(100, 8);
    roundtrip(b, &base_seq(), false);
    let mut seq10 = base_seq();
    seq10.general.bit_depth_idc = BitDepthIdc::Ten;
    let mut b = Bits::default();
    b.f(300, 9);
    roundtrip(b, &seq10, false);
    let mut seq_all = base_seq();
    let tq = seq_all.transform_quant_entropy.as_mut().unwrap();
    tq.y_dc_delta_q_enabled = true;
    tq.uv_dc_delta_q_enabled = true;
    tq.uv_ac_delta_q_enabled = true;
    tq.separate_uv_delta_q = true;
    let mut b = Bits::default();
    b.f(50, 8);
    b.bit(1);
    b.su(-3, 7);
    b.bit(1);
    b.bit(1);
    b.su(2, 7);
    b.bit(1);
    b.su(-5, 7);
    b.bit(1);
    b.su(4, 7);
    b.bit(1);
    b.su(-1, 7);
    roundtrip(b, &seq_all, false);
    let mut seq_eq = base_seq();
    let tq = seq_eq.transform_quant_entropy.as_mut().unwrap();
    tq.equal_ac_dc_q = true;
    tq.uv_ac_delta_q_enabled = true;
    let mut b = Bits::default();
    b.f(40, 8);
    b.bit(1);
    b.su(3, 7);
    roundtrip(b, &seq_eq, false);
    let mut b = Bits::default();
    b.f(60, 8);
    roundtrip(b, &base_seq(), true);
    let mut seq_uv = base_seq();
    seq_uv
        .transform_quant_entropy
        .as_mut()
        .unwrap()
        .uv_dc_delta_q_enabled = true;
    for (params, seq) in [
        (quant_params(256), base_seq()),
        (
            QuantizationParams {
                delta_q_y_dc: 1,
                ..quant_params(50)
            },
            base_seq(),
        ),
        (
            QuantizationParams {
                diff_uv_delta: true,
                ..quant_params(50)
            },
            seq_uv.clone(),
        ),
        (
            QuantizationParams {
                delta_q_u_dc: 2,
                delta_q_v_dc: 3,
                ..quant_params(50)
            },
            seq_uv,
        ),
    ] {
        let mut w = BitWriter::new();
        assert!(write_quantization_params(&mut w, &params, &seq, false).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}
#[test]
fn setup_qm_delta_q_and_lossless_round_trip_and_rejects() {
    let mut seq_qm = base_seq();
    seq_qm
        .transform_quant_entropy
        .as_mut()
        .unwrap()
        .separate_uv_delta_q = true;
    let mut qm = qm_disabled();
    let mut w = BitWriter::new();
    write_setup_qm_params(&mut w, &qm, &seq_qm, false).unwrap();
    assert_eq!(
        parse_setup_qm_params(&mut reader_at_zero(&w.into_bytes()), &seq_qm, false).unwrap(),
        qm
    );
    qm.using_qmatrix = true;
    qm.levels[0] = QmSetLevels {
        qm_y: 3,
        qm_u: 4,
        qm_v: 5,
    };
    let mut w = BitWriter::new();
    write_setup_qm_params(&mut w, &qm, &seq_qm, false).unwrap();
    assert_eq!(
        parse_setup_qm_params(&mut reader_at_zero(&w.into_bytes()), &seq_qm, false).unwrap(),
        qm
    );
    let mut bad_qm = qm;
    bad_qm.levels[1].qm_y = 1;
    let mut w = BitWriter::new();
    assert!(write_setup_qm_params(&mut w, &bad_qm, &seq_qm, false).is_err() && w.bit_len() == 0);
    for (base_q, dq) in [
        (
            0,
            DeltaQParams {
                delta_q_present: false,
                delta_q_res: 0,
            },
        ),
        (
            10,
            DeltaQParams {
                delta_q_present: true,
                delta_q_res: 2,
            },
        ),
    ] {
        let mut w = BitWriter::new();
        write_delta_q_params(&mut w, &dq, base_q).unwrap();
        assert_eq!(
            parse_delta_q_params(&mut reader_at_zero(&w.into_bytes()), base_q).unwrap(),
            dq
        );
    }
    for (base_q, dq) in [
        (
            0,
            DeltaQParams {
                delta_q_present: true,
                delta_q_res: 0,
            },
        ),
        (
            10,
            DeltaQParams {
                delta_q_present: false,
                delta_q_res: 1,
            },
        ),
        (
            10,
            DeltaQParams {
                delta_q_present: true,
                delta_q_res: 4,
            },
        ),
    ] {
        let mut w = BitWriter::new();
        assert!(write_delta_q_params(&mut w, &dq, base_q).is_err() && w.bit_len() == 0);
    }
    let (seq, qp, qm_off) = (base_seq(), quant_params(0), qm_disabled());
    let seg = parse_segmentation_params(
        &mut reader_at_zero(&[0]),
        seq.segment.as_ref().unwrap(),
        None,
    )
    .unwrap();
    let dq = DeltaQParams {
        delta_q_present: false,
        delta_q_res: 0,
    };
    let info =
        parse_lossless_info(&mut reader_at_zero(&[]), &seq, &qp, &qm_off, &dq, &seg, 8).unwrap();
    let mut w = BitWriter::new();
    write_lossless_info(&mut w, &info, &seq, &qp, &qm_off, &dq, &seg, 8).unwrap();
    assert_eq!(
        parse_lossless_info(
            &mut reader_at_zero(&w.into_bytes()),
            &seq,
            &qp,
            &qm_off,
            &dq,
            &seg,
            8
        )
        .unwrap(),
        info
    );
    let mut bad_info = info;
    bad_info.coded_lossless = !bad_info.coded_lossless;
    let mut w = BitWriter::new();
    assert!(
        write_lossless_info(&mut w, &bad_info, &seq, &qp, &qm_off, &dq, &seg, 8).is_err()
            && w.bit_len() == 0
    );
}
