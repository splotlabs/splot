# Splot AV2 two-pass encoding

Keep two-pass VBR opt-in. It saves bits on some clips and misallocates them on others. Improve the allocation before making the first pass more expensive.

> **Pass one keeps only the coded size of each picture.** Pass two gets no indication of how well that cost predicts the picture at its final size, quantizer and reference role.

### What changed at equal decoded quality

| Test clip | P5 default | P8 | P10 |
| --- | ---: | ---: | ---: |
| FourPeople | -1.32% | -10.40% | -13.76% |
| BlueSky | +1.96% | -0.90% | -3.66% |
| Bayshore | +5.52% | +7.18% | +3.44% |
| Mean of these clips | +2.06% | -1.37% | -4.66% |

Measured luma XPSNR BD-rate of two passes relative to one pass at the same preset. Negative means fewer bits at equal quality. Each cell compares four actual payload rates. These are three short, previously compressed sources, so the means describe only this sample.

Two passes won five of nine comparisons. At the default P5, they lost on BlueSky and Bayshore. Across 36 paired rate targets, mean absolute target error was about 0.34% in both modes. Hitting a file budget and spending it well are separate engineering goals.

### The first three changes I would make

**1   Protect the opening and count every byte.** In a separate synthetic test, the encoder spent the entire title budget by packet 22 of 96. Add packet-based rate checks and reserve enough for the remaining pictures before committing an expensive key or group.

**2   Keep the useful context.** Record the probe’s frame role, temporal layer, actual quantizer and scene evidence. Use the same planning rules as final VBR. When predictions disagree, trust the final lookahead more.

**3   Calibrate the proxy.** Test a depth-aware, target-aware quantizer and a restrained blend of probe cost with full-resolution local cost. Preserve the savings on FourPeople while treating Bayshore and screen openings as explicit regression cases.

