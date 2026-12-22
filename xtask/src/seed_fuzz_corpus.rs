// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Prepare fuzz inputs from committed fixtures and conformance vectors.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::fuzz_targets;
use crate::util::{collect_files, ensure_dir, read_bytes, write_bytes};

const RUNTIME_TARGETS: [&str; 3] = [
    "decode_runtime_hash_bytes",
    "decode_runtime_raw_bytes",
    "decode_runtime_y4m_bytes",
];
const STATIC_SEEDS: &[(&str, &str, &[u8])] = &[
    (
        "symbol_decoder_bytes",
        "finish-valid-two-byte-payload",
        &[0x02, 0x02, 0x80, 0x00, 0x01, 0x05],
    ),
    (
        "tile_payload_decode_bytes",
        "frontier-good-payload",
        &[0x06, 0x02, 0x7F, 0x00],
    ),
    (
        "recon_frame_hash_bytes",
        "mono-8bit-visible",
        &[
            0x00, 0x02, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04,
        ],
    ),
    (
        "recon_frame_plane_types_bytes",
        "mono-8bit-runtime-types",
        &[
            0x01, 0x00, 0x00, 0x03, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04,
        ],
    ),
    (
        "recon_reference_frame_store_bytes",
        "basic-state-machine",
        &[
            0x00, 0x01, 0x00, 0x02, 0x03, 0x04, 0x05, 0x06, 0x03, 0x00, 0x07, 0x05, 0x00, 0x03,
            0x00, 0x07,
        ],
    ),
];

pub(crate) fn run_seed_fuzz_corpus(root: &Path) -> Result<()> {
    let targets = fuzz_targets(root)?;
    let (fx, conf) = seed_corpus(root, &targets)?;
    println!(
        "seed-fuzz-corpus: ok ({} target(s), {fx} fixture(s), {conf} conformance vector(s))",
        targets.len()
    );
    Ok(())
}

fn seed_corpus(root: &Path, targets: &[String]) -> Result<(usize, usize)> {
    let dir = root.join("tests/fixtures");
    let fixtures = load_seeds(&dir, &dir, "av2", false)?;
    let conformance = load_seeds(root, &root.join("tests/conformance/vectors"), "ivf", true)?;
    for target in targets {
        ensure_dir(&root.join("fuzz/corpus").join(target))?;
        for (name, bytes) in &fixtures {
            write_seed(root, target, name, bytes)?;
        }
    }
    for &(target, name, bytes) in STATIC_SEEDS {
        write_seed(root, target, name, bytes)?;
    }
    for target in RUNTIME_TARGETS {
        write_seed(root, target, "minimal-fixture-unmutated", &[0x80, 0x00])?;
    }
    for (name, bytes) in &fixtures {
        seed_prefixed(root, name, bytes, "", &format!("fixture-{name}"))?;
        write_seed(root, "parse_ivf", &format!("ivf-{name}"), &ivf_wrap(bytes))?;
    }
    for (name, bytes) in &conformance {
        let cname = format!("conf-{name}");
        write_seed(root, "parse_ivf", &cname, bytes)?;
        seed_prefixed(root, name, bytes, "conf-", &cname)?;
        if let Some(obu) = ivf_dewrap(bytes) {
            let tag = format!("{cname}.obu");
            write_seed(root, "parse_obu", &tag, &obu)?;
            write_seed(root, "parse_bitstream", &tag, &obu)?;
        }
    }
    Ok((fixtures.len(), conformance.len()))
}

fn seed_prefixed(root: &Path, name: &str, bytes: &[u8], tag: &str, plan_name: &str) -> Result<()> {
    for (mode, pfx) in [("strict", &[0x01u8][..]), ("hls", &[0x03, 0xFF])] {
        write_seed(
            root,
            "validate_bytes",
            &format!("{tag}{mode}-{name}"),
            &[pfx, bytes].concat(),
        )?;
    }
    write_seed(
        root,
        "decode_plan_bytes",
        plan_name,
        &[&[0xFFu8][..], bytes].concat(),
    )?;
    let (raw, rname) = (&[runtime_flags(bytes)][..], format!("{tag}raw-{name}"));
    for target in RUNTIME_TARGETS {
        write_seed(root, target, &rname, &[raw, bytes].concat())?;
    }
    Ok(())
}

/// The first byte of a runtime seed: limits for one frame, or for four frames in the frame pipeline.
/// An IVF file gets four unless it counts one frame, up to 128x128 samples so that an execution stays short.
fn runtime_flags(bytes: &[u8]) -> u8 {
    let field = |at: usize| match bytes.get(at..at + 2) {
        Some(field) if bytes.starts_with(b"DKIF") => u32::from(field[0]) | u32::from(field[1]) << 8,
        _ => 1,
    };
    let several = field(24) != 1 && field(12) * field(14) <= 128 * 128;
    if several { 0x2F } else { 0x00 }
}

