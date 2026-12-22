// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! HDR source and lifetime checks on two 10-bit embedded layers.
#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use common::{obu_type, units};
use splot_parser::splot_core::span::ByteOffset;
use splot_parser::splot_core::types::{
    EmbeddedLayerId as M, ExtendedLayerId as X, ObuType, TemporalLayerId as T,
};
use splot_parser::{HdrMetadata, HdrStatus::*, HdrUncertainty as Reason, Parser};

const CI: [u8; 4] = [3, 0x60, 0x60, 0x44];
const CANCEL: [u8; 5] = [4, 0x20, 0x29, 1, 0x80];
fn light(mode: u8) -> [u8; 9] {
    [8, 0x20, mode, 1, 3, 232, 1, 144, 0x80]
}

fn stream() -> Vec<Vec<Vec<u8>>> {
    let mut stream = units("syn-mlayer2-reproducible-10bit.obu");
    assert_eq!(obu_type(&stream[0][3]), ObuType::ClosedLoopKey);
    stream[0].insert(3, CI.to_vec());
    stream
}
fn query(p: &Parser, m: u8) -> HdrMetadata {
    p.hdr_metadata(X::BASE, M::from_bits(m), T::BASE)
}
fn observe(p: &mut Parser, unit: &[Vec<u8>], offset: u64) {
    for obu in p.obus(&unit.concat(), ByteOffset::new(offset)) {
        obu.unwrap();
    }
    p.end_temporal_unit();
}

#[test]
fn source_group_override_and_reset() {
    let mut units = stream();
    let mut group = vec![
        54, 0x24, 0, 2, 1, 8, 4, 0x64, 0, 1, 3, 232, 1, 144, 2, 8, 24, 0x64, 0, 1,
    ];
    for v in [13250u16, 34500, 7500, 3000, 34000, 16000, 15635, 16450] {
        group.extend(v.to_be_bytes());
    }
    group.extend(10_000_000u32.to_be_bytes());
    group.extend(50u32.to_be_bytes());
    group.extend([1, 8, 4, 0x64, 0, 2, 2, 188, 1, 44, 0x80]);
    let mut p = Parser::with_hdr_metadata();
    units[0].insert(4, group);
    observe(&mut p, &units[0], 1000);
    for (m, index, expected) in [(0, 0, (1000, 400)), (1, 2, (700, 300))] {
        let hdr = query(&p, m);
        let Effective(c) = hdr.content_light else {
            panic!("{hdr:?}")
        };
        let Effective(d) = hdr.mastering_display else {
            panic!("{hdr:?}")
        };
        assert_eq!(c.light_bounds(), [Some(expected.0), Some(expected.1)]);
        assert_eq!(d.luminance_codes(), [Some(50), Some(10_000_000)]);
        assert_eq!(d.chromaticities()[3], [Some(15635), Some(16450)]);
        assert_eq!(
            (c.origin.offset.get(), c.origin.size, c.origin.group_index),
            (1038, 54, Some(index))
        );
        assert_eq!(
            (c.inherited_from, c.origin.mlayer_map),
            (None, Some(1 << m))
        );
        assert_eq!(
            (d.origin.group_index, d.inherited_from),
            (Some(1), (m == 1).then_some(M::BASE))
        );
        assert_eq!(
            (d.value.luminance_max, d.value.luminance_min),
            (10_000_000, 50)
        );
    }
    let before = query(&p, 1);
    observe(&mut p, &units[1], 2000);
    assert_eq!(query(&p, 1), before);
    observe(&mut p, &stream()[0], 3000);
    assert_eq!(
        query(&p, 1),
        HdrMetadata {
            content_light: Absent,
            mastering_display: Absent
        }
    );
}

#[test]
fn cancellation_and_frame_lifetime() {
    for mode in [0x20, 0x21, 0x22] {
        let mut units = stream();
        units[0].insert(4, light(mode).to_vec());
        let mut p = Parser::with_hdr_metadata();
        observe(&mut p, &units[0], 0);
        let first = query(&p, 1).content_light;
        assert!(
            matches!(first,Effective(d) if d.inherited_from==Some(M::BASE)),
            "{first:?}"
        );
        p.end_temporal_unit();
        assert_eq!(query(&p, 1).content_light, first);
        observe(&mut p, &units[1], 1000);
        assert_eq!(
            query(&p, 1).content_light,
            if mode == 0x22 { Absent } else { first }
        );
        units[2].insert(1, CANCEL.to_vec());
        observe(&mut p, &units[2], 2000);
        assert_eq!(
            query(&p, 1).content_light,
            if mode == 0x20 { first } else { Absent }
        );
        p.reset();
        assert!(matches!(
            query(&p, 1).content_light,
            Unresolved {
                reason: Reason::Context,
                ..
            }
        ));
        observe(&mut p, &units[0], 0);
        assert_eq!(query(&p, 1).content_light, first);
    }
}

