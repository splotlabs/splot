// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

fn encode_1p_and_2p(
    base: &Config,
    total: u64,
    make_frame: impl Fn(&Config, u64) -> SourceFrame,
) -> [(Vec<u64>, u16); 2] {
    let mut pass1 = FirstPass::new(base).unwrap();
    for i in 0..total {
        pass1.send_frame(make_frame(base, i)).unwrap();
    }
    let fp = pass1.finish().unwrap();

    let run = |with_fp: bool| {
        let mut cfg = base.clone();
        if with_fp {
            cfg.first_pass = fp.clone();
        }
        let mut enc = Encoder::new_with_extent(cfg.clone(), StreamExtent::Verified(total)).unwrap();
        let mut packet_bits = Vec::new();
        let mut key_qp = None;
        for i in 0..=total {
            if i == total {
                enc.flush().unwrap();
            } else {
                enc.send_frame(make_frame(&cfg, i)).unwrap();
            }
            while let Some(pkt) = enc.receive_packet().unwrap() {
                if key_qp.is_none() {
                    key_qp = Some(pkt.stats[0].qp);
                }
                packet_bits.push(pkt.data.len() as u64 * 8);
            }
        }
        (packet_bits, key_qp.unwrap())
    };
    [run(false), run(true)]
}

#[test]
fn changing_screen_opening_protects_key_and_wave_inters() {
    let mut window = Vec::new();
    for i in 0..58u64 {
        let kind = if i == 0 {
            FrameType::Key
        } else {
            FrameType::Inter
        };
        window.push(FramePlanInfo {
            is_screen: true,
            complexity: if i == 0 {
                12_000_000
            } else if i <= 12 {
                4_000_000
            } else {
                100
            },
            min_complexity: 100,
            group_end: 120,
            window_extent: StreamExtent::Verified(130),
            conserved_budget: Some(1_170_000),
            layer: if i == 0 { 0 } else { (i % 2) as u8 },
            ..plan(i, kind, 0)
        });
    }
    let mut one_pass = Vbr::new(135, (15, 1)).unwrap();
    one_pass.plan_window(&window);
    let mut two_pass = Vbr::new(135, (15, 1))
        .unwrap()
        .with_first_pass(&vec![5_000; 130]);
    two_pass.plan_window(&window);

    let key_limit_1p = one_pass.frame_limit(&window[0]).unwrap();
    let key_limit_2p = two_pass.frame_limit(&window[0]).unwrap();
    let target_58 = 58 * (135_000 / 15);
    assert_eq!(key_limit_1p, target_58 * 24 / (24 + 12));
    assert_eq!(key_limit_1p, key_limit_2p);
    assert!(one_pass.frame_qp(&window[0]) > 1);
    assert!(two_pass.frame_qp(&window[0]) > 1);
    assert_eq!(one_pass.frame_limit(&window[2]), Some(4 * 9_000));
    assert_eq!(two_pass.frame_limit(&window[1]), Some(2 * 9_000));

    let mut config = Config::new(256, 192);
    config.preset = Preset::new(8).unwrap();
    config.preset_overrides = tool_overrides(8);
    config.keyint = core::num::NonZeroU32::new(120).unwrap();
    config.frame_rate = (15, 1);
    config.content_class = crate::config::ContentClass::Screen;
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 30 };

    let total = 48u64;
    let runs = encode_1p_and_2p(&config, total, |cfg, i| {
        let sizes = cfg.plane_sizes().unwrap();
        let (w, h) = (sizes[0].width(), sizes[0].height());
        let luma = (0..w * h)
            .map(|at| {
                let (x, y) = (at % w, at / w);
                let active_y = if y < h / 2 { y } else { y + (i as usize * 7) };
                let glyph = ((x as u32 * 37) ^ (active_y as u32 * 101)).wrapping_mul(2_654_435_761);
                24 + ((glyph >> 24) as u16 % 200)
            })
            .collect();
        let chroma = vec![128u16; sizes[1].width() * sizes[1].height()];
        SourceFrame::new(cfg, i, [luma, chroma.clone(), chroma]).unwrap()
    });

    let budget = 30_000 * total / 15;
    for (idx, (packet_bits, key_qp)) in runs.into_iter().enumerate() {
        assert!(key_qp > 1, "pass={idx}: q0=1");
        let cum_8: u64 = packet_bits.iter().take(8).sum();
        assert!(
            cum_8 < budget,
            "pass={idx}: pkt-8 exhaustion {cum_8} >= {budget}"
        );
        let spent: u64 = packet_bits.iter().sum();
        assert!(spent <= budget * 11 / 10, "pass={idx}: {spent} vs {budget}");
    }
}

