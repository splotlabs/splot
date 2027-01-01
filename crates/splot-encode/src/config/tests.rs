// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for [`super::Config`] validation and overrides.

use super::*;

/// `preset_overrides` win over the tune and fast-decode overrides:
/// `--tune psnr` with the `xpsnr_aq` of the preset codes the default row, and
/// `max_block_log2=7` undoes the 64x64 superblocks of `--fast-decode`.
#[test]
fn preset_overrides_win_over_tune_and_fast_decode() -> Result<()> {
    let mut config = Config::new(64, 64);
    let default = config.override_preset(config.preset.params())?;
    config.tune = Tune::Psnr;
    config.fast_decode = true;
    let tuned = config.override_preset(config.preset.params())?;
    assert_eq!((tuned.xpsnr_aq, tuned.max_block_log2), (0, 6));
    config.fast_decode = false;
    config.preset_overrides = vec![("xpsnr_aq".into(), default.xpsnr_aq.to_string())];
    assert_eq!(config.override_preset(config.preset.params())?, default);
    config.fast_decode = true;
    config
        .preset_overrides
        .push(("max_block_log2".into(), "7".into()));
    let row = config.override_preset(config.preset.params())?;
    assert_eq!(
        (row.xpsnr_aq, row.max_block_log2, row.gdf_candidates),
        (default.xpsnr_aq, 7, 0)
    );
    Ok(())
}

/// The tune sets the `xpsnr_aq` of the rows of both content classes.
#[test]
fn a_tune_sets_the_weight_of_each_content_class() -> Result<()> {
    for (tune, expected) in [(Tune::default(), 50), (Tune::Psnr, 0)] {
        let mut config = Config::new(64, 64);
        config.tune = tune;
        let resolved = config.resolve()?;
        for row in [resolved.normal, resolved.screen.unwrap()] {
            assert_eq!(row.params.xpsnr_aq, expected);
            assert_eq!(row.params.psnr_aq, 0);
        }
    }
    let mut seg_psnr = Config::new(64, 64);
    seg_psnr.tune = Tune::Psnr;
    seg_psnr.preset_overrides = vec![("segmentation".into(), "1".into())];
    let resolved = seg_psnr.resolve()?;
    assert_eq!(resolved.normal.params.psnr_aq, 30);
    assert_eq!(
        resolved.normal.origin(
            PresetParams::field("psnr_aq").unwrap(),
            PresetContext::default()
        ),
        PresetOrigin::Tune
    );
    seg_psnr
        .preset_overrides
        .push(("psnr_aq".into(), "45".into()));
    assert_eq!(seg_psnr.resolve()?.normal.params.psnr_aq, 45);
    seg_psnr.rate_control = RateControlMode::ConstantQp { qp: 0 };
    assert!(seg_psnr.resolve().is_err());
    Ok(())
}

#[test]
fn default_config_is_valid() {
    assert!(Config::new(64, 64).validate().is_ok());
}

