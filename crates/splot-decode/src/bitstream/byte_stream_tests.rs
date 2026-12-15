// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::{DecodeLimitThreshold, DecodeSourceIssueKind, DecodeUnsupportedReason};
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn units(bytes: &[u8], opts: &DecodeOptions) -> Result<(Vec<(u64, usize)>, usize)> {
    let mut src = ReaderUnits::new(bytes, opts.limits());
    let (mut bufs, mut seen) = (Vec::new(), Vec::new());
    while let Some(u) = src.next_unit(&mut bufs)? {
        let mut obus = Vec::new();
        runtime_obus(unit_obus(u.bytes.view()), &mut obus)?;
        seen.push((u.bytes.view().base(), obus.len()));
    }
    Ok((seen, bufs.len()))
}
fn ivf(frames: &[(u64, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let hdr = IvfHeader::new(*b"AV02", 16, 16, 24, 1, frames.len() as u32);
    write_ivf_header(&mut out, &hdr).unwrap();
    for &(ts, d) in frames {
        write_ivf_frame(&mut out, ts, d).unwrap();
    }
    out
}
fn large_cnt(bufs: &[Arc<Vec<u8>>], min: usize) -> usize {
    bufs.iter().filter(|b| b.capacity() >= min).count()
}
fn lim_o(f: impl FnOnce(DecodeLimits) -> DecodeLimits) -> DecodeOptions {
    DecodeOptions::new(f(DecodeLimits::unlimited()))
}

#[test]
fn ivf_annex_b_unit_reading_limits_and_scratch_trimming() {
    let (def, max) = (DecodeOptions::default(), DecodeLimitThreshold::Max);
    let ivf3 = ivf(&[(0, &[1, 8, 1, 4]), (1, &[]), (2, &[1, 16])]);
    eqs! { units(&ivf3, &def).unwrap() => (vec![(44, 2), (72, 1)], 1); }
    let ivf2 = ivf(&[(7, &[1, 8]), (8, &[1, 4])]);
    let mut src = ReaderUnits::new(ivf2.as_slice(), DecodeLimits::unlimited());
    let spare = Vec::with_capacity(64);
    let (sptr, mut bufs) = (spare.as_ptr(), vec![Arc::new(spare)]);
    let (u0, u1) = (
        src.next_unit(&mut bufs).unwrap().unwrap(),
        src.next_unit(&mut bufs).unwrap().unwrap(),
    );
    eqs! {
        (u0.bytes.view().bytes(), u1.bytes.view().bytes()) => (&[1, 8][..], &[1, 4][..]);
        (u1.bytes.view().bytes().as_ptr(), bufs.len()) => (sptr, 2);
    }
    let (delim, pay) = ([1u8, 8], [1u8, 4]);
    let ab = [delim.as_slice(), &pay, &pay, &delim, &pay, &delim].concat();
    eqs! { units(&ab, &def).unwrap().0 => [(0, 3), (6, 2), (10, 1)]; }
    ok! { matches!(units(&[], &def).unwrap_err(), DecodeError::UnsupportedFeature { .. }); units(&ivf(&[]), &def).unwrap().0.is_empty(); }
    let lim_b = lim_o(|l| l.with_max_input_bytes(max(2)));
    let ivf_in = ivf(&[(0, &[1, 8, 1, 4])]);
    for bytes in [ivf_in.as_slice(), &[1, 8, 5, 16][..]] {
        ok! { matches!(units(bytes, &lim_b).unwrap_err(), DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxInputBytes); }
    }
    let lim_obu = lim_o(|l| l.with_max_obus(max(1)));
    let lim_fr = lim_o(|l| l.with_max_frames_to_decode(max(1)));
    ok! {
        matches!(plan_byte_stream(&[1, 8, 5, 16], &lim_obu).unwrap_err(), DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxObus);
        matches!(plan_byte_stream(&[2, 0xD0, 3, 1, 8], &lim_obu).unwrap_err(), DecodeError::UnsupportedStructure { unsupported } if unsupported.reason() == DecodeUnsupportedReason::InvalidLayerScope);
    }
    for bytes in [[1, 0x14, 5, 0x10], [1, 0x1D, 5, 0x10]] {
        ok! { matches!(plan_byte_stream(&bytes, &def).unwrap_err(), DecodeError::MalformedSource { issue } if issue.kind() == DecodeSourceIssueKind::AnnexBParseError); }
    }
    for bytes in [&[1, 0x10, 1, 0x10, 5, 0x10][..], &[1, 0x10, 1, 0x38]] {
        ok! { matches!(plan_byte_stream(bytes, &lim_fr).unwrap_err(), DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxFramesToDecode); }
    }
    let (kf, sm, md) = (
        vec![0xAA; 512 * 1024],
        vec![0x11; 8 * 1024],
        vec![0x22; 12 * 1024],
    );
    let mut bufs = Vec::new();
    let k0 = fill_buffer(&mut bufs, &kf);
    let kptr = k0.as_ptr();
    let (ia, ib, ic) = (
        fill_buffer(&mut bufs, &sm),
        fill_buffer(&mut bufs, &sm),
        fill_buffer(&mut bufs, &sm),
    );
    drop((k0, ia));
    let (reused, k1) = (fill_buffer(&mut bufs, &md), fill_buffer(&mut bufs, &kf));
    ok! { reused.as_ptr() != kptr; k1.as_ptr() == kptr; }
    drop((ib, ic, reused, k1));
    eqs! { large_cnt(&bufs, kf.len()) => 1; }
    let (oa, ob) = (fill_buffer(&mut bufs, &kf), fill_buffer(&mut bufs, &kf));
    drop((oa, ob));
    let _s = fill_buffer(&mut bufs, &sm);
    eqs! { large_cnt(&bufs, kf.len()) => 1; }
    let mut two = Vec::new();
    let (b0, b1) = (fill_buffer(&mut two, &kf), fill_buffer(&mut two, &kf));
    eqs! { two.len() => 2; }
    drop((b0, b1));
    let _live = fill_buffer(&mut two, &sm);
    eqs! { large_cnt(&two, kf.len()) => 1; }
    let (kf_i, it_i) = (vec![1; 512 * 1024], vec![1; 128]);
    let seq: Vec<_> = [true, true, false, false, true, false, false]
        .into_iter()
        .enumerate()
        .map(|(i, k)| (i as u64, if k { &kf_i[..] } else { &it_i[..] }))
        .collect();
    let data = ivf(&seq);
    let mut src = ReaderUnits::new(data.as_slice(), DecodeLimits::unlimited());
    let (mut b2, mut prev) = (Vec::new(), None);
    while let Some(u) = src.next_unit(&mut b2).unwrap() {
        drop(prev.replace(u));
    }
    drop(prev);
    assert!(large_cnt(&b2, kf_i.len()) <= 1);
    let mut scr = InputScratch::default();
    let (r0, r1) = (
        fill_buffer(&mut scr.records, &kf),
        fill_buffer(&mut scr.records, &kf),
    );
    eqs! { scr.records.len() => 2; }
    drop((r0, r1));
    scr.last_record_bytes = kf.len();
    scr.trim_idle();
    ok! { scr.records.iter().all(|buf| buf.capacity() >= kf.len()); }
    scr.last_record_bytes = 128;
    scr.trim_idle();
    ok! { scr.records.iter().all(|buf| buf.capacity() == 0); }
    let (cap, mut s2) = ((16 << 20) + 1, InputScratch::default());
    let live = Arc::new(Vec::with_capacity(cap));
    s2.records.push(Arc::clone(&live));
    s2.obus
        .reserve(oversize_threshold(0) / size_of::<ObuEnvelope<'_>>() + 1);
    s2.selected.reserve(8);
    s2.trim_idle();
    ok! { s2.obus.capacity() == 0; s2.selected.capacity() >= 8; live.capacity() >= cap; }
    drop(live);
    s2.trim_idle();
    eqs! { s2.records[0].capacity() => 0; }
}
