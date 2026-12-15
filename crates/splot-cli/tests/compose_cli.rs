// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end checks for atlas presentation and raw canvas output.

#[expect(
    clippy::expect_used,
    reason = "shared test helpers require fixture paths and child processes"
)]
mod common;

use common::{Tmp, conformance_vector, run_flags, sha256_hex, splot};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_core::stream_reader::TemporalUnitReader;
use splot_core::types::ObuType;

const ALPHA10_HASH: &str = "2286b9dc5c613cf1da66d598a6a67bc2da6ad37095006fd3a19ce4124f49adb4";

fn atlas_units(fixture: &str) -> anyhow::Result<Vec<Vec<u8>>> {
    let src = std::fs::read(conformance_vector(fixture))?;
    let (mut r, mut out) = (TemporalUnitReader::new(src.as_slice()), Vec::new());
    while let Some(u) = r.next_temporal_unit()? {
        out.push(u.bytes.to_vec());
    }
    Ok(out)
}

fn compose_at_one_timestamp(units: &[Vec<u8>]) -> anyhow::Result<std::process::Output> {
    let mut ivf = Vec::new();
    write_ivf_header(
        &mut ivf,
        &IvfHeader::new(*b"AV02", 144, 64, 1, 1, u32::try_from(units.len())?),
    )?;
    for u in units {
        write_ivf_frame(&mut ivf, 9, u)?;
    }
    Ok(splot(&[
        "compose",
        Tmp::input("ivf", &ivf).s(),
        "-o",
        "-",
        "--threads",
        "1",
    ]))
}

#[test]
fn atlas_presentation_filters_and_validation() {
    for (fixture, bytes, nearest, bilinear, lanczos3) in [
        (
            "syn-atlas-multistream-side-by-side-8bit.obu",
            55_296,
            "85b9b854163552e0c00ee6d0acc5b5ce36356da01f4e3b4d0357a303626cc249",
            "8a0fcddc45d99c75f499aecf642f62a01df700586ca73c0ae3a234362094dbc8",
            "8f5d89416113b2ed2c6c8a49422df93de291e53e38cfe164cec438d6e939cf5a",
        ),
        (
            "syn-atlas-alpha-paired-8bit.obu",
            55_296,
            "20a8e51779232b000421884c4b7e4b8f8fa74780d7c1fa93f9f1259dfe159d2d",
            "33f4ac6a9f939a6d70341eec9b644cdc953d8670c1f025c73e1392d593ce98ed",
            "9c166eadab967d6cf6d3c6b36560a713b9d6633f1fde53aaa0d83386379ec1a3",
        ),
        (
            "syn-atlas-multistream-side-by-side-10bit.obu",
            276_480,
            "748bcce6e28d05c5bd9348e5dc37a159dd324eeeaca674c45f2d9d88a599c313",
            "0f29123dddbd8b260a8c217a4b664f8b0a012f199012d310b82ff050b22aa881",
            "08794513fc7bb033ab3b8fafe174121438a75bd4909e51384d1e283ae5ee8ea4",
        ),
        (
            "syn-atlas-alpha-paired-10bit.obu",
            276_480,
            ALPHA10_HASH,
            "51280edab797f00870ecb25f592b217103ad6cf8d75328d3ae27fc7c386461a0",
            "a455c0851f90701e8eb7f3efa86071f5c22114d20ae59eca1912eb4bfc73f7be",
        ),
    ] {
        let inp = conformance_vector(fixture);
        let p = inp.to_str().unwrap();
        for (flags, want) in [
            ("--threads 1 -o -", nearest),
            ("--threads 3 -o -", nearest),
            ("--threads 12 -o -", nearest),
            ("--filter nearest --threads 1 -o -", nearest),
            ("--filter bilinear --threads 1 -o -", bilinear),
            ("--filter lanczos3 --threads 1 -o -", lanczos3),
            ("--filter lanczos --threads 1 -o -", lanczos3),
        ] {
            let r = run_flags(&["compose", p], flags);
            assert!(
                r.status.success() && r.stdout.len() == bytes && sha256_hex(&r.stdout) == want,
                "{fixture} {flags}: {}",
                String::from_utf8_lossy(&r.stderr)
            );
        }
    }
    let inp = conformance_vector("syn-atlas-alpha-paired-8bit.obu");
    let p = inp.to_str().unwrap();
    let hashes: Vec<_> = ["spline36", "Spline36", "mitchell-netravalli"]
        .into_iter()
        .map(|f| {
            let r = run_flags(&["compose", p], &format!("--filter {f} --threads 1 -o -"));
            assert!(r.status.success() && r.stdout.len() == 55_296, "{f}");
            sha256_hex(&r.stdout)
        })
        .collect();
    assert!(hashes[0] == hashes[1] && hashes[0] != hashes[2]);
    let out_p = Tmp::input("yuv", b"existing");
    let r = splot(&["compose", p, "--filter", "not-a-filter", "-o", out_p.s()]);
    assert!(!r.status.success() && out_p.read() == b"existing");
    assert!(String::from_utf8_lossy(&r.stderr).contains("invalid value 'not-a-filter'"));
    let lim = splot(&["compose", p, "-o", "-", "--max-bytes", "6144"]);
    assert!(!lim.status.success() && lim.stdout.is_empty());
    assert!(String::from_utf8_lossy(&lim.stderr).contains("Pending atlas pictures exceed"));
}