fn ivf_wrap(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"DKIF\x00\x00\x20\x00AV02\x40\x00\x40\x00");
    for v in [30u32, 1, 1, 0, data.len() as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn ivf_dewrap(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 32 {
        return None;
    }
    let (mut off, mut obu) = (u16::from_le_bytes([data[6], data[7]]) as usize, Vec::new());
    while off + 12 <= data.len() {
        let size =
            u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        off += 12;
        obu.extend_from_slice(&data[off..off.saturating_add(size).min(data.len())]);
        off = off.saturating_add(size);
    }
    Some(obu)
}

fn load_seeds(
    root: &Path,
    dir: &Path,
    ext: &str,
    recursive: bool,
) -> Result<Vec<(String, Vec<u8>)>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = if recursive {
        collect_files(dir, &[ext])?
    } else {
        std::fs::read_dir(dir)
            .with_context(|| format!("read {}", dir.display()))?
            .map(|e| Ok(e?.path()))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some(ext))
            .collect()
    };
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let name = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("-");
            Ok((name, read_bytes(&p)?))
        })
        .collect()
}

fn write_seed(root: &Path, target: &str, name: &str, bytes: &[u8]) -> Result<()> {
    let dir = root.join("fuzz/corpus").join(target);
    ensure_dir(&dir)?;
    write_bytes(&dir.join(name), bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TestDir;

    fn make_ivf(frames: &[&[u8]]) -> Vec<u8> {
        let mut ivf = b"DKIF\x00\x00\x20\x00AV02".to_vec();
        ivf.extend_from_slice(&[0u8; 12]);
        ivf.extend_from_slice(&(frames.len() as u64).to_le_bytes());
        for p in frames {
            ivf.extend_from_slice(&(p.len() as u32).to_le_bytes());
            ivf.extend_from_slice(&0u64.to_le_bytes());
            ivf.extend_from_slice(p);
        }
        ivf
    }

    #[test]
    fn ivf_wrap_dewrap_and_seed_corpus() {
        let data = [0xDE, 0xAD, 0xBE, 0xEF];
        let w = ivf_wrap(&data);
        assert!(w.len() == 48 && &w[0..4] == b"DKIF" && &w[8..12] == b"AV02" && w[44..] == data);
        assert_eq!(
            (
                u16::from_le_bytes([w[6], w[7]]),
                u16::from_le_bytes([w[12], w[13]]),
                u32::from_le_bytes([w[32], w[33], w[34], w[35]])
            ),
            (32, 64, 4)
        );
        assert_eq!(ivf_dewrap(&w).as_deref(), Some(&data[..]));
        assert_eq!(
            ivf_dewrap(&make_ivf(&[&[0xA1, 0xA2], &[0xB1, 0xB2, 0xB3]])),
            Some(vec![0xA1, 0xA2, 0xB1, 0xB2, 0xB3])
        );
        assert_eq!(ivf_dewrap(&[0u8; 31]), None);
        let dir = TestDir::new("xtask-seed-fuzz-corpus", &[]);
        let (fx, ivf) = ([0x10u8, 0x20, 0x30], make_ivf(&[&[0x77, 0x88, 0x99]]));
        let two = make_ivf(&[&[0x77], &[0x88]]);
        let large = [&two[..12], &[0, 1, 0, 1], &two[16..]].concat();
        let flags = [&fx[..], &ivf, &two, &large].map(runtime_flags);
        assert_eq!(flags, [0x00, 0x00, 0x2F, 0x00]);
        dir.write("tests/fixtures/sample.av2", fx);
        dir.write("tests/conformance/vectors/valid/v.ivf", &ivf);
        assert_eq!(
            seed_corpus(&dir, &["parse_ivf".into(), "validate_bytes".into()]).unwrap(),
            (1, 1)
        );
        let c = "tests-conformance-vectors-valid-v.ivf";
        let chk = |rel: &str, exp: &[u8]| {
            assert_eq!(
                std::fs::read(dir.join("fuzz/corpus").join(rel)).unwrap(),
                exp,
                "{rel}"
            );
        };
        chk("parse_ivf/sample.av2", &fx);
        chk("validate_bytes/sample.av2", &fx);
        chk(
            "validate_bytes/strict-sample.av2",
            &[0x01, 0x10, 0x20, 0x30],
        );
        chk(
            "validate_bytes/hls-sample.av2",
            &[0x03, 0xFF, 0x10, 0x20, 0x30],
        );
        chk(
            "decode_plan_bytes/fixture-sample.av2",
            &[0xFF, 0x10, 0x20, 0x30],
        );
        chk(
            "decode_runtime_hash_bytes/raw-sample.av2",
            &[0x00, 0x10, 0x20, 0x30],
        );
        chk("parse_ivf/ivf-sample.av2", &ivf_wrap(&fx));
        chk(
            "symbol_decoder_bytes/finish-valid-two-byte-payload",
            &[0x02, 0x02, 0x80, 0x00, 0x01, 0x05],
        );
        chk(
            "decode_runtime_y4m_bytes/minimal-fixture-unmutated",
            &[0x80, 0x00],
        );
        chk(&format!("parse_ivf/conf-{c}"), &ivf);
        chk(
            &format!("validate_bytes/conf-hls-{c}"),
            &[&[0x03u8, 0xFF][..], &ivf].concat(),
        );
        chk(&format!("parse_obu/conf-{c}.obu"), &[0x77, 0x88, 0x99]);
        chk(
            &format!("parse_bitstream/conf-{c}.obu"),
            &[0x77, 0x88, 0x99],
        );
    }
}
