// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame coders that code beside the coder of an encoder.

use super::{CodedState, IntraFrameCoder};
use crate::config::Config;
use crate::encoder::CodedFrame;
use crate::error::Result;
use crate::frame::{SourceFrame, by_depth};
use crate::gop::GopFrame;

impl IntraFrameCoder {
    /// A coder in the state of this one, which changes on its own and captures no
    /// decisions.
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
            trace: None,
            ..*self
        })
    }

    /// A coder for the frames from the closed-loop key frame `key` on, which
    /// read no frame before it. `self` goes on as if it had coded `key` too.
    #[cold]
    pub(crate) fn start_section(&mut self, config: &Config, key: &GopFrame) -> Result<Self> {
        let tools = self.params.tools;
        let pool = self.pool.clone();
        let mut coder = Self::from_preset(
            config,
            &self.preset,
            pool,
            tools.seq_header_id,
            Some(self.state.references.backend),
        )?;
        coder.set_tools(tools)?;
        coder.cancel = self.cancel.clone();
        coder.progress = self.progress.clone();
        self.past.frames = key.frame_index;
        coder.past = self.past.clone();
        self.past.plan(&self.sequence.general, key);
        Ok(coder)
    }

    /// Codes `source` as `plan` at `qp` against `state`, with the hash of its samples.
    pub(crate) fn code_planned(
        &self,
        state: &CodedState,
        source: &SourceFrame,
        plan: &GopFrame,
        qp: u16,
    ) -> Result<CodedFrame> {
        let quant = self.superblock_quant(plan, source, qp);
        let mut frame = self.code_frame(state, source, plan, qp, &quant)?;
        if (plan.show_frame || plan.implicit_output)
            && let Some(hash) = self.frame_metadata.0.decoded_frame_hash
        {
            let layers = (self.xlayer, plan.mlayer, plan.tlayer);
            let obu = by_depth!(&frame.recon, recon => hash.obu(state.references.backend, recon, &self.sequence, layers));
            frame.temporal_unit.extend(obu?);
        }
        Ok(frame)
    }
}
