// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

pub(super) const NUM_TAPS: usize = 8;
pub(super) const NUM_PHASES: usize = 16;
pub(super) const NUM_FILTER_TYPES: usize = 6;

/// AV2 § 7.13.3.18 `Subpel_Filters[6][16][8]` interpolation-filter coefficients.
pub(super) const SUBPEL_FILTERS: [[[i32; NUM_TAPS]; NUM_PHASES]; NUM_FILTER_TYPES] = {
    #[rustfmt::skip]
    const HALVES: [[[i32; NUM_TAPS]; 8]; 5] = [
        [[0,2,-6,126,8,-2,0,0],[0,2,-10,122,18,-4,0,0],[0,2,-12,116,28,-8,2,0],[0,2,-14,110,38,-10,2,0],
         [0,2,-14,102,48,-12,2,0],[0,2,-16,94,58,-12,2,0],[0,2,-14,84,66,-12,2,0],[0,2,-14,76,76,-14,2,0]],
        [[0,2,28,62,34,2,0,0],[0,0,26,62,36,4,0,0],[0,0,22,62,40,4,0,0],[0,0,20,60,42,6,0,0],
         [0,0,18,58,44,8,0,0],[0,0,16,56,46,10,0,0],[0,-2,16,54,48,12,0,0],[0,-2,14,52,52,14,-2,0]],
        [[-2,2,-6,126,8,-2,2,0],[-2,6,-12,124,16,-6,4,-2],[-2,8,-18,120,26,-10,6,-2],[-4,10,-22,116,38,-14,6,-2],
         [-4,10,-22,108,48,-18,8,-2],[-4,10,-24,100,60,-20,8,-2],[-4,10,-24,90,70,-22,10,-2],[-4,12,-24,80,80,-24,12,-4]],
        [[0,0,-4,126,8,-2,0,0],[0,0,-8,122,18,-4,0,0],[0,0,-10,116,28,-6,0,0],[0,0,-12,110,38,-8,0,0],
         [0,0,-12,102,48,-10,0,0],[0,0,-14,94,58,-10,0,0],[0,0,-12,84,66,-10,0,0],[0,0,-12,76,76,-12,0,0]],
        [[0,0,30,62,34,2,0,0],[0,0,26,62,36,4,0,0],[0,0,22,62,40,4,0,0],[0,0,20,60,42,6,0,0],
         [0,0,18,58,44,8,0,0],[0,0,16,56,46,10,0,0],[0,0,14,54,48,12,0,0],[0,0,12,52,52,12,0,0]],
    ];
    const fn mirror(half: [[i32; NUM_TAPS]; 8]) -> [[i32; NUM_TAPS]; NUM_PHASES] {
        let mut out = [[0; NUM_TAPS]; NUM_PHASES];
        out[0][3] = 128;
        let mut phase = 1;
        while phase <= 8 {
            out[phase] = half[phase - 1];
            if phase < 8 {
                let mut tap = 0;
                while tap < NUM_TAPS {
                    out[16 - phase][tap] = half[phase - 1][NUM_TAPS - 1 - tap];
                    tap += 1;
                }
            }
            phase += 1;
        }
        out
    }
    let mut bilinear = [[0; NUM_TAPS]; NUM_PHASES];
    let mut phase = 0;
    while phase < NUM_PHASES {
        let weight = (phase as i32) * 8;
        bilinear[phase] = [0, 0, 0, 128 - weight, weight, 0, 0, 0];
        phase += 1;
    }
    [
        mirror(HALVES[0]),
        mirror(HALVES[1]),
        mirror(HALVES[2]),
        bilinear,
        mirror(HALVES[3]),
        mirror(HALVES[4]),
    ]
};
