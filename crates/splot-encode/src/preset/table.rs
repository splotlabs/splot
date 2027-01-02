// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::levels::{frames, frames_high, frames_sd};
use super::parse::{AssignField, FieldValue, assign_field};
use super::validate::MAX_COMPOUND_TYPES;
use super::{LeafRefine, PresetError, PresetField, PresetGroup, PresetIntegerRange, PresetParams};

/// Builds the preset rows, field descriptors and setter from one table.
/// Each field takes help text, optional validation bounds and 11 preset values.
macro_rules! preset_table {
    (
        preset: [p0, p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
        $($group:ident { $($help:literal $([$min:expr, $max:expr])? $field:ident: $values:expr,)* })*
    ) => {
        /// Search limits indexed by preset: `0` is the slowest and best, `10` the fastest.
        pub const PRESETS: [PresetParams; 11] = {
            const fn preset(i: usize) -> PresetParams {
                PresetParams { $($($field: { let values: [_; 11] = $values; values[i] },)*)* }
            }
            [
                preset(0), preset(1), preset(2), preset(3), preset(4), preset(5),
                preset(6), preset(7), preset(8), preset(9), preset(10),
            ]
        };

        pub(super) mod ranges {
            use super::PresetIntegerRange;

            $($($(
                #[expect(non_upper_case_globals, reason = "the name matches the preset field")]
                pub(in crate::preset) const $field: PresetIntegerRange = PresetIntegerRange::new($min, $max);
            )?)*)*
        }

        impl PresetParams {
            /// Describes each accepted override field, in table order.
            pub const FIELD_DESCRIPTORS: &'static [PresetField] = &[
                $($(
                    PresetField::new(
                        stringify!($field),
                        PresetGroup::$group,
                        $help,
                        preset_table!(@range $field $(, $min)?),
                        |p| &p.$field,
                        |p, context| p.$field.value_at(context),
                    ),
                )*)*
            ];

            /// Finds the descriptor for one exact override key.
            #[must_use]
            pub fn field(name: &str) -> Option<&'static PresetField> {
                Self::FIELD_DESCRIPTORS.iter().find(|field| field.name == name)
            }

            /// The field names [`Self::set`] accepts, in table order.
            pub const FIELDS: &'static [&'static str] = &[$($(stringify!($field),)*)*];

            /// Sets the field `name` to `value`: an integer in the field's
            /// type range, `0`, `1`, `false` or `true` for a flag, one value
            /// or four comma-separated values (key, base, mid, leaf frames)
            /// for a [`super::Levels`] field, three comma-separated flags for
            /// `mvd_tools`, and three comma-separated integers, or four such
            /// triples separated by `/`, for `mds0_budgets`.
            ///
            /// # Errors
            /// Returns [`PresetError::UnknownField`] when no field has this
            /// name, or [`PresetError::InvalidValue`] when `value` does not fit
            /// the field.
            pub fn set(&mut self, name: &str, value: &str) -> core::result::Result<(), PresetError> {
                self.set_field(name, value).map(|_| ())
            }

            pub(crate) fn set_field(
                &mut self,
                name: &str,
                value: &str,
            ) -> core::result::Result<&'static str, PresetError> {
                let (field, slot): (&'static str, &mut dyn AssignField) = match name {
                    $($(stringify!($field) => (stringify!($field), &mut self.$field),)*)*
                    _ => return Err(PresetError::UnknownField { name: name.to_owned() }),
                };
                assign_field(slot, field, value)
            }
        }
    };
    (@range $field:ident, $min:expr) => { Some(ranges::$field) };
    (@range $field:ident) => { None };
}

