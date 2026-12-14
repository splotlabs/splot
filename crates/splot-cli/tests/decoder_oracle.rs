// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Committed decoder-output oracle runner (CONF-AVM-DECODE-ORACLE).

#![expect(clippy::expect_used, clippy::panic)]

#[path = "decoder_oracle/atlas.rs"]
mod atlas;
mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::sha256_hex;
use serde::Deserialize;
use splot_core::stream_reader::{StreamUnit, TemporalUnitReader};
use splot_decode::{
    DataProps, DecodeContext, DecodeOptions, DecodeRuntimeConfig, Decoder, DecoderSettings,
    Picture, PictureSamples, PlaneId, SendStatus,
};
use splot_parallel::ThreadCount;

const THREAD_LEGS: [usize; 2] = [1, 8];
const SB256_INTRA_FIXTURE: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-sb256-intra-129x16-q180.ivf");
const SB256_INTRA_IVF_SHA256: &str =
    "bfdf8c13d29f022dfbc1abd03f69efd51d6361bb51ae600af7812a2df11fedaf";
const SB256_INTRA_RAW_SHA256: &str =
    "6304c67c4e126342e56bc55b26ef1750444fc3e55cde4416f7d385aba4226cc6";

const FILM_GRAIN_SKIPPED: [(&[u8], &str); 3] = [
    (
        include_bytes!("../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf"),
        "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53",
    ),
    (
        include_bytes!(
            "../../../tests/conformance/vectors/valid/syn-3frame-filmgrain-inter-64x64-10bit.ivf"
        ),
        "5e4da3a2658836d7f15696188ecf895b16992d6fd033d30e4c62f579b81cdf89",
    ),
    (
        include_bytes!(
            "../../../tests/conformance/vectors/valid/syn-bru-inactive-filmgrain-8bit.ivf"
        ),
        "6571db3ede2a79b9568e602483e1f38b266f7b4cfe3408e9e0f011c33c39791b",
    ),
];

#[derive(Deserialize)]
struct Manifest {
    schema_version: u32,
    vectors_dir: String,
    #[serde(default)]
    fixture: Vec<Fixture>,
}
#[derive(Deserialize)]
struct Fixture {
    id: String,
    ivf_sha256: String,
    avm_raw_sha256: String,
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}
fn decode_raw_with(
    bytes: &[u8],
    threads: usize,
    options: &DecodeOptions,
) -> splot_decode::Result<Vec<u8>> {
    let ctx =
        DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(threads))).expect("ctx");
    let mut out = Vec::new();
    ctx.decode_raw_bytes(bytes, *options, &mut out)?;
    Ok(out)
}
fn decode_streaming(bytes: &[u8], threads: usize) -> splot_decode::Result<Vec<u8>> {
    let (mut dec, mut out, mut reader) = (
        Decoder::new(DecoderSettings::default().with_threads(ThreadCount::from(threads)))?,
        Vec::new(),
        TemporalUnitReader::new(bytes),
    );
    let mut drain = |d: &mut Decoder| -> splot_decode::Result<()> {
        while let Some(pic) = d.get_picture()? {
            append_raw(&pic, &mut out);
        }
        Ok(())
    };
    while let Some(unit) = reader.next_unit().expect("IVF record") {
        let StreamUnit::IvfFrame { payload, .. } = unit else {
            continue;
        };
        while dec.send_data(payload, DataProps::default())? == SendStatus::Full {
            drain(&mut dec)?;
        }
        drain(&mut dec)?;
    }
    dec.drain();
    drain(&mut dec)?;
    Ok(out)
}
fn append_raw(picture: &Picture, out: &mut Vec<u8>) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        match picture.plane(plane) {
            Some(PictureSamples::Eight(p)) => {
                p.visible_rows().for_each(|r| out.extend_from_slice(r));
            }
            Some(PictureSamples::Ten(p)) => p
                .visible_rows()
                .flatten()
                .for_each(|s| out.extend_from_slice(&s.to_le_bytes())),
            None => {}
        }
    }
}
fn check_fixture(vectors: &Path, fx: &Fixture, threads: usize) {
    let bytes = std::fs::read(vectors.join(format!("{}.ivf", fx.id)))
        .unwrap_or_else(|e| panic!("read {}.ivf: {e}", fx.id));
    assert_eq!(sha256_hex(&bytes), fx.ivf_sha256, "{} ivf hash", fx.id);
    let raw = decode_raw_with(&bytes, threads, &DecodeOptions::default())
        .unwrap_or_else(|e| panic!("{} failed at {threads}t: {e}", fx.id));
    let streamed = decode_streaming(&bytes, threads)
        .unwrap_or_else(|e| panic!("{} stream failed at {threads}t: {e}", fx.id));
    assert!(
        sha256_hex(&raw) == fx.avm_raw_sha256 && sha256_hex(&streamed) == fx.avm_raw_sha256,
        "{} != AVM oracle at {threads}t",
        fx.id
    );
}