#[test]
fn moving_screen_uses_screen_motion_in_both_passes() {
    let mut base = Config::new(192, 128);
    base.preset = Preset::new(8).unwrap();
    base.preset_overrides = tool_overrides(8);
    base.content_class = crate::config::ContentClass::Screen;
    base.rate_control = RateControlMode::Vbr { bitrate_kbps: 96 };

    let total = 48u64;
    let runs = encode_1p_and_2p(&base, total, |cfg, i| {
        let sizes = cfg.plane_sizes().unwrap();
        let luma = (0..sizes[0].width() * sizes[0].height())
            .map(|at| {
                let (x, y) = (at % sizes[0].width(), at / sizes[0].width());
                let cell = ((x + (i as usize * 3)) / 16) ^ ((y + (i as usize * 2)) / 16);
                let grad = (x.wrapping_mul(5) + y.wrapping_mul(3) + i as usize * 17) & 63;
                (40 + ((cell & 3) * 42) + grad) as u16
            })
            .collect();
        let chroma = vec![128u16; sizes[1].width() * sizes[1].height()];
        SourceFrame::new(cfg, i, [luma, chroma.clone(), chroma]).unwrap()
    });

    let target = 96_000 * total / 30;
    for (idx, (packet_bits, key_qp)) in runs.into_iter().enumerate() {
        let bits: u64 = packet_bits.iter().sum();
        assert!(key_qp > 1, "pass={idx}: q0=1");
        assert!(
            bits.abs_diff(target) * 20 <= target,
            "pass={idx}: {bits} vs {target}"
        );
    }
}