#[rustfmt::skip]
preset_table! {
    preset:                    [   p0,    p1,    p2,    p3,    p4,    p5,    p6,    p7,    p8,    p9,   p10],
    Partition {
        "Smallest square block size to search, as a base-2 logarithm. The maximum block size limits this value." [2, 8]
        min_block_log2:        frames([
                               [    2,     2,     2,     2,     2,     2,     2,     3,     3,     3,     3],
                               [    2,     2,     2,     2,     2,     2,     3,     3,     3,     3,     3],
                               [    2,     2,     2,     2,     2,     2,     3,     3,     3,     3,     3],
                               [    2,     2,     2,     2,     2,     2,     3,     3,     3,     3,     3]]),
        "Largest square block size to search, as a base-2 logarithm." [2, 8]
        max_block_log2:        [    8,     8,     7,     7,     6,     6,     6,     6,     6,     6,     6],
        "Minimum frame height in samples for 256x256 superblocks. Requires max_block_log2 of 8." [64, u16::MAX as i32]
        sb256_min_height:      [  720,   720,   720,   720,   720,   720,   720,   720,   720,   720,   720],
        "Code reduce_pb_aspect_ratio: leaves at most this aspect ratio, 2 or 4. Zero keeps every aspect ratio." [0, 4]
        max_pb_aspect_ratio:   [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Stop the partition search when the unsplit cost is at most the best split cost."
        partition_early_exit:  frames([
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true]]),
        "Threshold for ending the partition search after testing an unsplit block. Zero disables this check."
        none_breakout:         frames([
                               [    0,     1,     1,     1,     4,     4,     4,     4,     4,     4,     4],
                               [    0,     1,     1,     1,     4,     4,     4,     4,     4,     4,     4],
                               [    0,     1,     1,     1,     4,     4,     4,     4,     4,     4,     4],
                               [    0,     1,     1,     1,     4,     4,     4,     4,     4,     4,     4]]),
        "Largest unsplit block with no coefficients that can end the search, as a base-2 logarithm of luma area."
        breakout_area:         frames([
                               [  255,   255,   255,   255,   255,   255,   255,   255,   255,   255,   255],
                               [  255,   255,   255,   255,   255,   255,   255,   255,   255,   255,   255],
                               [   10,    10,    10,    10,    10,    10,    10,    10,   255,   255,   255],
                               [   10,    10,    10,    10,    10,    10,    10,    10,   255,   255,   255]]),
        "Reuse decisions when different partition paths reach the same block. Use 0 for none, 1 for inter, or 2 for all."
        leaf_reuse:            frames_sd([
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2]], [
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     2,     2,     2,     2]]),
        "Depth of the search for extended partition shapes. Zero disables this search." [0, 2]
        ext_partitions:        [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Cost margin in units of 1/256 for testing three-way partitions. Use 255 to always test these partitions."
        ext_three_way_margin:  [    8,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Cost margin in units of 1/256 for testing four-way partitions. Use 255 to always test these partitions."
        ext_four_way_margin:   [    4,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Maximum difference in binary partition levels from the first-pass decision. Use 255 to search every partition."
        pd_window:             frames_sd([
                               [  255,     2,     6,     6,     6,     6,     6,     2,     2,     0,     0],
                               [  255,     6,     6,     6,     6,     2,     2,     2,     2,     0,     0],
                               [  255,     6,     6,     6,     6,     2,     2,     2,     2,     0,     0],
                               [  255,     6,     6,     6,     6,     2,     2,     2,     2,     0,     0]], [
                               [  255,     2,     6,     6,     6,     6,     6,     2,     2,     0,     0],
                               [  255,     6,     6,     6,     6,     2,     2,     2,     2,     0,     0],
                               [  255,     6,     6,     6,     6,     2,     2,     1,     2,     0,     0],
                               [  255,     6,     6,     6,     6,     2,     2,     2,     2,     0,     0]]),
        "Search each superblock with quick trials first, then test only the partition shapes that cost at most this many percent more than the best shape of their block. Zero disables this pass."
        guide_margin:          frames([
                               [  100,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
                               [   50,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
                               [   15,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
                               [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0]]),
        "Extra bits to charge each block in the first partition pass."
        pd0_leaf_bits:         [    8,     8,     8,     8,     8,     8,     8,     8,     8,     8,     8],
        "Partition depth floor for squares that the first pass finds flat. Zero disables this check." [0, 32]
        hme_depth_floor:       frames([[    0,     0,     0,     0,     8,     8,     8,     8,     8,     8,     8]; 4]),
        "Fast partition search level per frame kind (0 off, 1 early exit near the first pass, 2 quadtree with quadrants merged both ways, 3 quadtree with quadrants merged one way, 4 direct first-pass tree)." [0, 4]
        fast_partition:        frames_high([
                               [    0,     1,     0,     1,     1,     1,     1,     3,     3,     4,     4],
                               [    0,     0,     0,     1,     1,     1,     1,     3,     3,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4]], [
                               [    0,     1,     0,     1,     1,     2,     2,     3,     3,     4,     4],
                               [    0,     0,     0,     1,     1,     3,     3,     3,     3,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4]]),
        "Margin in 8x8 cells for skipping intra search based on the primary reference. Use 255 to disable this check."
        ref_intra_margin:      [    1,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
        "Margin, in sixteenths, of the best inter cost within which an inter leaf still searches intra modes. Use 255 to search every intra mode first."
        intra_gate:            frames([
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [    8,   255,   255,   255,   255,     0,     0,     0,     0,     0,     0],
                               [    8,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0]]),
        "Search only DC, the luma mode and CFL with derived alphas for chroma."
        chroma_fast:           frames([
                               [false, false, false, false, false, false, false,  true,  true,  true,  true],
                               [false, false, false, false, false,  true,  true,  true,  true,  true,  true],
                               [false, false, false, false, false,  true,  true,  true,  true,  true,  true],
                               [false, false, false, false, false,  true,  true,  true,  true,  true,  true]]),
        "Search the leaves of the chosen partition tree again and keep the choice with the lowest cost at final quality: 1 tries all choices, 2 only the transform partitions."
        leaf_refine:           { use LeafRefine::{All, Off, Splits}; frames([
                               [  Off,   Off,   All,   All,   All,   All,   All,Splits,   Off,   Off,   Off],
                               [  Off,   All,   All,   All,   All,Splits,Splits,   Off,   Off,   Off,   Off],
                               [  Off,   All,   All,   All,   All,Splits,Splits,   Off,   Off,   Off,   Off],
                               [  All,   All,   All,   All,   All,Splits,Splits,   Off,   Off,   Off,   Off]]) },
        "Estimate the residual cost from the prediction during the search, and code the residual of the chosen tree only."
        estimate_residual:     frames([[false, false, false, false, false, false, false, false,  true,  true,  true]; 4]),
        "Maximum distance from an intra refresh for the reference-based intra search check."
        ref_intra_refresh:     [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Allow separate luma and chroma partition trees."
        sdp:                   [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Search more chroma partitions when separate partition trees are active." [0, 2]
        sdp_chroma_search:     [    2,     2,     2,     1,     0,     0,     0,     0,     0,     0,     0],
        "Search for isolated chroma regions in separate partition trees." [0, 2]
        extended_sdp:          [    1,     1,     1,     0,     0,     0,     0,     0,     0,     0,     0],
    }
    Intra {
        "Number of luma and chroma intra modes to test per block." [1, u8::MAX as i32]
        intra_modes:           frames([
                               [   13,     6,    12,     8,     8,     8,     8,     1,     1,     1,     1],
                               [   13,    12,    12,     8,     8,     8,     8,     1,     1,     1,     1],
                               [   12,    12,    12,     8,     8,     8,     8,     1,     1,     1,     1],
                               [   12,    12,    12,     8,     8,     8,     8,     1,     1,     1,     1]]),
        "Number of multiple reference line candidates to test."
        mrl_trials:            [    2,     2,     2,     2,     2,     2,     2,     0,     0,     0,     0],
        "Number of shortlisted directional modes whose MRL lines are ranked. Values above 2 add mode-rate ranking." [1, 56]
        mrl_modes:             [    4,     4,     4,     4,     2,     2,     2,     2,     2,     2,     2],
        "Select the chroma-from-luma downsampling filter from the first frame."
        cfl_filter:            [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Allow zero alpha in one plane of the explicit chroma-from-luma candidate."
        cfl_zero_alpha:        [ true,  true,  true,  true,  true,  true, false, false, false, false, false],
        "Compete explicit chroma-from-luma zero-alpha variants in RD and rank chroma modes with syntax rate."
        cfl_rdo:               [ true,  true,  true, false, false, false, false, false, false, false, false],
        "Test multi-hypothesis cross-component prediction on chroma-from-luma leaves."
        mhccp:                 [ true,  true,  true, false, false, false, false, false, false, false, false],
        "Test the best derived intra prediction when its SATD is lower than the best angular prediction."
        dip:                   [ true,  true,  true,  true,  true, false, false, false, false, false, false],
        "Number of derived intra prediction candidates to test."
        dip_trials:            [    4,     2,     2,     1,     1,     1,     1,     1,     1,     1,     1],
        "Rank luma base, angle-delta, and DIP shortlist candidates by SATD plus mode syntax rate."
        intra_rate_rank:       [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
    }
    Transform {
        "Number of ranked candidates that receive full quantization and transform search. Use 255 for all candidates or 0 for only the final leaf trial."
        full_trials:           frames([
                               [    6,     4,     4,     4,     4,     4,     0,     0,     0,     0,     0],
                               [    4,     4,     4,     0,     0,     0,     0,     0,     0,     0,     0],
                               [    4,     4,     4,     0,     0,     0,     0,     0,     0,     0,     0],
                               [    4,     4,     4,     0,     0,     0,     0,     0,     0,     0,     0]]),
        "Use rate-distortion optimized quantization."
        rdoq:                  [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Use rate-distortion optimized quantization for identity and one-dimensional transforms outside mode trials."
        rdoq_every_type:       [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Chroma rate-distortion multiplier percentage for 4:2:0 (100 neutral, attenuated for 4:2:2 and 4:4:4)." [25, 200]
        chroma_lambda_pct:     [   70,    70,    70,    70,    70,    70,    70,    70,    80,   100,   100],
        "Rate-distortion multiplier percentage (100 neutral)." [25, 200]
        lambda_pct:            [   65,    65,    65,    65,    65,    65,    65,    70,    70,    70,    70],
        "Allow luma blocks to hide the parity of the first nonzero coefficient."
        parity_hiding:         [false, false, false, false, false, false, false, false, false, false, false],
        "Use trellis-coded quantization. This mode excludes parity hiding."
        tcq:                   frames([
                               [ true; 11],
                               [ true; 11],
                               [ true; 11],
                               [ true; 11]]),
        "Run the quantization trellis in each leaf's final trial during partition search."
        tcq_search_trellis:    [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
        "Run the quantization trellis during luma transform search and before the chroma search."
        tcq_type_trellis:      [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
        "Depth of the luma transform-type search. Zero uses DCT_DCT for each intra luma block."
        tx_type_depth:         frames([
                               [    8,     8,     8,     8,     8,     8,     8,     3,     3,     2,     2],
                               [    8,     8,     8,     8,     8,     8,     8,     3,     3,     2,     2],
                               [    8,     8,     8,     8,     8,     8,     8,     3,     3,     2,     2],
                               [    8,     8,     8,     8,     8,     8,     8,     3,     3,     2,     2]]),
        "Number of ranked luma transform types to test exactly. Zero tests all offered types. One codes the cheapest type without a test."
        tx_type_model_keep:    frames([
                               [    0,     0,     0,     0,     0,     0,     0,     0,     0,     1,     1],
                               [    0,     0,     0,     0,     0,     0,     2,     0,     0,     1,     1],
                               [    0,     0,     0,     0,     2,     2,     2,     0,     0,     1,     1],
                               [    0,     0,     0,     0,     2,     2,     2,     0,     0,     1,     1]]),
        "Skip remaining luma transform types when DCT_DCT yields eob == 0 (1) or eob <= 1 (2), or test only the identity then (3). Zero disables early exit." [0, 3]
        tx_eob_skip:           [    0,     0,     0,     0,     0,     0,     0,     2,     2,     2,     2],
        "Code enable_chroma_dctonly: every chroma block uses DCT_DCT."
        chroma_dct_only:       [false, false, false, false, false, false, false, false, false, false, false],
        "Code reduced_tx_part_set: blocks with one split axis use only two-way transform partitions."
        reduced_tx_part_set:   [false, false, false, false, false, false, false, false, false, false, false],
        "Frame reduced_tx_set, 0 to 3. Four derives it from tx_type_depth." [0, 4]
        reduced_tx_set:        [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Search luma transform partitions. If disabled, each block uses its largest transform."
        tx_partition_search:   frames([
                               [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false]]),
        "Residual threshold for testing inter transform splits. Zero disables this test."
        inter_tx_split:        [   24,    24,    24,    24,    24,    24,    24,    24,     0,     0,     0],
        "Number of secondary transforms to test for each intra luma transform type. Zero disables them." [0, 12]
        intra_ist_trials:      [   12,     4,     4,     4,     4,     4,     4,     3,     3,     1,     0],
        "Limit for intra_ist_trials in a mode trial." [0, 12]
        intra_ist_mode_trials: [   12,     2,     2,     2,     2,     1,     1,     1,     1,     1,     0],
        "Test cross-chroma transform rotation in the final leaf trial."
        cctx:                  [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true, false],
        "Number of cross-chroma transform candidates to test." [1, 6]
        cctx_candidates:       [    4,     4,     4,     4,     3,     3,     3,     2,     2,     1,     1],
        "Number of secondary transforms to test for each inter luma block with DCT_DCT. Zero disables them." [0, 3]
        inter_ist_trials:      [    3,     2,     2,     2,     2,     2,     2,     2,     2,     0,     0],
        "Allow data-driven transforms on inter blocks."
        inter_ddt:             [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Quantizer matrix curve tuning: 0 auto (follows xpsnr_aq), 1 perceptual/XPSNR, 2 PSNR." [0, 2]
        qm_tuning:             [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Perceptual frequency-weighting percentage for RDOQ and TCQ when not PSNR-tuned." [0, 100]
        qm_rdo_alpha:          [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
    }
    Inter {
        "Full-pel motion search radius in luma samples. Values of 128 or more have the same effect."
        motion_range:          frames([[  256,   128,   128,    64,    64,    64,    64,    24,     8,     8,     8]; 4]),
        "Lookahead motion search radius in quarter-resolution samples. Distant references double the radius."
        hme_range:             [   16,    16,    16,     4,     4,     4,     4,     4,     1,     1,     1],
        "Lookahead refinement radius in full-resolution luma samples."
        me_range:              [   16,    16,    16,     8,     8,     8,     8,     6,     1,     1,     1],
        "Open-loop SAD threshold for reducing the full-pel search near a lookahead vector. Zero disables the extra seeds."
        me_seeds:              [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Skip compound search, and TIP in the single pass, below this mean open-loop SAD per sample, in sixteenths. Zero disables this check."
        compound_skip_sad:     [    0,    16,    16,    24,    24,    24,    24,    24,    24,    24,    24],
        "Prune inter references whose SAD exceeds the best by more than this margin, in sixteenths. Zero disables this check, but the staged search then uses 6."
        hme_ref_prune:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     2,     2],
        "Extra reference candidates within this cost margin, in sixteenths, receive a NEWMV trial. Use 255 to search all references."
        newmv_ref_margin:      frames([
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0],
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0],
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0],
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0]]),
        "Motion precision to test. Use 0 for full, 1 for half, 2 for quarter, or 3 for eighth samples." [0, 3]
        subpel_depth:          [    3,     3,     3,     3,     3,     3,     3,     2,     2,     2,     2],
        "Fast motion search level per frame kind (0 full, 1 lazy pyramid/5-pt subpel, 2 3-step diamond/4-pt halfpel, 3 1-step cross/2-pt halfpel)." [0, 3]
        fast_me:               frames([
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     2],
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     2],
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     1],
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     1]]),
        "Largest qindex, on the 8-bit scale, that allows eighth-pel vectors. Requires subpel_depth of 3. Zero disables eighth-pel vectors."
        eighth_pel_max_qindex: [  255,   128,   128,   128,   128,   128,   128,     0,     0,     0,     0],
        "Number of compound candidates to test with full rate-distortion trials. Zero also disables skip-mode blocks."
        compound_candidates:   [    6,     6,     6,     4,     4,     4,     4,     2,     2,     2,     2],
        "Number of closest references to use in compound pairs." [1, 7]
        compound_refs:         [    3,     3,     3,     3,     3,     3,     3,     3,     3,     3,     3],
        "Number of joint motion-vector difference scales to test." [1, 5]
        jmvd_scales:           [    5,     5,     5,     3,     3,     2,     1,     1,     1,     1,     1],
        "Test more compound modes that use the same reference twice."
        same_ref_modes:        [ true,  true,  true,  true,  true, false, false, false, false, false, false],
        "Test adaptive motion-vector differences for compound motion. Requires the first mvd_tools flag."
        compound_amvd:         [ true,  true,  true, false, false, false, false, false, false, false, false],
        "Test adaptive motion-vector differences for TIP NEWMV. Requires the first mvd_tools flag and tip_newmv."
        tip_amvd:              [ true, false, false, false, false, false, false, false, false, false, false],
        "Test warp with smooth inter-intra masks, wedge masks at level 2, and wedge mode re-search at level 3. Requires warp." [0, 3]
        warp_interintra:       [    3,     2,     2,     1,     0,     0,     0,     0,     0,     0,     0],
        "Test local warp for compound NEW_NEWMV. Requires warp."
        compound_local_warp:   [ true,  true,  true, false, false, false, false, false, false, false, false],
        "Allow inter searches on large leaves."
        large_inter:           [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Predict motion vectors from projected reference motion fields."
        mv_prediction:         [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Number of motion-vector stack entries to test, minus one." [1, 5]
        drl_bits:              [    5,     3,     3,     3,     3,     3,     3,     2,     1,     1,     1],
        "Allow dynamic reference list reordering without its usual constraint. Requires mv_prediction."
        drl_reorder_always:    [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
        "Allow motion trajectory projection. Requires mv_prediction."
        mv_traj:               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
        "Flags for adaptive motion-vector differences, derived motion-vector sign, and flexible motion-vector precision, in that order."
        mvd_tools:             [[true; 3], [true; 3], [true; 3], [true; 3], [false, true, true], [false, true, true], [false; 3],
                               [false; 3], [false; 3], [false; 3], [false; 3]],
        "Interpolation filter search depth. Zero uses the EIGHTTAP filter." [0, 2]
        interp_filter_search:  [    2,     2,     2,     2,     1,     1,     1,     1,     1,     1,     1],
        "Carry symbol probabilities from a reference frame into an inter frame."
        cdf_carry:             [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Average symbol probabilities across tiles. Requires cdf_carry."
        cdf_avg_across_tiles:  [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Keep the primary reference and start from default symbol probabilities. Requires cdf_carry."
        primary_default_cdfs:  [false, false, false, false, false, false, false, false, false, false, false],
        "Keep symbol probabilities fixed during each frame."
        disable_cdf_update:    [false, false, false, false, false, false, false, false, false, false, false],
        "Save symbol probabilities from the first tile at 0 or the middle tile at 1." [0, 1]
        cdf_update_tile:       [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Omit the primary reference index when the decoder can derive the same reference."
        primary_ref_choose:    [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Number of bits for long-term key-frame identifiers. Requires open_loop_key to be zero." [0, 7]
        long_term_id_bits:     [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Show a hidden reference frame without a show-existing frame."
        implicit_output:       [false, false, false, false, false, false, false, false, false, false, false],
        "Show the previous frame again when the input matches it on all planes."
        sef_repeat:            [false, false, false, false, false, false, false, false, false, false, false],
        "Number of reference slots. Zero selects the default. The mini-GOP sizes constrain this value." [0, 16]
        num_ref_frames:        [   16,    16,    16,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select frames to code as intra-only frames."
        intra_only:            [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Code every nth periodic key frame as open-loop. Zero disables open-loop key frames. Requires long_term_id_bits to be zero."
        open_loop_key:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Code the layer-0 frame of every nth mini-GOP as a switch frame. Zero disables switch frames." [0, 255]
        switch_frames:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select the switch frame type: 0 codes OBU_SWITCH, 1 codes OBU_RAS_FRAME, 2 codes OBU_SWITCH with restricted_prediction_switch. Requires switch_frames above zero; 1 requires long_term_id_bits above zero and a keyint of at most 65536. Random access at a RAS frame needs the key frame from external means; the encoder does not write that copy." [0, 2]
        switch_type:           [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Highest temporal layer: mini-GOP depths above it share it. Zero codes one layer. Keyint may reach 65535; open_loop_key requires implicit_output." [0, 3]
        max_tlayer_id:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Code local LCR (1) or local LCR and local OPS (2) OBUs before each sequence header. Single-picture streams require zero." [0, 2]
        layer_records:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select the explicit frame reference signaling mode." [0, 8]
        explicit_refs:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select which tile information the sequence header signals." [0, 3]
        seq_tile_info:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Allow shorter signaling of refreshed reference slots."
        short_refresh:         [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Quantization matrix mode: 0 off, 1..=3 built-in level bands, 4 user-defined matrices in OBU_QUANTIZATION_MATRIX. Lossless mode requires zero." [0, 4]
        quant_matrices:        [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Temporal interpolated prediction level. Zero disables TIP." [0, 2]
        tip:                   [    2,     2,     2,     1,     1,     1,     1,     1,     1,     1,     0],
        "Threshold for outputting a TIP prediction, as a percentage. Zero disables TIP output." [0, 200]
        tip_output:            [  100,   100,   100,   100,   100,   100,   100,   100,   100,   100,     0],
        "Extra search for TIP output parameters." [0, 2]
        tip_output_search:     [    2,     2,     1,     1,     1,     1,     0,     0,     0,     0,     0],
        "Allow explicit TIP quantizers. Requires tip_output and df_sub_pu."
        tip_explicit_qp:       [false, false, false, false, false, false, false, false, false, false, false],
        "Allow TIP to fill gaps in projected motion. Requires tip."
        tip_hole_fill:         [false, false, false, false, false, false, false, false, false, false, false],
        "Choose TIP hole fill per frame by luma SSE (ref) or RD cost (output). Requires tip."
        tip_hole_fill_choose:  [ true,  true, false, false, false, false, false, false, false, false, false],
        "Enable optical flow refinement of compound predictions."
        opfl:                  [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true, false],
        "Refine all eligible compound predictions. Requires opfl."
        opfl_refine_all:       [false, false, false, false, false, false, false, false, false, false, false],
        "Choose per-frame optical flow refinement type (none, switchable, or all)."
        opfl_refine_choose:    [false, false, false, false, false, false, false, false, false, false, false],
        "Score use_optflow in the compound shortlist and compare compound types against it on REFINE_SWITCHABLE frames. Requires opfl or opfl_refine_choose."
        optflow_typed_rank:    [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Allow decoder-side motion vector refinement."
        refinemv:              [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
        "Refine TIP motion vectors. Requires opfl or refinemv."
        tip_refinemv:          [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
        "Warped motion search level. Zero disables warp. Level 1 requires global_motion." [0, 4]
        warp:                  [    4,     3,     3,     2,     2,     2,     2,     1,     0,     0,     0],
        "Global motion search level. Zero disables global motion search." [0, 2]
        global_motion:         [    2,     1,     1,     1,     1,     1,     1,     1,     0,     0,     0],
        "Predict global motion parameters from reference frames. Requires global_motion."
        global_motion_predict: [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
        "Number of compound prediction types to search beyond the basic type." [0, super::MAX_COMPOUND_TYPES as i32]
        compound_types:        [    2,     2,     2,     2,     2,     2,     2,     2,     2,     0,     0],
        "Allow implicit masks in compound prediction."
        implicit_mask:         [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Test a blend of inter and intra predictions."
        interintra:            [ true,  true,  true,  true,  true,  true, false, false, false, false, false],
        "Test wedge masks as well as smooth inter-intra masks. Requires interintra." [0, 1]
        interintra_search:     [    1,     1,     1,     1,     1,     0,     0,     0,     0,     0,     0],
        "Allow block adaptive weighted prediction."
        bawp:                  [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Search extra block adaptive weights. Requires bawp." [0, 2]
        bawp_search:           [    2,     2,     1,     1,     1,     0,     0,     0,     0,     0,     0],
        "Test NEWMV for temporal interpolated prediction."
        tip_newmv:             [ true,  true,  true, false, false, false, false, false, false, false, false],
    }
    Filters {
        "Search depth for deblocking and CDEF parameters." [0, 3]
        loop_filter_search:    [    2,     2,     2,     1,     1,     1,     1,     0,     0,     0,     0],
        "Fast in-loop filter search level per frame kind (0 full, 1 without rare choices, 2 fast diet, 3 default deblocking and one CDEF strength, 4 the same without CDEF)." [0, 4]
        fast_filter_search:    frames([
                               [    0,     0,     0,     0,     1,     1,     1,     1,     1,     1,     2],
                               [    0,     0,     0,     0,     1,     1,     1,     1,     2,     2,     3],
                               [    0,     0,     0,     0,     1,     1,     1,     2,     2,     2,     3],
                               [    0,     0,     0,     0,     1,     1,     1,     2,     3,     3,     4]]),
        "Number of cross-component sample offset candidates to test." [0, 112]
        ccso_candidates:       [  112,    16,    12,     8,     8,     6,     4,     4,     2,     1,     0],
        "Maximum log2 band count for CCSO band-only offsets." [3, 6]
        ccso_bo_band_log2:     [    6,     6,     5,     5,     4,     4,     3,     3,     3,     3,     3],
        "Test all four CCSO scale indices in band-only mode without extra ladder candidates."
        ccso_bo_all_scales:    [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
        "Control which earlier CCSO parameters to test again." [0, 2]
        ccso_reuse:            [    2,     2,     2,     2,     1,     1,     1,     0,     0,     0,     0],
        "Code ccso_unit_matches_sb_size: CCSO units use the superblock size. Requires ccso_candidates."
        ccso_unit_sb:          [false, false, false, false, false, false, false, false, false, false, false],
        "Code gdf_unit_matches_sb_size: GDF units use the superblock size. Requires gdf_candidates and max_block_log2 of at most 6."
        gdf_unit_sb:           [false, false, false, false, false, false, false, false, false, false, false],
        "Search depth for the nonseparable luma Wiener filter."
        wiener_ns:             [    2,     2,     2,     2,     2,     2,     2,     2,     2,     1,     0],
        "Number of luma loop restoration unit sizes to test." [1, 4]
        lr_unit_sizes:         [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Number of chroma loop restoration unit sizes to test." [1, 4]
        lr_chroma_unit_sizes:  [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Search depth for the nonseparable chroma Wiener filter."
        wiener_ns_chroma:      [    2,     2,     2,     2,     2,     2,     2,     2,     2,     1,     0],
        "Code lr_tools_disable for luma PC-Wiener, luma Wiener-NS and chroma Wiener-NS, such as 1,0,0."
        lr_tools_disable:      [[false; 3]; 11],
        "Maximum number of classes to test in a luma Wiener filter bank." [1, u8::MAX as i32]
        wiener_ns_classes:     [   16,    16,    16,    16,    16,    16,    16,     4,     4,     1,     1],
        "Test Wiener-NS filter banks of every active reference frame, not only the primary reference."
        wiener_ns_all_refs:    [ true,  true,  true,  true, false, false, false, false, false, false, false],
        "Number of guided detail filter candidates to test." [0, 16]
        gdf_candidates:        [   16,    16,    16,    16,    16,    16,    16,    16,     4,     2,     0],
        "Maximum number of CDEF strength sets to signal in a frame. Zero disables CDEF." [0, 8]
        cdef_strengths:        [    8,     8,     8,     8,     8,     8,     8,     8,     8,     4,     4],
        "Number of CDEF primary and secondary strength pairs to test. Zero uses loop_filter_search." [0, 64]
        cdef_pairs:            [   64,    64,    20,    20,    20,    20,    20,     0,     0,     0,     0],
        "Search all allowed CDEF damping values."
        cdef_damping_search:   [false, false, false, false, false, false, false, false, false, false, false],
        "Move each CDEF strength set to the best strengths of the units that use it."
        cdef_refine:           [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Code CdefOnSkipTxfm: 0 adaptive (cdef_on_skip chooses), 1 always on, 2 disabled." [0, 2]
        cdef_on_skip_mode:     [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test applying CDEF to skipped transform blocks."
        cdef_on_skip:          [false, false, false, false, false, false, false, false, false, false, false],
        "Search separate vertical and horizontal luma deblocking offsets. Requires loop_filter_search."
        deblock_luma_split:    [ true,  true,  true,  true, false, false, false, false, false, false, false],
        "Price deblocking header bits with lambda instead of minimizing raw SSE alone."
        deblock_rd:            [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
        "Number of bits available for deblocking offsets." [3, 5]
        deblock_offset_bits:   [    5,     5,     5,     3,     3,     3,     3,     3,     3,     3,     3],
        "Deblock edges inside prediction units."
        df_sub_pu:             [ true,  true,  true,  true,  true, false, false, false, false, false, false],
    }
    ScreenContent {
        "Test forward skip coding on the best intra luma mode."
        fsc:                   [ true, false, false, false, false, false, false, false, false, false, false],
        "Test an identity transform on the best intra luma mode when fsc is disabled."
        idtx_intra:            [false, false, false, false, false, false, false, false, false, false, false],
        "Test palette prediction on intra leaves."
        palette:               [false, false, false, false, false, false, false, false, false, false, false],
        "Test all palette sizes 2..=8 up to 128 distinct values and neighbor PaletteCache-snapped candidates in RD."
        palette_rdo:           [false, false, false, false, false, false, false, false, false, false, false],
        "Test intra block copy."
        intrabc:               [ true, false, false, false, false, false, false, false, false, false, false],
        "Allow local intra block copy in key frames. Requires intrabc."
        intrabc_local:         [ true, false, false, false, false, false, false, false, false, false, false],
        "Allow intra block copy in inter frames. Requires intrabc_local."
        intrabc_inter:         [false, false, false, false, false, false, false, false, false, false, false],
        "Number of bits minus one for the intra block copy reference index." [0, 2]
        intrabc_drl:           [    2,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Allow intra block copy on small or chroma-offset blocks. Requires intrabc."
        intrabc_small:         [ true, false, false, false, false, false, false, false, false, false, false],
        "Refine the best intra block copy to subpixel precision. Requires intrabc."
        intrabc_subpel:        [ true, false, false, false, false, false, false, false, false, false, false],
        "Test morph prediction for intra block copy. Requires intrabc and bawp."
        intrabc_morph:         [ true, false, false, false, false, false, false, false, false, false, false],
        "Restrict inter motion vectors to whole samples."
        integer_mv:            [false, false, false, false, false, false, false, false, false, false, false],
    }
    Lossless {
        "Test differential pulse-code modulation on lossless intra leaves."
        lossless_dpcm:         [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Test DCT_DCT or IDTX on each 4x4 luma unit of lossless inter leaves (1), and also one IDTX per 32x32 (2)." [0, 2]
        lossless_inter_tx:     [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test FSC on lossless intra leaves with plain IDTX coefficients (1), or with the FSC coefficient path (2)." [0, 2]
        lossless_fsc:          [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test palette prediction on lossless intra leaves."
        lossless_palette:      [false, false, false, false, false, false, false, false, false, false, false],
        "Test intra block copy on lossless key and intra-only frames."
        lossless_intrabc:      [false, false, false, false, false, false, false, false, false, false, false],
    }
    Gop {
        "Number of frames per mini-GOP. One shows every frame directly. With tpl_pyramid, a value above 2 usually gives an adaptive size, up to 32." [1, 32]
        mini_gop_size:         [   16,    16,    16,     8,     8,     8,     8,     8,     8,     8,     8],
        "Number of frames per mini-GOP in bitrate modes. The mini_gop_size field limits this value. With tpl_pyramid, 3 to 16 usually give an adaptive size, up to 16." [1, 32]
        bitrate_mini_gop_size: [    8,     8,     8,     8,     8,     8,     8,     8,     8,     8,     8],
        "Number of frames to analyze before encoding. Use at least mini_gop_size." [1, u8::MAX as i32]
        lookahead_frames:      [   16,    16,    16,     8,     8,     8,     8,     8,     8,     8,     8],
        "Pyramid layers below the base that later frames may reference. Use 255 for every layer."
        reference_layers:      [    4,     4,     3,     2,     2,     2,     2,     2,     2,     2,     2],
        "Block-level temporal model strength, in percent." [0, 200]
        tpl_delta_q:           [   80,    80,    80,    80,    80,    80,    80,    80,    80,    80,    60],
        "Adaptive mini-GOP sizing, and a temporal model that searches every reference of the decoded picture buffer."
        tpl_pyramid:           [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true, false],
        "Strength of adaptive quantization with the XPSNR weights of the source, in percent." [0, 200]
        xpsnr_aq:              [   50,    50,    50,    50,    50,    50,    50,    50,    50,    50,    50],
        "Strength of spatial variance adaptive quantization under PSNR tune, in percent." [0, 200]
        psnr_aq:               [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Enable segmentation (1: 4-seg ALT_Q; 2: ext seg, SKIP/GLOBALMV, temporal, per-seg QM). It needs xpsnr_aq or psnr_aq. Lossless requires 0." [0, 2]
        segmentation:          [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Number of neighboring frames per side for temporal filtering. Zero disables it." [0, 8]
        tf_frames:             frames([[8; 11], [2; 11], [0; 11], [0; 11]]),
        "Temporal filter strength, in percent. Zero disables it."
        tf_strength:           frames([[50; 11]; 4]),
        "Amount to reduce the key-frame qindex in CRF and bitrate modes."
        key_qindex_boost:      frames_sd([[0; 11]; 4], [
                               [4, 4, 4, 4, 4, 4, 4, 4, 0, 0, 0],
                               [0; 11], [0; 11], [0; 11]]),
        "Log2 step size for superblock quantizer offsets." [0, 3]
        delta_q_res:           [    1,     1,     1,     2,     2,     2,     2,     2,     2,     2,     2],
        "Luma DC quantizer offset, in qindex units. Lossless mode requires zero."
        y_dc_delta_q:          [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "U plane quantizer offset, in qindex units. Lossless mode requires zero."
        u_delta_q:             [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "V plane quantizer offset, in qindex units. Lossless mode requires zero."
        v_delta_q:             [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
    }
    ModeDecision {
        "Three candidate budgets for the first mode decision pass. Use slashes to separate frame kinds." [1, u8::MAX as i32]
        mds0_budgets:          frames_sd([
                               [[12, 8, 8], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[6, 4, 4], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[6, 4, 4], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[6, 4, 4], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]]], [
                               [[12, 8, 8], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[6, 4, 4], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [2, 1, 1], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[6, 4, 4], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [2, 1, 1], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[6, 4, 4], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [2, 1, 1], [1, 1, 1], [1, 1, 1], [1, 1, 1]]]),
        "Control how much work the encoder omits for inexpensive inter leaves."
        light_leaf:            frames([
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0]]),
        "Threshold for breaking out early on a zero-coefficient inter skip candidate. Zero disables this check." [0, 32]
        skip_early_breakout:   frames([
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8],
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8],
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8],
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8]]),
        "Fast mode decision level (0 full search, 1 fast cost selection, 2 single pass with trials of close inter leaves, 3 single pass)." [0, 3]
        fast_md:               frames([
                               [    0,     0,     1,     1,     1,     1,     1,     1,     1,     3,     3],
                               [    0,     1,     1,     1,     1,     1,     1,     1,     1,     3,     3],
                               [    0,     1,     1,     1,     1,     1,     1,     1,     2,     3,     3],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     3,     3]]),
    }
    Threading {
        "Allow parallel searches across rows and frames in a mini-GOP."
        wavefront:             [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Choose up to four tiles from the frame size when the tile layout is auto."
        auto_tiles:            [false, false, false, false, false, false, false, false,  true,  true,  true],
    }
}
