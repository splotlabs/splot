// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

pub(crate) fn spec_dip(
    (w, h, max): (usize, usize, i32),
    (mode, tr): (usize, bool),
    left: &[u16],
    above: &[u16],
    tl: u16,
) -> Vec<i32> {
    let avg = |edge: &[u16], n: usize| -> [i32; 5] {
        let d = n >> 2;
        core::array::from_fn(|i| {
            ((0..d)
                .map(|j| i32::from(edge[(i * d + j).min(edge.len() - 1)]))
                .sum::<i32>()
                + (d as i32 >> 1))
                / d as i32
        })
    };
    let (first, second) = if tr {
        (avg(left, h), avg(above, w))
    } else {
        (avg(above, w), avg(left, h))
    };
    let mut f = [i32::from(tl); 11];
    for i in 0..4 {
        (f[i + 1], f[i + 5]) = (first[i], second[i]);
    }
    (f[9], f[10]) = (first[4], second[4]);
    let mut grid = [[0i32; 8]; 8];
    for i in 0..8 {
        for j in 0..8 {
            let ws = &splot_tables::tables::loop_restoration::DIP_WEIGHTS[mode][i * 8 + j];
            let v =
                (((0..11).map(|k| i32::from(ws[k]) * f[k]).sum::<i32>() + 512) >> 10).clamp(0, max);
            if tr {
                grid[j][i] = v;
            } else {
                grid[i][j] = v;
            }
        }
    }
    let (ux, uy, dx, dy) = (
        (w / 8).max(1),
        (h / 8).max(1),
        (8 / w).max(1),
        (8 / h).max(1),
    );
    let mut horz = vec![vec![0i32; w]; 8];
    for i in 0..h.min(8) {
        let y = (i + 1) * uy - 1;
        for j in 0..w.min(8) {
            let (p0, p1) = (
                if j == 0 {
                    i32::from(left[y])
                } else {
                    grid[i * dy][(j - 1) * dx]
                },
                grid[i * dy][j * dx],
            );
            for k in 0..ux {
                let w1 = (k + 1) as i32;
                horz[i][j * ux + k] = ((ux as i32 - w1) * p0 + w1 * p1) / ux as i32;
            }
        }
    }
    let mut pred = vec![0i32; w * h];
    for x in 0..w {
        for i in 0..h.min(8) {
            let (p0, p1) = (
                if i == 0 {
                    i32::from(above[x])
                } else {
                    horz[i - 1][x]
                },
                horz[i][x],
            );
            for k in 0..uy {
                let w1 = (k + 1) as i32;
                pred[(i * uy + k) * w + x] = ((uy as i32 - w1) * p0 + w1 * p1) / uy as i32;
            }
        }
    }
    pred
}
