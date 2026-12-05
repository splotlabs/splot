// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decoder oracles and helpers shared by the encoder tests.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use splot_decode::{DecodeContext, DecodeOptions, DecodeRuntimeConfig};
use splot_parallel::ThreadCount;
use splot_recon::BitDepth;

/// Planes as the decoder's raw output: `u8` samples at 8 bits, little-endian
/// `u16` samples otherwise.
pub(crate) fn raw_bytes<'a>(
    rows: impl IntoIterator<Item = &'a [u16]>,
    bit_depth: BitDepth,
) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        for &sample in row {
            match bit_depth {
                BitDepth::Eight => out.push(sample as u8),
                BitDepth::Ten => out.extend_from_slice(&sample.to_le_bytes()),
            }
        }
    }
    out
}

/// The raw splot-decode output of an Annex B stream.
pub(crate) fn decode(annexb: &[u8]) -> Vec<u8> {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1))).unwrap();
    let mut out = Vec::new();
    ctx.decode_raw_bytes(annexb, DecodeOptions::default(), &mut out)
        .unwrap();
    out
}

/// Runs `check` on every case in order; `cargo test` already runs tests across
/// worker threads, so nested pools here would oversubscribe the machine.
pub(crate) fn each_case<T, R>(
    cases: impl IntoIterator<Item = T>,
    check: impl Fn(T) -> R,
) -> Vec<R> {
    cases.into_iter().map(check).collect()
}

/// Asserts that `decoded` equals `expected` and names the first mismatch.
pub(crate) fn assert_same_samples(decoded: &[u8], expected: &[u8], case: &str) {
    assert_eq!(decoded.len(), expected.len(), "{case}: output length");
    if let Some(at) = decoded.iter().zip(expected).position(|(a, b)| a != b) {
        panic!("{case}: first sample mismatch at byte {at}");
    }
}

/// The AVM decoder named by `SPLOT_AVM_DECODER`, if set. A set path that
/// is not a file fails the test.
pub(crate) fn avm_decoder() -> Option<PathBuf> {
    let Some(path) = std::env::var_os("SPLOT_AVM_DECODER").map(PathBuf::from) else {
        eprintln!("skip: SPLOT_AVM_DECODER is not set");
        return None;
    };
    assert!(
        path.is_file(),
        "SPLOT_AVM_DECODER={} is not a file",
        path.display()
    );
    Some(path)
}

/// Decodes the Annex B frames `units` of a `width x height` stream with AVM
/// and returns its raw output; the IVF file holds one temporal unit per
/// record, each starting at a temporal delimiter.
pub(crate) fn avm_decode(
    avmdec: &Path,
    units: &[Vec<u8>],
    size: (u32, u32),
    bit_depth: BitDepth,
    name: &str,
) -> Vec<u8> {
    avm_decode_with_args(avmdec, units, size, bit_depth, name, &[])
}

/// Like [`avm_decode`], passing `extra_args` to `avmdec` (for example
/// `--select-local-ops=0,0,N`).
pub(crate) fn avm_decode_with_args(
    avmdec: &Path,
    units: &[Vec<u8>],
    (width, height): (u32, u32),
    bit_depth: BitDepth,
    name: &str,
    extra_args: &[&str],
) -> Vec<u8> {
    let delimiter = splot_core::headers::frame::encode_temporal_delimiter_obu().unwrap();
    let mut records: Vec<Vec<u8>> = Vec::new();
    for unit in units {
        match records.last_mut() {
            Some(record) if !unit.starts_with(&delimiter) => record.extend_from_slice(unit),
            _ => records.push(unit.clone()),
        }
    }
    let units = records.as_slice();
    let work = std::env::temp_dir().join(format!("splot-encode-avm-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let mut ivf = Vec::new();
    splot_core::ivf::write_ivf_header(
        &mut ivf,
        &splot_core::ivf::IvfHeader::new(
            *b"AV02",
            width as u16,
            height as u16,
            30,
            1,
            units.len() as u32,
        ),
    )
    .unwrap();
    for (pts, unit) in units.iter().enumerate() {
        splot_core::ivf::write_ivf_frame(&mut ivf, pts as u64, unit).unwrap();
    }
    let input = work.join(format!("{name}.ivf"));
    let output = work.join(format!("{name}.yuv"));
    std::fs::write(&input, &ivf).unwrap();
    let status = Command::new(avmdec)
        .arg(&input)
        .arg("--rawvideo")
        .arg(format!("--output-bit-depth={}", bit_depth.bits()))
        .args(extra_args)
        .arg("-o")
        .arg(&output)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "avmdec failed on {name}");
    std::fs::read(&output).unwrap()
}

/// Decodes a variable-frame-size stream with AVM (`--rawvideo --output-bit-depth=N`,
/// never passing `-S`) and splits the raw output according to each frame's coded
/// `(width, height)` in display order.
pub(crate) fn avm_decode_variable_sizes(
    avmdec: &Path,
    units: &[Vec<u8>],
    max_size: (u32, u32),
    frame_sizes: &[(u32, u32)],
    chroma: splot_recon::PixelFormat,
    bit_depth: BitDepth,
    name: &str,
) -> Vec<Vec<u8>> {
    let raw = avm_decode(avmdec, units, max_size, bit_depth, name);
    let sample_bytes = match bit_depth {
        BitDepth::Eight => 1usize,
        BitDepth::Ten => 2usize,
    };
    let mut frames = Vec::with_capacity(frame_sizes.len());
    let mut offset = 0usize;
    for &(w, h) in frame_sizes {
        let luma = splot_recon::PlaneSize::new(w as usize, h as usize).unwrap();
        let luma_samples = luma.width() * luma.height();
        let chroma_samples = chroma
            .chroma_size(luma)
            .unwrap()
            .map_or(0, |c| 2 * c.width() * c.height());
        let frame_bytes = (luma_samples + chroma_samples) * sample_bytes;
        assert!(
            offset + frame_bytes <= raw.len(),
            "{name}: avmdec output too short ({} bytes, need {} for frame {w}x{h})",
            raw.len(),
            offset + frame_bytes
        );
        frames.push(raw[offset..offset + frame_bytes].to_vec());
        offset += frame_bytes;
    }
    assert_eq!(
        offset,
        raw.len(),
        "{name}: avmdec output length mismatch (consumed {offset}, total {})",
        raw.len()
    );
    frames
}

/// Output layout of one frame decoded by [`avm_decode_segments`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameLayout {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) chroma: splot_recon::PixelFormat,
    pub(crate) bit_depth: BitDepth,
}

