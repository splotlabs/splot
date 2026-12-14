// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    CWP_EQUAL, CompoundMvCandidate, CompoundMvStackEntry, FixedStack, MAX_PR_NUM,
    MAX_REF_MV_STACK_SIZE, MotionVector, MvBlockContext, MvStackEntry, clamp_mv,
    insert_compound_mv_stack_entry,
};

const MIXTURE_PAIRS: &[(usize, usize)] = &[(0, 1), (1, 0), (0, 2), (2, 0), (1, 2), (2, 1)];

fn run_mixture_pairs<E: Copy>(
    block: &MvBlockContext,
    entries: &mut FixedStack<E, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
    mut insert_pair: impl FnMut(&mut FixedStack<E, MAX_REF_MV_STACK_SIZE>, &mut usize, E, E),
) {
    if block.bw4 <= 8 || block.bh4 <= 8 {
        return;
    }
    let pair_count = match entries.len() {
        0 | 1 => return,
        2 => 2,
        _ => MIXTURE_PAIRS.len(),
    };
    for &(y_idx, x_idx) in &MIXTURE_PAIRS[..pair_count] {
        if let (Some(&y_entry), Some(&x_entry)) = (entries.get(y_idx), entries.get(x_idx)) {
            insert_pair(entries, prune_count, y_entry, x_entry);
        }
    }
}

fn push_unique_single(
    entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
    mv: MotionVector,
) {
    if entries.len() >= MAX_REF_MV_STACK_SIZE {
        return;
    }
    if *prune_count < MAX_PR_NUM {
        for entry in entries.iter() {
            *prune_count += 1;
            if entry.mv == mv {
                return;
            }
        }
    }
    let _ = entries.try_push(MvStackEntry {
        mv,
        weight: 0,
        offsets: (0, 0),
    });
}

pub(super) fn extra_search(
    block: &MvBlockContext,
    global_mv: MotionVector,
    entries: &mut FixedStack<MvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
) {
    for entry in entries.iter_mut() {
        entry.mv = clamp_mv(block, entry.mv);
    }
    push_unique_single(entries, prune_count, global_mv);
    run_mixture_pairs(block, entries, prune_count, |entries, prune, y, x| {
        push_unique_single(
            entries,
            prune,
            MotionVector {
                row: y.mv.row,
                col: x.mv.col,
            },
        );
    });
}

pub(super) fn compound_extra_search(
    block: &MvBlockContext,
    global_mvs: [MotionVector; 2],
    entries: &mut FixedStack<CompoundMvStackEntry, MAX_REF_MV_STACK_SIZE>,
    prune_count: &mut usize,
) {
    for entry in entries.iter_mut() {
        entry.candidate.mvs = entry.candidate.mvs.map(|mv| clamp_mv(block, mv));
    }
    insert_compound_mv_stack_entry(
        entries,
        prune_count,
        CompoundMvCandidate {
            mvs: global_mvs,
            cwp_weight: CWP_EQUAL,
        },
        0,
    );
    run_mixture_pairs(block, entries, prune_count, |entries, prune, y, x| {
        let mvs = core::array::from_fn(|i| MotionVector {
            row: y.candidate.mvs[i].row,
            col: x.candidate.mvs[i].col,
        });
        insert_compound_mv_stack_entry(
            entries,
            prune,
            CompoundMvCandidate {
                mvs,
                cwp_weight: CWP_EQUAL,
            },
            0,
        );
    });
}
