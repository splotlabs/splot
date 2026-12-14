// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Narrow symbol resolver for generated AV2 § 9.2 conversion tables.

use anyhow::{Result, bail};

struct SymbolDomain {
    tables: &'static [&'static str],
    sequential: &'static [&'static str],
    extra: Option<(&'static str, i32)>,
}

const DOMAINS: &[SymbolDomain] = &[
    SymbolDomain {
        tables: &[
            "H_Partition_Midsize",
            "Partition_Subsize",
            "Size_To_Tx_Type_Group_Vert_And_Horz",
            "Size_To_Tx_Type_Group_Vert_Or_Horz",
        ],
        sequential: &[
            "BLOCK_4X4",
            "BLOCK_4X8",
            "BLOCK_8X4",
            "BLOCK_8X8",
            "BLOCK_8X16",
            "BLOCK_16X8",
            "BLOCK_16X16",
            "BLOCK_16X32",
            "BLOCK_32X16",
            "BLOCK_32X32",
            "BLOCK_32X64",
            "BLOCK_64X32",
            "BLOCK_64X64",
            "BLOCK_64X128",
            "BLOCK_128X64",
            "BLOCK_128X128",
            "BLOCK_128X256",
            "BLOCK_256X128",
            "BLOCK_256X256",
            "BLOCK_4X16",
            "BLOCK_16X4",
            "BLOCK_8X32",
            "BLOCK_32X8",
            "BLOCK_16X64",
            "BLOCK_64X16",
            "BLOCK_4X32",
            "BLOCK_32X4",
            "BLOCK_8X64",
            "BLOCK_64X8",
            "BLOCK_INVALID",
        ],
        extra: None,
    },
    SymbolDomain {
        tables: &[
            "Adjusted_Tx_Size",
            "Max_Tx_Size_Rect",
            "Tx_Size_Sqr",
            "Tx_Size_Sqr_Up",
        ],
        sequential: &[
            "TX_4X4", "TX_8X8", "TX_16X16", "TX_32X32", "TX_64X64", "TX_4X8", "TX_8X4", "TX_8X16",
            "TX_16X8", "TX_16X32", "TX_32X16", "TX_32X64", "TX_64X32", "TX_4X16", "TX_16X4",
            "TX_8X32", "TX_32X8", "TX_16X64", "TX_64X16", "TX_4X32", "TX_32X4", "TX_8X64",
            "TX_64X8", "TX_4X64", "TX_64X4",
        ],
        extra: Some(("TX_INVALID", 255)),
    },
    SymbolDomain {
        tables: &["Mode_To_Txfm"],
        sequential: &[
            "DCT_DCT",
            "ADST_DCT",
            "DCT_ADST",
            "ADST_ADST",
            "FLIPADST_DCT",
            "DCT_FLIPADST",
            "FLIPADST_FLIPADST",
            "ADST_FLIPADST",
            "FLIPADST_ADST",
            "IDTX",
            "V_DCT",
            "H_DCT",
            "V_ADST",
            "H_ADST",
            "V_FLIPADST",
            "H_FLIPADST",
        ],
        extra: None,
    },
];

/// Resolves supported symbolic table bodies into numeric bodies.
pub(super) fn resolve_body(table_name: &str, body: &str) -> Result<Option<String>> {
    let Some(domain) = DOMAINS.iter().find(|d| d.tables.contains(&table_name)) else {
        return Ok(None);
    };
    let (bytes, mut out, mut i) = (body.as_bytes(), String::with_capacity(body.len()), 0);
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let symbol = &body[start..i];
            let resolved = domain
                .sequential
                .iter()
                .position(|&s| s == symbol)
                .and_then(|pos| i32::try_from(pos).ok())
                .or_else(|| domain.extra.and_then(|(n, v)| (n == symbol).then_some(v)));
            let Some(value) = resolved else {
                bail!(
                    "gen-tables: unsupported symbol `{symbol}` in `{table_name}`; \
                     this table's symbolic enum domain is not modeled"
                );
            };
            out.push_str(&value.to_string());
        } else {
            out.push(char::from(b));
            i += 1;
        }
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_and_rejects_symbol_domains() -> Result<()> {
        for (table, input, expected) in [
            (
                "Partition_Subsize",
                "{ BLOCK_4X4, BLOCK_64X8, BLOCK_INVALID }",
                Some("{ 0, 28, 29 }"),
            ),
            (
                "Adjusted_Tx_Size",
                "{ TX_4X4, TX_64X64, TX_4X64, TX_64X4, TX_INVALID }",
                Some("{ 0, 4, 23, 24, 255 }"),
            ),
            (
                "Mode_To_Txfm",
                "{ DCT_DCT, ADST_DCT, DCT_ADST, ADST_ADST, IDTX, H_FLIPADST }",
                Some("{ 0, 1, 2, 3, 9, 15 }"),
            ),
            ("Max_Tx_Size_Rect", "{ TX_4X4, TX_64X64 }", Some("{ 0, 4 }")),
            (
                "Size_To_Tx_Type_Group_Vert_And_Horz",
                "{ BLOCK_4X4, BLOCK_INVALID }",
                Some("{ 0, 29 }"),
            ),
            (
                "Size_To_Tx_Type_Group_Vert_Or_Horz",
                "{ BLOCK_16X16, BLOCK_INVALID }",
                Some("{ 6, 29 }"),
            ),
            ("Unsupported_Table", "{ TX_4X4 }", None),
        ] {
            assert_eq!(resolve_body(table, input)?.as_deref(), expected, "{table}");
        }
        for (table, input) in [
            ("H_Partition_Midsize", "{ TX_4X4 }"),
            ("Tx_Size_Sqr", "{ BLOCK_4X4 }"),
            ("Mode_To_Txfm", "{ TX_4X4 }"),
        ] {
            assert!(resolve_body(table, input).is_err(), "{table}");
        }
        Ok(())
    }
}
