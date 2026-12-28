// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot encode presets` — list the fields of an encoder preset for `splot encode --preset-set`.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, value_parser};
use splot_encode::preset::{
    CoeffLevel, FrameKind, PresetContext, PresetFieldValue, ResolutionClass,
};
use splot_encode::{Preset, PresetParams};

/// Arguments for `splot encode presets`.
#[derive(Args, Debug)]
pub(super) struct PresetsArgs {
    /// Preset to show, 0 to 10.
    #[arg(default_value_t = Preset::default().get(), value_parser = value_parser!(u8).range(0..=i64::from(Preset::MAX)))]
    preset: u8,
}

/// `value` as `--preset-set` accepts it.
fn text(value: PresetFieldValue) -> String {
    match value {
        PresetFieldValue::Bool(value) => u8::from(value).to_string(),
        PresetFieldValue::U8(value) => value.to_string(),
        PresetFieldValue::I8(value) => value.to_string(),
        PresetFieldValue::U16(value) => value.to_string(),
        PresetFieldValue::BoolTriple(values) => values.map(|v| u8::from(v).to_string()).join(","),
        PresetFieldValue::U8Triple(values) => values.map(|v| v.to_string()).join(","),
    }
}

pub(super) fn run(args: &PresetsArgs) -> Result<ExitCode> {
    let params = Preset::new(args.preset)?.params();
    let mut out = String::new();
    writeln!(
        out,
        "Preset {0}. To change a field:\n  \
         splot encode in.y4m -o out.ivf --preset {0} --preset-set FIELD=VALUE\n\n\
         Four values are for key, base, mid and leaf frames. One value sets all four.\n\
         The values are for camera content at 1080p with --crf 20. * marks a field with\n\
         other values at other resolutions or quality levels. Screen content has its own\n\
         values, and --preset-set changes both.",
        args.preset
    )?;
    let mut group = None;
    for field in PresetParams::FIELD_DESCRIPTORS {
        if group != Some(field.group) {
            group = Some(field.group);
            writeln!(out, "\n{}:", field.group.name().replace('_', " "))?;
        }
        let at = |context| text(field.value(params, context));
        let frames = [
            FrameKind::Key,
            FrameKind::Base,
            FrameKind::Mid,
            FrameKind::Leaf,
        ]
        .map(|frame| {
            at(PresetContext {
                frame,
                resolution: ResolutionClass::Hd,
                coeff: CoeffLevel::High,
            })
        });
        let varies = PresetContext::ALL
            .iter()
            .any(|&context| at(context) != frames[context.frame as usize]);
        let value = if frames.iter().all(|value| *value == frames[0]) {
            frames[0].clone()
        } else {
            frames.join(if frames[0].contains(',') { "/" } else { "," })
        };
        let range = field
            .integer_range
            .map_or_else(|| "0..1".to_owned(), |r| format!("{}..{}", r.min, r.max));
        let mark = if varies { "*" } else { " " };
        writeln!(
            out,
            "  {:<26}{mark}{value:<16} {range:<9} {}",
            field.name, field.help
        )?;
    }
    match io::stdout().write_all(out.as_bytes()) {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(ExitCode::SUCCESS),
    }
}