#[test]
fn decoder_oracle_corpus_matches_manifest() {
    let root = repo_root();
    let manifest: Manifest = toml::from_str(
        &std::fs::read_to_string(root.join("tests/conformance/decoder-oracle.toml")).expect("read"),
    )
    .expect("parse");
    let vectors = root.join(&manifest.vectors_dir);
    assert!(manifest.schema_version == 2 && !manifest.fixture.is_empty());
    let mut ids = BTreeSet::new();
    for fx in &manifest.fixture {
        assert!(ids.insert(fx.id.as_str()), "duplicate {}", fx.id);
    }
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    for threads in THREAD_LEGS {
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..(cores / threads).max(1) {
                s.spawn(|| {
                    while let Some(fx) = manifest.fixture.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        check_fixture(&vectors, fx, threads);
                    }
                });
            }
        });
    }
    let orphans: Vec<_> = std::fs::read_dir(&vectors)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ivf"))
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .filter(|stem| !ids.contains(stem.as_str()))
        .collect();
    assert!(
        orphans.is_empty(),
        "valid .ivf missing from manifest: {orphans:?}"
    );
}
#[test]
fn sequence_sb256_intra_uses_effective_sb128_at_serial_and_parallel_widths() {
    assert_eq!(sha256_hex(SB256_INTRA_FIXTURE), SB256_INTRA_IVF_SHA256);
    for threads in THREAD_LEGS {
        assert_eq!(
            sha256_hex(
                &decode_raw_with(SB256_INTRA_FIXTURE, threads, &DecodeOptions::default())
                    .unwrap_or_else(|e| panic!("{threads}t: {e}"))
            ),
            SB256_INTRA_RAW_SHA256
        );
    }
    assert!(matches!(
        decode_raw_with(
            &SB256_INTRA_FIXTURE[..SB256_INTRA_FIXTURE.len() - 1],
            8,
            &DecodeOptions::default()
        ),
        Err(splot_decode::DecodeError::MalformedSource { .. })
    ));
}
#[test]
fn skipped_film_grain_output_matches_avmdec_skip_film_grain() {
    let options = DecodeOptions::default().with_skip_film_grain(true);
    for (fixture, sha) in FILM_GRAIN_SKIPPED {
        for threads in THREAD_LEGS {
            assert_eq!(
                sha256_hex(
                    &decode_raw_with(fixture, threads, &options)
                        .unwrap_or_else(|e| panic!("{threads}t: {e}"))
                ),
                sha
            );
        }
    }
}
#[test]
fn truncated_tile_payload_settles_at_every_width() {
    let bytes = std::fs::read(
        repo_root().join("tests/conformance/vectors/valid/syn-4frame-mono-inter-256x128.ivf"),
    )
    .expect("read");
    let full = decode_raw_with(&bytes, 1, &DecodeOptions::default()).expect("full");
    assert!(!full.is_empty());
    for cut in [bytes.len() / 3, bytes.len() / 2, bytes.len() * 3 / 4] {
        for threads in THREAD_LEGS {
            assert!(
                decode_raw_with(&bytes[..cut], threads, &DecodeOptions::default())
                    .map_or(0, |r| r.len())
                    < full.len(),
                "{cut} @ {threads}t"
            );
        }
    }
}
