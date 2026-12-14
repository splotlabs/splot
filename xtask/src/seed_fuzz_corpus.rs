// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Prepare fuzz inputs from committed fixtures and conformance vectors.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::fuzz_targets;
use crate::util::{collect_files, ensure_dir, read_bytes, write_bytes};

const VALIDATE_STRICT_PREFIX: &[u8] = &[0x01];
const VALIDATE_HLS_PREFIX: &[u8] = &[0x03, 0xFF];
const DECODE_PLAN_PREFIX: &[u8] = &[0xFF];
const RUNTIME_RAW_PREFIX: &[u8] = &[0x00];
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

/// Seeds `fuzz/corpus/<target>/` from committed fixtures and conformance vectors.
pub(crate) fn run_seed_fuzz_corpus(root: &Path) -> Result<()> {
    let targets = fuzz_targets(root)?;
    let (fixtures, conformance) = seed_corpus(root, &targets)?;
    println!(
        "seed-fuzz-corpus: ok ({} target(s), {fixtures} fixture(s), {conformance} conformance vector(s))",
        targets.len(),
    );
    Ok(())
}

struct Seed {
    name: String,
    bytes: Vec<u8>,
}

fn seed_corpus(root: &Path, targets: &[String]) -> Result<(usize, usize)> {
    let dir = root.join("tests/fixtures");
    let fixtures = load_seeds(&dir, &dir, "av2", false)?;
    let conformance = load_seeds(root, &root.join("tests/conformance/vectors"), "ivf", true)?;
    for target in targets {
        ensure_dir(&corpus_dir(root, target))?;
        for fixture in &fixtures {
            write_seed(root, target, &fixture.name, &fixture.bytes)?;
        }
    }
    for &(target, name, bytes) in STATIC_SEEDS {
        write_seed(root, target, name, bytes)?;
    }
    for target in RUNTIME_TARGETS {
        write_seed(root, target, "minimal-fixture-unmutated", &[0x80, 0x00])?;
    }
    for fixture in &fixtures {
        seed_prefixed(root, fixture, "", &format!("fixture-{}", fixture.name))?;
        write_seed(
            root,
            "parse_ivf",
            &format!("ivf-{}", fixture.name),
            &ivf_wrap(&fixture.bytes),
        )?;
    }
    for vector in &conformance {
        let name = format!("conf-{}", vector.name);
        write_seed(root, "parse_ivf", &name, &vector.bytes)?;
        seed_prefixed(root, vector, "conf-", &name)?;
        if let Some(obu) = ivf_dewrap(&vector.bytes) {
            let tag = format!("{name}.obu");
            write_seed(root, "parse_obu", &tag, &obu)?;
            write_seed(root, "parse_bitstream", &tag, &obu)?;
        }
    }
    Ok((fixtures.len(), conformance.len()))
}

fn seed_prefixed(root: &Path, seed: &Seed, tag: &str, plan_name: &str) -> Result<()> {
    for (mode, prefix) in [
        ("strict", VALIDATE_STRICT_PREFIX),
        ("hls", VALIDATE_HLS_PREFIX),
    ] {
        write_seed(
            root,
            "validate_bytes",
            &format!("{tag}{mode}-{}", seed.name),
            &[prefix, &seed.bytes].concat(),
        )?;
    }
    write_seed(
        root,
        "decode_plan_bytes",
        plan_name,
        &[DECODE_PLAN_PREFIX, &seed.bytes].concat(),
    )?;
    let raw = [RUNTIME_RAW_PREFIX, &seed.bytes].concat();
    let name = format!("{tag}raw-{}", seed.name);
    for target in RUNTIME_TARGETS {
        write_seed(root, target, &name, &raw)?;
    }
    Ok(())
}

fn ivf_wrap(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"DKIF");
    for v in [0u16, 32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(b"AV02");
    for v in [64u16, 64] {
        out.extend_from_slice(&v.to_le_bytes());
    }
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
    let mut off = u16::from_le_bytes([data[6], data[7]]) as usize;
    let mut obu = Vec::new();
    while off + 12 <= data.len() {
        let size =
            u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        off += 12;
        obu.extend_from_slice(&data[off..off.saturating_add(size).min(data.len())]);
        off = off.saturating_add(size);
    }
    Some(obu)
}

fn load_seeds(root: &Path, dir: &Path, ext: &str, recursive: bool) -> Result<Vec<Seed>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = if recursive {
        collect_files(dir, &[ext])?
    } else {
        std::fs::read_dir(dir)
            .with_context(|| format!("failed to read {}", dir.display()))?
            .map(|e| {
                e.with_context(|| format!("failed to read entry in {}", dir.display()))
                    .map(|e| e.path())
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some(ext))
            .collect()
    };
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let name = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("-");
            Ok(Seed {
                name,
                bytes: read_bytes(&path)?,
            })
        })
        .collect()
}

