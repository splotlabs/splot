// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! What a frame reads of the frames coded before it.

use std::sync::Arc;

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::types::{EmbeddedLayerId, TemporalLayerId};

use crate::encoder::CodedFrame;
use crate::encoder_syntax::{
    EncoderReferences, IntraTileSyntax, PartitionNode, SettledFrame, share_settled,
};
use crate::error::{Error, Result, coding};
use crate::tile_writer::{PartitionTree, TileWriterError};

/// The references of a frame: the committed frames, and with [`Self::after`]
/// the frames of its wave that it references.
pub(crate) struct CodedState {
    pub(crate) references: EncoderReferences,
    /// The intra superblocks of the frame in each reference slot.
    pub(crate) slot_intra: [Option<Arc<IntraCells>>; 16],
    /// The last show-existing hash. Repeats of one slot come in display order.
    pub(crate) shown_hash: Option<(u32, Vec<u8>)>,
}

/// The `(mlayer, tlayer)` of a frame.
pub(crate) type FrameLayers = (EmbeddedLayerId, TemporalLayerId);

/// The header and the layers of a frame that a [`CodedState`] stores.
pub(crate) type StoredFrame = (FrameHeaderCore, FrameLayers);

/// What the committed frames leave for the next ones besides references.
#[derive(Clone, Default)]
pub(crate) struct PastFrames {
    /// The number of frames: the coding index of the next one.
    pub(crate) frames: u64,
    /// The number of key frames; their long-term ids cycle over it.
    pub(crate) key_frames: u32,
    /// The coding index of the last random access point, from which
    /// `br_time` counts (§ 6.11).
    pub(crate) random_access: u64,
    /// The random access points that the frame metadata counts from.
    pub(crate) presentation: crate::content::PresentationClock,
    /// Which temporal layers code warped motion.
    pub(crate) warp_gate: crate::warp::WarpGate,
}

impl CodedState {
    pub(crate) fn new(references: EncoderReferences) -> Self {
        Self {
            references,
            slot_intra: Default::default(),
            shown_hash: None,
        }
    }

    pub(crate) fn refresh_slots(&mut self, mask: u32, cells: Option<&Arc<IntraCells>>) {
        if self
            .shown_hash
            .as_ref()
            .is_some_and(|(slot, _)| mask >> slot & 1 == 1)
        {
            self.shown_hash = None;
        }
        for (slot, intra) in self.slot_intra.iter_mut().enumerate() {
            if mask >> slot & 1 == 1 {
                *intra = cells.cloned();
            }
        }
    }

    /// What the slots keep of `frame`, which coded against `self`.
    pub(crate) fn settle(&self, frame: &mut CodedFrame) -> Result<(SettledFrame, FrameLayers)> {
        let (core, initial, cdfs, ccso_blocks, layers, hashes) =
            frame.reference.take().ok_or(Error::Unsupported {
                what: "a frame committed twice",
            })?;
        let settled = self
            .references
            .settled(core, frame.recon.share(), &initial, &cdfs, &ccso_blocks)
            .map_err(coding("reference update"))?;
        if let Some(hashes) = hashes {
            let _ = settled.6.source_hashes.set(hashes);
        }
        Ok((settled, layers))
    }

    /// Stores `frame`, which coded against the references that it names in
    /// `self`, in the slots it refreshes.
    pub(crate) fn store(&mut self, frame: &mut CodedFrame) -> Result<Arc<FrameHeaderCore>> {
        let (settled, layers) = match frame.settled.take() {
            Some(settled) => settled,
            None => self.settle(frame)?,
        };
        let core = Arc::clone(&settled.3);
        self.refresh(settled, layers, frame.intra_cells.as_ref())?;
        Ok(core)
    }

    fn refresh(
        &mut self,
        settled: SettledFrame,
        layers: FrameLayers,
        cells: Option<&Arc<IntraCells>>,
    ) -> Result<()> {
        self.refresh_slots(settled.3.refresh_frame_flags.unwrap_or(u32::MAX), cells);
        self.references
            .store(settled, layers)
            .map_err(coding("reference update"))
    }

    /// The same state, which changes on its own; the two share all samples.
    pub(crate) fn fork(&self) -> Result<Self> {
        Ok(Self {
            references: self.references.fork().map_err(coding("reference fork"))?,
            slot_intra: self.slot_intra.clone(),
            shown_hash: self.shown_hash.clone(),
        })
    }