#[test]
fn rejects_unsupported_settings() {
    let mut config = Config::new(0, 64);
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidDimensions { .. })
    ));
    config.width = MAX_FRAME_DIMENSION + 1;
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidDimensions { .. })
    ));
    config = Config::new(64, 64);
    config.tiles = TileLayout::Uniform {
        cols_log2: 0,
        rows_log2: TileLayout::MAX_LOG2 + 1,
    };
    assert!(matches!(config.validate(), Err(Error::InvalidTiles { .. })));
    for (widths, preset_set, reason) in [
        (vec![1, 0], None, "a tile of 0 superblocks"),
        (
            vec![1],
            Some(1),
            "seq_tile_info codes only a uniform layout",
        ),
    ] {
        config = Config::new(64, 64);
        config.tiles = TileLayout::Explicit {
            widths,
            heights: Vec::new(),
        };
        config.preset_overrides = preset_set
            .map(|value: u8| vec![("seq_tile_info".to_owned(), value.to_string())])
            .unwrap_or_default();
        assert!(
            matches!(config.validate(), Err(Error::InvalidTiles { reason: r, .. }) if r == reason)
        );
    }
    config = Config::new(64, 64);
    config.frame_rate = (30, 0);
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidFrameRate { .. })
    ));
    config = Config::new(64, 64);
    config.min_keyint = NonZeroU32::new(9);
    assert!(config.validate().is_ok());
    config.keyint = NonZeroU32::new(8).unwrap();
    assert!(matches!(
        config.validate(),
        Err(Error::MinKeyintAboveKeyint {
            min_keyint: 9,
            keyint: 8
        })
    ));
    config.scene_cut = false;
    assert!(matches!(
        config.validate(),
        Err(Error::MinKeyintWithoutSceneCut)
    ));
    config.single_picture = true;
    assert!(matches!(
        config.validate(),
        Err(Error::SinglePictureWith { .. })
    ));
    config = Config::new(64, 64);
    config.rate_control = RateControlMode::ConstantQp { qp: 0 };
    assert!(config.validate().is_ok() && config.is_lossless());
    let refused = |config: &Config| match config.validate() {
        Err(Error::LosslessWith { what }) => what,
        _ => String::new(),
    };
    for (name, value) in [
        ("segmentation", "1"),
        ("quant_matrices", "2"),
        ("y_dc_delta_q", "-3"),
        ("u_delta_q", "4"),
        ("v_delta_q", "1"),
    ] {
        let mut explicit = config.clone();
        explicit
            .preset_overrides
            .push((name.to_owned(), value.to_owned()));
        assert_eq!(refused(&explicit), name);
    }
    let mut grain = config.clone();
    grain.film_grain = true;
    assert_eq!(refused(&grain), "film grain");
    let mut resized = config.clone();
    resized.resize_denominator = Some(12);
    assert_eq!(refused(&resized), "resize");
    config
        .preset_overrides
        .push(("tcq".to_owned(), "1".to_owned()));
    let row = config.override_preset(config.preset.params());
    assert!(row.is_ok_and(|row| {
        !row.tcq.at(crate::preset::PresetContext::default()) && row.tpl_delta_q == 0
    }));
    config.rate_control = RateControlMode::ConstantQp { qp: 256 };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidQp { qp: 256, max: 255 })
    ));
    config.bit_depth = BitDepth::Ten;
    assert!(config.validate().is_ok());
    config.rate_control = RateControlMode::ConstantQp { qp: 304 };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidQp { max: 303, .. })
    ));
    config.bit_depth = BitDepth::Eight;
    config.rate_control = RateControlMode::Crf { crf: 64 };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidCrf { crf: 64 })
    ));
    config.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 100,
        buffer_ms: 0,
        initial_ms: 0,
    };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidBitrate {
            what: "buffer_ms",
            ..
        })
    ));
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 0 };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidBitrate { .. })
    ));
    config.rate_control = RateControlMode::Vbr {
        bitrate_kbps: u32::MAX,
    };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidBitrate {
            what: "bitrate_kbps",
            ..
        })
    ));
    config.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 100,
        buffer_ms: u32::MAX,
        initial_ms: 0,
    };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidBitrate {
            what: "buffer_ms",
            ..
        })
    ));
    config.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 100,
        buffer_ms: 500,
        initial_ms: 501,
    };
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidInitialBuffer {
            initial_ms: 501,
            buffer_ms: 500,
        })
    ));
    let capped = |crf, max_bitrate_kbps, (buffer_ms, initial_ms)| RateControlMode::CappedCrf {
        crf,
        max_bitrate_kbps,
        buffer_ms,
        initial_ms,
    };
    for (mode, what) in [
        (capped(30, 0, (500, 0)), "bitrate_kbps"),
        (capped(30, 100, (0, 0)), "buffer_ms"),
    ] {
        config.rate_control = mode;
        assert!(
            matches!(config.validate(), Err(Error::InvalidBitrate { what: w, .. }) if w == what)
        );
    }
    config.rate_control = capped(0, 100, (500, 250));
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidCrf { crf: 0 })
    ));
    config.rate_control = capped(30, 100, (500, 501));
    assert!(matches!(
        config.validate(),
        Err(Error::InvalidInitialBuffer {
            initial_ms: 501,
            ..
        })
    ));
    config.rate_control = capped(30, 100, (500, 500));
    assert!(config.validate().is_ok());
    config.rate_control = RateControlMode::Crf { crf: 63 };
    assert!(config.validate().is_ok());
}

#[test]
fn odd_sizes_round_chroma_up() -> Result<()> {
    let mut config = Config::new(5, 3);
    let &[y, u, v] = config.plane_sizes()?.as_slice() else {
        unreachable!("4:2:0 has three planes")
    };
    assert_eq!((y.width(), y.height()), (5, 3));
    assert_eq!((u.width(), u.height()), (3, 2));
    assert_eq!(u, v);
    config.chroma = PixelFormat::Monochrome;
    assert!(config.validate().is_ok());
    assert_eq!(config.plane_sizes()?, [y]);
    Ok(())
}

