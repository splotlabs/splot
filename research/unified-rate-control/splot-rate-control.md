# One rate controller for Splot AV2

Build one planner around Splot’s existing CRF quality decisions. Give it a rate target when the caller wants one, a buffer constraint when needed, and the best available forecast.

**+80.41%** One-pass miss on screen

**+3.97%** Two-pass BD-rate on FourPeople

**0 / 126** Tail changes beat both modes

Separate development experiments. The first is a 412 kb/s target on SceneComposition. The second compares seven achieved rates at equal XPSNR-Y. The last counts robust wins across two quality measures, detailed on page 4.

### The first decision to change

On a changing screen, Splot can let an opening key borrow against 96 frame periods. At 412 kb/s, the first key used 41% of the entire 130-frame budget. The next 32 packets alone used another 116%. **Protect the whole opening group and its successors.** A tighter keyframe limit alone leaves most of the failure exposed.

Preserve the relative quantizers that already work in CRF. Estimate a base quality for the remaining work, check each near-term packet against the available buffer, and update the forecast when a coding wave commits. Keep one authoritative count of spent and reserved bits.

### Three objectives and two sources of information

| Request | What the planner should do |
| --- | --- |
| **CRF** | Use the current quality mapping. A cap may force coarser quantization. Unused capacity carries no penalty. |
| **VBR** | Spend an average or finite budget where the next bit improves decoded quality most. Preserve future references and the last group. |
| **CBR** | Track the requested rate over time and stay inside the buffer. Control peak delay. Expose useful payload and optional filler separately. |
| **Lookahead / two-pass** | Supply local features or whole-title estimates to the same planner. In causal operation it sees only the current frame and past commits. |

> **Recommendation.** Start with shared accounting and a screen regression test. Keep current TPL and AQ. Test an AV2 rate predictor against the current model before adding a more expensive optimizer. Keep two-pass opt-in until it beats a freshly measured one-pass anchor.

