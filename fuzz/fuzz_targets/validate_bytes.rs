// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_validate::Validator;
use splot_validate::options::{ExternalHlsMode, ExternalHlsObjects, ValidationOptions};

fuzz_target!(|data: &[u8]| {
    let (flags, rest) = match data.split_first() {
        Some((flags, rest)) => (*flags, rest),
        None => (0, &[][..]),
    };
    let strict = flags & 0b0000_0001 != 0;
    let (external_hls, bitstream) = match rest.split_first() {
        Some((&len, rest)) if flags & 0b0000_0010 != 0 => {
            let (snapshot, bitstream) = rest.split_at(rest.len().min(usize::from(len)));
            let mode = ExternalHlsObjects::from_annex_b(snapshot)
                .map_or(ExternalHlsMode::Disabled, ExternalHlsMode::Objects);
            (mode, bitstream)
        }
        _ => (ExternalHlsMode::Disabled, rest),
    };
    let options = ValidationOptions { external_hls };
    let validator = Validator::new(strict);
    let _ = validator.validate_bytes_with_options(bitstream, &options);
});
