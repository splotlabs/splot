// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::write::test_bits::{bits_bytes, reader_at_zero};
    use splot_core::headers::sequence::{
        parse_sequence_inter_config, parse_sequence_intra_config, parse_sequence_partition_config,
        parse_sequence_scc_config, parse_sequence_segment_config,
        parse_sequence_transform_quant_entropy_config,
    };

    fn roundtrip<T: PartialEq + core::fmt::Debug>(
        data: &[u8],
        parse: impl Fn(&[u8]) -> splot_core::error::Result<T>,
        write: impl Fn(&mut BitWriter, &T) -> WriteResult<()>,
        exact_bytes: bool,
    ) -> T {
        let cfg = parse(data).unwrap();
        let mut w = BitWriter::new();
        write(&mut w, &cfg).unwrap();
        let out = w.into_bytes();
        if exact_bytes {
            assert_eq!(out, data);
        }
        assert_eq!(parse(&out).unwrap(), cfg);
        cfg
    }

    fn assert_rejects<T>(cfg: &T, write: impl FnOnce(&mut BitWriter, &T) -> WriteResult<()>) {
        let mut w = BitWriter::new();
        assert!(write(&mut w, cfg).is_err());
        assert_eq!(w.bit_len(), 0);
    }

    #[test]
    fn sequence_child_configs_round_trip_and_rejects() {
        type Mutate = fn(&mut SequencePartitionConfig);
        for (raw, mono, single) in [
            ("0000", true, true),
            ("01111111", false, false),
            ("1100", false, true),
        ] {
            roundtrip(
                &bits_bytes(|b| b.raw(raw)),
                |d| parse_sequence_partition_config(&mut reader_at_zero(d), mono, single),
                |w, c| write_sequence_partition_config(w, c, mono, single),
                true,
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
            assert_rejects(&cfg, |w, c| {
                write_sequence_partition_config(w, c, mono, single)
            });
        }

        let mut bad_seg = roundtrip(
            &bits_bytes(|b| {
                b.bit(0);
            }),
            |d| parse_sequence_segment_config(&mut reader_at_zero(d)),
            write_sequence_segment_config,
            false,
        );
        bad_seg.max_segments = 4;
        assert_rejects(&bad_seg, write_sequence_segment_config);

        for (raw, mono) in [("000000", true), ("111111111111", false)] {
            roundtrip(
                &bits_bytes(|b| b.raw(raw)),
                |d| parse_sequence_intra_config(&mut reader_at_zero(d), mono),
                |w, c| write_sequence_intra_config(w, c, mono),
                false,
            );
        }
        let mut bad_intra =
            parse_sequence_intra_config(&mut reader_at_zero(&[0u8; 4]), true).unwrap();
        bad_intra.cfl_ds_filter_index = 1;
        assert_rejects(&bad_intra, |w, c| write_sequence_intra_config(w, c, true));

        for single in [true, false] {
            roundtrip(
                &[0u8; 16],
                |d| parse_sequence_inter_config(&mut reader_at_zero(d), single),
                |w, c| write_sequence_inter_config(w, c, single),
                false,
            );
            roundtrip(
                &[0u8; 4],
                |d| parse_sequence_scc_config(&mut reader_at_zero(d), single),
                |w, c| write_sequence_scc_config(w, c, single),
                false,
            );
        }
        let mut bad_inter =
            parse_sequence_inter_config(&mut reader_at_zero(&[0u8; 16]), false).unwrap();
        bad_inter.order_hint_bits = 0;
        assert_rejects(&bad_inter, |w, c| write_sequence_inter_config(w, c, false));

        let mut bad_scc = parse_sequence_scc_config(&mut reader_at_zero(&[0u8; 4]), false).unwrap();
        bad_scc.seq_force_screen_content_tools = 3;
        assert_rejects(&bad_scc, |w, c| write_sequence_scc_config(w, c, false));

        for (mono, single) in [(true, true), (false, false)] {
            roundtrip(
                &[0u8; 12],
                |d| {
                    parse_sequence_transform_quant_entropy_config(
                        &mut reader_at_zero(d),
                        mono,
                        single,
                    )
                },
                |w, c| write_sequence_transform_quant_entropy_config(w, c, mono, single),
                false,
            );
        }
        let mut bad_tq = parse_sequence_transform_quant_entropy_config(
            &mut reader_at_zero(&[0u8; 12]),
            true,
            true,
        )
        .unwrap();
        bad_tq.enable_cctx = true;
        assert_rejects(&bad_tq, |w, c| {
            write_sequence_transform_quant_entropy_config(w, c, true, true)
        });
    }
}

#[cfg(test)]
mod proptests {
    use super::super::*;
    use crate::write::test_bits::reader_at_zero;
    use proptest::prelude::*;
    use splot_core::headers::sequence::{
        parse_sequence_inter_config, parse_sequence_intra_config, parse_sequence_partition_config,
        parse_sequence_scc_config, parse_sequence_segment_config,
        parse_sequence_transform_quant_entropy_config,
    };

    fn check_rt<T: PartialEq + core::fmt::Debug>(
        bytes: &[u8],
        parse: impl Fn(&[u8]) -> splot_core::error::Result<T>,
        write: impl Fn(&mut BitWriter, &T) -> WriteResult<()>,
    ) {
        if let Ok(config) = parse(bytes) {
            let mut w = BitWriter::new();
            write(&mut w, &config).unwrap();
            let out = w.into_bytes();
            let reparsed = parse(&out).unwrap();
            assert_eq!(reparsed, config);
            let mut w2 = BitWriter::new();
            write(&mut w2, &reparsed).unwrap();
            assert_eq!(w2.into_bytes(), out);
        }
    }

    proptest! {
        #[test]
        fn roundtrip_sequence_child_configs(
            bytes in proptest::collection::vec(any::<u8>(), 0..16),
            mono in any::<bool>(),
            single in any::<bool>(),
        ) {
            check_rt(&bytes, |d| parse_sequence_partition_config(&mut reader_at_zero(d), mono, single), |w, c| write_sequence_partition_config(w, c, mono, single));
            check_rt(&bytes, |d| parse_sequence_segment_config(&mut reader_at_zero(d)), write_sequence_segment_config);
            check_rt(&bytes, |d| parse_sequence_intra_config(&mut reader_at_zero(d), mono), |w, c| write_sequence_intra_config(w, c, mono));
            check_rt(&bytes, |d| parse_sequence_inter_config(&mut reader_at_zero(d), single), |w, c| write_sequence_inter_config(w, c, single));
            check_rt(&bytes, |d| parse_sequence_scc_config(&mut reader_at_zero(d), single), |w, c| write_sequence_scc_config(w, c, single));
            check_rt(&bytes, |d| parse_sequence_transform_quant_entropy_config(&mut reader_at_zero(d), mono, single), |w, c| write_sequence_transform_quant_entropy_config(w, c, mono, single));
        }
    }
}
