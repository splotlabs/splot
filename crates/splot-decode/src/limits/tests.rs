// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const MAX: fn(u64) -> DecodeLimitThreshold = DecodeLimitThreshold::Max;

#[test]
fn limits_policies_names_getters_checks_and_errors() {
    use DecodeLimitError as Err;
    use DecodeLimitName as N;
    use DecodeLimitUnit as U;

    let unl = DecodeLimits::default();
    assert_eq!(DecodeOptions::default(), DecodeOptions::DEFAULT);
    assert_eq!(DecodeOptions::default().limits(), DecodeLimits::DEFAULT);
    assert_eq!(unl, DecodeLimits::unlimited());
    assert_eq!(DecodeOptions::default().y4m_frame_rate_override(), None);
    assert_eq!(DecodeOptions::new(unl).limits(), unl);

    let custom = DecodeLimits::unlimited()
        .with_max_input_bytes(MAX(1))
        .with_max_obus(MAX(2))
        .with_max_ivf_frame_records(MAX(3))
        .with_max_frames_to_decode(MAX(4))
        .with_max_output_frames(MAX(5))
        .with_max_frame_width(MAX(6))
        .with_max_frame_height(MAX(7))
        .with_max_luma_samples_per_frame(MAX(8))
        .with_max_decoded_frame_bytes(MAX(9))
        .with_max_reference_slots(MAX(10))
        .with_max_reference_store_bytes(MAX(11))
        .with_max_tile_count(MAX(12))
        .with_max_tile_partition_steps(MAX(13))
        .with_max_tile_payload_bytes(MAX(14))
        .with_max_loop_restoration_source_reads(MAX(15));
    let getters: [fn(DecodeLimits) -> DecodeLimitThreshold; 15] = [
        DecodeLimits::max_input_bytes,
        DecodeLimits::max_obus,
        DecodeLimits::max_ivf_frame_records,
        DecodeLimits::max_frames_to_decode,
        DecodeLimits::max_output_frames,
        DecodeLimits::max_frame_width,
        DecodeLimits::max_frame_height,
        DecodeLimits::max_luma_samples_per_frame,
        DecodeLimits::max_decoded_frame_bytes,
        DecodeLimits::max_reference_slots,
        DecodeLimits::max_reference_store_bytes,
        DecodeLimits::max_tile_count,
        DecodeLimits::max_tile_partition_steps,
        DecodeLimits::max_tile_payload_bytes,
        DecodeLimits::max_loop_restoration_source_reads,
    ];
    let labels = [
        ("max_input_bytes", U::Bytes),
        ("max_obus", U::Count),
        ("max_ivf_frame_records", U::Count),
        ("max_frames_to_decode", U::Count),
        ("max_output_frames", U::Count),
        ("max_frame_width", U::LumaSamples),
        ("max_frame_height", U::LumaSamples),
        ("max_luma_samples_per_frame", U::LumaSamples),
        ("max_decoded_frame_bytes", U::Bytes),
        ("max_reference_slots", U::Count),
        ("max_reference_store_bytes", U::Bytes),
        ("max_tile_count", U::Count),
        ("max_tile_partition_steps", U::Count),
        ("max_tile_payload_bytes", U::Bytes),
        ("max_loop_restoration_source_reads", U::Count),
    ];
    for (i, ((name, get), (lbl, u))) in N::ALL.into_iter().zip(getters).zip(labels).enumerate() {
        assert_eq!((name.as_str(), name.unit()), (lbl, u));
        assert_eq!(get(unl), DecodeLimitThreshold::Unlimited);
        assert_eq!(unl.threshold(name), DecodeLimitThreshold::Unlimited);
        assert_eq!(DecodeLimits::zero().threshold(name), MAX(0));
        let exp = MAX(i as u64 + 1);
        assert_eq!((get(custom), custom.threshold(name)), (exp, exp));
    }
    assert_eq!((U::Bytes.as_str(), U::Count.as_str()), ("bytes", "count"));
    assert_eq!(U::LumaSamples.as_str(), "luma_samples");
    assert_eq!(N::MaxTilePayloadBytes.to_string(), "max_tile_payload_bytes");
    assert_eq!(DecodeLimitOp::Mul.to_string(), "mul");

    let chk = DecodeLimitCheck::new;
    let exc = |n, m, a| Err::LimitExceeded {
        check: chk(n, MAX(m), a),
    };
    let (wl, zl) = (unl.with_max_frame_width(MAX(10)), unl.with_max_obus(MAX(0)));
    assert!(
        wl.check(N::MaxFrameWidth, 9).is_allowed() && !wl.check(N::MaxFrameWidth, 11).is_allowed()
    );
    assert!(zl.check(N::MaxObus, 0).is_allowed() && !zl.check(N::MaxObus, 1).is_allowed());
    assert!(unl.check(N::MaxInputBytes, u64::MAX).is_allowed());
    assert_eq!(
        wl.ensure(N::MaxFrameWidth, 10),
        Ok(chk(N::MaxFrameWidth, MAX(10), 10))
    );
    assert_eq!(
        wl.ensure(N::MaxFrameWidth, 11),
        Err(exc(N::MaxFrameWidth, 10, 11))
    );

    let bl = unl.with_max_input_bytes(MAX(100));
    assert_eq!(
        bl.ensure_mul(N::MaxInputBytes, 6, 7),
        Ok(chk(N::MaxInputBytes, MAX(100), 42))
    );
    let ovf = Err::ArithmeticOverflow {
        name: N::MaxInputBytes,
        op: DecodeLimitOp::Mul,
        left: u64::MAX,
        right: 2,
    };
    assert_eq!(bl.ensure_mul(N::MaxInputBytes, u64::MAX, 2), Err(ovf));
    assert_eq!(
        bl.ensure_mul(N::MaxInputBytes, 11, 10),
        Err(exc(N::MaxInputBytes, 100, 110))
    );

    let al = unl.with_max_input_bytes(MAX(42));
    assert_eq!(al.ensure_allocation_len(N::MaxInputBytes, 42), Ok(42));
    assert_eq!(
        al.ensure_allocation_len(N::MaxInputBytes, 43),
        Err(exc(N::MaxInputBytes, 42, 43))
    );
    let big = isize::MAX as u64 + 1;
    let host = Err::HostAllocationTooLarge {
        name: N::MaxInputBytes,
        actual: big,
    };
    assert_eq!(unl.ensure_allocation_len(N::MaxInputBytes, big), Err(host));

    let exp = exc(N::MaxInputBytes, 3, 4);
    assert_eq!(
        unl.with_max_input_bytes(MAX(3)).ensure(N::MaxInputBytes, 4),
        Err(exp)
    );
    assert_eq!(
        (exp.name(), exp.actual(), exp.op()),
        (N::MaxInputBytes, Some(4), None)
    );
    assert_eq!(
        (
            exp.check().map(DecodeLimitCheck::actual),
            exp.left(),
            exp.right()
        ),
        (Some(4), None, None)
    );
    for e in [exp, ovf, host] {
        assert!(!e.to_string().contains(concat!("decode/", "resource-limit")));
    }
    assert_ne!(
        core::any::type_name::<Err>(),
        core::any::type_name::<crate::DecodeDiagnostic>()
    );
}