I inspected [Splot at f67f46525](https://github.com/splotlabs/splot/commit/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7), ran 192 scored encodes across the main comparison and controls, and reviewed AV2, AV1, VVC, HEVC and VP9 sources. The proposed changes remain unimplemented. This is a Linux diagnostic run. Native M2 Max and i7-12700H qualification remains open.

## Compression and bitrate accuracy

The main experiment used Splot’s stock VBR with one worker per encode, automatic content selection and 130 frames per clip. Only the two-pass flag changed within each pair.

| Clip and preset | Y BD-rate | 6:1:1 BD-rate | Y cubic | Error 1p | Error 2p |
| --- | ---: | ---: | ---: | ---: | ---: |
| FourPeople   /   P5 | -1.32% | -0.92% | -1.03% | 0.96% | 0.08% |
| FourPeople   /   P8 | -10.40% | -11.34% | -10.44% | 0.08% | 0.14% |
| FourPeople   /   P10 | -13.76% | -14.50% | -13.82% | 0.33% | 0.06% |
| BlueSky   /   P5 | +1.96% | +2.41% | +1.97% | 0.26% | 1.23% |
| BlueSky   /   P8 | -0.90% | -0.60% | -0.90% | 0.23% | 0.47% |
| BlueSky   /   P10 | -3.66% | -2.89% | -3.58% | 0.16% | 0.18% |
| Bayshore   /   P5 | +5.52% | +5.21% | +5.47% | 0.88% | 0.79% |
| Bayshore   /   P8 | +7.18% | +6.57% | +7.12% | 0.09% | 0.09% |
| Bayshore   /   P10 | +3.44% | +3.76% | +3.32% | 0.07% | 0.06% |

The first two BD-rate columns use monotone piecewise cubic interpolation (PCHIP). The next uses a single cubic like Splot’s regression task. Error is the mean absolute deviation from 250, 500, 1,000 and 2,000 kb/s. The 6:1:1 score combines plane XPSNR values as (6Y + U + V) / 8.

### What the numbers support

**FourPeople benefits most at the fastest presets.** P10 gains 0.94 dB at 500 kb/s, with actual rates of 500.42 and 499.80 kb/s. At P5, its four-point luma gain shrinks to 1.32% BD-rate. There is little basis here for predicting the result from a preset alone.

**Bayshore loses at all three presets.** The 6:1:1 results and the single-cubic cross-check preserve the sign in every main comparison. All P8 and P10 two-pass results were within 0.55% of target. The worst main two-pass miss was BlueSky P5 at 1,000 kb/s, where the output reached 1,020 kb/s.

**The sample is deliberately small.** The three sources run for 2.17 to 5.2 seconds. They expose opening and keyframe effects. They do not measure feature-length behavior, raw camera masters, long-run quality variation, 4K or native performance on the two target CPUs.

### What earlier measurements said

[PR #1687](https://github.com/splotlabs/splot/pull/1687) reported P9 BD-rate changes of -7.89% on Paris and -2.32% on Niklas at about 19–24% more CPU. Both modes overshot by about 21% on the 30-frame Paris excerpt. The PR does not identify the quality metric in that table. Those historical values are separate from this run.

**Sources**   [Splot corpus](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/tests/conformance/ewouth-av2.toml#L1-L16)   /   [quality aggregation](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/xtask/src/bd_rate.rs#L392-L399)   /   [cubic calculation](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/xtask/src/bd_rate.rs#L525-L574)   /   [IVF writer](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/ivf.rs#L51-L59)

## Why the same policy wins and loses

At P8 and 500 kb/s, all four encodes below landed between 499.25 and 499.58 kb/s. The important difference is where the encoder spent those bits.

### Where the first 30 pictures landed

| P8 at 500 kb/s | Proxy share | 1-pass share | 2-pass share | 1-pass Y | 2-pass Y |
| --- | ---: | ---: | ---: | ---: | ---: |
| FourPeople | 25.72% | 22.60% | 26.01% | 35.25 dB | 37.69 dB |
| Bayshore | 13.75% | 23.43% | 13.69% | 35.31 dB | 33.30 dB |

Shares are coded-frame bits attributed by display index, divided by coded bits for the full clip. Y here means the arithmetic mean of frame XPSNR-Y across frames 0 through 29. The full-clip RD curves use the separate decoded sequence scorer and actual packet payload.

**FourPeople.** Two-pass follows the proxy’s higher initial share. It also raises the final ten pictures from 11.34% to 19.08% of coded bits. Mean frame XPSNR-Y in that tail rises from 33.61 to 37.34 dB. The decoded sequence score improves by 0.67 dB.

**Bayshore.** The proxy gives little weight to the beginning. Two-pass shifts bits to pictures 90–119, whose share rises from 22.30% to 30.92%. Those frames gain 1.52 dB, but the first 30 lose 2.00 dB and the decoded sequence loses 0.25 dB. Better target accuracy alone cannot fix this allocation.

### Is the late keyframe responsible?

| P8 luma BD-rate | Key interval 120 | Key interval 240 | Change |
| --- | ---: | ---: | ---: |
| FourPeople | -10.40% | -10.36% | 0.04 pp |
| Bayshore | +7.18% | +7.22% | 0.04 pp |

The 130-frame samples barely exceed Splot’s default 120-frame interval. Raising the interval to 240 moves the next scheduled key beyond the clip. Both results persist. This rules out that scheduled boundary as the sole explanation for these two curves.

### Does the coding order agree?

I recreated the proxy settings through the CLI and compared coding-order PTS with two-pass output at 500 kb/s. On these Y4M inputs the CLI assigns unique, sequential PTS. At P5, the proxy starts FourPeople with 0, 32, 16, 8. The final pass starts 0, 16, 8, 4. Across 130 coding positions, 51 differ on FourPeople, 51 on BlueSky and 43 on Bayshore.

> **Both problems matter.** P8 shows identical ordering in all three pairs, yet Bayshore still regresses. Matching frame roles is worth testing at P5. At P8, the stronger experiment is to reduce trust in a misleading cost distribution. Identical order alone does not establish identical references.

Source data in the companion archive include segments.csv, camera/keyint.csv and both proxy and final coding records. The proxy run is a separate reconstruction of settings, not a trace captured inside the first pass.

## The opening can spend the entire budget

A 96-frame FFmpeg test pattern at 192×128, 30 fps and 96 kb/s gives the encoder 307,200 payload bits. Both P8 auto runs exceed that total on output packet 22.

### Cumulative payload as a percentage of the entire budget

| Run | 9 packets | 22 packets | 24 packets | 48 packets | 72 packets | 96 packets |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Auto, one pass | 60.43% | 101.62% | 102.89% | 120.67% | 129.41% | 137.93% |
| Auto, two passes | 60.43% | 101.62% | 102.89% | 120.05% | 132.70% | 149.77% |
| Natural, two passes | 13.22% | 26.78% | 28.64% | 49.65% | 72.90% | 100.09% |

### Achieved payload rate

| Content selection | One pass | Two passes | Two-pass error |
| --- | ---: | ---: | ---: |
| Auto | 132.410 kb/s | 143.778 kb/s | +49.77% |
| Screen | 132.410 kb/s | 143.075 kb/s | +49.04% |
| Natural | 96.095 kb/s | 96.090 kb/s | +0.09% |

Auto and explicit screen produced byte-identical one-pass streams at this target. The recreated auto proxy was byte-identical to the natural proxy. Its coding order began 0, 2, 1, 4 while both final auto runs began 0, 8, 4, 2. The screen-only two-pass result still overshoots substantially. A classifier change by itself would miss the underlying spending problem.

Both auto encodes start with three frames at base qindex 1. The first nine output packets already cost 185,640 bits, or 60.4% of the entire budget. The screen path amortizes key cost over a long span and omits the direct frame limit on screen inters. Test a future-cost reserve and a tighter opening limit. The run isolates the symptom, not the contribution of each branch.

### A second failure has a simpler fix

```
splot encode tile.y4m --preset 7 --bitrate 200 --threads 1 --tile-widths 1,3 -o a.ivf
splot encode tile.y4m --preset 7 --bitrate 200 --threads 1 --tile-widths 1,3 --two-pass -o b.ivf
```

With two 200×136 test frames, the first command exits 0. The second exits 2 during first-pass setup because the four-superblock layout exceeds the resized frame edge. Validate the final layout on the final grid. Derive a separate legal layout for the proxy and test tile-group constraints.

**Sources**   [proxy config](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/config.rs#L1170-L1195)   /   [screen key model](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L638-L690)   /   [limits](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L852-L863)   /   [tile geometry](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/gop/header.rs#L53-L81)   /   [edge test](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/intra_frame_tile_layout_tests.rs#L223-L244)

## What survives the first pass

Splot pays for a real encode of a smaller picture. Only a vector of coded bit counts crosses the boundary between passes. The second encoder builds its own view of the source.

### 1   Analyze the input once at reduced size

The CLI requires `--bitrate`, rejects CBR and stdin, and opens a second Y4M reader for analysis. It retains the original reader for the final pass. Both readers obey the frame limit. The CLI also disallows sequence changes with two passes.

The proxy halves each input dimension, rounded, and sets a constant AV2 base qindex of 128 at both 8 and 10 bits. It keeps the requested preset, overrides the nominal mini-GOP size from the bitrate row, and clears denoising, grain, cropping, scheduled resizing, bridge frames and several layering options. A pre-existing resize is replaced. A second pass at half size can therefore have the same dimensions as the probe.

### 2   Turn measured sizes into weights

Each submitted picture gets a slot. The encoder drains coded-frame statistics, adding bits to the slot for the source display index, even for a hidden reference coded early. It discards the frame qindex, PSNR, XPSNR, structure and motion information. A pure show-existing event adds no coded-frame statistic.

```
F = clamp(floor(1000 × kbps × fps_den / fps_num), 1, 2^40)
B = N × F                 S = sum(p[i])
b[i] = min(2^40, floor(B × p[i] / S))     when S > 0
```

Here N is the supplied vector length and p[i] is the proxy bit count. Missing suffix entries and an all-zero vector use F. A zero inside a nonzero vector gets zero. Rescaling every p[i] by the same positive factor preserves every share. The overall difficulty of the title is lost at this step.

### 3   Fit the final window and learn from committed frames

The final encoder plans a group, runs lookahead and temporal dependency modeling (TPL), and supplies complexity, frame offsets and key boosts. Natural VBR sums b[i] for the planned base pictures, applies bounded drift correction and searches for a common base qindex. The individual qindex follows from the offset. Screen content has a separate projection and step limits.

Actual sizes update class-specific rate models for keys and inter layers, with separate flat/detail and screen/natural histories. After initialization the blend is 75% old and 25% observed. The controller tracks both clamped drift and cumulative excess, and can request coarser recodes. These are soft VBR controls. The decoder buffer belongs to CBR and capped CRF.

> **A useful first experiment**   Blend each normalized group share with its fraction of the display duration. Sweep proxy weights of 0, 0.25, 0.5, 0.75 and 1 while leaving local control fixed. If a blend helps Bayshore but hurts FourPeople, use the result to design a confidence rule and validate it on disjoint titles.

**Sources**   [CLI](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-cli/src/commands/encode.rs#L119-L129)   /   [two readers](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/cli_driver.rs#L659-L674)   /   [first pass](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/cli_driver.rs#L791-L826)   /   [proxy settings](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/config.rs#L1158-L1196)   /   [stats drain](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L1193-L1255)   /   [shares](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L310-L331)   /   [budgets and learning](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L412-L516)   /   [TPL](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L1109-L1225)   /   [VBR](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L773-L889)   /   [retry logic](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L1088-L1135)

## Where the passes disagree

The vector is indexed correctly for reordering. The risk is that a picture cost measured as a leaf can later be used to budget an important reference, or vice versa.

| Case | What the source allows | Why it matters |
| --- | --- | --- |
| P5 natural | Both nominal sizes are 4. The adaptive CQP probe can grow to 32 pictures and queue 64 for analysis. VBR can grow to 16 and queue 24. | The first anchor after the key can move. A smaller source can also move cut and motion decisions. |
| P8 auto | The natural bitrate row selects 2 for the proxy override. If the final encoder selects the screen row, its bitrate size can be 8. | Compare auto with explicit screen and natural on both passes. Classification and structure can both change. |
| P10 natural | Both sizes are 1. The quality-mode planner can retain a four-picture low-delay hierarchy. The bitrate path switches this off. | Display order alone cannot detect this mismatch. Record layer and references. |
| 10-bit probe | 128 stays fixed. Splot’s CRF mapping adds 48 indices for equal step relative to sample range. | Compare 128 with 176 and a target-aware probe. 176 is an experimental control. |

The 10-bit Mandelbrot test gives a reason to run that control. With the current fixed probe, luma BD-rate changes by +4.99% at P5, -4.49% at P8 and -5.58% at P10. This pattern alone cannot isolate a bit-depth effect.

### What to test before changing the algorithm

**The initial window loses contrast.** Hold the natural-content window, offsets, model and history fixed. Proxy weights [1, 9] and [9, 1] give the same total window target and initial base. Individual recode limits and subsequent feedback may still differ. The pass-one signal has no direct route into per-picture offsets.

**Opening protection differs by mode.** Nonempty budgets bypass the special 10-bit opening credit. Screen VBR also changes its opening logic and extrapolates future rate from the mean. Even an equal-weight vector can behave differently from one pass. Preserve a uniform-weight control in every experiment.

**A recoverable error can leave a phantom slot.** In the Rust helper, a zero is pushed before the inner encoder accepts the frame. A configuration mismatch followed by a valid retry can inflate N. Append after successful acceptance, before draining. Add a rejection/retry test. This is a source finding, untested through Rust here.

**Tests should preserve intentional behavior.** The legacy Rust vector deliberately accepts a short list and repeated PTS. Keep those semantics for callers. For a strict new record format, reject incomplete or incompatible data. A display-only event can have a valid zero proxy cost. Do not silently interpret it as a missing observation.

**Sources**   [PTS identity](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/tests/packet_identity.rs#L278-L296)   /   [preset rows](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/preset/table.rs#L539-L553)   /   [screen rows](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/preset/screen.rs#L148-L169)   /   [slot limits](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/preset/validate.rs#L80-L97)   /   [row resolution](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/config.rs#L692-L704)   /   [overrides](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/config.rs#L1222-L1246)   /   [planning](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L1866-L2048)   /   [low delay](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/gop.rs#L981-L999)   /   [depth](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L145-L167)   /   [credit](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L572-L584)   /   [screen](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L638-L751)   /   [rejection](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L619-L635)   /   [helper](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L1227-L1241)

## What other encoders do with pass one

The closest production comparison is SVT-AV2. AVM provides a useful alternative for reducing analysis cost. Both place more responsibility on planning than a fixed size vector can carry.

| Implementation | Technique and advantage | Cost or limitation for Splot |
| --- | --- | --- |
| [SVT-AV2](https://github.com/AOMediaCodec/SVT-AV2/blob/ccf93dd74c642744a0363e5f1758af1d5dc12099/Docs/Appendix-Rate-Control.md#L173-L223) | Uses a fast full-size M9 CRF probe in supported modes. Matches the prediction design, seeds qindex from target bits per pixel and depth, and retains picture, layer, qindices and actual bits. This enables target-aware estimates. | Extra pixels cost time. Its closed, random-access VBR restrictions and decode-order feedback simplify scheduling. Preserve Splot’s parallelism. |
| [AVM AV2](https://aomedia.googlesource.com/avm/+/refs/tags/research-v13.0.0/doc/dev_guide/av2_encoder.dox#586) | Restricted 16×16 analysis, motion and reference error statistics, activity and flash recovery. Estimates group importance without emitting a full proxy stream. | Analysis costs need calibration to real coded sizes. Use Splot’s existing motion and cut analysis before introducing new searches. |
| [SVT-AV1](https://github.com/AOMediaCodec/SVT-AV1/blob/main/Docs/Appendix-Rate-Control.md) | The documented fast path halves both axes and bypasses non-reference coding. A useful speed baseline for expensive presets. | Skipping leaves requires imputation. Small moving text, grain and thin edges are vulnerable to sampling loss. |
| [VVenC](https://github.com/fraunhoferhhi/vvenc/blob/529cef5f31baf6cf3cdd602c701e6314548164e7/source/Lib/EncoderLib/RateCtrl.cpp#L797-L827) | Sorts observations into display order, detects cuts and scales groups. Its per-picture controller corrects cumulative error and adjusts QP and lambda together. | The VVC QP scale, perceptual model and GOP policy differ. Transfer the feedback principle and refit the model. |
| [x264](https://github.com/mstorsjo/x264/blob/master/doc/ratecontrol.txt#L280-L285) / [x265](https://x265.readthedocs.io/en/stable/cli.html#cmdoption-slow-firstpass) | Use whole-clip scaling and feedback, or compare matched and turbo first passes. Reusing selected motion hints can save work. | Historical x264 complexity exponents predate MB-tree. Hard reuse of modes across scale or changed references can suppress the best choice. |
| [rav1e](https://docs.rs/rav1e/latest/rav1e/struct.Context.html#method.rc_receive_pass_data) | A Rust pattern for passing frame records, a summary on flush and explicit demand for second-pass statistics. | A public format adds compatibility and failure cases. Keep an internal record first. |

### The important distinction in SVT-AV2

SVT still splits some group bits proportionally. It also predicts how the cost changes with the quantizer step, uses a remaining group budget, and corrects rate error. Its M9-to-M5 fit uses an exponent of 1.25, with factors 0.83 for the sequence and 0.79 for a mini-GOP. These are encoder-specific fitted parameters.

The [VVenC v1.14 benchmarks](https://github.com/fraunhoferhhi/vvenc/wiki/Encoder-Performance#rate-control) show why a single quality number is insufficient. Mean bitrate deviation improves from about 2% to 1.3%. Yet at the faster preset, a four-second intra period and perceptual AQ, MS-SSIM BD-rate against fixed QP worsens from +2.01% to +2.90% in Table VIII.

**Sources**   [SVT-AV2 fit](https://github.com/AOMediaCodec/SVT-AV2/blob/ccf93dd74c642744a0363e5f1758af1d5dc12099/Source/Lib/Codec/pass2_strategy.c#L338-L345)   /   [qstep search](https://github.com/AOMediaCodec/SVT-AV2/blob/ccf93dd74c642744a0363e5f1758af1d5dc12099/Source/Lib/Codec/pass2_strategy.c#L474-L496)   /   [mode limits](https://github.com/AOMediaCodec/SVT-AV2/blob/ccf93dd74c642744a0363e5f1758af1d5dc12099/Docs/Parameters.md#L68)   /   [AVM analysis](https://aomedia.googlesource.com/avm/+/refs/heads/main/av2/encoder/firstpass.c#927)   /   [AVM feedback](https://aomedia.googlesource.com/avm/+/refs/heads/main/av2/encoder/pass2_strategy.c#3139)   /   [VVenC correction](https://github.com/fraunhoferhhi/vvenc/blob/529cef5f31baf6cf3cdd602c701e6314548164e7/source/Lib/EncoderLib/RateCtrl.cpp#L1264-L1310)

## Techniques worth testing first

Published results use different encoders, quality metrics and cost limits. Each study below motivates a separate experiment in Splot.

### 01   Fit the rate response around a measured probe

[Helmrich et al., VCIP 2021](https://www.ecodis.de/video/helmrich_2prc_rev2.pdf) use a fast probe, scale its measured bits, correct the rate-to-quantizer estimate and distribute cumulative error by GOP share. Their equations 17–18 strengthen correction in the last GOP. They also combine rate control with XPSNR-based visual activity.

**Benefit.** Better initial estimates and a way to handle short tails. **Risk.** Aggressive final repayment can destroy quality when bits stop responding to qindex. **Splot test.** Fit a rate model in AV2 quantizer-step space, constrain the change, then measure overshoot and worst-second quality together.

### 02   Allocate what remains, subject to feasibility

[Wang et al., IEEE TCSVT 2017](https://ece.uwaterloo.ca/~z70wang/publications/TCSVT_2Pass_HEVC.pdf) optimize perceptual rate-distortion across HEVC GOPs. Within a group, equations 20–23 allocate the unspent budget by remaining weights, bounded by buffer constraints.

**Benefit.** Spending early becomes explicit and later targets can recover. **Risk.** A full perceptual solver needs reliable distortion curves. A single probe cannot identify their slopes. **Splot test.** Start with remaining-weight accounting and predicted minimum costs. Test marginal quality allocation only after calibration.

### 03   Distinguish noise from useful detail

[Helmrich et al., ICIP 2023](https://www.ecodis.de/video/helmrich_1prc_scc.pdf) use motion-compensated prefilter residuals to estimate noise and improve screen classification and rate control in VVenC. [Shen and Kuo, 2018](https://vcsd-lab.github.io/publications/conference/2018-two-pass-rate-control/) estimate a common lambda from a downsampled HEVC pass and adjust QP to stabilize quality.

**Benefit.** Cheap evidence about whether a reduced image is trustworthy. **Risk.** Motion errors resemble grain. A common lambda can undervalue reference pictures. **Splot test.** Sample source-edge energy and a motion residual before resize, skip the latter when unavailable, and use both to adjust confidence.

### 04   Make scene boundaries useful beyond lookahead

[Li, Han and Xu, ICASSP 2021](https://doi.org/10.1109/ICASSP39728.2021.9414161) classify stationary, high-variance, blended and cut regions using a hidden Markov model, then choose GOP lengths with frame correlations. Their comparison uses fixed GOPs. Splot already adapts its groups.

**Benefit.** Avoid a poor anchor near a fade or cut. **Risk.** Changing the group invalidates reference-dependent estimates. **Splot test.** Use deterministic region labels as soft boundaries for budgeting first. Change actual coding structure in a separate experiment.

## What to defer and why

The main danger is crediting two-pass encoding for gains from a different optimization target, an expensive search or a weaker starting encoder.

### 05   Frame allocation from temporal dependency

[Chen et al., Electronic Imaging 2022](https://doi.org/10.2352/EI.2022.34.10.IPAS-365) used AV1 TPL information for frame rate allocation. They reported 6.15% PSNR and 6.54% VMAF BD-rate savings on forty 360p user videos, using 150 frames per clip. The experiment allowed repeated encoding to approach each picture target.

**Benefit.** It estimates how a poor reference affects future frames. **Risk.** Splot already adjusts frame qindex and superblock importance through TPL. Adding another reference multiplier can count the same benefit twice. Test replacement of a single term under equal recode limits.

### 06   Estimate propagation with reconstructed references

[Han et al., A Quantitative Approach to the Temporal Dependency in Video Coding](https://arxiv.org/abs/2108.11586) compare source and reconstructed predictors and propagate the difference. Their 720p/1080p table reports -3.226% PSNR BD-rate at +5.76% instructions, versus -2.819% for MB-tree-Quant on the same baseline. The baseline already used two passes.

**Benefit.** A more direct estimate of quantization damage. **Risk.** Extra reconstruction and dependence on final references and qindex. Try final-scale analysis on anchors only, after group selection. Reject it if matched-time gains disappear.

### 07   Predict probe costs with a learned model

[Premkumar et al., 2026 preprint](https://arxiv.org/abs/2602.06242) report 33.3% lower total encoding time than VVenC two-pass using feature-based random forests. Their evaluation used 8-bit, 30 fps UHD content, the faster preset and no temporal filtering. B-frame prediction was the weakest, with R² of 0.77.

**Benefit.** Potentially replaces expensive probe coding. **Risk.** Distribution shift across presets, screen content and AV2 tool changes. Train only after a deterministic baseline and held-out traces exist. Retain the analytic fallback.

### 08   Let a learned policy select frame quantizers

[Mandhane et al., MuZero-RC, 2022](https://arxiv.org/abs/2202.06626) report -6.28% PSNR and -1.88% VMAF BD-rate for the augmented VP9 policy. The share within 5% of target was 70.12%, compared with 71.34% for libvpx. They used 3,062 five-second clips.

**Benefit.** A policy can optimize delayed effects. **Risk.** Metric sensitivity, reproducibility, training and maintenance cost. Keep rate accounting deterministic and defer learned control. A learned residual predictor is the smaller experiment.

## Give pass two a budget for the whole title

Keep the current fast path as a control. Add a private two-pass planner inside the existing VBR path, with one owner for budget corrections. Leave one-pass VBR, CBR, CRF and the bitstream syntax unchanged.

### Use the entire duration once

For constant frame rate, calculate B = round(1000 × kbps × N × fps_den / fps_num) in checked wide arithmetic. Carry fractional remainders between allocations. Use the actual accepted frame count from the completed pass. The target covers encoded payload. A requested file-size mode would also need a separate container allowance.

### Allocate a non-overlapping group, then reconcile

```
available = B - committed_payload_bits - in_flight_reservations
slack     = available - sum(floors for all unreserved groups)
plan[g]   = floor[g] + slack × weight[g] / sum(unreserved weights)
```

If all remaining weights are zero, use display duration. For a feasible plan, cap groups with little remaining quality benefit and redistribute the remainder. For a negative slack, flag the target as infeasible under the current model, limit the next group and report the residual. Keep the error visible. Reserve plausible syntax, inter and upcoming key costs before funding a large opening key.

A window can overlap the next one. Use those windows for forecasts. Reserve bits only for new work admitted to coding. At commit, release that reservation and charge actual bytes exactly once. Rejected trials cost CPU only. Attribute hidden references when coded and bill show-existing bytes separately. Reconcile this event ledger with total packet sizes at flush.

> **Do not pay the same debt twice.** If the first of four equal groups consumes 400 kbit of a 1,000 kbit title, three equal groups have 200 kbit each left. Subtracting the old 150 kbit debt again would leave just 150 kbit each. Keep local drift only for deviations within a fixed reservation and settle it at the boundary.

### Keep the local controller useful

Start with fixed weights from today’s vector aggregated over each group. This alone changes nothing if no feedback or bounds intervene. Freeze weights behind the commit point. Reweight only unreserved work, with deterministic tie-breaking, bounded qindex movement and a final remainder. Use the existing TPL offsets and actual local rate model to spend each grant.

For screen content, stop projecting all future frames at the mean when the probe already shows a burst. Protect the cheapest credible future plan and limit the initial key by available headroom. Avoid a late upward qindex spiral on near-flat repeated content.

**Sources**   [current drift](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L506-L526)   /   [screen projection](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L692-L751)   /   [show-existing](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L1293-L1313)   /   [recording](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L1692-L1719)   /   [AVM separate debt design](https://aomedia.googlesource.com/avm/+/refs/heads/main/av2/encoder/pass2_strategy.c#3139)   /   [bounded correction](https://aomedia.googlesource.com/avm/+/refs/heads/main/av2/encoder/ratectrl.c#1995)

## Make each observation trustworthy

Measure what remains predictive after resizing, rate changes and changes of frame role. Keep full-resolution motion, local rate-distortion decisions and reference legality in the final encoder.

### A compact internal record

| Scope | Retain | How to use it |
| --- | --- | --- |
| Sequence | Schema, accepted count, fps, depth, chroma, dimensions, preprocessing, preset, probe mode and forced-key identity. | Reject mismatched cached data. With in-process input, verify count, source identity and preprocessing without rescanning. |
| Display picture | Display index, generation, PTS as metadata, cut and flash flags, type, layer, group, reference fingerprint, probe bits and qindex. | Match by display identity. Treat PTS as nonunique. Downweight frame detail on reference mismatch, retaining valid scene evidence. |
| Source signal | Intra and inter cost, motion share, fine-edge loss after scaling, screen confidence, optional noise proxy. | Retain aggregates. Distinguish missing data, a true repeat and a coded picture with a very small cost. |
| Final encode | Projected bits and grant, actual payload by event, committed qindex, recode count, model residual and any clamp. | Expose in diagnostics. Avoid storing final frame maps in the pass-one record. |

A 64-byte target per picture costs about 26.4 MiB at two hours and 60 fps, before indexes. Today one 8-byte vector is about 3.3 MiB. Share immutable storage, measure peak memory and stream records if necessary. Avoid copying larger records through every Config clone.

### Calibrate in quantizer-step space

```
R_proxy(g, q) = H_g + k_c × max(P_g - H_probe,g, 0) × (Q_probe / Q(q))^e_c
R_fit(g, q)   = w_g × R_proxy(g, q) + (1 - w_g) × R_local(g, q)
```

P is group cost and H is estimated non-scalable overhead. Q is the positive AV2 step, normalized by bit depth, at a common base. For varying probe q, sum per-picture predictions or fit a group reference step. Fit positive scale k and exponent e by preset family, scale and content, with fallback to pooled values for sparse classes. One point cannot identify both.

Use a bounded confidence w based on reference agreement, detail retention, q distance and recent prediction error. With poor confidence, move toward the local estimate and duration-weighted future priors. Keep w fixed while searching q to preserve monotonicity. Calibrate offline, quantize coefficients and test determinism. Never copy SVT’s constants.

**Sources**   [lookahead](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/lookahead.rs#L4-L14)   /   [existing TPL](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/tpl.rs#L4-L34)   /   [frame statistics](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/stats.rs#L6-L34)   /   [quantizer and divisor](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control.rs#L233-L254)   /   [decision trace](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/trace.rs#L204-L251)   /   [SVT model](https://github.com/AOMediaCodec/SVT-AV2/blob/ccf93dd74c642744a0363e5f1758af1d5dc12099/Source/Lib/Codec/pass2_strategy.c#L338-L345)

## What I would merge, in order

Each stage has a distinct failure test. Keep experimental switches internal until the evidence supports an external option.

| Priority | Change and benefit | Risk and acceptance test |
| --- | --- | --- |
| P0   Fix input handling | Derive a legal proxy tile layout and compatible group count. Append a statistics slot only after successful frame acceptance. | No change to the requested final layout. Test full-size edge tiles, rejected input followed by retry, odd sizes, forced keys, partial vectors and legitimate zeros. |
| P0   Measure | Extend the existing bd-rate task with payload parsing, paired one/two-pass rows and explicit target misses. Keep legacy-vs-candidate comparisons separate. | Extra CI time. Put two short cases on PRs and longer rate sweeps on native runs. Assert payload accounting, identical decoded frames across decoders and stable output across threads. |
| P1   Bound spending | Add the title ledger, future-cost reserve and a screen opening limit. First keep the existing probe and local rate model unchanged. | Over-tight limits can starve a key. Repeat the 96 kb/s case and the historical scroll cases. Require lower overshoot without a new worst-second collapse. |
| P1   Match roles | Separate planner policy from quantizer policy. Reuse final VBR planning limits and both content rows. Compare observed order and roles. | Half-size content still differs. Test group-only fallback and confidence blending on mismatches. Recheck Bayshore, FourPeople and mixed camera/UI. |
| P2   Fit rate | Ablate a depth-aware probe, target-bpp initialization, then group calibration and shrinkage toward the local estimate. | More coefficients can overfit. Use held-out titles. Require lower group prediction error and improved realized quality at equal payload. |
| P3   Reduce cost | Try skipping unused quality reductions, then a cheap analysis path, then a matched fast full-size probe on risky sources. | Keep activity needed by AQ and classifier inputs. Prove byte identity for removal of unused work. For other probes compare total time and memory at equal RD. |

### What I would leave out of the first implementation

Defer reusable disk caches, mandatory full-resolution analysis, saved partition trees, neural quantizer control and new two-pass CBR modes. Re-running local search protects against changed references and quantizers. Only introduce another probe if the cheaper variants leave a measured gap.

The previous Splot Auto ticket [#2670](https://github.com/splotlabs/splot/issues/2670) closed as not planned. Its two-read and validation ideas remain useful. Keep this work independent of Auto. The current content classifier is a separate feature. Align evaluation with the XPSNR work in [#3136](https://github.com/splotlabs/splot/issues/3136).

**Sources**   [gate](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/xtask/src/bd_rate.rs#L54-L93)   /   [input checks](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L619-L635)   /   [tile geometry](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/gop/header.rs#L53-L83)   /   [statistics](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L1724-L1749)   /   [mode selection](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L1901-L1945)

## How to decide whether to ship

Use the current two-pass encoder as the regression anchor. Use one-pass VBR at the same preset and at matched total time to decide whether two reads are worth paying for.

### Separate the effects

Run stock one pass, constant nonzero weights, stock two passes, new accounting with old weights, matched planning, calibrated weights and the combined design. Compare each policy with the preceding stage and both stock controls. Use the same input bytes, key requests and scorer. Include an offline full-size probe as a cost reference. A third input traversal is unnecessary in the shipping path.

Use frame-only DecisionTraceRequest on the proxy encoder and final encoder in diagnostic runs. Join committed events by generation and display index, preserve attempt counts, and reject truncated traces. Add actual reference identities where absent. Tracing disables background frame coding. Time a separate run. A custom controller changes TPL and scheduling eligibility, so add the experiment inside stock VBR.

### Extend the existing gate

The eight existing rows include one-pass VBR at P8 and P10 on 33-frame excerpts. The P9 still-to-pan unit test proves a change of allocation and deterministic probe sizes. The 3% pan test is single pass. Keep the round-trip and AVM smoke tests. Parse IVF packet lengths for the rate axis and retain the decoded XPSNR-Y and 6:1:1 scorer.

Add raw 8/10-bit sources, 720p through 4K, noisy dark footage, grain removal, short cuts, flash/fade, pans, animation, scrolling text and mixed UI. Include durations below and across key intervals, 29.97/59.94 fps, repeats and long titles. Split by source title before fitting. Report signed and absolute rate errors, worst one-second quality, p95 packet bursts, recodes, PTS and decoder agreement.

### Provisional release criteria

**Correctness first.** No new input failures, decoder differences, lost frames or accounting gaps. No output changes to unaffected modes. Log infeasible targets and count them separately under a predeclared rule.

**Quality and cost.** On held-out feasible clips of at least 30 seconds, aim for median absolute error ≤1% and p95 ≤3%. Seek at least 1% mean XPSNR-Y BD-rate improvement over stock two-pass with no class worse than 1%, or a material cost saving at neutral quality. Reject new outliers above 5% rate error pending review. Tune these proposed thresholds after baseline runs.

**Native performance.** Require Apple M2 Max and Intel Core i7-12700H, 1T and fixed multi-thread, paired A/A then alternating A/B trials. Record revisions, build flags, power, first packet, p99 latency, both passes, drain, RSS and decoder cost. Keep scoring outside the timer.

**Sources**   [gate metrics](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/xtask/src/bd_rate.rs#L365-L467)   /   [pan tests](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control_tests.rs#L1193-L1253)   /   [single pass](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/rate_control_tests.rs#L793-L825)   /   [smoke](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-cli/tests/encode_decode_roundtrip.rs#L523-L534)   /   [AVM](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/scripts/check-encoder-avm.py#L41-L49)   /   [tracing](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L584-L596)   /   [custom controller](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L385-L391)   /   [trace limits](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/trace.rs#L105-L121)

## How the results were obtained

All quality comparisons use the existing encoder. The proposed controller is a design for future experiments. No repository changes or benchmarks on the owner’s hardware were made.

### Build and material

I used the Linux x86-64 release CLI from [CI run 52296933633](https://github.com/splotlabs/splot/actions/runs/52296933633), artifact perf-base. The binary reports Splot 0.19.0. Its source is [7b7b72c38](https://github.com/splotlabs/splot/commit/7b7b72c38267ca3bc3cae5233ec036799cd96882). The [comparison to the audited main revision](https://github.com/splotlabs/splot/compare/7b7b72c38267ca3bc3cae5233ec036799cd96882...f67f4652533388cf1c6b2f0fa66e9eae8e8986e7) contains only a CI workflow edit. I checked the downloaded archive digest against the GitHub receipt. The AVM decoder from the same run uses revision 01803db6a.

**72 main encodes.** I verified three [EwoutH samples](https://github.com/EwoutH/AV2/tree/6b5210a15d015421ada90da846f4660745583a21/samples) against Splot’s hashes and decoded each Q110 source to Y4M. BlueSky is 640×360 at 25 fps, FourPeople 480×270 at 60 fps, and vertical Bayshore 270×480 at 30000/1001 fps. Each has 130 frames. I tested three presets, four rates, two pass counts and key interval 120. An additional 16 encodes repeated P8 on FourPeople and Bayshore at key interval 240.

**104 diagnostic encodes.** FFmpeg 7.1.6 supplied testsrc2, a hold for 48 frames then a jump to the moving sequence at index 48, and a Mandelbrot zoom exported to 10-bit YUV. Each had 96 frames at 30 fps. I tested 48, 96, 192 and 384 kb/s. The extra P8 screen control used the same moving pattern. These are stress tests. Very high quality can saturate their achievable rate.

### Rate, quality and decoder agreement

I parsed every IVF record and divided summed packet bits by exact duration. I excluded the container header and per-record framing, checked packet counts and PTS, then scored each decoded file with Splot xpsnr. At P8 the main streams contained 2,520 more bits than their CSV totals. The CSV measures coded frames and omits display-only overhead.

I integrated log achieved rate over the common quality interval with PCHIP and checked a global cubic fit. The latter follows Splot’s curve convention with a corrected payload axis. Signs agree across all nine main curves. Some synthetic curves change sign between fits. Avoid summarizing those as a compression gain.

> **Independent decode check.** For all 192 scored files, Splot and the pinned AVM decoder produced identical raw YUV hashes and lengths, covering 21,424 displayed frames. This establishes agreement for the tested outputs only.

### Exploratory CPU cost

On FourPeople at 500 kb/s, P8 took 6.64 vs 8.62 CPU seconds (1.30×), and P10 took 1.51 vs 1.95 CPU seconds (1.29×). These are ratios of medians from three alternating pairs after other test jobs finished on a shared AMD EPYC VM. Each process used one encoder thread. The timer covered the whole encode command and excluded scoring. The initial concurrent batch was noisy and is archived separately. Treat timing as indicative.

**Sources**   [CI base build](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/.github/workflows/ci.yml#L645-L678)   /   [AVM pin](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/.github/workflows/ci.yml#L322-L358)   /   [packet semantics](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/encoder.rs#L44-L67)   /   [CSV data](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/crates/splot-encode/src/cli_driver.rs#L709-L728)   /   [BD-rate gate](https://github.com/splotlabs/splot/blob/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7/xtask/src/bd_rate.rs#L250-L276)