#[test]
fn unresolved_declarations_keep_their_own_source() {
    for (mode, reason) in [
        (1, Reason::ExternalScope),
        (0x24, Reason::Reserved),
        (0x41, Reason::Reserved),
        (0x23, Reason::Enhanced),
    ] {
        let mut units = stream();
        units[0].insert(4, light(0x21).to_vec());
        units[0].insert(5, light(mode).to_vec());
        let mut p = Parser::with_hdr_metadata();
        observe(&mut p, &units[0], 0);
        let Unresolved {
            reason: r,
            declaration: Some(d),
        } = query(&p, 0).content_light
        else {
            panic!()
        };
        assert_eq!(
            (r, d.origin.offset.get(), d.value.max_cll),
            (reason, 47, 1000)
        );
        assert_eq!(query(&p, 0).mastering_display, Absent);
    }
}

#[test]
fn malformed_and_excess_input_do_not_leak_prior_values() {
    for (bytes, reason) in [
        (
            vec![6, 0x20, 0x21, 1, 3, 232, 0x80],
            Reason::Malformed(ByteOffset::new(1003)),
        ),
        (
            light(0x21).repeat(1025),
            Reason::Limit(ByteOffset::new(1003 + 1024 * 9)),
        ),
    ] {
        let mut units = stream();
        let mut p = Parser::with_hdr_metadata();
        units[0].insert(4, light(0x21).to_vec());
        units[1].insert(1, bytes);
        observe(&mut p, &units[0], 0);
        observe(&mut p, &units[1], 1000);
        observe(&mut p, &units[2], 20000);
        assert_eq!(
            query(&p, 1).content_light,
            Unresolved {
                reason,
                declaration: None
            }
        );
        observe(&mut p, &stream()[0], 30000);
        assert_eq!(query(&p, 0).content_light, Absent);
    }
}

#[test]
fn global_projection_suffix_and_temporal_dependency() {
    let mut p = Parser::with_hdr_metadata();
    let mut stream = units("syn-tlayer2-dependent-10bit.ivf");
    let group = vec![
        19, 0xa4, 31, 0, 0, 1, 16, 4, 0x64, 0, 0, 0, 0, 1, 1, 3, 232, 1, 144, 0x80,
    ];
    stream[0].insert(2, group);
    observe(&mut p, &stream[0], 0);
    let higher = |p: &Parser| {
        p.hdr_metadata(X::BASE, M::BASE, T::from_bits(1))
            .content_light
    };
    let base = query(&p, 0).content_light;
    assert!(
        matches!(base,Effective(d) if d.origin.xlayer_map==Some(1) && d.origin.header.extended_layer_id.is_global()),
        "{base:?}"
    );
    assert_eq!(higher(&p), base);
    let mut suffix = light(0xa2);
    suffix[1] |= 1;
    stream[1].push(suffix.to_vec());
    observe(&mut p, &stream[1], 1000);
    assert_eq!(query(&p, 0).content_light, base);
    assert!(
        matches!(higher(&p),Effective(d) if d.origin.suffix && d.origin.header.temporal_layer_id.get()==1)
    );
    observe(&mut p, &stream[2], 2000);
    assert_eq!(higher(&p), Absent);
    assert_eq!(query(&p, 0).content_light, base);
}

#[test]
fn unspecified_fields_are_independent_and_retain_raw_codes() {
    let mut units = stream();
    let mut display = vec![28, 0x20, 0x21, 2];
    for v in [4u16, 42000, 37000, 42001, 5, 5, 37001, 0] {
        display.extend(v.to_be_bytes());
    }
    display.extend(49_999u32.to_be_bytes());
    display.extend(1u32.to_be_bytes());
    display.push(0x80);
    units[0].insert(4, display);
    units[0].insert(5, vec![8, 0x20, 0x21, 1, 0, 0, 1, 144, 0x80]);
    let mut p = Parser::with_hdr_metadata();
    observe(&mut p, &units[0], 0);
    let hdr = query(&p, 0);
    let (Effective(c), Effective(d)) = (hdr.content_light, hdr.mastering_display) else {
        panic!("{hdr:?}")
    };
    assert_eq!(c.light_bounds(), [None, Some(400)]);
    assert_eq!(d.luminance_codes(), [Some(1), None]);
    assert_eq!(d.value.luminance_max, 49_999);
    assert_eq!(
        d.chromaticities(),
        [
            [None, Some(42000)],
            [Some(37000), None],
            [Some(5), Some(5)],
            [None, None]
        ]
    );
}
