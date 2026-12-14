// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

macro_rules! repro {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../tests/conformance/vectors/valid/",
            $name
        ))
    };
}

#[test]
fn independently_encoded_msdo_and_ops_components_match_avm() {
    let cases: [(&[u8], BitDepth, &[u8], &str); 3] = [
        (
            repro!("syn-msdo-reproducible-two-streams-8bit.obu"),
            BitDepth::Eight,
            &[3, 7, 3, 7, 3, 7, 3, 7],
            "eeb71b784ebb1a91727c489bd894065c85b1ff1c5fcfd6660c2deb3b14c4856e",
        ),
        (
            repro!("syn-msdo-reproducible-two-streams-10bit.obu"),
            BitDepth::Ten,
            &[2, 9, 2, 9, 2, 2, 9, 9, 2, 9],
            "d8599f59de7943c3e3574a955a066e7cd20dbbb06f84102c66cb898aff0f7489",
        ),
        (
            repro!("syn-msdo-reproducible-four-streams-obu-order.obu"),
            BitDepth::Eight,
            &[1, 5, 12, 20, 1, 5, 12, 20, 1, 5, 12, 20],
            "dd776ef10bc346a53bcf66e595ae426989c3fa0a9cfbeac6b53e9597ccd60d38",
        ),
    ];
    for (fx, depth, tl, sha) in cases {
        for t in [1usize, 3, 12] {
            let pics = stream_decode(fx, &set_t(t)).unwrap();
            let ids: Vec<_> = pics.iter().map(|p| p.extended_layer_id().get()).collect();
            assert_eq!(ids, tl);
            assert!(pics.iter().all(|p| p.bit_depth() == depth) && all_sha(&pics) == sha);
        }
    }
    let ops_rap = repro!("syn-msdo-reproducible-ops-random-access.obu");
    let ops = [
        (
            Op::None,
            12,
            "2e831b82d6636d4e6cbdcb333f1575785c7b12816d38309d827a056bbd15140a",
        ),
        (
            op_g(0, 0),
            6,
            "ab2c9fcbb2a58f759bb898529d832eb0121c41ec8c793535f44119495f2f3c29",
        ),
        (
            op_g(0, 1),
            6,
            "b637d3cfb5c6729d922c4879431eb14f79df6cebe2a1b27de1e352e9badbf419",
        ),
        (
            op_g(1, 0),
            9,
            "387d9cc42c4f5019d0da760e945f38ce48450adb2fed16d1f3c72560ac8fa1e4",
        ),
        (
            op_l(3, 2, 0),
            9,
            "23b839d8523c966235aad5c50ef9a35a0a128a124d6c8937b999175d2f2a76fd",
        ),
    ];
    for (op, n, sha) in ops {
        for t in [1usize, 3, 12] {
            let pics =
                stream_decode(ops_rap, &op_set(op).with_threads(ThreadCount::from(t))).unwrap();
            assert_eq!((pics.len(), all_sha(&pics).as_str()), (n, sha));
        }
    }
}
