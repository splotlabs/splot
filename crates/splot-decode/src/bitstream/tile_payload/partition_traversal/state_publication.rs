// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Publication of decoded leaf facts into tile state.

use super::super::block_decoded_state::TileBlockDecodedState;
use super::tree_walk::GeneralIntraTreeWalkError;
use super::{
    BlockSize, DecodeBlockFrontier, GeneralIntraLeafMode, IntraFacts, PartitionTreeType,
    TileIntraFactsState, TileMiSizeState, TilePartitionCall, TilePartitionFrameFacts,
    TilePartitionTraversalError, plane_range_for_tree_type,
};

pub_structs! {
    /// Leaf position in the superblock, measured in 4x4 cells.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DecodedLeafPublication {
        sub_block_origin: [u8; 2], block_size: BlockSize, tree_type: PartitionTreeType,
    }
}

impl DecodedLeafPublication {
    crate_getters! {
        pub fn new(call: TilePartitionCall, sub_size: BlockSize, sb_mask: usize) -> Self => Self::at(call.r(), call.c(), sb_mask, sub_size, call.tree_type);
        pub(crate) const fn from_frontier(f: &DecodeBlockFrontier, sb_mask: usize) -> Self => Self::at(f.r, f.c, sb_mask, f.b_size, f.tree_type());
        const fn at(r: usize, c: usize, sb_mask: usize, block_size: BlockSize, tree_type: PartitionTreeType) -> Self => Self { sub_block_origin: [(r & sb_mask) as u8, (c & sb_mask) as u8], block_size, tree_type };
        const fn sub_block_origin(self) -> [usize; 2] => [self.sub_block_origin[0] as usize, self.sub_block_origin[1] as usize];
        pub(crate) fn luma_tree_block(self, sb_origin: [usize; 2]) -> Option<(usize, usize, usize, usize)> => (!matches!(self.tree_type, PartitionTreeType::ChromaPart)).then(|| self.tree_block(sb_origin));
        pub(crate) fn tree_block(self, [r, c]: [usize; 2]) -> (usize, usize, usize, usize) {
            let [sr, sc] = self.sub_block_origin();
            (r + sr, c + sc, self.block_size.num_4x4_wide(), self.block_size.num_4x4_high())
        }
        pub fn publish_block_decoded(self, bd: &mut TileBlockDecodedState) {
            let (ps, pe) = plane_range_for_tree_type(self.tree_type, bd.num_planes());
            let [sr, sc] = self.sub_block_origin();
            bd.set_leaf(ps..pe, sr, sc, self.block_size.num_4x4_wide(), self.block_size.num_4x4_high());
        }
    }
}

#[expect(clippy::inline_always, reason = "measured: one call per decoded leaf")]
#[inline(always)]
pub fn publish_intra_leaf_state<E>(
    frame: &TilePartitionFrameFacts,
    call: &TilePartitionCall,
    frontier: &DecodeBlockFrontier,
    leaf_mode: GeneralIntraLeafMode,
    sub_size: BlockSize,
    intra_facts: &mut TileIntraFactsState,
    mi_size_state: &mut TileMiSizeState,
) -> Result<(), GeneralIntraTreeWalkError<E>> {
    let tt = frontier.tree_type();
    if tt != PartitionTreeType::ChromaPart {
        let facts = match leaf_mode.luma {
            Some(facts) => Some(facts),
            None if leaf_mode.is_intrabc() => Some(IntraFacts::NONE),
            None if frame.frame_is_intra => {
                return Err(GeneralIntraTreeWalkError::Traversal(
                    super::TilePartitionTraversalErrorKind::MissingIntraLumaModeState {
                        r: call.r(),
                        c: call.c(),
                    }
                    .into(),
                ));
            }
            None => None,
        };
        if let Some(facts) = facts.filter(|_| tt == PartitionTreeType::LumaPart) {
            intra_facts.grid_mut().record_block(
                (call.r(), call.c()),
                (sub_size.num_4x4_wide(), sub_size.num_4x4_high()),
                facts.collocated(),
            );
        }
        mi_size_state
            .update_luma_block(call.r(), call.c(), sub_size, facts, leaf_mode.palette_y)
            .map_err(TilePartitionTraversalError::from)?;
    }
    if frontier.has_chroma || tt == PartitionTreeType::ChromaPart {
        let cr = frontier.chroma_ref_geometry();
        mi_size_state
            .update_chroma_block(cr.row(), cr.col(), cr.size(), leaf_mode.uv)
            .map_err(TilePartitionTraversalError::from)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn leaf_publication_uses_the_owning_superblock_origin() {
        let size = BlockSize::new(6).unwrap();
        let publication = DecodedLeafPublication::at(21, 33, 15, size, PartitionTreeType::Shared);
        let mut state = TileBlockDecodedState::new(3, 1, 1, 16, 64, 64).unwrap();
        let origin = [16, 32];
        let (r, c, _, _) = publication.luma_tree_block(origin).unwrap();
        assert_eq!([r, c], [21, 33]);
        state.clear_superblock(origin[0], origin[1]);
        publication.publish_block_decoded(&mut state);
        assert_eq!(state.count_top_right_avail(0, 0, 6, 1), 1);
        assert_eq!(state.count_top_right_avail(0, 0, 5, 1), 0);
    }
}
