// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

pub(crate) use super::*;
pub(crate) use crate::context::ValidatorContext;
pub(crate) use crate::diagnostic::ValidationReport;
pub(crate) use crate::options::ValidationOptions;

macro_rules! obus {
    ($($part:expr),* $(,)?) => {{
        let mut out = Vec::new();
        $(out.extend_from_slice(AsRef::<[u8]>::as_ref(&($part)));)*
        out
    }};
}
macro_rules! bits_obu {
    ($hdr:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{
        let mut b = Bits::default();
        $(b.$m($($a),*);)+
        annex_b_obu($hdr, &b.into_bytes())
    }};
    (layer $ty:expr, $tl:expr, $ml:expr, $xl:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{
        let mut b = Bits::default();
        $(b.$m($($a),*);)+
        annex_b_obu_with_header(&layer_obu_header($ty, $tl, $ml, $xl), &b.into_bytes())
    }};
    (ext $ty:expr, $tl:expr, $ml:expr, $xl:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{
        let mut b = Bits::default();
        $(b.$m($($a),*);)+
        extensible_obu_tail(&mut b);
        annex_b_obu_with_header(&layer_obu_header($ty, $tl, $ml, $xl), &b.into_bytes())
    }};
}
macro_rules! chk_cases {
    ($($rule:expr => $([$($p:expr),+ $(,)?] => $want:expr),+ $(,)?);+ $(;)?) => {{
        $($({
            let d = obus![$($p),+];
            if $want { check_err(&d, $rule); } else { check_ok(&d, $rule); }
        })+)+
    }};
    (sec $($rule:expr, $sec:expr => $([$($p:expr),+ $(,)?] => $want:expr),+ $(,)?);+ $(;)?) => {{
        $($({
            let d = obus![$($p),+];
            if $want { check_sec(&d, $rule, $sec); } else { check_ok(&d, $rule); }
        })+)+
    }};
}
macro_rules! chk {
    (err $id:expr; $($p:expr),+ $(,)?) => { check_err(&obus![$($p),+], $id) };
    (ok $id:expr; $($p:expr),+ $(,)?) => { check_ok(&obus![$($p),+], $id) };
    (sec $id:expr, $s:expr; $($p:expr),+ $(,)?) => { check_sec(&obus![$($p),+], $id, $s) };
    (cnt $id:expr, $n:expr; $($p:expr),+ $(,)?) => { check_cnt(&obus![$($p),+], $id, $n) };
    (msg $id:expr, $m:expr; $($p:expr),+ $(,)?) => { check_msg(&obus![$($p),+], $id, $m) };
    (warn $id:expr; $($p:expr),+ $(,)?) => { assert_warn(&validate(&obus![$($p),+]), $id) };
    (nowarn $id:expr; $($p:expr),+ $(,)?) => { assert_no_warn(&validate(&obus![$($p),+]), $id) };
    (noerrs $ids:expr; $($p:expr),+ $(,)?) => { assert_no_errs(&validate(&obus![$($p),+]), $ids) };
    (opt $o:expr, ok $id:expr; $($p:expr),+ $(,)?) => { assert_no_err(&validate_opts(&obus![$($p),+], &$o), $id) };
    (opt $o:expr, noerrs $ids:expr; $($p:expr),+ $(,)?) => { assert_no_errs(&validate_opts(&obus![$($p),+], &$o), $ids) };
    (both $e:expr, $n:expr; $($p:expr),+ $(,)?) => {{ let r = validate(&obus![$($p),+]); assert_err(&r, $e); assert_no_err(&r, $n); }};
    (both_sec $e:expr, $s:expr, $n:expr; $($p:expr),+ $(,)?) => {{ let r = validate(&obus![$($p),+]); assert_err_sec(&r, $e, $s); assert_no_err(&r, $n); }};
}

mod annex_a_iop;
mod annex_a_levels;
mod annex_a_profiles;
mod celu;
mod content_interpretation_timing;
mod decoder_model;
mod distinct_mlayer;
mod external_hls;
mod fixtures;
mod frame_header_core;
mod frame_size_semantics;
mod frame_tile_qm;
mod frame_unit_metadata;
mod frame_unit_order;
mod hls_frame_header;
mod hls_syntax;
mod layer_dependency_core;
mod layer_dependency_deferred;
mod lcr_atlas;
mod lcr_msdo_cmvs;
mod lcr_ptl;
mod lcr_rep_info;
mod metadata_semantics;
mod metadata_syntax;
mod mfh_external_hls;
mod monotonic_output_order;
mod msdo_substream;
mod obu_header_and_syntax;
mod ops_brt;
mod public_api;
mod qm_film_grain;
mod rap_replay_foundation;
mod rap_replay_layers;
mod reference_state;
mod scan_type;
mod sequence_activation;
mod sequence_state;
mod tile_group;
mod timecode_basic;
mod timecode_targeting;
pub(crate) use annex_a_iop::*;
pub(crate) use annex_a_profiles::*;
pub(crate) use content_interpretation_timing::*;
pub(crate) use distinct_mlayer::*;
pub(crate) use fixtures::*;
pub(crate) use frame_header_core::*;
pub(crate) use frame_size_semantics::*;
pub(crate) use frame_tile_qm::*;
pub(crate) use frame_unit_order::*;
pub(crate) use hls_frame_header::*;
pub(crate) use hls_syntax::*;
pub(crate) use layer_dependency_core::*;
pub(crate) use lcr_atlas::*;
pub(crate) use lcr_msdo_cmvs::*;
pub(crate) use lcr_ptl::*;
pub(crate) use lcr_rep_info::*;
pub(crate) use metadata_semantics::*;
pub(crate) use metadata_syntax::*;
pub(crate) use mfh_external_hls::*;
pub(crate) use msdo_substream::*;
pub(crate) use qm_film_grain::*;
pub(crate) use reference_state::*;
pub(crate) use scan_type::*;
pub(crate) use sequence_activation::*;
pub(crate) use tile_group::*;
pub(crate) use timecode_basic::*;