Scope as of 29 December 2026. Code reviewed at [519c953a0](https://github.com/splotlabs/splot/commit/519c953a0711c2677eaf5ff0bfd7be4e68e8f525). I recalculated 584 archived rows and checked 147 archived combinations. These include repeated outputs and research builds. There were no new encoder runs, native speed tests or repository changes.

Guide   •   2–5  Splot evidence     /     6–9  Code and research     /     10–14  Design     /     15–16  Validation

## The opening can spend the entire title

SceneComposition_1, 1080p15, P8, 130 displays, key interval 120, automatic content selection. Both pass counts exceed the 412 kb/s budget at packet eight.

Cumulative shares at packets 1, 9, 22, 48, 96, 130 were 41.35%, 101.27%, 149.59%, 164.31%, 170.44%, 180.41% for one pass and 41.35%, 101.27%, 149.59%, 164.31%, 172.03%, 200.84% for two passes.

| Target | Passes | First q | First packet | Crossing | Delivered | Rate error |
| --- | --- | --- | --- | --- | --- | --- |
| 135 kb/s | 1 | 65 | 57.58% | 106 | 148.78 kb/s | +10.20% |
| 135 kb/s | 2 | 65 | 57.58% | 26 | 212.02 kb/s | +57.05% |
| 412 kb/s | 1 | 1 | 41.35% | 8 | 743.31 kb/s | +80.41% |
| 412 kb/s | 2 | 1 | 41.35% | 8 | 827.46 kb/s | +100.84% |

The first packet column shows its share of the entire requested budget. Crossings are one-based, as recorded by Splot. Chart lines join archived checkpoints. Both modes overlap through packet 48 at this scale.

### What the bytes establish

At 412 kb/s, 130 / 15 seconds buys 3,570,667 bits. Packet one costs 1,476,432 bits. Packets 2–17 cost 3,390,232 and 18–33 cost 752,912. Even subtracting the first key entirely leaves **4,143,144 bits** in the next 32 packets. Changing the key can also change the later residuals, so this arithmetic describes only the observed stream.

A separate two-pass trial got the 412 result down to 457.75 kb/s and moved the first crossing to packet 121. The final ten displays then took 32.39% of the budget. The trial changed multiple rules. Keep the two boundaries as independent tests.

> **Why the old limit can pass.** With uniform one-pass funding the nominal 96-period allowance at 412 kb/s and 15 fps is about 2.64 Mbit. The 1.48 Mbit first packet fits easily. A check on the whole group would also have to fund the frames that follow.

Sources   [Reproduction](https://github.com/splotlabs/splot/issues/3293)   /   [Four payload records](https://github.com/splotlabs/splot/blob/19c5c68d2a656a6f44a144a066ca1ba7bcaf72cf/research/av2-vbr/compose-clean4.points.csv)   /   [Packet groups](https://github.com/splotlabs/splot/blob/19c5c68d2a656a6f44a144a066ca1ba7bcaf72cf/research/av2-vbr/compose-clean4.windows.csv)   /   [Separate trial](https://github.com/splotlabs/splot/issues/3215#issuecomment-8182085732). Stock build 3eb79bc75. The experiment does not identify a unique first bad commit.

## Accuracy improved while efficiency fell

I recomputed the seven-point P8 curves from 42 camera encodes. Every two-pass output was within 0.70% of its target. Two clips still cost 3–4% more bits at equal luma quality.

| Title | 1p MAE | 2p MAE | BD-Y | BD-611 | Y overlap |
| --- | --- | --- | --- | --- | --- |
| Bayshore | 0.142% | 0.139% | −0.145% | −0.340% | 97.9% |
| BlueSky | 0.388% | 0.579% | +3.042% | +3.986% | 98.4% |
| FourPeople | 0.891% | 0.148% | +3.969% | +4.720% | 98.3% |
| **Equal mean** | **0.473%** | **0.289%** | **+2.289%** | **+2.789%** | — |

MAE is mean absolute relative bitrate error. BD values compare two passes to one using PCHIP over common quality. Positive means a bitrate penalty. BD-611 uses weighted XPSNR (6Y + U + V) / 8. Overlap is the fraction of the union quality span.

### What changes at the same delivered rate

| Average change in dB | Whole clip Y | Worst second Y | Last second Y | P95 jump |
| --- | --- | --- | --- | --- |
| Bayshore | +0.006 | −0.155 | +0.655 | +0.013 |
| BlueSky | −0.128 | +0.674 | +1.202 | −0.254 |
| FourPeople | −0.256 | +0.530 | +0.531 | −0.103 |

Two passes lift the final second on all three clips. On BlueSky and FourPeople they improve the worst second too, while the sequence score falls. The existing trade can be worthwhile for consistency. It deserves an explicit limit on quality dips so the encoder can use the remaining freedom to improve BD-rate.

These deltas integrate each archived scalar on a PCHIP curve over the shared log-rate interval. Negative jump is better. Also inspect the worst individual result. Whole-clip XPSNR and means of frame scores have different pooling.

### Why the baseline matters

The longer lookahead helped both modes. On the newer build, FourPeople now favors one pass. On Bayshore, four points give +0.273% and seven give −0.145%. That crossing is a tie for practical purposes. PCHIP, Akima and cubic fits all retain the two larger losses.

The seven targets are 250, 354, 500, 707, 1,000, 1,414 and 2,000 kb/s. All 42 errors are negative. The improvement in the pooled average is concentrated in FourPeople. BlueSky actually loses accuracy.

Sources   [Camera records](https://github.com/splotlabs/splot/blob/f715c0c11b6b66ae104074912d1fee6f95ba1ec8/research/av2-vbr/main2-7-camera.points.csv)   /   [Baseline change](https://github.com/splotlabs/splot/issues/3209#issuecomment-8176486722)   /   [Original comparison](https://github.com/splotlabs/splot/issues/3209#issuecomment-8178447937). Release 3949810c6, 1T, K120. Three 130-frame transcodes of 2.17–5.2 seconds. No general estimate of typical performance.

## Can a different last key recover the loss?

I tested the recorded outputs against both stock modes. The final ten frames offer some room for improvement. Changing their share alone failed to close the gap on this grid.

Rows give the prefix donor target and columns give the last ten frames’ donor target, in kb/s. Green 1 beats one-pass. Blue 2 beats two-pass. Dark grey marks unchanged pairs. Blank cells beat neither under this test.

The Splot lab combined 120 packets from one two-pass encode with ten from another at a closed key. Seven rates give 49 choices per clip. I checked the 21 same-rate identities and compared each of the 126 remaining combinations to interpolated stock one-pass and two-pass quality at its **actual** bitrate.

| Positive on both XPSNR measures | Bayshore | BlueSky | FourPeople | Total |
| --- | --- | --- | --- | --- |
| Against stock two-pass | 0 | 9 | 12 | 21 |
| Against stock one-pass | 4 | 0 | 0 | 4 |
| Against both stock modes | 0 | 0 | 0 | 0 |

Positive means better than the named anchor on Y and 6:1:1 under all three fits to quality versus log payload rate, using PCHIP, log-linear and cubic least squares. No extrapolation. These point comparisons do not measure BD-rate or significance.

### One example shows the decision risk

The FourPeople 1,000/707 pair delivered 963.20 kb/s. It gained 0.110 dB XPSNR-Y against two-pass but lost 0.165 dB against one-pass using PCHIP. Even with PCHIP alone, no BlueSky or FourPeople alternative improved luma over one-pass.

> **Next experiment.** Hold the terminal policy fixed. Measure the value of moving bits between the opening, middle reference groups and leaves. Check the result against both current anchors before reintroducing a terminal adjustment.

Sources   [147 verified combinations](https://github.com/splotlabs/splot/blob/15f3281bd089449b8734925e485f67cb10f1ebb5/research/av2-vbr/verified-dense.csv)   /   [Donor construction](https://github.com/splotlabs/splot/issues/3217#issuecomment-8178368072)   /   [Both anchor curves](https://github.com/splotlabs/splot/blob/f715c0c11b6b66ae104074912d1fee6f95ba1ec8/research/av2-vbr/main2-7-camera.points.csv). Results are limited to these donor encodes and this one boundary. A fresh encoder could also change references, residuals or within-group allocation.

## Four shortcuts that failed in Splot

Small changes can improve the number they target while moving the failure to another frame. Preserve these cases as controls for any redesign.

### 1   Spending all available credit

On a still-to-motion sequence, allowing all saved credit cut P8 p95 absolute error from 14.18% to 0.67% across the 20 onset positions through frame 80. At onset 64, output moved only from 95.95 to 96.16 kb/s, yet whole-clip Y fell 54.97 → 52.51 dB. The last picture hit q255 and fell from 46.54 to 23.21 dB. Reserve enough to code the tail before releasing savings.

[Transition records](https://github.com/splotlabs/splot/blob/e147804a444adb5462ced6e39a1bba37979ad591/research/av2-vbr/whole4.points.csv)   /   [Earlier control](https://github.com/splotlabs/splot/blob/15071de96d832bbbe4ea3aef5d6538280e86b4f2/research/av2-vbr/onset4.points.csv)   /   [Last-frame evidence](https://github.com/splotlabs/splot/issues/3215#issuecomment-8182077943). These offsets vary one title. Six later offsets per preset remain in the replay and include severe misses even at fine fixed q.

### 2   Replacing the temporal model

| P8, AQ 50 vs existing TPL | Bayshore | BlueSky | FourPeople |
| --- | --- | --- | --- |
| Remove frame offset | +6.22 / +13.01 | +15.22 / +21.37 | +27.43 / +31.15 |
| Halve offset | −1.70 / +1.52 | +1.30 / +4.64 | +7.23 / +9.07 |
| Use propagated noise | −1.20 / +1.87 | +1.22 / +4.75 | +0.09 / +0.31 |

PCHIP BD-rate %, XPSNR-Y / 6:1:1. Even the Bayshore luma gains reverse with AQ off. [AQ 50](https://github.com/splotlabs/splot/blob/d40936787ac562d8471a579f2f09e6415f149931/research/av2-vbr/tpl50.points.csv)   /   [AQ 0](https://github.com/splotlabs/splot/blob/d16eeb1ad02dca7610d9a59a49c3b6420b22da79/research/av2-vbr/tpl0.points.csv)   /   [Interaction](https://github.com/splotlabs/splot/issues/3219#issuecomment-8178624977). Keep frame importance and block AQ fixed in the first controller experiments.

### 3   Making the remaining budget exact

On Bridge Close, a whole-title ledger reduced the absolute error from 0.0225% to 0.0027%, yet the last second lost 0.780 dB. Keep an exact record of what is left. Let a separate allocation rule decide how quickly to repay. [QCIF points](https://github.com/splotlabs/splot/blob/73f79a30d49d4f3939eec5385d6cbb04eb1e2be7/research/av2-vbr/qcif.points.csv)   /   [Trace](https://github.com/splotlabs/splot/issues/3214#issuecomment-8181695878).

### 4   Tuning just the final key

A square-root discount on excess terminal-key weight saved 1.37% Y on BlueSky and 2.60% on FourPeople against the unadjusted two-pass research build. Both still lost to one-pass. A linear discount cut more bits on FourPeople but made bursts and tail quality worse. [Seven-rate trial](https://github.com/splotlabs/splot/blob/87c64cb6307fccac3dd4a16532638e7228d3d71a/research/av2-vbr/end7.points.csv)   /   [Controls](https://github.com/splotlabs/splot/issues/3217#issuecomment-8181434206).

**Another reason to keep the current controls.** In [#3264](https://github.com/splotlabs/splot/pull/3264), limiting mini-GOP length and fitting the buffer reduced reported P8 error from 17.4% to 1.1% at 250 ms. In [#3272](https://github.com/splotlabs/splot/pull/3272), bracketing retries cut 100 ms P8 error from 12.2% to 1.6%. These are separate historical, same-target tests. Neither is an equal-rate BD result.

> **Interpretation.** Exact accounting is necessary. Rate accuracy, compression, temporal stability and burst size must each pass independently. Never average a large local failure away.

## Where the modes already meet

Splot has one public RateController interface. The built-in controllers share prediction and temporal analysis, but decide how much they can spend in several places.

| Current path | Behavior at the pinned revision | Design consequence |
| --- | --- | --- |
| [Dispatch](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/encoder.rs#L1729-L1756) and [CRF](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L148-L198) | CRF sets a depth-adjusted base of 4 × CRF plus the range shift. Capped CRF calls Cbr::capped. Cbr contains Vbr. | Keep the CRF scale and a direct, allocation-free path. CQP, including lossless, stays independent. |
| [Window](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/encoder.rs#L942-L1109) and [TPL](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/tpl.rs#L321-L364) | The planner supplies coding and display indices, layer, cost, q offset, screen flags and group end. TPL propagates reference value. AQ can change cost. | Use the same frame plan. Distinguish a known title end, a predicted scene boundary and a queue boundary. |
| [VBR model](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L471-L540) and [update](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L542-L607) | Bits scale with complexity divided by a qstep-based term. Separate flat/detail classes learn a Q8 scale with a 3:1 moving average. | Keep as baseline. Measure signed prediction residuals at the q actually used, separately from budget error. |
| [Screen pricing](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L703-L825) and [limits](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L838-L953) | The opening can amortize a key over 96 frames. The retry ceiling expands the budget by 96 / window length. Screen inter frames have no VBR frame limit. | A discounted forecast and expanded ceiling can reinforce each other. Limit physical spending across the whole admitted group. |
| [Buffer fit](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L1043-L1148) and [CBR](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L1186-L1312) | CBR adds a q range, a pending estimate, opening reserve and tail adjustment. The fit skips screen anchors. A separate buffer still checks actual sizes. | Keep a predictive prefix check and a final check. Feed both the same byte and time events. |
| [Probe](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/config.rs#L1163-L1198) and [weights](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L471-L495) | The half-size probe uses qindex 128. VBR receives display-indexed bit counts. A nonempty budget vector changes screen and future-key rules as well as weights. | Compare empty, uniform nonempty and real vectors. Separate “has evidence” from the choice of charging rule. |

**There are two clocks.** [VBR learning](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L542-L555) applies the display-index budget when a coded picture commits. The [packet path](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/encoder.rs#L1184-L1220) closes a temporal unit later. That difference is intentional for hidden pictures. Test balance at both boundaries.

### Two implementation traps

**Ending is inferred.** The VBR path tests whether the last planned display advanced. That is a useful hint but cannot identify every flush or forced key. The CLI’s [frame count hint](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/cli_driver.rs#L683-L705) can also come from a requested limit. Only trusted length or accepted frames at drain should settle a finite budget.

**A custom controller changes the experiment.** It affects [TPL eligibility](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/encoder.rs#L1563-L1570) and [independent scheduling](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/flight.rs#L48-L66). Run comparisons in the built-in path with identical planning before changing the public interface.

The branches above are code observations. No trace proves that one condition alone caused the screen regression. Preserve the existing [limit tests](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control_tests.rs#L1721-L1765) as comparators and add packet-level tests for the new contract.

## What current AV2 encoders do

The closest comparison comes from SVT-AV2’s December 2026 encoder work. Its own results show how a model can close much of the quality gap while still missing bitrate targets.

| SVT-AV2 M5 | BD vs own CRF | Mean abs. miss | Within ±5% | Worst miss |
| --- | --- | --- | --- | --- |
| One-pass VBR | +1.11% | 13.9% | 25% | −36% / +76% |
| Two-pass VBR | +2.01% | 4.5% | 61% | −20% / +10% |

[SVT-AV2 PR 602](https://github.com/AOMediaCodec/SVT-AV2/pull/602) • 11 Dec 2026. Project-reported results, 108 encodes per accuracy row. The composite uses different quality measures from Splot’s gate. These results cannot rank the two encoders.

### Keep the hierarchy and recalibrate the rate model

The one-pass M5 penalty in this study fell from +34.92% to +1.11% after a bundle of changes. SVT fitted an AV2 model using motion error, variance and q, returned key savings to the group, and aligned parts of the reference hierarchy with CRF. The experiment does not isolate a contribution from each change.

The [SVT-AV2 design](https://github.com/AOMediaCodec/SVT-AV2/blob/263896a86f52c227510626cda77a2ea12b937a66/Docs/Appendix-Rate-Control.md) uses motion estimates for one pass and a faster CRF encode with a matching hierarchy for two. It records role, q and size, then adjusts for qstep and preset. It serializes picture feedback in bitrate modes. Borrow the ordering and test the features. Preserve Splot’s parallel waves and fit its own coefficients.

### The hardest short clips still miss

On a **different** 51-clip set with four targets per clip, [PR 609](https://github.com/AOMediaCodec/SVT-AV2/pull/609) widened the allowed quantizer range more quickly after large overshoots. At M5, mean absolute error on 60 frames went from 40.4% to 37.2%. On 130 frames it went from 15.8% to 14.5%. Emergency correction helps after the first miss. It cannot retrieve bytes already committed.

### Two checks worth porting

[AVM rate control](https://aomedia.googlesource.com/avm/+/bace6f58abc8a6025151302df2e15ef41c7749f8/av2/encoder/ratectrl.c#265) charges coded non-immediate output without granting another frame interval. Its [model correction](https://aomedia.googlesource.com/avm/+/bace6f58abc8a6025151302df2e15ef41c7749f8/av2/encoder/ratectrl.c#536) compares size with a prediction at the coded q. Use the actual Splot output schedule for time accounting.

[SVT’s truncated-GOP fix](https://github.com/AOMediaCodec/SVT-AV2/commit/6a5f8d18543fe1bdf00f5ddb103afa2153254fb2) returns savings to a group that can shrink at EOF. A [libaom two-pass fix](https://aomedia.googlesource.com/aom/+/03afa68a2191752320db67e27d07115a5c5a4c7a) suppresses fast redistribution while overspending. Both point to a single owner for unused bits.

A real [SVT-AV2 recode bug](https://github.com/AOMediaCodec/SVT-AV2/pull/558) kept a primary reference selected for the old q. The decoder chose a different entropy context. Test q-dependent reference choices, CDF initialization and reconstruction after every retry. Test for this in Splot before changing the retry path.

SVT-AV2 restricts CBR to experimental low delay, VBR to random access and multipass to closed-GOP VBR. These restrictions belong to that implementation. They need not constrain Splot’s internal design.

## Spend bits where they prevent distortion

The strongest reason to keep Splot’s reference-aware quantizers is the cost of damaging a picture that many later frames copy. Research also shows why λ tuning and rate tracking need separate experiments.

### AV1 and HEVC foundations

[Chen et al. · AV1 temporal dependency allocation · 2022](https://doi.org/10.2352/EI.2022.34.10.IPAS-365) used the reference graph to estimate how errors propagate. Across 40 short 360p clips, the authors reported **−6.15% PSNR and −6.54% VMAF BD-rate** versus the older libaom first-pass allocator. They allowed repeated frame encodes to hit targets. Test a fixed-retry version in Splot before attributing gains to allocation.

[Li et al. · λ-domain control · 2014](https://doi.org/10.1109/TIP.2014.2336550) model the relationship between rate and marginal distortion cost. [Wang et al. · HEVC two-pass VBR · 2017](https://ece.uwaterloo.ca/~z70wang/publications/TCSVT_2Pass_HEVC.pdf) equalize a perceptual λ across GOPs before local allocation. The useful principle is equal marginal benefit. The SSIM-specific calibration does not transfer directly to XPSNR.

[Ringis et al. · libaom λ search · 2023](https://doi.org/10.3389/frsip.2023.1205104) found 2.47% average MS-SSIM BD savings with per-clip, frame-type tuning versus 0.69% with one factor per clip on 100 AV1 videos. This was an expensive offline search. Use it to estimate headroom on a small training set.

### Recent hierarchical and screen-content work

[Wang et al. · Information Sciences · Nov 2025](https://doi.org/10.1016/j.ins.2025.122333) split GOP-level dependency and frame distortion feedback, including skipped and coded regions. [Lu et al. · JVCIR · Jan 2026](https://doi.org/10.1016/j.jvcir.2025.104705) separate skip cost before distributing non-skip bits with a gradient-sensitive objective. Test the skip split first. A full game-theoretic solver would add work with no verified AV2 benefit.

[Gong, Li and Yang · IEEE Transactions on Broadcasting · 2026](https://doi.org/10.1109/TBC.2026.3735583) report a quadratic rate model with spatial and temporal screen classification, with −4.35% average BD-rate against VVC’s recommended controller. Compare a monotone curved model with the current square-root rule on still text, scroll and changing slides. [Earlier low-delay VVC work](https://doi.org/10.1109/TCSVT.2023.3243225) likewise models screen residuals before allocation.

[Jeon and Choi · 30 Nov 2026](https://doi.org/10.5909/JBE.2026.31.6.1282) adapt λ using statistics from 16 pictures. VTM 23.11 random access Main10 showed −0.25% Y and −2.58% / −2.31% U / V. The authors call for independent threshold validation. This is RDO evidence, with no CBR guarantee.

[Helmrich et al. · VVenC · ICIP 2023](https://www.ecodis.de/video/helmrich_1prc_scc.pdf#page=1) reuse prefilter data for screen detection and GOP rate control. Table 2 reports −0.75% YUV XPSNR BD-rate at 101% runtime versus their prior RC. A +3.04% penalty remained against fixed QP. Keep a fixed-quality efficiency comparison alongside the mode regression gate.

Evidence limits   •   Wang 2025, Lu 2026 and the low-delay screen paper were assessed from abstracts. For Gong et al. the [indexed abstract](https://documentation.eurekamag.com/research/111/112/111112534.php) was available. Treat these as model candidates. Reported gains have different baselines and cannot be added.

## Use learning to improve the forecast

An accurate global rate can coexist with poor frame predictions. A good prediction can still lead to an unsafe packet burst. Test each stage on its own output.

### Which models merit a trial?

[Premkumar et al. · VVenC · Feb 2026 preprint](https://arxiv.org/abs/2602.06242) replace the first pass with frame-type random forests. Table II reports 33.3% lower total time versus two passes and 0.05% target deviation on six UHD random-access clips. Table I gives I/P/B errors of 6.84%, 8.21% and **12.94%** despite a broader statement below 9%. Reuse lookahead features as a prior and validate real output.

[Eichermüller et al. · SVT-AV1 · 2024](https://arxiv.org/html/2407.05900v1) show that the motion-search plus VCA predictor’s P5 error rises from 5.3% on Inter4K to 11.9% on AOM material. That is their log-rate error metric. Measure signed payload error on both originals and transcodes.

[Zhao et al. · TCSVT · Jan 2026 issue](https://doi.org/10.1109/TCSVT.2025.3595555) combine learned block weights with dependency-aware λ. Their abstract reports −6.48% PSNR and −13.75% VMAF BD-rate versus VTM 19 Low Delay P. A block network overlaps Splot’s AQ and TPL work. Defer it until that interaction can be isolated.

### The controller still owns the constraints

[Xu et al. · Apr 2026 preprint](https://arxiv.org/html/2604.20104v1) use log-domain PI with bounded integration and increments. They disable the derivative term because it amplifies noise. Their feedback is an entropy estimate in a neural codec. Use emitted bits in Splot and avoid adding another integral on top of cumulative debt.

[Mandhane et al. · MuZero-RC / VP9 · 2022](https://arxiv.org/pdf/2202.06626) report −4.72% PSNR BD-rate and 84.14% within ±5% of target. The augmented variant achieves −6.28% but only 70.12% within ±5%, versus 71.34% for libvpx. A single reward can favor a less reliable result.

### How much can a forecast guarantee?

[Helmrich et al. · VVenC capped quality · ICIP 2024](https://www.ecodis.de/video/helmrich_ccqf_rev1.pdf#page=1) use spatial activity and motion-compensated prefilter statistics. Their UHD XPSNR-YUV penalty averaged 0.99%, yet HD Spree averaged 129% of the cap in Table 3. Use a cheap advance estimate and verify each packet. A GOP average alone cannot guarantee a peak limit.

Splot also has a [negative calibration result](https://github.com/splotlabs/splot/issues/3218#issuecomment-8182309177). A role-based update reduced held-out calibration mean absolute log error from 0.630 to 0.501. On separate development sources it rose from 0.122 to 0.130. Require benefits on unseen titles and in live encoding.

### Live delivery needs an independent delay measure

[Meng et al. · MAE · NSDI 2026](https://www.usenix.org/system/files/nsdi26-meng.pdf) shrink a virtual allowance during congestion. Their WebRTC and x264 system reduced p99 latency by 54.7% in trace experiments. [Meta’s AV1 deployment · June 2026](https://engineering.fb.com/2026/06/22/video-engineering/adopting-av1-for-real-time-communication-rtc-meta/) tracks the time needed to send queued bits and the new frame. Sustained undershoot can impede bandwidth estimation. Keep pacing and bandwidth probing outside Splot.

The MAE result combines transport and encoder changes. It is not a forecast of Splot latency. Compare sender delay and actual buffer excursions for each low-delay configuration.

## Which approach fits Splot?

Use the current quality hierarchy as the baseline. Add a constrained search over base quantizers, then test whether different groups benefit from different base values.

| Approach | Why consider it | Failure mode and decision |
| --- | --- | --- |
| **More local clamps** | Small diffs for a well-understood bug. Low runtime cost. | Masks systematic prediction errors. Keep the final safety check and remove superseded exceptions. |
| **PI or PID alone** | Causal, cheap and easy to drive from measured bits. | Feedback arrives after a burst. Derivatives react to normal layer changes. Test bounded PI only as a causal baseline. |
| **Shared CRF shape and base-q search** | Preserves TPL and quantizer ordering. Existing integer qstep search is close. Works at all horizons. | One base neglects differing marginal value. Start here and refit the uncommitted suffix after each wave. |
| **Hierarchical R–λ allocation** | Makes cross-scene and cross-GOP trades explicit. Estimates how much distortion the next bit removes. | Needs reliable slopes and normalized units. Test a small group-level model as a challenger. |
| **Receding-horizon planning** | Check near-term packet prefixes and long-term budget together. Correct after real output. | A full nonlinear solver is expensive and relies on forecasts. Use short prefix simulation with integer search. |
| **Coded probe or learned prior** | Improves information about unseen scenes. A cheap predictor can reduce first-pass cost. | Role, scale, bit depth and speed can change errors. Gate by transfer accuracy. Preserve a deterministic fallback. |
| **End-to-end RL / neural control** | Can learn interactions beyond simple power curves. | Costly training, unstable under new presets, weak hard guarantees. Defer. Export a small bounded residual only if it wins. |

### Useful precedents for a small implementation

[rav1e](https://github.com/xiph/rav1e/blob/9bcf74a1a4b10719f9ac13b90dabbf8fba42f929/src/rate.rs#L723-L1035) combines forecast or pass data with a reservoir search over log quantizer. [VVenC](https://github.com/fraunhoferhhi/vvenc/blob/529cef5f31baf6cf3cdd602c701e6314548164e7/source/Lib/EncoderLib/RateCtrl.cpp#L749-L832) feeds cached GOPs and offline pass data into common processing. [x264](https://github.com/mirror/x264/blob/c24e06c2e184345ceb33eb20a15d1024d9fd3497/encoder/ratecontrol.c#L2217-L2245) reserves in-flight bits. [libaom’s experimental VBR path](https://aomedia.googlesource.com/aom/+/refs/heads/main/av1/encoder/tpl_model.c#2660) estimates group cost using role and TPL step ratios.

> **Preferred combination.** One shared base-q search, a separate check of packet feasibility and one ordered update per commit. Add group-level R–λ only after the simple controller has a measured weakness.

## Separate the request from the forecast

Keep today’s public modes. Internally, specify what to optimize, which constraints apply and how far the encoder can see. A longer forecast changes the evidence available to the same decision.

~~~text
Goal       = Quality(crf)  |  Average(rate)  |  Track(rate)
Limits     = optional buffer(capacity, initial, refill) + retry policy
Evidence   = current features + optional lookahead + optional pass data
Extent     = unknown duration | hint | verified duration | drained
Decision   = base q + existing offsets + reservation + reason
~~~

| Public request | Goal and limits | Evidence and expected behavior |
| --- | --- | --- |
| CRF | Quality only | Keep the current base and offsets exactly. Skip rate fitting, history and reservations. |
| Capped CRF | Quality + max-rate buffer | Use the desired CRF whenever feasible. Increase base q only under pressure. No catch-up spending or filler. |
| VBR, streaming | Average, unknown end | Track long-run balance. Permit bounded borrowing over known work. At EOF settle only remaining feasible bits. |
| VBR, two passes | Average, verified duration | Use verified duration and group forecasts. Reprice the suffix after each commit. |
| CBR, buffered | Track + buffer | Use available future frames for scheduling. Check every predicted and emitted temporal unit. Optional padding is explicit. |
| CBR, low delay | Track + buffer | Current picture and committed history only. No hidden wait for future frames. Respect the current low-delay contract. |

### Make a failed probe a true fallback

The first pass should improve estimates of cost or utility. It must not silently switch the screen classifier, key charging, TPL, GOP plan or timing. Preserve legacy behavior at the public vector boundary. A private test with zero probe confidence should reproduce the same decisions as the corresponding length-aware one-pass planner.

Keep the existing [RateController API](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L72-L125). Implement shared state as concrete private Rust types. Leave the extension point, raw first-pass vector and CQP semantics intact. Do not expose a matrix of untested CLI combinations. Offline stats for a capped or tracked stream can be an internal experiment later.

The internal representation is a proposal. Keep the fast independent scheduling of eligible CRF/CQP configurations. Treat “causal” as an information restriction at decision time.

## Predict size at the q that will be coded

Start with a fixed, monotone estimate for a frozen plan. Adapt its scale from accepted pictures. Treat model error, budget debt and packet risk as different signals.

### A minimal rate model to challenge the existing predictor

~~~text
s(q,d) = AV2 luma AC step in sample units / 2^(d - 8)
R_i(q) = H_i + A_i × [s(q,d) / s_ref]^(-b_i)       A_i ≥ 0, b_i > 0
e_i    = clip(log2((actual_i + ε) / (R_i(q_used) + ε)), -E, +E)
g_new  = clip(g_old + gain × e_i, g_min, g_max)
~~~

Use Splot’s quantizer tables. H is the estimated fixed cost of this coding event, A is residual scale at a common reference step, and b is rate sensitivity. Model A as a function of luma residual, skipped or copied area, motion, reference quality and a multiplicative correction 2^g. Fit b offline by role, using several q values for comparable input and prediction structure. One probe cannot identify both scale and slope.

First freeze the current divisor and test the feedback rule alone. Compare today’s arithmetic moving average with clipped log updates, then a scalar Kalman update using residual variance. [SVT-AV1’s CBR implementation](https://github.com/AOMediaCodec/SVT-AV1/blob/2b58f5bf1c63c14972979094cb7eed2f99f6a1ad/Source/Lib/Codec/rc_rtc_cbr.c#L691-L773) shares an inter correction with layer-specific adjustment. Key and inter history stay separate. Test each independently. Do not update residual parameters from filler, repeats or rejected attempts.

### The first few pictures dominate the risk

A page with no motion, a scrolling copy and a slide transition may have similar downscaled SATD. Compare changed block coverage, repeated rows, coherent displacement and motion-compensated residual. A small stationary header should not veto the moving area. Interpolate between still and change models with a confidence score. Keep the same budget equation for both.

Forecast the cost of the full key and following references at the candidate q. Estimate a conservative upper error from **packet-group** residuals. Use upper estimates near a binding limit and central estimates in the unconstrained quality search. Calibrate coverage on held-out titles. Summing a high percentile per frame can itself create chronic undershoot.

### What to keep fixed during fitting

For a cold start compare the present priors against role-specific priors fitted on disjoint raw sources. Compare 8-bit and 10-bit at equivalent normalized steps. Splot’s legal lossy qindex ceilings are 255 and 303 respectively.

Use the current [λ mapping](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rd/mod.rs#L244-L288) and [block propagation](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/tpl.rs#L425-L464). Keep reference q and classification fixed within each inner fit. Check neighboring solutions after replaying actual dependent q changes. Re-evaluate the suffix if the original monotonicity assumption breaks.

Avoid copying external coefficients or tables. Quantize fitted parameters after training and verify monotonicity across legal depths and qindices. Report cold starts, cuts, natural motion and screen transitions separately.

## Spend the remaining budget once

Allocate across groups, then fit the actual planned pictures inside each group. Replan only the work that has not been committed. Future windows can overlap without earning a second budget.

### 1   Choose the spending horizon

~~~text
T(n) = round_half_up(rate_bps × n × fps_den / fps_num)
B    = T(N) − committed_payload − reservations_of_other_work
S    = B − sum(future_group_floors)
G_i  = floor_i + S × w_i / sum(w)      for feasible, uncapped groups
~~~

N is a verified display count. A planning call replacing an existing reservation excludes only its own reservation. Floors cover plausible syntax and future reference costs and are estimates unless proven. Use exact cumulative differences for each refill. Carry rounding residuals, reassign capped shares and fall back to duration when all weights vanish. Negative slack is an explicit event.

With no known end, replace T(N) by accrued bits plus the rate times the duration of unique future displays. Limit borrowing against unseen work and discount uncertain reuse. The local balance already includes previous overspend. Do not debit it again. At a cut, reset prediction confidence and retain the bit balance.

### 2   Start with the existing quality structure

Estimate w from group cost at a shared reference quality. Beyond visible lookahead, use duration or validated pass evidence. For visible groups, compare current importance-adjusted cost with a common-q forecast. Use one normalization across groups. Interpolate **normalized** probe and local shares only when both describe the same spans. Keep a separate all-duration baseline.

Test a second model only if unequal marginal returns persist. With positive estimated scalable bits x, model distortion as D = a × x^(−p). Fit a and p on independent data, then equalize weighted marginal return, clipping at feasible bounds.

~~~text
x_i(μ) = clamp((p_i × a_i × weight_i / μ)^(1/(1+p_i)), lo_i, hi_i)
Choose μ so Σ(H_i + x_i) fits B.  For p = 1, x scales as √(a × weight).
~~~

For known spans, evaluate cumulative weights or a suffix sum once. Keep the online work proportional to the active horizon and q search. Never scan the whole remaining title on every frame.

Use one utility weight per dependency. If the q offsets already incorporate TPL, do not multiply that same benefit into group weights again. A surrogate for pooled distortion must be validated against decoded sequence XPSNR. A simple mean of per-frame dB is a different objective.

In an [18-comparison diagnostic](https://github.com/splotlabs/splot/issues/3217#issuecomment-8182636708) on frozen abf4940d3, mean absolute log error for a relative marginal benefit estimate was 0.426 using raw bits, 0.211 using √(bits × duration) and 0.177 using √(bits × summed root error). Bayshore favored raw bits. Compare all three live. These correlated observations do not establish a BD-rate gain.

## A packet must fit before it leaves

Use one ordered stream of coding and output events. Maintain distinct totals for target error, the application’s buffer, and any AV2 decoder-model validation.

### Use an unambiguous buffer convention

~~~text
C_t = decoder credit before temporal unit t, in bits
U_t = all coded + display-only + other payload + actual filler bits
violation_t = max(0, U_t − C_t)                 check before clipping
C_next = min(capacity, C_t − U_t + refill_t)   on a feasible unit
~~~

Hidden pictures charge bytes without another refill. Close the temporal unit once per output period in the current Splot path. If available credit would exceed capacity, count unused opportunity or emit permitted padding and bill its actual OBU size. Never report that padding as useful video. Keep raw violations visible even when the internal state saturates.

### Decision order for each coding wave

**1. Forecast.** At the current CRF shape, simulate all upcoming temporal units through at least the next important reference where visible. Reserve sibling work once. If a prefix is too large, raise its base q and reprice dependent frames. If saving more would waste usable CBR capacity, refine a valuable earlier picture when useful.

**2. Select.** Search the integer base with fixed offsets. Check both neighboring q values. Use the closest feasible rate for VBR and the safe side for a cap. Relax q smoothing before risking a buffer violation. For capped CRF, preserve the base floor even if extra bits remain. Check the entire candidate after any tail adjustment.

**3. Commit.** Recheck actual bytes including bridges and headers before publishing references. Retry only from a clean snapshot. Settle the one reservation and update the model at the selected q. Reconcile all events with final packet lengths without a second debit.

**4. Fail explicitly.** If the coarsest legal choice still cannot fit, report infeasibility before publishing under a strict contract. A best-effort contract must expose the violation. Skip, resize, delay and lossless changes require their own explicit policy.

> **AV2 conformance is a separate test.** [Annex E](https://av2.aomedia.org/v1.0.0/index.html) uses decodable frame groups, operating points, layers and removal timing. A show-existing event can belong to a different accounting group. Overflow is forbidden. Strict mode also forbids underflow. If timing is missing, mark the result unverified.

For real-time transport also track sender delay as (unsent bits + new packet bits) / current link rate. A token budget alone cannot predict burst latency. [Splot buffer](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/rate_control.rs#L1390-L1448)   /   [Output](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/encoder.rs#L1199-L1236)   /   [Retry loop](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/flight.rs#L906-L948).

## What to build first

Keep the current development, timing and release work separate. The first experiment should change only the physical allowance of the opening and its immediate successors.

### A   Establish one observable baseline

Pin a fresh base on both sides. Run SceneComposition 135/412, changing screen, Wikipedia, still text, scroll under a stationary header and the P7 Drive/Sky cut. Trace the planned group end, q, undiscounted predicted size, charged size, active reservations, remaining funds, recodes, output packet and reasons for each constraint. Reconcile actual bytes to independent IVF parsing at flush.

Run this first as a read-only check beside the built-in controller. Preserve hashes, output order, launch timing rules and public behavior with telemetry disabled. Reuse [FrameAttempt](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/trace.rs#L207-L256) and the [ordered commit point](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/crates/splot-encode/src/flight.rs#L817-L856). A rejected attempt uses CPU and never earns a refill.

### B   Isolate the opening and tail fixes

Use a 2 × 2 experiment. Vary full versus amortized predicted key cost and present versus reserve-aware group limits. Keep screen classification, q model, TPL, key positions and pass evidence unchanged. Measure both pass counts. Then vary transition onset, forced keys, GOP length and how much of the tail is known. A key-only fix must also protect the following inter bundle.

Cover [#3293](https://github.com/splotlabs/splot/issues/3293) separately from the two-pass work in [#3214](https://github.com/splotlabs/splot/issues/3214) and [#3215](https://github.com/splotlabs/splot/issues/3215). Confirm the known still and scrolling controls. Include cheap frames after debt, new motion before another key, and a final partial GOP with 1, 2, 7, 9, 10 or 17 displays.

### C   Change one predictor or allocator at a time

Ablate current versus log-scale feedback, then role pooling, then rate curvature. Freeze the best simple predictor before testing group allocation. Compare duration, current raw weights, normalized cost at a common reference quality, then a slope-aware allocation. Include an independent check where every group has the same cost.

Evaluate live estimates and first-pass information under identical constraints. Measure probe cost at half size and a fast full-size preset. Test the [lookahead work](https://github.com/splotlabs/splot/issues/3265) independently of [two-pass VBR](https://github.com/splotlabs/splot/issues/3208). Run the [P7 cut](https://github.com/splotlabs/splot/issues/3259) with incoming-key charging, debt and layer changes isolated.

CBR matrix   •   100, 250, 500, 1,000 and 2,000 ms buffers, empty/half/full startup, filler on/off, forced keys, hidden bundles, scene cut and motion onset. Simulate 2 → 0.5 → 2 Mb/s steps in a replay harness if live changes are unavailable. Preserve existing backlog at a rate change. Track useful payload recovery time and p99 queue delay.

> **D   Integrate only proven changes.** CBR must retain short-buffer protections. Capped CRF must recover its requested quality when pressure clears. Keep unbounded CRF byte-identical in the refactor. Delete failed experiments and any branches they supersede.

## What earns a change of default

Compare against the current version of each mode and against the current CRF efficiency curve. For two-pass, also beat the best supported one-pass setting at comparable total work.

| Question | Release evidence |
| --- | --- |
| **Is the rate right?** | Use IVF payload, including display-only bytes, excluding file and record headers. Report signed bias, absolute median, p95, maxima and every miss over 5%. Separate useful bits from padding. |
| **Does it compress better?** | Measure XPSNR-Y, weighted 6:1:1, and independent perceptual metrics. Plot equal-rate deltas and BD-rate over shared quality. Flag missing points, crossings, saturation and narrow support. |
| **Are bursts safe?** | Check every temporal unit with its real initial buffer. Report minimum credit, violations, unused refill, packet p95/peak, sender p99 delay and 100/500/1,000 ms rates. Check Annex E separately. |
| **Is quality stable?** | Report the worst sliding second, last second, p95 absolute frame-quality jump, q saturation by role, worst cut and recode counts. Verify AVM decode and reconstruction. |
| **Is total cost acceptable?** | Time both passes, setup and drain. Use Apple M2 Max and Intel Core i7-12700H separately at 1T and fixed 4T. Check 1T/N determinism, wall, CPU, RSS, first packet, p99 interval and retry work. |

### Keep the existing gates and add the missing stress cases

The pinned [xtask gate](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/xtask/src/bd_rate.rs#L74-L164) has five points and 37 rows. Its SceneComposition row uses CRF. The screen VBR rows exercise scroll at P10. Add P8 changing-screen rows with both pass counts, capped CRF, and short-buffer CBR. The [current error verdict](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/xtask/src/bd_rate.rs#L752-L790) limits the increase in row mean error. Test the absolute and worst-case errors independently.

Respect the [frozen two-pass protocol](https://github.com/splotlabs/splot/issues/3209#issuecomment-8154941829). For feasible clips ≥30 s, median absolute error <1%, p95 <3%, no unexplained >5%. For a quality win, mean BD-Y ≤−1%, paired 95% upper bound below zero, worst title ≤+2%, mean 6:1:1 ≤0%. Also enforce the full per-class, perceptual, latency, memory and temporal limits. Keep related titles together and hold final titles out of tuning.

### How to reproduce this review

The companion archive contains the Markdown report, input tables, source URLs, checksums, analysis and numerical tests. Run python3 replay.py and python3 test_contract.py after extraction. The replay checks payload arithmetic, donor identities and 30 curve comparisons. The 16 synthetic tests check the proposed arithmetic. Neither script encodes media.

Method   [Herglotz et al. on BD interpolation](https://arxiv.org/abs/2304.12852)   /   [Splot cubic fit](https://github.com/splotlabs/splot/blob/519c953a0711c2677eaf5ff0bfd7be4e68e8f525/xtask/src/bd_rate.rs#L847-L909)   /   [Rival comparison limits](https://github.com/splotlabs/splot/issues/3221#issuecomment-8179486702). Data and code have different pinned revisions. No performance or market-leadership claim follows from these records.
