// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    MAX_FRAME_DISTANCE, MotionFieldLayout, ReferenceOrderEntry, TemporalMotionFieldMetadata,
    TemporalProjectionConfig, reference_order,
};
use crate::reference::buffer::RefSlots;

pub(super) type ProjectionQueue = splot_core::tile::InlineVec<TemporalProjection, MFMV_STACK_SIZE>;
const TIP_MFMV_STACK_SIZE: usize = 3;
pub(super) const MFMV_STACK_SIZE: usize = 4;

fms_structs! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(super) struct TemporalProjection { pub(super) ref_index: usize, pub(super) side: usize, pub(super) target_ref: Option<usize> }
}

fms_fns! {
    fn relative_distance(a: u32, b: u32) -> i32 => super::super::super::get_relative_dist(i32::try_from(a).unwrap_or(i32::MAX), i32::try_from(b).unwrap_or(i32::MAX));
    fn reference_motion_field['a](ref_index: usize, ref_frame_idx: &[u32], fields: &'a [Option<TemporalMotionFieldMetadata>]) -> Option<&'a TemporalMotionFieldMetadata> => fields.get(*ref_frame_idx.get(ref_index)? as usize)?.as_ref();

    fn topo_sort_reference(ref_index: usize, ref_frame_idx: &[u32], ref_order_hints: &[Option<u32>], fields: &[Option<TemporalMotionFieldMetadata>], overlays: &[bool], visited: &mut [bool], stack: &mut RefSlots<usize>) => {
        if visited.get(ref_index).copied().unwrap_or(true) { return; }
        visited[ref_index] = true;
        if let Some(src) = reference_motion_field(ref_index, ref_frame_idx, fields).filter(|s| s.is_inter && !s.is_switch) {
            for &th in src.ref_order_hints.iter().flatten() {
                if let Some(target) = ref_order_hints.iter().zip(overlays).position(|(h, &ov)| !ov && h.is_some_and(|h| relative_distance(h, th) == 0)) {
                    topo_sort_reference(target, ref_frame_idx, ref_order_hints, fields, overlays, visited, stack);
                }
            }
        }
        let _ = stack.push(ref_index);
    };

    fn has_reference_on_side(source: &TemporalMotionFieldMetadata, source_hint: u32, future: bool) -> bool => {
        source.ref_order_hints.iter().flatten().any(|&h| { let d = relative_distance(h, source_hint); if future { d > 0 } else { d < 0 } })
    };

    fn closest_interpolation_distance(source: &TemporalMotionFieldMetadata, source_hint: u32, current_hint: u32, forward: bool) -> i32 => source.ref_order_hints.iter().flatten().filter_map(|&h| {
        let (sr, cr) = (relative_distance(source_hint, h), relative_distance(current_hint, h));
        (if forward { sr > 0 && cr > 0 } else { sr < 0 && cr < 0 }).then_some(sr.abs())
    }).min().unwrap_or(i32::MAX);

    fn reference_stack(ref_frame_idx: &[u32], ref_order_hints: &[Option<u32>], fields: &[Option<TemporalMotionFieldMetadata>]) -> RefSlots<usize> => {
        let mut overlays = RefSlots::<bool>::default();
        overlays.extend_within((0..ref_order_hints.len()).map(|i| {
            ref_order_hints[i].is_some_and(|h| reference_motion_field(i, ref_frame_idx, fields).is_some_and(|f| f.ref_order_hints.iter().flatten().any(|&t| relative_distance(h, t) == 0)))
        }));
        let (mut visited, mut stack) = (RefSlots::<bool>::default(), RefSlots::<usize>::default());
        visited.extend_within(core::iter::repeat_n(false, ref_order_hints.len()));
        for i in 0..ref_order_hints.len() {
            if ref_order_hints[i].is_some() { topo_sort_reference(i, ref_frame_idx, ref_order_hints, fields, &overlays, &mut visited, &mut stack); }
        }
        stack
    };

    pub(super) fn projection_queue(
        mi_dims: (usize, usize), current_hint: u32, config: TemporalProjectionConfig,
        ref_frame_idx: &[u32], ref_order_hints: &[Option<u32>],
        fields: &[Option<TemporalMotionFieldMetadata>], layouts: &[Option<MotionFieldLayout>],
    ) -> ProjectionQueue => {
        let mut buf = [ReferenceOrderEntry::default(); super::MAX_SORTED_REFS];
        let order = reference_order(ref_order_hints, i32::try_from(current_hint).unwrap_or(i32::MAX), &mut buf);
        let (sorted, stack) = (order.sorted, reference_stack(ref_frame_idx, ref_order_hints, fields));
        if stack.len() < 2 { return ProjectionQueue::default(); }
        let (cur_idx, mut checked, mut queue) = (order.past_index.map_or(-1, |i| i as isize), RefSlots::<[bool; 2]>::default(), ProjectionQueue::default());
        checked.extend_within(core::iter::repeat_n([false; 2], ref_order_hints.len()));
        let expected = (mi_dims.1.div_ceil(2), mi_dims.0.div_ceil(2));
        let mut add = |p: TemporalProjection, max_check: usize| {
            let (Some(sh), Some(src)) = (ref_order_hints.get(p.ref_index).copied().flatten(), reference_motion_field(p.ref_index, ref_frame_idx, fields)) else { return; };
            let layout = ref_frame_idx.get(p.ref_index).and_then(|&s| layouts.get(usize::try_from(s).ok()?)?.as_ref());
            if queue.len() >= max_check || checked[p.ref_index][p.side] || !src.is_inter || src.frame_size != Some(config.frame_size)
                || layout.is_none_or(|l| (l.width8(), l.height8()) != expected) || relative_distance(sh, current_hint).abs() > MAX_FRAME_DISTANCE
                || config.bru_ref.is_some_and(|b| b == p.ref_index || p.target_ref == Some(b))
            { return; }
            checked[p.ref_index][p.side] = true;
            let _ = queue.push(p);
        };
        if config.enable_tip && let Some([past, future]) = order.tip_pair() {
            let (past, future) = (past.index, future.index);
            let (pd, fd) = (stack.iter().position(|&i| i == past).unwrap_or(0), stack.iter().position(|&i| i == future).unwrap_or(0));
            let (start, target) = if pd > fd { (past, future) } else { (future, past) };
            add(TemporalProjection { ref_index: start, side: usize::from(relative_distance(ref_order_hints[start].unwrap_or(0), ref_order_hints[target].unwrap_or(0)) < 0), target_ref: Some(target) }, TIP_MFMV_STACK_SIZE);
        }
        let sorted_at = |pos: isize| usize::try_from(pos).ok().and_then(|p| sorted.get(p).map(|e| e.index));
        for group in 0..2isize {
            let side_cand = |pos: isize, future: bool| sorted_at(pos).filter(|&i| reference_motion_field(i, ref_frame_idx, fields).is_some_and(|f| has_reference_on_side(f, ref_order_hints[i].unwrap_or(0), future)));
            let (past, future) = (side_cand(cur_idx - group, true), side_cand(cur_idx + 1 + group, false));
            let dist = |idx: Option<usize>, fwd| idx.and_then(|i| Some((reference_motion_field(i, ref_frame_idx, fields)?, ref_order_hints.get(i).copied().flatten()?))).map_or(-1, |(f, h)| closest_interpolation_distance(f, h, current_hint, fwd));
            let mut cands = [(past, 1), (future, 0)];
            if dist(future, true) < dist(past, false) { cands.reverse(); }
            for (cand, side) in cands {
                if let Some(ref_index) = cand { add(TemporalProjection { ref_index, side, target_ref: None }, TIP_MFMV_STACK_SIZE); }
            }
        }
        for pos in [cur_idx, cur_idx - 1] {
            if let Some(ref_index) = sorted_at(pos) { add(TemporalProjection { ref_index, side: 0, target_ref: None }, TIP_MFMV_STACK_SIZE); }
        }
        for &ref_index in stack.iter().skip(1).rev() {
            let side = usize::from(ref_order_hints[ref_index].is_some_and(|h| relative_distance(h, current_hint) < 0));
            for side in [side, 1 - side] { add(TemporalProjection { ref_index, side, target_ref: None }, MFMV_STACK_SIZE); }
        }
        if config.reduced { queue.truncate(1); }
        queue
    };
}

