// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `OBU_SEQUENCE_HEADER` syntax check and `tile_params()` constraints (AV2 § 5.4).

use splot_core::annexb::ObuEnvelope;
use splot_core::error::Error;
use splot_core::tile::{MAX_TILE_COLS, MAX_TILE_ROWS, TileParams};

use super::{
    ParsedSequenceHeader, emit_tail_error, payload_parse_error_diagnostic, syntax_error_diagnostic,
};
use crate::diagnostic::ValidationReport;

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
        Err(error) => report.push(
            syntax_error_diagnostic(error)
                .unwrap_or_else(|| payload_parse_error_diagnostic(error, "5.4")),
        ),
    }
}

pub(crate) fn check_tile_params(
    params: &TileParams,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    if params.tile_cols > MAX_TILE_COLS {
        report.err(
            "tile-params/tile-cols-out-of-range",
            "6.17.7.2",
            obu.offset,
            format!(
                "TileCols {} must be less than or equal to MAX_TILE_COLS ({MAX_TILE_COLS})",
                params.tile_cols
            ),
        );
    }
    if params.tile_rows > MAX_TILE_ROWS {
        report.err(
            "tile-params/tile-rows-out-of-range",
            "6.17.7.2",
            obu.offset,
            format!(
                "TileRows {} must be less than or equal to MAX_TILE_ROWS ({MAX_TILE_ROWS})",
                params.tile_rows
            ),
        );
    }
    if !params.uniform_spacing {
        if !params.covers_cols {
            report.err(
                "tile-params/nonuniform-cols-do-not-cover-frame",
                "6.17.7.3",
                obu.offset,
                format!(
                    "non-uniform tile column widths must sum to sbCols ({})",
                    params.sb_cols
                ),
            );
        }
        if !params.covers_rows {
            report.err(
                "tile-params/nonuniform-rows-do-not-cover-frame",
                "6.17.7.3",
                obu.offset,
                format!(
                    "non-uniform tile row heights must sum to sbRows ({})",
                    params.sb_rows
                ),
            );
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
        let base = TileParams {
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
            (base, &[]),
            (
                TileParams {
                    tile_cols: MAX_TILE_COLS + 1,
                    tile_rows: MAX_TILE_ROWS + 1,
                    ..base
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
                    ..base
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
                    ..base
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
