// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use ssimulacra2::{
    ColorPrimaries, Frame, MatrixCoefficients, Plane, TransferCharacteristic, Yuv, YuvConfig,
    compute_frame_ssimulacra2,
};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, PartialEq)]
struct Format {
    w: usize,
    h: usize,
    bits: u8,
}

fn input(name: &str) -> Result<(BufReader<File>, Format)> {
    let mut reader = BufReader::new(File::open(name)?);
    let mut header = String::new();
    reader.read_line(&mut header)?;
    let fields = || header.split_ascii_whitespace();
    let value = |k| {
        fields()
            .find_map(|s| s.strip_prefix(k))
            .ok_or("missing field")
    };
    if fields().next() != Some("YUV4MPEG2") || fields().any(|s| s == "XCOLORRANGE=FULL") {
        return Err("limited range Y4M only".into());
    }
    let bits = match value('C').unwrap_or("420") {
        "420" | "420mpeg2" | "420jpeg" => 8,
        "420p10" => 10,
        _ => return Err("unsupported Y4M input".into()),
    };
    let (w, h) = (value('W')?.parse()?, value('H')?.parse()?);
    if [w, h]
        .into_iter()
        .any(|v| !(8..=16384).contains(&v) || v % 2 != 0)
    {
        return Err("invalid or odd dimensions".into());
    }
    Ok((reader, Format { w, h, bits }))
}

impl Format {
    fn unpack(self, buf: &[u8]) -> Result<Yuv<u16>> {
        let bytes = usize::from(self.bits > 8) + 1;
        let mut start = 0;
        let planes = [0, 1, 1].map(|s| {
            let (w, h) = (self.w >> s, self.h >> s);
            let mut plane = Plane::<u16>::new(w, h, s, s, 0, 0);
            let end = start + w * h * bytes;
            plane.copy_from_raw_u8(&buf[start..end], w * bytes, bytes);
            start = end;
            plane
        });
        Ok(Yuv::new(
            Frame { planes },
            YuvConfig {
                bit_depth: self.bits,
                subsampling_x: 1,
                subsampling_y: 1,
                full_range: false,
                matrix_coefficients: MatrixCoefficients::BT709,
                color_primaries: ColorPrimaries::BT709,
                transfer_characteristics: TransferCharacteristic::BT1886,
            },
        )?)
    }
}

fn next(reader: &mut BufReader<File>, buf: &mut [u8]) -> Result<bool> {
    let mut header = String::new();
    if reader.read_line(&mut header)? == 0 {
        return Ok(false);
    }
    if header.split_whitespace().next() != Some("FRAME") {
        return Err("lost frame boundary".into());
    }
    reader.read_exact(buf)?;
    Ok(true)
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let (mut original, format) = input(&args.next().ok_or("source.y4m")?)?;
    let (mut coded, other) = input(&args.next().ok_or("decoded.y4m")?)?;
    if format != other {
        return Err("format mismatch".into());
    }
    let mut a = vec![0; format.w * format.h * 3 / 2 * (1 + usize::from(format.bits > 8))];
    let mut b = vec![0; a.len()];
    let (mut total, mut count) = (0.0, 0u64);
    println!("kind,index,ssimulacra2");
    for i in 0u64.. {
        match (next(&mut original, &mut a)?, next(&mut coded, &mut b)?) {
            (false, false) if count > 0 => {
                println!("video,{i},{}", total / count as f64);
                return Ok(());
            }
            (true, true) => {}
            _ => return Err("empty or incomplete pair".into()),
        }
        if i % 2 == 0 {
            let score = compute_frame_ssimulacra2(format.unpack(&a)?, format.unpack(&b)?)?;
            if !score.is_finite() {
                return Err("nonfinite score".into());
            }
            println!("frame,{i},{score}");
            total += score;
            count += 1;
        }
    }
    Err("video too long".into())
}