#[cfg(test)]
mod tests {

    use super::super::TemporalMotionField;
    use super::*;

    fn reference_field(
        mi_rows: usize,
        mi_cols: usize,
        hints: &[u32],
    ) -> (TemporalMotionFieldMetadata, MotionFieldLayout) {
        let mut field = TemporalMotionField::new(mi_rows, mi_cols).unwrap();
        field.set_reference_metadata(
            true,
            (mi_cols * 4, mi_rows * 4),
            &hints.iter().copied().map(Some).collect::<Vec<_>>(),
        );
        (field.metadata(), field.layout())
    }

    fn stack_of(hints: &[u32], fields: Vec<TemporalMotionFieldMetadata>) -> Vec<usize> {
        let slots = (0..hints.len() as u32).collect::<Vec<_>>();
        let hints = hints.iter().copied().map(Some).collect::<Vec<_>>();
        let fields = fields.into_iter().map(Some).collect::<Vec<_>>();
        reference_stack(&slots, &hints, &fields).to_vec()
    }

    #[test]
    fn topo_sort_skips_an_overlay_for_the_same_hint_base_reference() {
        let field = |hints: &[u32]| reference_field(16, 16, hints).0;
        let fields = vec![field(&[8, 6]), field(&[6]), field(&[8])];
        assert_eq!(stack_of(&[8, 8, 12], fields), [1, 0, 2]);
    }

