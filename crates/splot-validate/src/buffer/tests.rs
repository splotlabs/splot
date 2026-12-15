// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Three 64×64 I420 frames, Y = 16 + (x + y + 3i) % 200, U = V = 128.
//! For 10-bit, multiply every sample by four and add one. Splot v0.8.0
//! reads Y4M F25:1 Ip A1:1 C420jpeg or C420p10 with this command.
//! `splot encode in.y4m -o out.av2 --output-format annexb --timing-info --decoder-model --level 2.0 --rc cbr --bitrate 200 --initial-buffer 500 --preset 9 --threads 1 --low-delay`

//! Annex B group sizes with length fields are 156/32/23 and 269/21/21 bytes.
//! At 1,500,000 bits/s each arrival ends at cumulative bits / 1,500,000.
//! Level 2.0 gives 4,096 / 5,529,600 = 1/1,350 s from removal to output.
//! IVF headers have no effect. Equal-time tests use 750,000 bits in 0.5 s.

use super::*;
use EventKind::{Deferred, FirstBit, LastBit, Output, Removal, Underflow};

const EIGHT: &[u8] = include_bytes!("../../../../tests/fixtures/schedule-420-8bit.av2");
const TEN: &[u8] = include_bytes!("../../../../tests/fixtures/schedule-420-10bit.av2");

const LIMITS: crate::ValidationLimits = crate::ValidationLimits {
    max_unit_bytes: 4096,
    max_obus: 64,
    max_diagnostics: 0,
};

#[test]
fn timing_and_byte_boundaries_come_from_the_stream() {
    for (bytes, sizes, prefixes) in [
        (EIGHT, [151, 29, 20], [5, 3, 3]),
        (TEN, [263, 18, 18], [6, 3, 3]),
    ] {
        let rows = input::collect(bytes, LIMITS, || false).unwrap();
        assert_eq!(rows.len(), 3);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parameters, LEVEL);
            assert_eq!(row.group.coded_bits, (sizes[i] + prefixes[i]) * 8);
            assert_eq!(row.group.prefix_bits, prefixes[i] * 8);
            assert_eq!(row.group.removal_time, i as u32);
            assert_eq!(row.group.luma_samples, 4096);
        }
    }
}

const LEVEL: Parameters = Parameters {
    layer: 0,
    bit_rate: 1_500_000,
    decode_rate: 5_529_600,
    time_scale: 25,
    decode_tick: 1,
    display_interval: 1,
    decoder_delay: 45_000,
    encoder_delay: 45_000,
    low_delay: false,
    initial_display_delay_minus_1: 0,
};

fn group(removal_time: u32, bits: u64) -> Group {
    Group {
        sequence: 3,
        content: 37,
        timing: 50,
        frame: 53,
        temporal: 0,
        embedded: 0,
        coded_bits: bits,
        prefix_bits: 0,
        removal_time,
        random_access: removal_time == 0,
        luma_samples: 4096,
    }
}

#[test]
fn equality_at_the_removal_boundary_includes_the_last_bit() {
    let schedule = LEVEL
        .schedule(vec![group(0, 750_000), group(1, 60_000)])
        .unwrap();
    assert_eq!(schedule.ticks_per_second, 3_456_000_000);
    assert_eq!(schedule.units_per_bit, 2304);
    let expected = [
        (0, FirstBit, 0, 0, 0),
        (0, LastBit, 1_728_000_000, 1_728_000_000, 1_728_000_000),
        (0, Removal, 1_728_000_000, 1_728_000_000, 0),
        (1, FirstBit, 1_728_000_000, 0, 0),
        (0, Output, 1_730_560_000, 2_560_000, 2_560_000),
        (1, LastBit, 1_866_240_000, 138_240_000, 138_240_000),
        (1, Removal, 1_866_240_000, 138_240_000, 0),
        (1, Output, 1_868_800_000, 0, 0),
    ];
    assert_eq!(schedule.events.len(), expected.len());
    for (event, (group, kind, time, before, after)) in schedule.events.iter().zip(expected) {
        assert_eq!(
            *event,
            BufferEvent {
                group,
                kind,
                time,
                before,
                after,
                overflow: false
            }
        );
    }
}