impl FrameLayout {
    pub(crate) fn byte_len(self) -> usize {
        let bytes_per_sample = match self.bit_depth {
            BitDepth::Eight => 1,
            BitDepth::Ten => 2,
        };
        let y = (self.width as usize) * (self.height as usize);
        let chroma = if self.chroma == splot_recon::PixelFormat::Monochrome {
            0
        } else {
            let cw = (self.width as usize).div_ceil(1 << self.chroma.subsampling_x());
            let ch = (self.height as usize).div_ceil(1 << self.chroma.subsampling_y());
            2 * cw * ch
        };
        (y + chroma) * bytes_per_sample
    }
}

/// Decodes a multi-segment Annex B stream with AVM (`--rawvideo`, without `-S`
/// or `--output-bit-depth`) and splits the concatenated raw output by each
/// frame's `(width, height, chroma, bit_depth)` layout.
pub(crate) fn avm_decode_segments(
    avmdec: &Path,
    units: &[Vec<u8>],
    frames: &[FrameLayout],
    name: &str,
) -> Vec<Vec<u8>> {
    assert!(!frames.is_empty(), "{name}: empty frame layout list");
    let delimiter = splot_core::headers::frame::encode_temporal_delimiter_obu().unwrap();
    let mut records: Vec<Vec<u8>> = Vec::new();
    for unit in units {
        match records.last_mut() {
            Some(record) if !unit.starts_with(&delimiter) => record.extend_from_slice(unit),
            _ => records.push(unit.clone()),
        }
    }
    let work = std::env::temp_dir().join(format!("splot-encode-avm-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let mut ivf = Vec::new();
    splot_core::ivf::write_ivf_header(
        &mut ivf,
        &splot_core::ivf::IvfHeader::new(
            *b"AV02",
            frames[0].width as u16,
            frames[0].height as u16,
            30,
            1,
            records.len() as u32,
        ),
    )
    .unwrap();
    for (pts, unit) in records.iter().enumerate() {
        splot_core::ivf::write_ivf_frame(&mut ivf, pts as u64, unit).unwrap();
    }
    let input = work.join(format!("{name}.ivf"));
    let output = work.join(format!("{name}.yuv"));
    std::fs::write(&input, &ivf).unwrap();
    let status = Command::new(avmdec)
        .arg(&input)
        .arg("--rawvideo")
        .arg("-o")
        .arg(&output)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "avmdec failed on {name}");
    let raw = std::fs::read(&output).unwrap();
    let expected: usize = frames.iter().map(|f| f.byte_len()).sum();
    assert_eq!(
        raw.len(),
        expected,
        "{name}: avmdec raw output length {} != expected {}",
        raw.len(),
        expected
    );
    let mut cursor = 0;
    frames
        .iter()
        .map(|layout| {
            let len = layout.byte_len();
            let slice = raw[cursor..cursor + len].to_vec();
            cursor += len;
            slice
        })
        .collect()
}

/// An empty reference buffer for the key frames of `seq`.
pub(crate) fn refs_for(
    seq: &splot_core::headers::sequence::SequenceHeader,
) -> splot_decode::encoder_syntax::EncoderReferences {
    splot_decode::encoder_syntax::EncoderReferences::new(seq).unwrap()
}

/// A small deterministic generator (xorshift64*).
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    }
}
