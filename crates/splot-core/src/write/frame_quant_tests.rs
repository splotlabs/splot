// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::frame::{
        QmSetLevels, parse_delta_q_params, parse_lossless_info, parse_quantization_params,
        parse_setup_qm_params, read_delta_q,
    };
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::test_support::{base_quant, seg_params};

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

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
            assert_eq!(read_delta_q(&mut reader(&w.into_bytes())).unwrap(), value);
        }
        for bad in [64, -65, i32::MAX, i32::MIN] {
            let mut w = BitWriter::new();
            assert_eq!(
                write_read_delta_q(&mut w, bad).unwrap_err(),
                WriteError::ValueOutOfRange {
                    descriptor: "su",
                    value: i64::from(bad),
                }
            );
            assert_eq!(w.bit_len(), 0);
        }
    }

    #[test]
    fn quantization_params_round_trip_and_rejects() {
        let roundtrip = |bits: Bits, quant: &CoreSeqQuantView, tip: bool| {
            let data = bits.into_bytes();
            let mut rd = reader(&data);
            let params = parse_quantization_params(&mut rd, quant, tip).unwrap();
            let mut w = BitWriter::new();
            write_quantization_params(&mut w, &params, quant, tip).unwrap();
            assert_eq!(w.bit_len(), rd.consumed_bits());
            assert_eq!(
                parse_quantization_params(&mut reader(&w.into_bytes()), quant, tip).unwrap(),
                params
            );
        };

        let mut b = Bits::default();
        b.f(100, 8);
        roundtrip(b, &base_quant(), false);

        let mut b = Bits::default();
        b.f(300, 9);
        roundtrip(
            b,
            &CoreSeqQuantView {
                bit_depth: 10,
                ..base_quant()
            },
            false,
        );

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
        roundtrip(
            b,
            &CoreSeqQuantView {
                y_dc_delta_q_enabled: true,
                uv_dc_delta_q_enabled: true,
                uv_ac_delta_q_enabled: true,
                separate_uv_delta_q: true,
                ..base_quant()
            },
            false,
        );

        let mut b = Bits::default();
        b.f(40, 8);
        b.bit(1);
        b.su(3, 7);
        roundtrip(
            b,
            &CoreSeqQuantView {
                equal_ac_dc_q: true,
                uv_ac_delta_q_enabled: true,
                ..base_quant()
            },
            false,
        );

        let mut b = Bits::default();
        b.f(60, 8);
        roundtrip(b, &base_quant(), true);

        let rejects = [
            (quant_params(256), base_quant(), false),
            (
                QuantizationParams {
                    delta_q_y_dc: 1,
                    ..quant_params(50)
                },
                base_quant(),
                false,
            ),
            (
                QuantizationParams {
                    diff_uv_delta: true,
                    ..quant_params(50)
                },
                CoreSeqQuantView {
                    uv_dc_delta_q_enabled: true,
                    ..base_quant()
                },
                false,
            ),
            (
                QuantizationParams {
                    delta_q_u_dc: 2,
                    delta_q_v_dc: 3,
                    ..quant_params(50)
                },
                CoreSeqQuantView {
                    uv_dc_delta_q_enabled: true,
                    ..base_quant()
                },
                false,
            ),
        ];
        for (params, quant, tip) in rejects {
            let mut w = BitWriter::new();
            assert!(write_quantization_params(&mut w, &params, &quant, tip).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }

    #[test]
    fn setup_qm_delta_q_and_lossless_round_trip_and_rejects() {
        let q_with_qm = CoreSeqQuantView {
            separate_uv_delta_q: true,
            ..base_quant()
        };
        let mut qm = qm_disabled();
        let mut w = BitWriter::new();
        write_setup_qm_params(&mut w, &qm, &q_with_qm, false).unwrap();
        assert_eq!(
            parse_setup_qm_params(&mut reader(&w.into_bytes()), &q_with_qm, false).unwrap(),
            qm
        );

        qm.using_qmatrix = true;
        qm.pic_qm_num_minus_1 = 0;
        qm.levels[0] = QmSetLevels {
            qm_y: 3,
            qm_u: 4,
            qm_v: 5,
        };
        let mut w = BitWriter::new();
        write_setup_qm_params(&mut w, &qm, &q_with_qm, false).unwrap();
        assert_eq!(
            parse_setup_qm_params(&mut reader(&w.into_bytes()), &q_with_qm, false).unwrap(),
            qm
        );

        let mut bad_qm = qm;
        bad_qm.levels[1].qm_y = 1;
        let mut w = BitWriter::new();
        assert!(write_setup_qm_params(&mut w, &bad_qm, &q_with_qm, false).is_err());
        assert_eq!(w.bit_len(), 0);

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
                parse_delta_q_params(&mut reader(&w.into_bytes()), base_q).unwrap(),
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
            assert!(write_delta_q_params(&mut w, &dq, base_q).is_err());
            assert_eq!(w.bit_len(), 0);
        }

        let seg = seg_params(false);
        let quant = base_quant();
        let qp = quant_params(0);
        let qm_off = qm_disabled();
        let dq = DeltaQParams {
            delta_q_present: false,
            delta_q_res: 0,
        };
        let info =
            parse_lossless_info(&mut reader(&[]), &quant, &qp, &qm_off, &dq, &seg, 8).unwrap();
        let mut w = BitWriter::new();
        write_lossless_info(&mut w, &info, &quant, &qp, &qm_off, &dq, &seg, 8).unwrap();
        assert_eq!(
            parse_lossless_info(
                &mut reader(&w.into_bytes()),
                &quant,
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
            write_lossless_info(&mut w, &bad_info, &quant, &qp, &qm_off, &dq, &seg, 8).is_err()
        );
        assert_eq!(w.bit_len(), 0);
    }
}
