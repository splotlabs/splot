// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Exhaustive tests for AV2 § 5.20.7.26 `Subsampled_Size`.

use super::*;

#[rustfmt::skip]
const SUBSAMPLED_SIZE: [[usize; 4]; 29] = [
    [0, 0, 0, 0], [1, 0, 29, 0], [2, 29, 0, 0], [3, 2, 1, 0], [4, 3, 19, 1],
    [5, 20, 3, 2], [6, 5, 4, 3], [7, 6, 21, 4], [8, 22, 6, 5], [9, 8, 7, 6],
    [10, 9, 23, 7], [11, 24, 9, 8], [12, 11, 10, 9], [13, 12, 29, 10], [14, 29, 12, 11],
    [15, 14, 13, 12], [16, 15, 29, 13], [17, 29, 15, 14], [18, 17, 16, 15], [19, 1, 29, 1],
    [20, 29, 2, 2], [21, 4, 25, 19], [22, 26, 5, 20], [23, 7, 27, 21], [24, 28, 8, 22],
    [25, 19, 29, 19], [26, 29, 20, 20], [27, 21, 29, 25], [28, 29, 22, 26],
];

#[test]
fn get_plane_residual_size_matches_subsampled_size_table() {
    for (bs, row) in SUBSAMPLED_SIZE.into_iter().enumerate() {
        let size = BlockSize::new(bs).unwrap();
        for (i, exp) in row.into_iter().enumerate() {
            let got = get_plane_residual_size(size, 1, i >= 2, i & 1 == 1).map(BlockSize::index);
            assert_eq!(got, (exp != 29).then_some(exp));
        }
    }
}
