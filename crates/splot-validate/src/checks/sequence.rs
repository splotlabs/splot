// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `OBU_SEQUENCE_HEADER` syntax check and `tile_params()` constraints (AV2 § 5.4).

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::tile::{MAX_TILE_COLS, MAX_TILE_ROWS, TileParams};

use super::{ParsedSequenceHeader, emit_syntax_or_parse_error, emit_tail_error};
use crate::diagnostic::{ValidationReport, emit_err};

pub(super) fn check_sequence_header(
    obu: &ObuEnvelope<'_>,
    result: &Result<ParsedSequenceHeader, Error>,
    report: &mut ValidationReport,
) {
    match result {
        Ok(parsed) => {
            if let Some(params) = &parsed.tile_params {
                check_tile_params(params, obu, report);
            }
            if let Some(tail) = &parsed.tail {
                emit_tail_error(tail, report);
            }
        }
        Err(error) => emit_syntax_or_parse_error(error, "5.4", report),
    }
}

pub(crate) fn check_tile_params(
    params: &TileParams,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    let off = obu.offset;
    for (rule, name, val, max_name, max) in [
        (
            "tile-params/tile-cols-out-of-range",
            "TileCols",
            params.tile_cols,
            "MAX_TILE_COLS",
            MAX_TILE_COLS,
        ),
        (
            "tile-params/tile-rows-out-of-range",
            "TileRows",
            params.tile_rows,
            "MAX_TILE_ROWS",
            MAX_TILE_ROWS,
        ),
    ] {
        if val > max {
            emit_err!(report, off, rule, "6.17.7.2"; "{name} {val} must be less than or equal to {max_name} ({max})");
        }
    }
    if !params.uniform_spacing {
        if !params.covers_cols {
            emit_err!(report, off, "tile-params/nonuniform-cols-do-not-cover-frame", "6.17.7.3"; "non-uniform tile column widths must sum to sbCols ({})", params.sb_cols);
        }
        if !params.covers_rows {
            emit_err!(report, off, "tile-params/nonuniform-rows-do-not-cover-frame", "6.17.7.3"; "non-uniform tile row heights must sum to sbRows ({})", params.sb_rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::obu::ObuHeader;
    use splot_core::span::ByteOffset;
    use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, TemporalLayerId};
    #[test]
    fn check_tile_params_cases() {
        let obu = ObuEnvelope {
            offset: ByteOffset::new(0),
            size: 1,
            header: ObuHeader {
                has_header_extension: false,
                obu_type: ObuType::SequenceHeader,
                temporal_layer_id: TemporalLayerId::from_bits(0),
                embedded_layer_id: EmbeddedLayerId::from_bits(0),
                extended_layer_id: ExtendedLayerId::from_bits(0),
                header_size_bytes: 1,
            },
            payload: &[],
        };
        let b = TileParams {
            tile_cols: 1,
            tile_rows: 1,
            tile_cols_log2: 0,
            tile_rows_log2: 0,
            sb_cols: 1,
            sb_rows: 1,
            uniform_spacing: true,
            covers_cols: true,
            covers_rows: true,
        };
        let cases: &[(TileParams, &[&str])] = &[
            (b, &[]),
            (
                TileParams {
                    tile_cols: MAX_TILE_COLS + 1,
                    tile_rows: MAX_TILE_ROWS + 1,
                    ..b
                },
                &[
                    "tile-params/tile-cols-out-of-range",
                    "tile-params/tile-rows-out-of-range",
                ],
            ),
            (
                TileParams {
                    uniform_spacing: false,
                    covers_cols: false,
                    covers_rows: false,
                    ..b
                },
                &[
                    "tile-params/nonuniform-cols-do-not-cover-frame",
                    "tile-params/nonuniform-rows-do-not-cover-frame",
                ],
            ),
            (
                TileParams {
                    uniform_spacing: true,
                    covers_cols: false,
                    covers_rows: false,
                    ..b
                },
                &[],
            ),
        ];
        for (params, expected) in cases {
            let mut report = ValidationReport::new();
            check_tile_params(params, &obu, &mut report);
            let got: Vec<&str> = report
                .diagnostics
                .iter()
                .map(|d| d.rule_id.as_str())
                .collect();
            assert_eq!(got.as_slice(), *expected);
        }
    }
}
