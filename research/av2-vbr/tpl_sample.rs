// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::fs::File;
use std::io::{BufReader, BufWriter, Seek, Write};

use splot_encode::ivf::IvfWriter;
use splot_encode::trace::FrameOutcome;
use splot_encode::y4m::Y4mReader;
use splot_encode::{
    BitDepth, Config, DecisionEvent, DecisionKind, DecisionTraceRequest, DecisionTraceStatus,
    Encoder, FirstPass, FrameType, PlaneRect, Preset, RateControlMode, SourceFrame, ThreadCount,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn read(
    mut reader: Y4mReader<BufReader<&File>>,
    config: &Config,
    force: u64,
    mut accept: impl FnMut(SourceFrame) -> Result<()>,
) -> Result<()> {
    let n = config.frame_count_hint.ok_or("no length")?;
    for index in 0..n {
        let planes = reader.read_frame()?.ok_or("short stream")?;
        let source = SourceFrame::new(config, index, planes)?;
        accept(if index == force {
            source.with_key_frame()
        } else {
            source
        })?;
    }
    if reader.read_frame()?.is_some() {
        return Err("extra picture".into());
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [
        path,
        frames,
        rate,
        preset,
        aq,
        prediction,
        forced,
        threads,
        trace,
    ] = args.as_slice()
    else {
        return Err("expected input count kbps preset AQ ra|ld forced-key threads on|off".into());
    };
    let n: u64 = frames.parse()?;
    let force: u64 = forced.parse()?;
    if n > 256 || n < 2 || !(1..n).contains(&force) {
        return Err("expected a short clip and an interior key".into());
    }
    let input = File::open(path)?;
    let mut stream = &input;
    let first = Y4mReader::new(BufReader::new(stream))?;
    let hdr = first.header();
    let mut config = Config::new(hdr.width, hdr.height);
    config.chroma = hdr.format;
    config.bit_depth = match hdr.bit_depth {
        8 => BitDepth::Eight,
        10 => BitDepth::Ten,
        _ => return Err("expected 8 or 10 bits".into()),
    };
    config.content = hdr.content_description();
    config.frame_rate = hdr.frame_rate;
    config.frame_count_hint = Some(n);
    config.keyint = 120u32.try_into()?;
    config.preset = Preset::new(preset.parse()?)?;
    config.threads = ThreadCount::from(threads.parse::<usize>()?);
    config.rate_control = RateControlMode::Vbr {
        bitrate_kbps: rate.parse()?,
    };
    if prediction == "ld" {
        for field in ["mini_gop_size", "bitrate_mini_gop_size", "lookahead_frames"] {
            config.preset_overrides.push((field.to_owned(), "1".into()));
        }
    } else if prediction != "ra" {
        return Err("prediction structure".into());
    }
    config
        .preset_overrides
        .push(("xpsnr_aq".into(), aq.clone()));
    let mut pass = FirstPass::new(&config)?;
    read(first, &config, force, |frame| Ok(pass.send_frame(frame)?))?;
    let mut final_config = config.clone();
    final_config.first_pass = pass.finish()?;
    if final_config.first_pass.len() != n as usize {
        return Err("first pass length".into());
    }
    let mut weights = BufWriter::new(File::create_new("weights.csv")?);
    writeln!(weights, "display,weight")?;
    for (index, bits) in final_config.first_pass.iter().enumerate() {
        writeln!(weights, "{index},{bits}")?;
    }
    weights.flush()?;
    let mut out = IvfWriter::new(BufWriter::new(File::create_new("out.ivf")?), &config)?;
    let mut encoder = Encoder::new(final_config)?;
    if trace == "on" {
        let req = DecisionTraceRequest::new(0..n, 65536, 16 << 20)
            .with_region(PlaneRect::new(0, 0, 1, 1)?)
            .with_kind(DecisionKind::CommittedBlocks);
        encoder.start_decision_trace(req);
    } else if trace != "off" {
        return Err("trace on or off".into());
    }
    let mut packets = 0;
    let mut drain = |enc: &mut Encoder| -> Result<()> {
        while let Some(packet) = enc.receive_packet()? {
            if packet.pts != packets
                || packet.display_index != packets
                || (packet.pts == force && packet.frame_type != FrameType::Key)
            {
                return Err("unexpected packet time or missing forced key".into());
            }
            packets += 1;
            out.write_packet(&packet)?;
        }
        Ok(())
    };
    stream.rewind()?;
    read(
        Y4mReader::new(BufReader::new(stream))?,
        &config,
        force,
        |frame| {
            encoder.send_frame(frame)?;
            drain(&mut encoder)
        },
    )?;
    encoder.flush()?;
    drain(&mut encoder)?;
    out.finish()?.flush()?;
    if packets != n {
        return Err("incomplete flush".into());
    }
    if trace == "off" {
        return Ok(());
    }
    let capture = encoder.take_decision_trace().ok_or("missing capture")?;
    if capture.status != DecisionTraceStatus::Complete || capture.dropped_events != 0 {
        return Err("trace truncated".into());
    }
    let mut rows = BufWriter::new(File::create_new("decisions.csv")?);
    writeln!(
        rows,
        "display,order,key,layer,attempt,committed,packet,bits,offset,q,sb_q,lambda_q16"
    )?;
    let mut events = capture.events.iter().peekable();
    while let Some(event) = events.next() {
        let DecisionEvent::Frame(a) = event else {
            return Err("orphan search".into());
        };
        let mut sample = None;
        while let Some(event) = events.next_if(|item| !matches!(item, DecisionEvent::Frame(_))) {
            if let DecisionEvent::Superblock(sb) = event {
                if sample.replace((sb.qindex, sb.lambda_q16)).is_some() {
                    return Err("multiple sampled superblocks".into());
                }
            }
        }
        let packet = match a.outcome {
            FrameOutcome::Committed(d) => Some(d.packet),
            FrameOutcome::Recoded => None,
            _ => return Err("unknown outcome".into()),
        };
        let plan = a.plan;
        let (q, lambda) = sample.map_or((String::new(), String::new()), |(q, lambda)| {
            (q.to_string(), lambda.to_string())
        });
        writeln!(
            rows,
            "{},{},{},{},{},{},{},{},{},{},{q},{lambda}",
            plan.display_index,
            plan.frame_index,
            u8::from(plan.frame_type == FrameType::Key),
            plan.layer,
            a.attempt,
            u8::from(packet.is_some()),
            packet.map(|i| i.to_string()).unwrap_or_default(),
            a.bits,
            plan.qindex_offset,
            a.qindex
        )?;
    }
    rows.flush()?;
    Ok(())
}
