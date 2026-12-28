// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{BitDepth, max_quantizer_index, quantizer_value};

fn main() {
    println!("depth,qindex,ac,normalized");
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let scale = f64::from(1u32 << (depth.bits() - 8));
        let mut previous = 0;
        for q in 1..=max_quantizer_index(depth) {
            let ac = quantizer_value(q, 0, depth);
            assert!(ac > 0 && ac >= previous);
            println!("{},{},{},{}", depth.bits(), q, ac, f64::from(ac) / scale);
            previous = ac;
        }
    }
}