#[test]
fn screen_repeated_rows_latch_cbr_isolation_and_wide_window_clamp() {
    let mut long_win: Vec<_> = (0..104u64)
        .map(|i| FramePlanInfo {
            is_screen: true,
            group_end: 104,
            ..plan(i, FrameType::Inter, 0)
        })
        .collect();
    long_win[0].frame_type = FrameType::Key;
    long_win[5].frame_type = FrameType::Key;
    long_win[5].group_end = 10;

    let mut vbr = Vbr::new(300, (30, 1)).unwrap();
    vbr.plan_window(&long_win);
    assert!(vbr.frame_qp(&long_win[0]) >= 1);

    let mut cbr_vbr = Vbr::with_limits(10_000, 300_000, (30, 1), 1, (50_000, 50_000));
    let mut screen_motion_win: Vec<_> = (0..16u64)
        .map(|i| FramePlanInfo {
            is_screen: true,
            group_end: 30,
            ..plan(i, FrameType::Inter, 0)
        })
        .collect();
    screen_motion_win[0].frame_type = FrameType::Key;
    cbr_vbr.plan_window(&screen_motion_win);
    assert!(!cbr_vbr.screen_motion);
    assert_eq!(cbr_vbr.frame_limit(&screen_motion_win[1]), None);

    let mut latched = Vbr::new(300, (30, 1)).unwrap();
    let mut key_win: Vec<_> = (0..16u64)
        .map(|i| FramePlanInfo {
            is_screen: true,
            group_end: 64,
            repeated_rows: i == 0,
            ..plan(
                i,
                if i == 0 {
                    FrameType::Key
                } else {
                    FrameType::Inter
                },
                0,
            )
        })
        .collect();
    key_win[0].complexity = 2_000;
    latched.plan_window(&key_win);
    assert!(latched.screen_repeated_rows);
    assert_eq!(latched.frame_limit(&key_win[1]), None);
    let inter_win: Vec<_> = (8..24u64)
        .map(|i| FramePlanInfo {
            is_screen: true,
            group_end: 64,
            repeated_rows: false,
            ..plan(i, FrameType::Inter, 0)
        })
        .collect();
    latched.plan_window(&inter_win);
    assert!(latched.screen_repeated_rows);
    assert_eq!(latched.frame_limit(&inter_win[0]), None);

    let mut cfg = Config::new(192, 128);
    cfg.preset = Preset::new(8).unwrap();
    cfg.preset_overrides = tool_overrides(8);
    cfg.preset_overrides
        .push(("lookahead_frames".to_owned(), "12".to_owned()));
    cfg.content_class = crate::config::ContentClass::Screen;
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 50 };
    let total = 32u64;
    let [bits_1p, bits_2p] = encode_1p_and_2p(&cfg, total, |c, i| {
        let sizes = c.plane_sizes().unwrap();
        let (w, h) = (sizes[0].width(), sizes[0].height());
        let luma = (0..w * h)
            .map(|at| {
                let (x, y) = (at % w, at / w);
                let active_y = if y < (h * 3) / 4 {
                    y
                } else {
                    y + (i as usize * 4)
                };
                let glyph = ((x as u32 * 37) ^ (active_y as u32 * 101)).wrapping_mul(2_654_435_761);
                24 + ((glyph >> 24) as u16 % 200)
            })
            .collect();
        let chroma = vec![128u16; sizes[1].width() * sizes[1].height()];
        SourceFrame::new(c, i, [luma, chroma.clone(), chroma]).unwrap()
    });
    assert_eq!(bits_1p.0.len(), total as usize);
    assert_eq!(bits_2p.0.len(), total as usize);
}

#[test]
fn screen_show_existing_repeat_and_short_key_group_charge_stay_bounded() {
    let make_win = |group_end: u64, budget: Option<i128>| -> Vec<FramePlanInfo> {
        (0..16u64)
            .map(|i| FramePlanInfo {
                is_screen: true,
                complexity: if i == 0 { 12_000_000 } else { 1_000 },
                min_complexity: 100,
                group_end,
                window_extent: StreamExtent::Verified(16),
                conserved_budget: budget,
                ..plan(
                    i,
                    if i == 0 {
                        FrameType::Key
                    } else {
                        FrameType::Inter
                    },
                    0,
                )
            })
            .collect()
    };

    let win = make_win(16, Some(15_000));
    let mut vbr = Vbr::new(300, (30, 1)).unwrap();
    vbr.plan_window(&win);
    assert_eq!(vbr.frame_limit(&win[1]), Some(15_000));
    vbr.update_show_existing(3_000);
    assert_eq!(vbr.screen_inter_cap, 12_000);
    assert_eq!(vbr.frame_limit(&win[1]), Some(12_000));
    vbr.update_repeat(1_500, 1);
    assert_eq!(vbr.screen_inter_cap, 10_500);
    assert_eq!(vbr.frame_limit(&win[1]), Some(10_500));

    let short_win = make_win(8, None);
    let full_win = make_win(16, None);
    let mut vbr_short = Vbr::new(300, (30, 1)).unwrap();
    let mut vbr_full = Vbr::new(300, (30, 1)).unwrap();
    vbr_short.plan_window(&short_win);
    vbr_full.plan_window(&full_win);
    let short_qp = vbr_short.frame_qp(&short_win[0]);
    assert!(short_qp > 1);
    assert_eq!(short_qp, vbr_full.frame_qp(&full_win[0]));
    assert!(vbr_short.predict(&short_win[0], short_qp) * 2 > 16 * 10_000);
}
