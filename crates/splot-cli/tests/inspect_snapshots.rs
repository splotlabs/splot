// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Golden JSON snapshots for committed OBU fixtures (CONF-INSPECT-SNAPSHOTS).

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;

macro_rules! inspect_snapshot {
    ($test:ident, $fixture:literal) => {
        #[test]
        fn $test() {
            insta::assert_snapshot!($fixture, common::inspect($fixture, &["--json"]));
        }
    };
}

inspect_snapshot!(inspect_conformant, "conformant.av2");
inspect_snapshot!(inspect_operating_point_set, "operating-point-set.av2");
inspect_snapshot!(inspect_film_grain, "film-grain.av2");
inspect_snapshot!(inspect_buffer_removal_timing, "buffer-removal-timing.av2");
inspect_snapshot!(inspect_metadata_group, "metadata-group.av2");
inspect_snapshot!(inspect_metadata_short, "metadata-short.av2");
inspect_snapshot!(inspect_frame_header_core, "frame-header-core.av2");
inspect_snapshot!(inspect_frame_header_core_mfh, "frame-header-core-mfh.av2");
inspect_snapshot!(inspect_frame_header_prefix, "frame-header-prefix.av2");
inspect_snapshot!(inspect_quantizer_matrix, "quantizer-matrix.av2");
inspect_snapshot!(inspect_seq_header_tile_params, "seq-header-tile-params.av2");
inspect_snapshot!(inspect_padding, "padding.av2");
