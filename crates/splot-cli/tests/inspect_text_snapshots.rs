// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Golden default and header-only text output (CONF-CLI-SNAPSHOT-COVERAGE).

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;

macro_rules! inspect_text_snapshot {
    ($test:ident, $name:literal, $fixture:literal, $mode:expr) => {
        #[test]
        fn $test() {
            insta::assert_snapshot!($name, common::inspect($fixture, $mode));
        }
    };
}

inspect_text_snapshot!(
    headers_conformant,
    "headers_conformant",
    "conformant.av2",
    &["--headers"]
);
inspect_text_snapshot!(
    headers_operating_point_set,
    "headers_operating_point_set",
    "operating-point-set.av2",
    &["--headers"]
);
inspect_text_snapshot!(
    headers_frame_header_core,
    "headers_frame_header_core",
    "frame-header-core.av2",
    &["--headers"]
);
inspect_text_snapshot!(
    headers_metadata_group,
    "headers_metadata_group",
    "metadata-group.av2",
    &["--headers"]
);

inspect_text_snapshot!(
    default_conformant,
    "default_conformant",
    "conformant.av2",
    &[]
);
inspect_text_snapshot!(
    default_frame_header_core,
    "default_frame_header_core",
    "frame-header-core.av2",
    &[]
);