#[test]
fn atlas_reorder_limits_errors_selection_and_external_sidecar() -> anyhow::Result<()> {
    let units = atlas_units("syn-atlas-alpha-paired-10bit.obu")?;
    for (pad, ok) in [(0, true), (29, true), (30, false)] {
        let mut recs = units.clone();
        if pad > 0 {
            recs.splice(2..2, std::iter::repeat_n(Vec::new(), pad));
        }
        let r = compose_at_one_timestamp(&recs)?;
        assert_eq!(
            r.status.success(),
            ok,
            "{}",
            String::from_utf8_lossy(&r.stderr)
        );
        if ok {
            assert_eq!(sha256_hex(&r.stdout), ALPHA10_HASH);
        } else {
            assert!(
                String::from_utf8_lossy(&r.stderr)
                    .contains("Pictures exceed the reorder window of 32 temporal units")
            );
        }
    }
    let out_p = Tmp::input("yuv", b"existing");
    let mut bytes = std::fs::read(conformance_vector("syn-atlas-alpha-paired-8bit.obu"))?;
    let last = parse_annex_b_obus(&bytes)?
        .into_iter()
        .rfind(|o| o.header.extended_layer_id.get() == 3)
        .unwrap();
    bytes.truncate((last.offset.get() + u64::from(last.size)) as usize);
    let r = splot(&["compose", Tmp::input("obu", &bytes).s(), "-o", out_p.s()]);
    assert!(!r.status.success() && out_p.read() == b"existing");
    assert!(String::from_utf8_lossy(&r.stderr).contains("lacks one or more atlas pictures"));
    let mut stream = std::fs::read(conformance_vector("syn-msdo-two-streams-8bit.obu"))?;
    let src = std::fs::read(conformance_vector(
        "syn-atlas-multistream-side-by-side-8bit.obu",
    ))?;
    let atlas = parse_annex_b_obus(&src)?
        .into_iter()
        .find(|o| o.header.obu_type == ObuType::AtlasSegment)
        .unwrap();
    let (hdr, size) = (atlas.offset.get() as usize, atlas.size as usize);
    assert!(size < 128);
    let mut recs = Vec::new();
    for id in [2, 5] {
        let mut copy = src[hdr..hdr + size].to_vec();
        let pl = usize::from(atlas.header.header_size_bytes);
        copy[pl] = (copy[pl] & 0x1f) | (id << 5);
        recs.push(size as u8);
        recs.extend(copy);
    }
    let offs: Vec<_> = parse_annex_b_obus(&stream)?
        .into_iter()
        .filter(|o| o.header.obu_type == ObuType::Msdo)
        .map(|o| (o.offset.get() + u64::from(o.size)) as usize)
        .collect();
    for at in offs.into_iter().rev() {
        stream.splice(at..at, recs.iter().copied());
    }
    let inp = Tmp::input("obu", &stream);
    let amb = splot(&["compose", inp.s(), "-o", "-"]);
    assert!(
        !amb.status.success()
            && String::from_utf8_lossy(&amb.stderr).contains("Select one with --atlas-id")
    );
    let sel = splot(&["compose", inp.s(), "-o", "-", "--atlas-id", "5"]);
    assert!(sel.status.success() && sel.stdout.len() == 55_296);
    let stream = std::fs::read(conformance_vector("syn-atlas-alpha-paired-8bit.obu"))?;
    let (mut tu, mut suffix, mut sidecar) = (
        TemporalUnitReader::new(stream.as_slice()),
        Vec::new(),
        Vec::new(),
    );
    while let Some(u) = tu.next_temporal_unit()? {
        if u.index < 2 {
            continue;
        }
        let mut start = 0;
        for obu in parse_annex_b_obus(u.bytes)? {
            let end = (obu.offset.get() + u64::from(obu.size)) as usize;
            let dst = if obu.header.obu_type == ObuType::AtlasSegment {
                &mut sidecar
            } else {
                &mut suffix
            };
            dst.extend_from_slice(&u.bytes[start..end]);
            start = end;
        }
    }
    let (inp, atlas, out_p) = (
        Tmp::input("obu", &suffix),
        Tmp::input("annexb", &sidecar),
        Tmp::input("yuv", b"existing"),
    );
    let miss = splot(&["compose", inp.s(), "-o", out_p.s()]);
    assert!(!miss.status.success() && out_p.read() == b"existing");
    assert!(String::from_utf8_lossy(&miss.stderr).contains("Global atlas 5 is unavailable"));
    let r = splot(&[
        "compose",
        inp.s(),
        "-o",
        out_p.s(),
        "--external-atlas",
        atlas.s(),
    ]);
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let samples = out_p.read();
    assert_eq!(samples.len(), 27_648);
    assert_eq!(
        sha256_hex(&samples),
        "3be335cfc4560e3c6b1675729501fd20e288f23c09a537cc37c434b427a6390c"
    );
    Ok(())
}