#[test]
fn resize_scales_the_coded_size_by_8_over_the_denominator() {
    let mut config = Config::new(160, 90);
    assert_eq!(config.coded(), config);
    for (denominator, size) in [(9, (142, 80)), (12, (107, 60)), (16, (80, 45))] {
        config.resize_denominator = Some(denominator);
        assert!(config.validate().is_ok());
        let coded = config.coded();
        assert_eq!(
            ((coded.width, coded.height), coded.resize_denominator),
            (size, None)
        );
    }
    config.width = 1;
    assert_eq!(config.coded().width, 1);
    config.width = 160;
    for denominator in [0, 8, 17] {
        config.resize_denominator = Some(denominator);
        assert_eq!((config.coded().width, config.coded().height), (160, 90));
        assert!(matches!(
            config.validate(),
            Err(Error::InvalidResize { denominator: d }) if d == denominator
        ));
    }
}

#[test]
fn resize_schedule_validates_bounds_and_incompatibilities() {
    let mut config = Config::new(160, 90);
    config.resize_schedule = vec![8, 12, 16];
    assert!(config.validate().is_ok());
    assert_eq!(config.scheduled_dimensions(0), Some((160, 90)));
    assert_eq!(config.scheduled_dimensions(1), Some((107, 60)));
    assert_eq!(config.scheduled_dimensions(2), Some((80, 45)));
    assert_eq!(config.scheduled_dimensions(3), Some((160, 90)));

    let first = config.first_pass_config().unwrap();
    assert!(first.resize_schedule.is_empty());
    assert!(first.validate().is_ok());

    for bad in [0, 7, 17] {
        let mut c = Config::new(160, 90);
        c.resize_schedule = vec![8, bad];
        assert!(matches!(
            c.validate(),
            Err(Error::InvalidResizeSchedule { denominator }) if denominator == bad
        ));
    }

    let mut with_denom = Config::new(160, 90);
    with_denom.resize_denominator = Some(12);
    with_denom.resize_schedule = vec![8, 12];
    assert!(matches!(
        with_denom.validate(),
        Err(Error::ResizeScheduleWith {
            what: "resize_denominator"
        })
    ));

    let mut lossless = Config::new(160, 90);
    lossless.rate_control = RateControlMode::ConstantQp { qp: 0 };
    lossless.resize_schedule = vec![8, 12];
    assert!(matches!(
        lossless.validate(),
        Err(Error::LosslessWith { .. })
    ));

    let mut still = Config::new(160, 90);
    still.single_picture = true;
    still.resize_schedule = vec![12];
    assert!(matches!(
        still.validate(),
        Err(Error::SinglePictureWith { .. })
    ));

    let mut with_crop = Config::new(160, 90);
    with_crop.crop = Some(CroppingWindow {
        left: 2,
        right: 2,
        top: 2,
        bottom: 2,
    });
    with_crop.resize_schedule = vec![8, 12];
    assert!(matches!(
        with_crop.validate(),
        Err(Error::ResizeScheduleWith { what: "crop" })
    ));

    let mut with_explicit_tiles = Config::new(160, 90);
    with_explicit_tiles.tiles = TileLayout::Explicit {
        widths: vec![1],
        heights: vec![],
    };
    with_explicit_tiles.resize_schedule = vec![8, 12];
    assert!(matches!(
        with_explicit_tiles.validate(),
        Err(Error::ResizeScheduleWith {
            what: "explicit tile layout"
        })
    ));

    let mut with_embedded = Config::new(160, 90);
    with_embedded.embedded_layers = 2;
    with_embedded.resize_schedule = vec![8, 12];
    assert!(matches!(
        with_embedded.validate(),
        Err(Error::EmbeddedLayersWith {
            what: "resize_schedule"
        })
    ));

    let mut clamped_uniform_tiles = Config::new(128, 128);
    clamped_uniform_tiles.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    clamped_uniform_tiles.resize_schedule = vec![8, 16];
    assert!(crate::Encoder::new(clamped_uniform_tiles).is_ok());

    let mut small_level = Config::new(24, 24);
    small_level.level = Some(LevelIdx::from_bits(0));
    assert!(crate::Encoder::new(small_level.clone()).is_ok());
    small_level.resize_schedule = vec![8, 16];
    assert!(matches!(
        crate::Encoder::new(small_level.clone()),
        Err(Error::InvalidLevel { .. })
    ));
    small_level.level = None;
    assert!(crate::Encoder::new(small_level).is_ok());

    let mut with_bru = Config::new(160, 144);
    with_bru.bru = true;
    with_bru.preset_overrides = vec![
        ("mini_gop_size".to_owned(), "1".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
        ("max_tlayer_id".to_owned(), "0".to_owned()),
        ("implicit_output".to_owned(), "false".to_owned()),
        ("sef_repeat".to_owned(), "false".to_owned()),
    ];
    with_bru.resize_schedule = vec![8, 12];
    assert!(matches!(
        with_bru.validate(),
        Err(Error::BruWith {
            what: "resize_schedule"
        })
    ));
}

#[test]
fn bridge_frames_validates_bounds_and_incompatibilities() {
    let mut config = Config::new(320, 200);
    config.resize_schedule = vec![8, 20, 24, 32, 16, 8];
    config.bridge_frames = true;
    assert!(config.validate().is_ok());

    let first = config.first_pass_config().unwrap();
    assert!(!first.bridge_frames);
    assert!(first.resize_schedule.is_empty());

    for bad in [0, 7, 33] {
        let mut c = config.clone();
        c.resize_schedule = vec![8, bad];
        assert!(matches!(
            c.validate(),
            Err(Error::InvalidResizeSchedule { denominator }) if denominator == bad
        ));
    }

    let mut empty = Config::new(320, 200);
    empty.bridge_frames = true;
    assert!(matches!(
        empty.validate(),
        Err(Error::BridgeFramesWith {
            what: "an empty resize_schedule"
        })
    ));

    let mut still = config.clone();
    still.single_picture = true;
    assert!(matches!(
        still.validate(),
        Err(Error::SinglePictureWith { .. })
    ));

    let mut lossless = config.clone();
    lossless.rate_control = RateControlMode::ConstantQp { qp: 0 };
    assert!(matches!(
        lossless.validate(),
        Err(Error::LosslessWith { .. })
    ));

    let mut with_denom = config.clone();
    with_denom.resize_denominator = Some(12);
    assert!(matches!(
        with_denom.validate(),
        Err(Error::BridgeFramesWith {
            what: "resize_denominator"
        })
    ));

    let mut with_crop = config.clone();
    with_crop.crop = Some(CroppingWindow {
        left: 2,
        right: 2,
        top: 2,
        bottom: 2,
    });
    assert!(matches!(
        with_crop.validate(),
        Err(Error::BridgeFramesWith { what: "crop" })
    ));

    let mut with_explicit_tiles = config.clone();
    with_explicit_tiles.tiles = TileLayout::Explicit {
        widths: vec![1],
        heights: vec![],
    };
    assert!(matches!(
        with_explicit_tiles.validate(),
        Err(Error::BridgeFramesWith {
            what: "explicit tile layout"
        })
    ));

    let mut with_embedded = config.clone();
    with_embedded.embedded_layers = 2;
    assert!(matches!(
        with_embedded.validate(),
        Err(Error::EmbeddedLayersWith { .. })
    ));

    let mut with_olk = config.clone();
    with_olk.preset_overrides = vec![("open_loop_key".to_owned(), "1".to_owned())];
    assert!(matches!(
        with_olk.validate(),
        Err(Error::BridgeFramesWith {
            what: "open_loop_key"
        })
    ));

    let mut with_switch = config.clone();
    with_switch.preset_overrides = vec![("switch_frames".to_owned(), "1".to_owned())];
    assert!(matches!(
        with_switch.validate(),
        Err(Error::BridgeFramesWith {
            what: "switch_frames"
        })
    ));

    let mut with_bru = config.clone();
    with_bru.bru = true;
    with_bru.preset_overrides = vec![
        ("mini_gop_size".to_owned(), "1".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
        ("max_tlayer_id".to_owned(), "0".to_owned()),
        ("implicit_output".to_owned(), "false".to_owned()),
        ("sef_repeat".to_owned(), "false".to_owned()),
    ];
    assert!(matches!(with_bru.validate(), Err(Error::BruWith { .. })));

    let mut with_one_lt_ref = config.clone();
    with_one_lt_ref.preset_overrides = vec![
        ("num_ref_frames".to_owned(), "1".to_owned()),
        ("long_term_id_bits".to_owned(), "1".to_owned()),
        ("mini_gop_size".to_owned(), "1".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
        ("max_tlayer_id".to_owned(), "0".to_owned()),
        ("implicit_output".to_owned(), "false".to_owned()),
        ("sef_repeat".to_owned(), "false".to_owned()),
    ];
    assert!(matches!(
        with_one_lt_ref.validate(),
        Err(Error::BridgeFramesWith {
            what: "num_ref_frames=1 with long_term_id_bits above 0"
        })
    ));
}

#[test]
fn derived_preset_origins_track_causing_overrides_per_row() {
    let field = |name| {
        PresetParams::FIELD_DESCRIPTORS
            .iter()
            .find(|f| f.name == name)
            .unwrap()
    };
    let ctx = PresetContext::default();
    let gdf_sb = field("gdf_unit_sb");

    let mut auto_p6 = Config::new(128, 128);
    auto_p6.preset = Preset::new(6).unwrap();
    let r = auto_p6.resolve().unwrap();
    assert_eq!(r.normal.origin(gdf_sb, ctx), PresetOrigin::Preset);
    assert_eq!(
        r.screen.as_ref().unwrap().origin(gdf_sb, ctx),
        PresetOrigin::ScreenContent
    );

    let mut auto_p6_fast = Config::new(128, 128);
    auto_p6_fast.preset = Preset::new(6).unwrap();
    auto_p6_fast.fast_decode = true;
    let r = auto_p6_fast.resolve().unwrap();
    assert!(!r.normal.params.gdf_unit_sb);
    assert_eq!(r.normal.origin(gdf_sb, ctx), PresetOrigin::Preset);
    let screen = r.screen.as_ref().unwrap();
    assert!(!screen.params.gdf_unit_sb);
    assert_eq!(screen.origin(gdf_sb, ctx), PresetOrigin::FastDecode);

    let mut explicit_block = Config::new(128, 128);
    explicit_block.preset = Preset::new(6).unwrap();
    explicit_block.preset_overrides = vec![("max_block_log2".into(), "7".into())];
    let r = explicit_block.resolve().unwrap();
    assert!(!r.normal.params.gdf_unit_sb);
    assert_eq!(r.normal.origin(gdf_sb, ctx), PresetOrigin::Preset);
    assert_eq!(
        r.screen.as_ref().unwrap().origin(gdf_sb, ctx),
        PresetOrigin::Explicit
    );

    let mut explicit_gdf = Config::new(128, 128);
    explicit_gdf.preset = Preset::new(6).unwrap();
    explicit_gdf.fast_decode = true;
    explicit_gdf.preset_overrides = vec![
        ("gdf_candidates".into(), "4".into()),
        ("max_block_log2".into(), "7".into()),
    ];
    let r = explicit_gdf.resolve().unwrap();
    assert_eq!(r.normal.origin(gdf_sb, ctx), PresetOrigin::Preset);
    assert_eq!(
        r.screen.as_ref().unwrap().origin(gdf_sb, ctx),
        PresetOrigin::Explicit
    );

    let mut screen_class_fast = Config::new(128, 128);
    screen_class_fast.preset = Preset::new(6).unwrap();
    screen_class_fast.content_class = ContentClass::Screen;
    screen_class_fast.fast_decode = true;
    let r = screen_class_fast.resolve().unwrap();
    assert!(r.screen.is_none());
    assert!(!r.normal.params.gdf_unit_sb);
    assert_eq!(r.normal.origin(gdf_sb, ctx), PresetOrigin::FastDecode);

    let mut p10_fast = Config::new(128, 128);
    p10_fast.preset = Preset::new(10).unwrap();
    p10_fast.fast_decode = true;
    let r = p10_fast.resolve().unwrap();
    assert_eq!(r.normal.origin(gdf_sb, ctx), PresetOrigin::Preset);
    assert_eq!(
        r.screen.as_ref().unwrap().origin(gdf_sb, ctx),
        PresetOrigin::Preset
    );

    let mut screen_intrabc = Config::new(128, 128);
    screen_intrabc.preset = Preset::new(6).unwrap();
    screen_intrabc.preset_overrides = vec![
        ("intrabc_local".into(), "0".into()),
        ("mini_gop_size".into(), "2".into()),
    ];
    let r = screen_intrabc.resolve().unwrap();
    assert_eq!(
        r.normal.origin(field("intrabc_inter"), ctx),
        PresetOrigin::Preset
    );
    assert_eq!(
        r.screen
            .as_ref()
            .unwrap()
            .origin(field("intrabc_inter"), ctx),
        PresetOrigin::Explicit
    );
    assert_eq!(
        r.normal.origin(field("bitrate_mini_gop_size"), ctx),
        PresetOrigin::Explicit
    );
}