    #[test]
    fn topo_sort_does_not_follow_the_references_of_a_switch_frame() {
        let source = |is_switch: bool| {
            let mut field = TemporalMotionField::new(16, 16).unwrap();
            field.set_reference_metadata(true, (64, 64), &[Some(8)]);
            field.set_switch(is_switch);
            field.metadata()
        };
        let leaf = || reference_field(16, 16, &[]).0;
        assert_eq!(stack_of(&[4, 8], vec![source(false), leaf()]), [1, 0]);
        assert_eq!(stack_of(&[4, 8], vec![source(true), leaf()]), [0, 1]);
    }

    #[test]
    fn tip_pair_leads_the_priority_queue() {
        let products = [
            Some(reference_field(4, 4, &[3])),
            Some(reference_field(4, 4, &[1])),
        ];
        let fields = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.0.clone()))
            .collect::<Vec<_>>();
        let layouts = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.1))
            .collect::<Vec<_>>();
        let config = TemporalProjectionConfig {
            frame_size: (16, 16),
            step: 1,
            unit_size8: 8,
            enable_tip: true,
            enable_trajectory: false,
            reduced: false,
            bru_ref: None,
        };

        assert_eq!(
            *projection_queue(
                (4, 4),
                2,
                config,
                &[0, 1],
                &[Some(1), Some(3)],
                &fields,
                &layouts,
            )
            .as_ref(),
            vec![
                TemporalProjection {
                    ref_index: 0,
                    side: 1,
                    target_ref: Some(1),
                },
                TemporalProjection {
                    ref_index: 1,
                    side: 0,
                    target_ref: None,
                },
                TemporalProjection {
                    ref_index: 0,
                    side: 0,
                    target_ref: None,
                },
            ]
        );
    }

    #[test]
    fn bru_ref_motion_field_is_not_projected() {
        let products = [
            Some(reference_field(4, 4, &[3])),
            Some(reference_field(4, 4, &[1])),
        ];
        let fields = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.0.clone()))
            .collect::<Vec<_>>();
        let layouts = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.1))
            .collect::<Vec<_>>();
        let config = |bru_ref| TemporalProjectionConfig {
            frame_size: (16, 16),
            step: 1,
            unit_size8: 8,
            enable_tip: true,
            enable_trajectory: false,
            reduced: false,
            bru_ref,
        };
        let queue = |bru_ref| {
            projection_queue(
                (4, 4),
                2,
                config(bru_ref),
                &[0, 1],
                &[Some(1), Some(3)],
                &fields,
                &layouts,
            )
            .as_ref()
            .to_vec()
        };

        assert_eq!(
            queue(Some(0)),
            vec![TemporalProjection {
                ref_index: 1,
                side: 0,
                target_ref: None,
            }]
        );
        assert_eq!(
            queue(Some(1)),
            vec![
                TemporalProjection {
                    ref_index: 0,
                    side: 1,
                    target_ref: None,
                },
                TemporalProjection {
                    ref_index: 0,
                    side: 0,
                    target_ref: None,
                },
            ]
        );
        assert_eq!(queue(None).len(), 3);
    }

    #[test]
    fn tip_projection_pair_matches_sort_ref_order_for_equal_future_hints() {
        let products = std::array::from_fn::<_, 7, _>(|_| Some(reference_field(4, 4, &[])));
        let fields = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.0.clone()))
            .collect::<Vec<_>>();
        let layouts = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.1))
            .collect::<Vec<_>>();
        let ref_order_hints = [
            Some(10),
            Some(7),
            Some(6),
            Some(10),
            Some(5),
            Some(4),
            Some(3),
        ];
        let queue = projection_queue(
            (4, 4),
            8,
            TemporalProjectionConfig {
                frame_size: (16, 16),
                step: 1,
                unit_size8: 8,
                enable_tip: true,
                enable_trajectory: false,
                reduced: false,
                bru_ref: None,
            },
            &[0, 1, 2, 3, 4, 5, 6],
            &ref_order_hints,
            &fields,
            &layouts,
        );

        assert_eq!(
            queue.first(),
            Some(&TemporalProjection {
                ref_index: 3,
                side: 0,
                target_ref: Some(1),
            })
        );
    }

    #[test]
    fn reduced_mode_keeps_only_the_highest_priority_projection() {
        let products = [
            Some(reference_field(4, 4, &[3])),
            Some(reference_field(4, 4, &[1])),
        ];
        let fields = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.0.clone()))
            .collect::<Vec<_>>();
        let layouts = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.1))
            .collect::<Vec<_>>();

        assert_eq!(
            *projection_queue(
                (4, 4),
                2,
                TemporalProjectionConfig {
                    frame_size: (16, 16),
                    step: 1,
                    unit_size8: 8,
                    enable_tip: true,
                    enable_trajectory: false,
                    reduced: true,
                    bru_ref: None,
                },
                &[0, 1],
                &[Some(1), Some(3)],
                &fields,
                &layouts,
            )
            .as_ref(),
            vec![TemporalProjection {
                ref_index: 0,
                side: 1,
                target_ref: Some(1),
            }]
        );
    }

    #[test]
    fn current_reference_does_not_enable_a_tip_pair() {
        let products = [
            Some(reference_field(4, 4, &[2])),
            Some(reference_field(4, 4, &[1])),
        ];
        let fields = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.0.clone()))
            .collect::<Vec<_>>();
        let layouts = products
            .iter()
            .map(|product| product.as_ref().map(|product| product.1))
            .collect::<Vec<_>>();

        let queue = projection_queue(
            (4, 4),
            2,
            TemporalProjectionConfig {
                frame_size: (16, 16),
                step: 1,
                unit_size8: 8,
                enable_tip: true,
                enable_trajectory: false,
                reduced: false,
                bru_ref: None,
            },
            &[0, 1],
            &[Some(1), Some(2)],
            &fields,
            &layouts,
        );

        assert!(
            queue
                .iter()
                .all(|projection| projection.target_ref.is_none())
        );
    }
}
