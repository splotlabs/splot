<!-- SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 -->
<!-- SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> -->

# Temporal guardrails on the development runs

**No-go for release of the tested global budget policies.** Moving bits away from the opening helped the end of one motion clip. The camera trials also show real late losses, even when the new and baseline payloads differ by less than 0.1%. Test pre-key debt and opening quality separately before combining them.

These are quality and payload diagnostics from 2026-12-28 receipts. No new encodes, matched-time comparisons or native qualification. See [source revisions, executable digests and flags](README.md#sources-and-flags), [point settings and hashes](results/points.csv), [measured pairs](results/measured.csv), [estimated pairs](results/common.csv) and [coverage](results/coverage.csv). The measurements use the [frozen window and percentile definitions](https://github.com/splotlabs/splot/issues/3209#issuecomment-8154941829). The ±1% near-rate band is descriptive. Exact equality and interpolation have separate rows.

## Measured close pairs

At preset 8, 500 kb/s, 1T, key interval 120, compare each two-pass arm to the traced stock-policy stream in `obsv1`. Both cameras have keys at 0 and 120. Every pair in this table has unchanged zero final-pass recodes. The largest payload difference is +0.086%. Negative dB means a loss.

| Arm | Bayshore worst second | Bayshore last second | FourPeople worst second | FourPeople last second |
|---|---:|---:|---:|---:|
| Aligned only | +0.223 | −0.281 | −0.002 | −0.002 |
| Ledger, uniform | +1.203 | −1.062 | −0.829 | −0.829 |
| Ledger, 25% probe | +1.616 | −0.930 | −0.744 | −0.744 |
| Ledger, 50% probe | +1.520 | −0.827 | −0.545 | −0.545 |
| Ledger, 75% probe | +1.066 | −0.696 | −0.435 | −0.435 |
| Ledger, 100% probe | +0.541 | −0.633 | −0.285 | −0.285 |

Bayshore loses more than 0.5 dB in the last second at every blend. At 100% probe the 20 displays before the key within that second lose 0.689 dB. The key moves from qindex 99 to 103. Nine frames after it lose 0.517 dB. FourPeople’s key moves from 94 to 102 and the nine following frames lose 1.712 dB, diluted by its 60-frame window. Test whether protecting both the transition and the next key helps more than just increasing the key grant.

**Packet costs and display decisions differ at this boundary.** Bayshore’s IVF packets [100, 120) fall from 366,208 bits to 322,160. The coded data for display 100 had already been sent in packet 99. Charging each picture’s coded bits to its own display instead gives 412,880 → 364,304 bits for the same display interval. The shortfall survives either convention. To reproduce the latter, read the pass-two rows of `trace.csv` in `obsv1` and `w4` for `Bayshore-auto-p8-r500-2p-k120-t1`. Sum `bits + display_bits` for `100 <= display < 120` after reconciling packet totals via `traces.load`. Use IVF payload lengths for achieved rate.

Two other measured regressions stand out.

* On hold, auto P10 at requested 384, stock delivers 346.1975 kb/s and start-guard delivers 346.015. Worst-second XPSNR-Y drops 71.679 → 58.797 dB. The worst start moves from frame 66 to 1. The last second gains 0.022 dB, while p95 jump worsens by 0.879 dB. The stock run has 95 qindex-one observations vs 51. Check saturation and feasible endpoints separately.
* On moving, natural P8 at requested 48 and 96, start-guard loses 0.738 and 1.052 dB in the tail despite +0.303% and +0.021% delivered bits. At 48 the p95 jump also worsens by 1.722 dB. On BlueSky P8 two-pass the old AQ control loses 0.805–1.377 dB in the tail across all four near matches.

## Unmatched rates and interpolation

At 96 kb/s on moving auto P8, stock two-pass consumes 60.91% of the entire budget by packet 9, 101.90% by 22 and 121.65% by 48. Start-guard uses 13.27%, 27.19% and 48.68% respectively. Final rates are 144.4575 vs 96.535 kb/s. This demonstrates less front-loading. Those raw quality scores cannot establish a same-rate gain.

None of the eight nominal P8 moving/hold auto pairs is within 1% of stock for start-guard. The log-payload estimate on moving at 373.285 kb/s loses **5.65 dB** in the worst second despite gaining 8.45 dB in the last. Start-step at 350.1975 kb/s has an estimated 3.61 dB worst-second loss. Measure denser high-rate anchors to confirm or reject these two estimates. The hold start-step ladder has nonmonotone payload and no modeled result.

## Coverage and checks

* Stock one-pass vs two-pass has 39 near matches among 44 camera pairs, with 16 worst-second losses above 0.5 dB and 23 peak-packet ratios above 1.20×. The 52 stress pairs have 3 exact, 27 near and 22 unmatched rates. Twelve stress streams have at least one nonfinite frame score. All 192 payloads remain in the rate accounting. Stock stress overshoots above 5% occur in 12 one-pass and 21 two-pass cases. Each pass count also has three undershoots beyond 5%.
* As a harness check, pairing each of the eleven observed receipts with itself produces exact equality and no signals. It does not test repeatability. Ten distinct stock stream checks against decoded campaign scores have identical IVF and raw hashes. Mapping CLI scores by PTS matches at four-decimal precision. An independent brute-force calculation verified every score window, worst and last second and nearest-rank jump p95 where finite across the 354 exported study rows. This count includes repeated controls. The 20 studies include 177 measured rows and 190 interpolation rows.
* The smoke comparison to SVT has no near-rate pairs at these settings. No competitive conclusion follows. No selected study provides complete exact-rate ladder coverage. Recodes remain unknown without traces. Further qualification needs measured retargets, complete ladder coverage, verified comparator constraints, balanced timing, perceptual checks and both native hosts.