#[test]
fn late_group_stops_strict_arrival_and_waits_in_low_delay() {
    let groups = vec![group(0, 750_008)];
    let strict = LEVEL.schedule(groups.clone()).unwrap();
    let failure = strict.events.last().unwrap();
    assert_eq!(failure.kind, Underflow);
    assert_eq!(failure.before, 750_000 * 2304);
    assert_eq!(failure.after, failure.before);
    let delayed = Parameters {
        low_delay: true,
        ..LEVEL
    }
    .schedule(groups)
    .unwrap();
    assert_eq!(delayed.events[1].kind, Deferred);
    assert_eq!(delayed.events[2].kind, LastBit);
    assert_eq!(delayed.events[3].kind, Removal);
    assert_eq!(delayed.events[3].time, 1_797_120_000);
    assert_eq!(delayed.events[3].after, 0);
}

#[test]
fn capacity_is_inclusive_and_checked_before_removal() {
    let params = Parameters {
        decoder_delay: 90_000,
        ..LEVEL
    };
    let schedule = params
        .schedule(vec![group(0, 750_000), group(13, 1_500_008)])
        .unwrap();
    let peak = schedule.events.iter().find(|e| e.overflow).unwrap();
    assert_eq!((peak.group, peak.kind), (1, LastBit));
    assert_eq!(peak.before, 1_500_008 * 2304);
    let full = params.schedule(vec![group(0, 1_500_000)]).unwrap();
    assert!(!full.events.iter().any(|e| e.overflow));
}

#[test]
fn checked_large_clocks_and_removal_origins() {
    let mut rap = group(25, 8);
    rap.random_access = true;
    let s = LEVEL.schedule(vec![group(0, 8), rap, group(1, 8)]).unwrap();
    let times: Vec<_> = s
        .events
        .iter()
        .filter(|e| e.kind == Removal)
        .map(|e| e.time)
        .collect();
    assert_eq!(times, [1_728_000_000, 5_184_000_000, 5_322_240_000]);
    assert_eq!(
        LEVEL.schedule(vec![group(0, 8), group(0, 8)]),
        Err(ModelError::InvalidOrder)
    );
    let large = Parameters {
        time_scale: u32::MAX,
        decode_tick: u32::MAX,
        display_interval: u64::MAX,
        ..LEVEL
    };
    let schedule = large.schedule(vec![group(0, 8), group(1, 8)]).unwrap();
    assert!(schedule.events.last().unwrap().time > u128::from(u64::MAX));
}

#[test]
fn container_headers_and_timestamps_do_not_supply_model_bits_or_time() {
    use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
    let mut wrapped = Vec::new();
    write_ivf_header(
        &mut wrapped,
        &IvfHeader::new(*b"AV02", 64, 64, 1001, 30_000, 3),
    )
    .unwrap();
    for (i, frame) in [&EIGHT[..156], &EIGHT[156..188], &EIGHT[188..]]
        .into_iter()
        .enumerate()
    {
        write_ivf_frame(&mut wrapped, i as u64 * 70, frame).unwrap();
    }
    let rows = input::collect(wrapped.as_slice(), LIMITS, || false).unwrap();
    assert_eq!(rows.len(), 3);
    for (i, (frame, brt, bytes)) in [(97, 94, 156), (218, 215, 32), (262, 259, 23)]
        .into_iter()
        .enumerate()
    {
        let row = &rows[i];
        assert_eq!(row.parameters, LEVEL);
        assert_eq!((row.group.frame, row.group.timing), (frame, brt));
        assert_eq!(row.group.coded_bits, bytes * 8);
    }
}

#[test]
fn timing_is_not_fabricated_on_early_exit() {
    let bad = input::collect(&EIGHT[..210], LIMITS, || false);
    assert_eq!(bad.err(), Some(ModelError::Malformed));
    let limits = crate::ValidationLimits {
        max_obus: 6,
        ..LIMITS
    };
    assert_eq!(
        input::collect(EIGHT, limits, || false).err(),
        Some(ModelError::Limit)
    );
    let mut polls = 0;
    assert_eq!(
        input::collect(TEN, LIMITS, || {
            polls += 1;
            polls > 5
        })
        .err(),
        Some(ModelError::Cancelled)
    );
    let mut no_timing = EIGHT.to_vec();
    no_timing.drain(49..52);
    assert_eq!(
        input::collect(no_timing.as_slice(), LIMITS, || false).err(),
        Some(ModelError::MissingTiming)
    );
}