    /// The state after the settled `frames`, in coding order. They stay ready
    /// to store in the committed state.
    pub(crate) fn after<'a>(&self, frames: impl Iterator<Item = &'a CodedFrame>) -> Result<Self> {
        let mut next = self.fork()?;
        next.shown_hash = None;
        for frame in frames {
            let (settled, layers) = frame.settled.as_ref().ok_or(Error::Unsupported {
                what: "a frame coded before its references",
            })?;
            next.refresh(share_settled(settled), *layers, frame.intra_cells.as_ref())?;
        }
        Ok(next)
    }
}

/// One flag per 8x8 luma cell of a frame, in raster order: whether an
/// intra leaf covers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IntraCells {
    /// Cells per row.
    pub(crate) cols: usize,
    /// Cell rows.
    pub(crate) rows: usize,
    /// Whether an intra leaf covers each cell.
    flags: Vec<bool>,
    /// Frames since the chain of primary references last searched intra in
    /// every leaf: `0` for a frame that skipped no intra search.
    pub(crate) age: u8,
}

impl IntraCells {
    /// The cells of a `width x height` luma frame that the luma rectangles
    /// `intra` cover, `age` frames after a full intra search.
    pub(crate) fn new(
        (width, height): (usize, usize),
        intra: impl IntoIterator<Item = (usize, usize, usize, usize)>,
        age: u8,
    ) -> Self {
        let (cols, rows) = (width.div_ceil(8), height.div_ceil(8));
        let mut cells = Self {
            cols,
            rows,
            flags: vec![false; cols * rows],
            age,
        };
        for rect in intra {
            let (columns, rows) = cells.span(rect, 0);
            for row in rows {
                for col in columns.clone() {
                    cells.flags[row * cols + col] = true;
                }
            }
        }
        cells
    }

    /// The cell columns and rows of the luma rectangle `(x, y, w, h)` grown
    /// by `margin` cells, inside the frame.
    fn span(
        &self,
        (x, y, w, h): (usize, usize, usize, usize),
        margin: usize,
    ) -> (core::ops::Range<usize>, core::ops::Range<usize>) {
        (
            (x / 8).saturating_sub(margin)..((x + w).div_ceil(8) + margin).min(self.cols),
            (y / 8).saturating_sub(margin)..((y + h).div_ceil(8) + margin).min(self.rows),
        )
    }

    /// Whether an intra leaf covers a cell of the luma rectangle `rect`
    /// grown by `margin` cells.
    pub(crate) fn near(&self, rect: (usize, usize, usize, usize), margin: u8) -> bool {
        let (cols, rows) = self.span(rect, usize::from(margin));
        rows.into_iter()
            .any(|row| cols.clone().any(|col| self.flags[row * self.cols + col]))
    }
}

/// Appends to `out` the luma rectangle of each intra leaf of `tree` at
/// `node` (the luma tree of an SDP node).
pub(crate) fn intra_leaves(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    tree: &PartitionTree,
    out: &mut Vec<(usize, usize, usize, usize)>,
) -> core::result::Result<(), TileWriterError> {
    if !syntax.in_frame(node) {
        return Ok(());
    }
    match (tree, syntax.sdp_roots(node)) {
        (PartitionTree::Sdp { luma, .. }, Some((root, _))) => intra_leaves(syntax, root, luma, out),
        (PartitionTree::Sdp { .. }, None) => {
            Err(TileWriterError::Shape("SDP tree at a shared node"))
        }
        (PartitionTree::Split { kind, children }, _) => {
            for (child, tree) in syntax.children(node, *kind)?.into_iter().zip(children) {
                intra_leaves(syntax, child, tree, out)?;
            }
            Ok(())
        }
        (PartitionTree::Region { .. }, _) => {
            let (w, h) = node.dimensions()?;
            out.push((node.col4() * 4, node.row4() * 4, w, h));
            Ok(())
        }
        (PartitionTree::Leaf(choice), _) => {
            if choice.inter.is_none() {
                let (w, h) = node.dimensions()?;
                out.push((node.col4() * 4, node.row4() * 4, w, h));
            }
            Ok(())
        }
    }
}
