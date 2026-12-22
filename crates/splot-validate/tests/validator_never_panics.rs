// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stable-toolchain counterpart to the `validate_bytes` fuzz target: the validator
//! accepts all bytes, with and without an external sequence header.

use proptest::prelude::*;
use splot_validate::Validator;
use splot_validate::options::{ExternalHlsMode, ExternalHlsObjects, ValidationOptions};

const VECTOR: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-output-ci-2frame-64x64.ivf");

proptest! {
    #[test]
    fn validator_never_panics(
        data in proptest::collection::vec(any::<u8>(), 0..2048),
        strict in any::<bool>(),
        external in any::<bool>(),
    ) {
        let _ = ExternalHlsObjects::from_annex_b(&data);
        let external_hls = if external {
            ExternalHlsMode::Objects(ExternalHlsObjects::from_annex_b(&VECTOR[46..70]).unwrap())
        } else {
            ExternalHlsMode::Disabled
        };
        let options = ValidationOptions { external_hls };
        let _ = Validator::new(strict).validate_bytes_with_options(&data, &options);
    }
}