/// Replace seq_decoder_model_info (bits 118..181) of the first 8-bit sequence.
/// Its OBU starts at bit 24 and its trailing marker is at bit 281.
fn first_unit_with_delay(delay: u32, low_delay: bool) -> Vec<u8> {
    let bit = |i: usize| (EIGHT[i / 8] >> (7 - i % 8)) & 1;
    let mut writer = splot_core::write::BitWriter::new();
    for i in 24..118 {
        writer.write_bit(bit(i)).unwrap();
    }
    writer.write_uvlc(delay).unwrap();
    writer.write_uvlc(90_000 - delay).unwrap();
    writer.write_bit(u8::from(low_delay)).unwrap();
    for i in 181..=281 {
        writer.write_bit(bit(i)).unwrap();
    }
    writer.align_to_byte();
    let unit = &EIGHT[..156];
    let coded = writer.into_bytes();
    let mut unit = unit.to_vec();
    unit.splice(
        2..36,
        std::iter::once(u8::try_from(coded.len()).unwrap()).chain(coded),
    );
    unit
}

#[test]
fn changed_model_at_a_closed_loop_key_uses_new_parameters() {
    assert_eq!(first_unit_with_delay(45_000, false), &EIGHT[..156]);
    let mut bytes = EIGHT.to_vec();
    bytes.extend(first_unit_with_delay(30_000, false));
    let rows = input::collect(bytes.as_slice(), LIMITS, || false).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2].parameters.decoder_delay, 45_000);
    assert_eq!(rows[3].parameters.decoder_delay, 30_000);
    assert_eq!(rows[3].group.sequence, 214);
    assert!(rows[3].group.random_access);
}

#[test]
fn three_group_schedule_matches_the_hand_calculation() {
    for (bytes, sizes) in [(EIGHT, [1248_u128, 256, 184]), (TEN, [2152, 168, 168])] {
        let runs = simulate(bytes, 4096, 64, || false).unwrap();
        assert_eq!(runs.len(), 1);
        let s = &runs[0];
        assert_eq!(s.events.len(), 12);
        let [a, b, c] = sizes;
        let expected = [
            (0, FirstBit, 0, 0, 0),
            (0, LastBit, a * 2304, a, a),
            (1, FirstBit, a * 2304, a, a),
            (1, LastBit, (a + b) * 2304, a + b, a + b),
            (2, FirstBit, (a + b) * 2304, a + b, a + b),
            (2, LastBit, (a + b + c) * 2304, a + b + c, a + b + c),
            (0, Removal, 1_728_000_000, a + b + c, b + c),
            (0, Output, 1_730_560_000, b + c, b + c),
            (1, Removal, 1_866_240_000, b + c, c),
            (1, Output, 1_868_800_000, c, c),
            (2, Removal, 2_004_480_000, c, 0),
            (2, Output, 2_007_040_000, 0, 0),
        ];
        for (e, (group, kind, time, before, after)) in s.events.iter().zip(expected) {
            assert_eq!(
                *e,
                BufferEvent {
                    group,
                    kind,
                    time,
                    before: before * 2304,
                    after: after * 2304,
                    overflow: false
                }
            );
        }
    }
}

#[test]
fn reset_starts_a_new_clock_and_incomplete_context_is_explicit() {
    let second = first_unit_with_delay(30_000, false);
    let joined = [EIGHT, second.as_slice()].concat();
    let runs = simulate(joined.as_slice(), 4096, 64, || false).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].events[0].before, 0);
    assert_eq!(runs[1].events[0].time, 0);
    assert_eq!(runs[1].events[2].time, 1_152_000_000);
    let invalid = first_unit_with_delay(0, false);
    assert_eq!(
        simulate(invalid.as_slice(), 4096, 64, || false),
        Err(ModelError::InvalidDelay)
    );
}

#[test]
fn stream_underflow_and_low_delay_overflow_keep_the_source_locator() {
    let strict = first_unit_with_delay(1, false);
    let runs = simulate(strict.as_slice(), 4096, 64, || false).unwrap();
    let failure = runs[0].events.last().unwrap();
    assert_eq!(failure.kind, Underflow);
    assert_eq!(failure.before, 38_400);
    assert_eq!(runs[0].groups[failure.group].sequence, 3);

    let mut delayed = first_unit_with_delay(45_000, true);
    let mut padded = splot_core::write::BitWriter::new();
    padded.write_leb128(187_500).unwrap();
    let mut padding = padded.into_bytes();
    padding.push(25 << 2);
    padding.resize(padding.len() + 187_498, 0);
    padding.push(0x80);
    delayed.splice(52..52, padding);
    let runs = simulate(delayed.as_slice(), 200_000, 64, || false).unwrap();
    let events = &runs[0].events;
    assert_eq!(events[1].kind, Deferred);
    assert_eq!(events[2].kind, LastBit);
    assert_eq!(events[2].before, 1_501_272 * 2304);
    assert!(events[2].overflow);
    assert_eq!(events[3].kind, Removal);
    assert_eq!(events[3].time, 3_594_240_000);
    assert_eq!(events[3].after, 0);
}