fn corpus_dir(root: &Path, target: &str) -> PathBuf {
    root.join("fuzz/corpus").join(target)
}

fn write_seed(root: &Path, target: &str, name: &str, bytes: &[u8]) -> Result<()> {
    let dir = corpus_dir(root, target);
    ensure_dir(&dir)?;
    write_bytes(&dir.join(name), bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::temp_root;

    fn make_ivf(frames: &[&[u8]]) -> Vec<u8> {
        let mut ivf = Vec::new();
        ivf.extend_from_slice(b"DKIF\x00\x00\x20\x00AV02");
        ivf.extend_from_slice(&[0u8; 20]);
        for payload in frames {
            ivf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            ivf.extend_from_slice(&0u64.to_le_bytes());
            ivf.extend_from_slice(payload);
        }
        ivf
    }

    #[test]
    fn ivf_wrap_dewrap_and_seed_corpus() {
        let data = [0xDE, 0xAD, 0xBE, 0xEF];
        let wrapped = ivf_wrap(&data);
        assert_eq!(wrapped.len(), 48);
        assert_eq!(
            (&wrapped[0..4], &wrapped[8..12], &wrapped[44..]),
            (&b"DKIF"[..], &b"AV02"[..], &data[..])
        );
        assert_eq!(u16::from_le_bytes([wrapped[6], wrapped[7]]), 32);
        assert_eq!(u16::from_le_bytes([wrapped[12], wrapped[13]]), 64);
        assert_eq!(
            u32::from_le_bytes([wrapped[32], wrapped[33], wrapped[34], wrapped[35]]),
            4
        );
        assert_eq!(ivf_dewrap(&wrapped).as_deref(), Some(&data[..]));
        assert_eq!(
            ivf_dewrap(&make_ivf(&[&[0xA1, 0xA2], &[0xB1, 0xB2, 0xB3]])),
            Some(vec![0xA1, 0xA2, 0xB1, 0xB2, 0xB3])
        );
        assert_eq!(ivf_dewrap(&[0u8; 31]), None);

        let root = temp_root("xtask-seed-fuzz-corpus").unwrap();
        let fixture = [0x10, 0x20, 0x30];
        ensure_dir(&root.join("tests/fixtures")).unwrap();
        std::fs::write(root.join("tests/fixtures/sample.av2"), fixture).unwrap();
        ensure_dir(&root.join("tests/conformance/vectors/valid")).unwrap();
        let ivf = make_ivf(&[&[0x77, 0x88, 0x99]]);
        std::fs::write(root.join("tests/conformance/vectors/valid/v.ivf"), &ivf).unwrap();
        assert_eq!(
            seed_corpus(
                &root,
                &["parse_ivf".to_owned(), "validate_bytes".to_owned()]
            )
            .unwrap(),
            (1, 1)
        );
        let read = |rel: &str| std::fs::read(root.join("fuzz/corpus").join(rel)).unwrap();
        let conf = "tests-conformance-vectors-valid-v.ivf";
        for (rel, expected) in [
            ("parse_ivf/sample.av2", fixture.to_vec()),
            ("validate_bytes/sample.av2", fixture.to_vec()),
            (
                "validate_bytes/strict-sample.av2",
                vec![0x01, 0x10, 0x20, 0x30],
            ),
            (
                "validate_bytes/hls-sample.av2",
                vec![0x03, 0xFF, 0x10, 0x20, 0x30],
            ),
            (
                "decode_plan_bytes/fixture-sample.av2",
                vec![0xFF, 0x10, 0x20, 0x30],
            ),
            (
                "decode_runtime_hash_bytes/raw-sample.av2",
                vec![0x00, 0x10, 0x20, 0x30],
            ),
            ("parse_ivf/ivf-sample.av2", ivf_wrap(&fixture)),
            (
                "symbol_decoder_bytes/finish-valid-two-byte-payload",
                vec![0x02, 0x02, 0x80, 0x00, 0x01, 0x05],
            ),
            (
                "decode_runtime_y4m_bytes/minimal-fixture-unmutated",
                vec![0x80, 0x00],
            ),
            (&format!("parse_ivf/conf-{conf}"), ivf.clone()),
            (
                &format!("validate_bytes/conf-hls-{conf}"),
                [&[0x03u8, 0xFF][..], &ivf].concat(),
            ),
            (
                &format!("parse_obu/conf-{conf}.obu"),
                vec![0x77, 0x88, 0x99],
            ),
            (
                &format!("parse_bitstream/conf-{conf}.obu"),
                vec![0x77, 0x88, 0x99],
            ),
        ] {
            assert_eq!(read(rel), expected, "{rel}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
