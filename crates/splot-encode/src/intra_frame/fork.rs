// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame coders that code beside the coder of an encoder.

use super::IntraFrameCoder;
use crate::encoder::CodedFrame;
use crate::error::Result;
use crate::frame::{SourceFrame, by_depth};
use crate::gop::GopFrame;

impl IntraFrameCoder {
    /// A coder in the state of this one, which changes on its own.
    pub(crate) fn fork(&self) -> Result<Self> {
        Ok(Self {
            params: self.params,
            sequence: self.sequence.clone(),
            state: self.state.fork()?,
            pre_seq_obus: self.pre_seq_obus.clone(),
            content_obus: self.content_obus.clone(),
            key_metadata: self.key_metadata.clone(),
            frame_metadata: self.frame_metadata.clone(),
            pool: self.pool.clone(),
            window: self.window.clone(),
            grain: self.grain.clone(),
            user_qm: self.user_qm.clone(),
            past: self.past.clone(),
            slot0_source: self.slot0_source.clone(),
            cancel: self.cancel.clone(),
            progress: self.progress.clone(),
            trace: self.trace.clone(),
            ..*self
        })
    }

    /// Codes `source` as `plan` at `qp`, with the hash of its samples.
    pub(crate) fn code_planned(
        &self,
        source: &SourceFrame,
        plan: &GopFrame,
        qp: u16,
    ) -> Result<CodedFrame> {
        #[cfg(test)]
        if let Some(fake) = self.fake {
            self.progress.superblocks(1);
            return fake.code(source, plan, qp);
        }
        let quant = self.superblock_quant(plan, source, qp);
        let mut frame = self.code_frame(source, plan, qp, &quant)?;
        if (plan.show_frame || plan.implicit_output)
            && let Some(hash) = self.frame_metadata.0.decoded_frame_hash
        {
            let layers = (self.xlayer, plan.mlayer, plan.tlayer);
            let obu = by_depth!(&frame.recon, recon => hash.obu(self.state.references.backend, recon, &self.sequence, layers));
            frame.temporal_unit.extend(obu?);
        }
        let (columns, rows, _) = self.superblock_grid(plan, source);
        self.progress.end_frame(columns * rows);
        Ok(frame)
    }
}
