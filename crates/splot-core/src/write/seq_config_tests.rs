// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::sequence::{
        parse_sequence_inter_config, parse_sequence_intra_config, parse_sequence_partition_config,
        parse_sequence_scc_config, parse_sequence_segment_config,
        parse_sequence_transform_quant_entropy_config,
    };
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

    #[test]
    fn partition_config_round_trip_and_rejects() {
        type Mutate = fn(&mut SequencePartitionConfig);
        for (raw, mono, single) in [
            ("0000", true, true),
            ("01111111", false, false),
            ("1100", false, true),
        ] {
            let mut b = Bits::default();
            b.raw(raw);
            let data = b.into_bytes();
            let cfg = parse_sequence_partition_config(&mut reader(&data), mono, single).unwrap();
            let mut w = BitWriter::new();
            write_sequence_partition_config(&mut w, &cfg, mono, single).unwrap();
            let out = w.into_bytes();
            assert_eq!(out, data);
            assert_eq!(
                parse_sequence_partition_config(&mut reader(&out), mono, single).unwrap(),
                cfg
            );
        }

        let base = SequencePartitionConfig {
            use_256x256_superblock: false,
            use_128x128_superblock: false,
            enable_sdp: false,
            enable_extended_sdp: false,
            enable_ext_partitions: false,
            enable_uneven_4way_partitions: false,
            reduce_pb_aspect_ratio: false,
            max_pb_aspect_ratio: 8,
        };
        let rejects: &[(Mutate, bool, bool)] = &[
            (
                |c| {
                    c.use_256x256_superblock = true;
                    c.use_128x128_superblock = true;
                },
                false,
                false,
            ),
            (|c| c.enable_sdp = true, true, true),
            (
                |c| {
                    c.enable_sdp = true;
                    c.enable_extended_sdp = true;
                },
                false,
                true,
            ),
            (|c| c.enable_uneven_4way_partitions = true, true, true),
            (|c| c.max_pb_aspect_ratio = 4, false, false),
        ];
        for &(mutate, mono, single) in rejects {
            let mut cfg = base;
            mutate(&mut cfg);
            let mut w = BitWriter::new();
            assert!(write_sequence_partition_config(&mut w, &cfg, mono, single).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }

    #[test]
    fn segment_and_intra_configs_round_trip_and_rejects() {
        let mut b = Bits::default();
        b.bit(0); // enable_segmentation = 0
        let seg_off = parse_sequence_segment_config(&mut reader(&b.into_bytes())).unwrap();
        let mut w = BitWriter::new();
        write_sequence_segment_config(&mut w, &seg_off).unwrap();
        assert_eq!(
            parse_sequence_segment_config(&mut reader(&w.into_bytes())).unwrap(),
            seg_off
        );
        let mut bad_seg = seg_off;
        bad_seg.max_segments = 4;
        let mut w = BitWriter::new();
        assert!(write_sequence_segment_config(&mut w, &bad_seg).is_err());
        assert_eq!(w.bit_len(), 0);

        for (raw, mono) in [("000000", true), ("111111111111", false)] {
            let mut b = Bits::default();
            b.raw(raw);
            let data = b.into_bytes();
            let cfg = parse_sequence_intra_config(&mut reader(&data), mono).unwrap();
            let mut w = BitWriter::new();
            write_sequence_intra_config(&mut w, &cfg, mono).unwrap();
            assert_eq!(
                parse_sequence_intra_config(&mut reader(&w.into_bytes()), mono).unwrap(),
                cfg
            );
        }
        let mut bad_intra = parse_sequence_intra_config(&mut reader(&[0u8; 4]), true).unwrap();
        bad_intra.cfl_ds_filter_index = 1;
        let mut w = BitWriter::new();
        assert!(write_sequence_intra_config(&mut w, &bad_intra, true).is_err());
        assert_eq!(w.bit_len(), 0);
    }

    #[test]
    fn inter_scc_and_tq_configs_round_trip_and_rejects() {
        for single in [true, false] {
            let cfg = parse_sequence_inter_config(&mut reader(&[0u8; 16]), single).unwrap();
            let mut w = BitWriter::new();
            write_sequence_inter_config(&mut w, &cfg, single).unwrap();
            assert_eq!(
                parse_sequence_inter_config(&mut reader(&w.into_bytes()), single).unwrap(),
                cfg
            );
        }
        let mut bad_inter = parse_sequence_inter_config(&mut reader(&[0u8; 16]), false).unwrap();
        bad_inter.order_hint_bits = 0;
        let mut w = BitWriter::new();
        assert!(write_sequence_inter_config(&mut w, &bad_inter, false).is_err());
        assert_eq!(w.bit_len(), 0);

        for single in [true, false] {
            let cfg = parse_sequence_scc_config(&mut reader(&[0u8; 4]), single).unwrap();
            let mut w = BitWriter::new();
            write_sequence_scc_config(&mut w, &cfg, single).unwrap();
            assert_eq!(
                parse_sequence_scc_config(&mut reader(&w.into_bytes()), single).unwrap(),
                cfg
            );
        }
        let mut bad_scc = parse_sequence_scc_config(&mut reader(&[0u8; 4]), false).unwrap();
        bad_scc.seq_force_screen_content_tools = 3;
        let mut w = BitWriter::new();
        assert!(write_sequence_scc_config(&mut w, &bad_scc, false).is_err());
        assert_eq!(w.bit_len(), 0);

        for (mono, single) in [(true, true), (false, false)] {
            let cfg = parse_sequence_transform_quant_entropy_config(
                &mut reader(&[0u8; 12]),
                mono,
                single,
            )
            .unwrap();
            let mut w = BitWriter::new();
            write_sequence_transform_quant_entropy_config(&mut w, &cfg, mono, single).unwrap();
            assert_eq!(
                parse_sequence_transform_quant_entropy_config(
                    &mut reader(&w.into_bytes()),
                    mono,
                    single
                )
                .unwrap(),
                cfg
            );
        }
        let mut bad_tq =
            parse_sequence_transform_quant_entropy_config(&mut reader(&[0u8; 12]), true, true)
                .unwrap();
        bad_tq.enable_cctx = true;
        let mut w = BitWriter::new();
        assert!(write_sequence_transform_quant_entropy_config(&mut w, &bad_tq, true, true).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::sequence::{
        parse_sequence_inter_config, parse_sequence_intra_config, parse_sequence_partition_config,
        parse_sequence_scc_config, parse_sequence_segment_config,
        parse_sequence_transform_quant_entropy_config,
    };
    use crate::span::ByteOffset;
    use proptest::prelude::*;

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

    proptest! {
        #[test]
        fn roundtrip_partition(
            bytes in proptest::collection::vec(any::<u8>(), 0..8),
            mono in any::<bool>(),
            single in any::<bool>(),
        ) {
            if let Ok(config) = parse_sequence_partition_config(&mut reader(&bytes), mono, single) {
                let mut w = BitWriter::new();
                write_sequence_partition_config(&mut w, &config, mono, single).unwrap();
                let out = w.into_bytes();
                let reparsed =
                    parse_sequence_partition_config(&mut reader(&out), mono, single).unwrap();
                prop_assert_eq!(&reparsed, &config);
                let mut w2 = BitWriter::new();
                write_sequence_partition_config(&mut w2, &reparsed, mono, single).unwrap();
                prop_assert_eq!(w2.into_bytes(), out);
            }
        }

        #[test]
        fn roundtrip_segment(bytes in proptest::collection::vec(any::<u8>(), 0..16)) {
            if let Ok(config) = parse_sequence_segment_config(&mut reader(&bytes)) {
                let mut w = BitWriter::new();
                write_sequence_segment_config(&mut w, &config).unwrap();
                let out = w.into_bytes();
                let reparsed = parse_sequence_segment_config(&mut reader(&out)).unwrap();
                prop_assert_eq!(&reparsed, &config);
                let mut w2 = BitWriter::new();
                write_sequence_segment_config(&mut w2, &reparsed).unwrap();
                prop_assert_eq!(w2.into_bytes(), out);
            }
        }

        #[test]
        fn roundtrip_intra(
            bytes in proptest::collection::vec(any::<u8>(), 0..4),
            mono in any::<bool>(),
        ) {
            if let Ok(config) = parse_sequence_intra_config(&mut reader(&bytes), mono) {
                let mut w = BitWriter::new();
                write_sequence_intra_config(&mut w, &config, mono).unwrap();
                let out = w.into_bytes();
                let reparsed = parse_sequence_intra_config(&mut reader(&out), mono).unwrap();
                prop_assert_eq!(&reparsed, &config);
                let mut w2 = BitWriter::new();
                write_sequence_intra_config(&mut w2, &reparsed, mono).unwrap();
                prop_assert_eq!(w2.into_bytes(), out);
            }
        }

        #[test]
        fn roundtrip_inter(
            bytes in proptest::collection::vec(any::<u8>(), 0..16),
            single in any::<bool>(),
        ) {
            if let Ok(config) = parse_sequence_inter_config(&mut reader(&bytes), single) {
                let mut w = BitWriter::new();
                write_sequence_inter_config(&mut w, &config, single).unwrap();
                let out = w.into_bytes();
                let reparsed = parse_sequence_inter_config(&mut reader(&out), single).unwrap();
                prop_assert_eq!(&reparsed, &config);
                let mut w2 = BitWriter::new();
                write_sequence_inter_config(&mut w2, &reparsed, single).unwrap();
                prop_assert_eq!(w2.into_bytes(), out);
            }
        }

        #[test]
        fn roundtrip_scc(
            bytes in proptest::collection::vec(any::<u8>(), 0..4),
            single in any::<bool>(),
        ) {
            if let Ok(config) = parse_sequence_scc_config(&mut reader(&bytes), single) {
                let mut w = BitWriter::new();
                write_sequence_scc_config(&mut w, &config, single).unwrap();
                let out = w.into_bytes();
                let reparsed = parse_sequence_scc_config(&mut reader(&out), single).unwrap();
                prop_assert_eq!(&reparsed, &config);
                let mut w2 = BitWriter::new();
                write_sequence_scc_config(&mut w2, &reparsed, single).unwrap();
                prop_assert_eq!(w2.into_bytes(), out);
            }
        }

        #[test]
        fn roundtrip_tq(
            bytes in proptest::collection::vec(any::<u8>(), 0..12),
            mono in any::<bool>(),
            single in any::<bool>(),
        ) {
            if let Ok(config) =
                parse_sequence_transform_quant_entropy_config(&mut reader(&bytes), mono, single)
            {
                let mut w = BitWriter::new();
                write_sequence_transform_quant_entropy_config(&mut w, &config, mono, single)
                    .unwrap();
                let out = w.into_bytes();
                let reparsed = parse_sequence_transform_quant_entropy_config(
                    &mut reader(&out),
                    mono,
                    single,
                )
                .unwrap();
                prop_assert_eq!(&reparsed, &config);
                let mut w2 = BitWriter::new();
                write_sequence_transform_quant_entropy_config(&mut w2, &reparsed, mono, single)
                    .unwrap();
                prop_assert_eq!(w2.into_bytes(), out);
            }
        }
    }
}
