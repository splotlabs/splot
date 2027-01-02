# Changelog

## Unreleased

## [0.21.0](https://github.com/splotlabs/splot/compare/v0.20.0...v0.21.0) - 2027-01-02

### Added

- *(encode)* upgrade film grain denoising, AR calibration, and slot stability ([#3466](https://github.com/splotlabs/splot/pull/3466))
- *(encode)* phase 5 holistic preset calibration and fsc decoupling ([#3462](https://github.com/splotlabs/splot/pull/3462))
- *(encode)* upgrade SOTA intra prediction tools (IBP, WAIP, MRLS, DIP, CfL, MHCCP, DPCM) ([#3451](https://github.com/splotlabs/splot/pull/3451))
- *(encode)* upgrade screen content tools with IntraBC morph, Palette RDO, and 3-class dynamic classifier ([#3443](https://github.com/splotlabs/splot/pull/3443))
- *(encode)* upgrade partitioning with SB256, extended partitions, and SDP ([#3439](https://github.com/splotlabs/splot/pull/3439))

### Fixed

- *(encode)* align config::options::TUNES with Tune::{Xpsnr, Psnr} ([#3455](https://github.com/splotlabs/splot/pull/3455))
- *(recon)* match source span before reusing TIP columns ([#3454](https://github.com/splotlabs/splot/pull/3454))
- *(recon)* validate extents, strides, and span in refine-MV area checks ([#3458](https://github.com/splotlabs/splot/pull/3458))
- *(recon)* check stride and source span in TIP overlap carry ([#3457](https://github.com/splotlabs/splot/pull/3457))
- *(recon)* saturate luma origin offsets before clipping in Wiener chroma ([#3459](https://github.com/splotlabs/splot/pull/3459))
- *(recon)* align GDF kernel labels and tile dispatch with AVX-512 ([#3460](https://github.com/splotlabs/splot/pull/3460))

### Other

- *(decode)* vectorize CDF store average, blend and count scaling ([#3477](https://github.com/splotlabs/splot/pull/3477))
- *(encode)* vectorize tx partition stats, fast-MD proxy and DPCM screening ([#3479](https://github.com/splotlabs/splot/pull/3479))
- *(encode)* eliminate redundant loop-filter, kernel, and header work ([#3475](https://github.com/splotlabs/splot/pull/3475))
- *(encode)* vectorize lookahead motion, half-pel SAD, region MADs, and chroma means ([#3471](https://github.com/splotlabs/splot/pull/3471))
- *(encode)* eliminate redundant search work and deduplicate mode decision ([#3470](https://github.com/splotlabs/splot/pull/3470))
- *(encode)* vectorize BRU squared error and peak block deviation ([#3453](https://github.com/splotlabs/splot/pull/3453))
- *(encode)* keep TCQ steps in the SIMD target scope ([#3450](https://github.com/splotlabs/splot/pull/3450))
- *(encode)* reuse AC parity after removing a level ([#3449](https://github.com/splotlabs/splot/pull/3449))
- *(encode)* verify weighted TCQ trellises through 32×32 ([#3447](https://github.com/splotlabs/splot/pull/3447))
- *(recon)* vectorize BAWP, user QM weights, IST 4x4/range and area_sad ([#3469](https://github.com/splotlabs/splot/pull/3469))
- *(recon)* shift LCG output by 7 in secondary transform test ([#3456](https://github.com/splotlabs/splot/pull/3456))
- *(recon)* prepare 10-bit bilinear predictions in 32 AVX-512 lanes ([#3445](https://github.com/splotlabs/splot/pull/3445))
- *(recon)* pair AVX-512 byte taps in CDEF luma ([#3438](https://github.com/splotlabs/splot/pull/3438))

## [0.20.0](https://github.com/splotlabs/splot/compare/v0.19.0...v0.20.0) - 2027-01-01

### Added

- *(encode)* use TCQ in all frames at every preset ([#3357](https://github.com/splotlabs/splot/pull/3357))
- *(encode)* use TCQ in all frames at presets 5 to 7 ([#3296](https://github.com/splotlabs/splot/pull/3296))
- *(encode)* validate both reads of two-pass CLI inputs ([#3244](https://github.com/splotlabs/splot/pull/3244))
- *(encode)* [**breaking**] remove the ssim and vq tunes ([#3237](https://github.com/splotlabs/splot/pull/3237))
- *(encode)* encode for XPSNR by default ([#3232](https://github.com/splotlabs/splot/pull/3232))
- *(encode)* default to preset 5 and group the encode and decode options ([#3194](https://github.com/splotlabs/splot/pull/3194))
- *(decode)* verify the decoded frame hash of each output frame ([#3192](https://github.com/splotlabs/splot/pull/3192))
- *(encode)* add adaptive quantization with the XPSNR weights ([#3154](https://github.com/splotlabs/splot/pull/3154))
- *(xtask)* judge the BD-rate gate by XPSNR ([#3145](https://github.com/splotlabs/splot/pull/3145))
- *(encode)* measure XPSNR of every coded frame ([#3144](https://github.com/splotlabs/splot/pull/3144))
- *(encode)* upgrade CCTX 6-angle RD search, inter/IntraBC support, and presets ([#3412](https://github.com/splotlabs/splot/pull/3412))
- *(encode)* upgrade deblocking RD search and single-pass CDEF optimization ([#3410](https://github.com/splotlabs/splot/pull/3410))
- *(encode)* calibrate QM presets and specialize unweighted RDOQ/TCQ/zero paths ([#3432](https://github.com/splotlabs/splot/pull/3432))
- *(encode)* upgrade BAWP fade/chroma search and BRU ROI/IntraBC ([#3434](https://github.com/splotlabs/splot/pull/3434))
- *(encode)* upgrade FSC RDOQ prefix search and joint parity hiding ([#3427](https://github.com/splotlabs/splot/pull/3427))
- *(encode)* upgrade Global Motion, Warped Motion, and cross-tool presets ([#3422](https://github.com/splotlabs/splot/pull/3422))
- *(encode)* optimize TIP output search, hole fill, and TIP inter mode decision ([#3421](https://github.com/splotlabs/splot/pull/3421))
- *(encode)* upgrade TPL, AQ, 16-seg, MCTF, CDF carry, and film grain ([#3418](https://github.com/splotlabs/splot/pull/3418))
- *(encode)* upgrade OPFL and RefineMV search, fast_md arbitration, and presets ([#3420](https://github.com/splotlabs/splot/pull/3420))
- *(encode)* upgrade compound, same-ref, JMVD, and closed-form interintra search ([#3419](https://github.com/splotlabs/splot/pull/3419))
- *(encode)* upgrade Loop Restoration Wiener-NS, switchable, and bank search ([#3417](https://github.com/splotlabs/splot/pull/3417))
- *(encode)* upgrade ME, MV prediction, MVD tools, and switchable interp search ([#3411](https://github.com/splotlabs/splot/pull/3411))
- *(encode)* upgrade GDF and CCSO SOTA search and presets ([#3413](https://github.com/splotlabs/splot/pull/3413))
- *(encode)* upgrade IST joint RDO and fast energy-guided search ([#3407](https://github.com/splotlabs/splot/pull/3407))
- *(encode)* upgrade adaptive transform selection and partition search ([#3405](https://github.com/splotlabs/splot/pull/3405))
- *(encode)* upgrade TCQ and RDOQ with exact rate modeling and zero-block RD ([#3404](https://github.com/splotlabs/splot/pull/3404))
- *(encode)* choose the FSC levels of screen content by rate ([#3361](https://github.com/splotlabs/splot/pull/3361))
- *(encode)* fit the step of a superblock to the blocks that cost bits ([#3329](https://github.com/splotlabs/splot/pull/3329))
- *(encode)* damp first-pass weights with confidence blend ([#3312](https://github.com/splotlabs/splot/pull/3312)) ([#3359](https://github.com/splotlabs/splot/pull/3359))
- *(encode)* adopt hier_inter warm-start and Kalman log feedback ([#3311](https://github.com/splotlabs/splot/pull/3311)) ([#3356](https://github.com/splotlabs/splot/pull/3356))
- *(encode)* recover undershoot and debt without tail collapse ([#3310](https://github.com/splotlabs/splot/pull/3310)) ([#3354](https://github.com/splotlabs/splot/pull/3354))
- *(encode)* adapt first-pass observations without switching rate policy ([#3309](https://github.com/splotlabs/splot/pull/3309)) ([#3348](https://github.com/splotlabs/splot/pull/3348))
- *(encode)* feed lookahead and isolate scene-cut penalty ([#3308](https://github.com/splotlabs/splot/pull/3308)) ([#3346](https://github.com/splotlabs/splot/pull/3346))
- *(encode)* move frames by the visibility of their errors ([#3337](https://github.com/splotlabs/splot/pull/3337))
- *(encode)* plan low-delay bitrate streams in cycles of four frames ([#3332](https://github.com/splotlabs/splot/pull/3332))
- *(encode)* conserve remaining budget across windows and partial GOPs ([#3305](https://github.com/splotlabs/splot/pull/3305)) ([#3327](https://github.com/splotlabs/splot/pull/3327))
- *(encode)* unify temporal-unit reservoir for CBR and capped CRF ([#3304](https://github.com/splotlabs/splot/pull/3304))
- *(encode)* plan a 58-frame lookahead in VBR and CBR ([#3233](https://github.com/splotlabs/splot/pull/3233))
- *(encode)* enable perceptual variance AQ (ssim_aq=25, delta_q_res=2) on natural presets ([#3159](https://github.com/splotlabs/splot/pull/3159))
- *(encode)* add 4-frame low-delay hierarchy and persistent anchor DPB ([#3148](https://github.com/splotlabs/splot/pull/3148))
- *(encode)* enable across-tile CDF averaging on multi-tile sequences ([#3137](https://github.com/splotlabs/splot/pull/3137))

### Fixed

- *(encode)* validate two-pass tiles on each coded grid ([#3243](https://github.com/splotlabs/splot/pull/3243))
- *(encode)* build release doctests and describe adaptive mini-GOPs ([#3252](https://github.com/splotlabs/splot/pull/3252))
- *(decode)* remove per-thread buffer lists that only grow ([#3253](https://github.com/splotlabs/splot/pull/3253))
- *(encode)* show small screen changes at preset 10 without slowdown ([#3403](https://github.com/splotlabs/splot/pull/3403))
- *(encode)* stabilize finite-GOP scrolling-screen VBR rate control ([#3402](https://github.com/splotlabs/splot/pull/3402))
- *(encode)* keep tail floor on multi-frame hinted ending windows ([#3312](https://github.com/splotlabs/splot/pull/3312)) ([#3370](https://github.com/splotlabs/splot/pull/3370))
- *(encode)* reuse the existing Ledger import in rate-control tests ([#3353](https://github.com/splotlabs/splot/pull/3353))
- *(encode)* search again after a buffer retry that jumps to the coarsest quantizer ([#3352](https://github.com/splotlabs/splot/pull/3352))
- *(encode)* find the scroll of a page below a still header ([#3294](https://github.com/splotlabs/splot/pull/3294))
- *(encode)* protect changing screen opening key and dependent group ([#3306](https://github.com/splotlabs/splot/pull/3306)) ([#3335](https://github.com/splotlabs/splot/pull/3335))
- *(encode)* search the reference that a screen partition was chosen for ([#3331](https://github.com/splotlabs/splot/pull/3331))
- *(encode)* restore TCQ before replaying refined leaves ([#3318](https://github.com/splotlabs/splot/pull/3318))
- *(encode)* limit the noise that the lookahead passes on ([#3277](https://github.com/splotlabs/splot/pull/3277))
- *(encode)* price CDEF sets by exact rate and search them in one pass ([#3278](https://github.com/splotlabs/splot/pull/3278))
- *(encode)* compare qindex limits on the 8-bit scale ([#3290](https://github.com/splotlabs/splot/pull/3290))
- *(encode)* show small changes on a still text page at p8 and p9 ([#3297](https://github.com/splotlabs/splot/pull/3297))
- *(encode)* plan capped CRF for the decoder buffer ([#3282](https://github.com/splotlabs/splot/pull/3282))
- *(encode)* show the frames after each base frame to its temporal filter ([#3276](https://github.com/splotlabs/splot/pull/3276))
- *(encode)* use the buffer room when CBR codes a frame again ([#3272](https://github.com/splotlabs/splot/pull/3272))
- *(encode)* keep the CBR plan within a buffer shorter than its lookahead ([#3264](https://github.com/splotlabs/splot/pull/3264))
- *(encode)* search intra for new text on a still screen page ([#3256](https://github.com/splotlabs/splot/pull/3256))
- *(encode)* search chroma partitions where a node cannot merge luma ([#3260](https://github.com/splotlabs/splot/pull/3260))
- *(encode)* fit CBR layers to the room the coded frames leave ([#3255](https://github.com/splotlabs/splot/pull/3255))
- *(encode)* budget sustained screen motion from inter residuals ([#3246](https://github.com/splotlabs/splot/pull/3246))
- *(encode)* keep the spare buffers of snapshots with their facade ([#3247](https://github.com/splotlabs/splot/pull/3247))
- *(encode)* count only accepted frames in the first pass ([#3240](https://github.com/splotlabs/splot/pull/3240))
- *(encode)* keep the first search of a lossy frame lossy at qindex 0 ([#3229](https://github.com/splotlabs/splot/pull/3229))
- *(encode)* scale the screen VBR opening model for 10-bit input ([#3228](https://github.com/splotlabs/splot/pull/3228))
- *(encode)* compare only predicted samples in shared chroma cells ([#3227](https://github.com/splotlabs/splot/pull/3227))
- *(encode)* compile least_offsets only for x86-64 ([#3204](https://github.com/splotlabs/splot/pull/3204))
- *(encode)* reserve screen VBR bits for motion after a quiet start ([#3199](https://github.com/splotlabs/splot/pull/3199))
- *(encode)* plan the bitrate with the xpsnr_aq step of each block ([#3202](https://github.com/splotlabs/splot/pull/3202))
- *(encode)* price coded inter modes in SATD units ([#3180](https://github.com/splotlabs/splot/pull/3180))
- *(encode)* weigh a block by the frames that copy it with xpsnr_aq ([#3189](https://github.com/splotlabs/splot/pull/3189))
- *(encode)* limit a screen key frame of VBR to its plan ([#3186](https://github.com/splotlabs/splot/pull/3186))
- *(encode)* recalibrate CBR inter costs at keyframes after underspending ([#3184](https://github.com/splotlabs/splot/pull/3184))
- *(encode)* deblock chroma at the segment of its luma leaf ([#3182](https://github.com/splotlabs/splot/pull/3182))
- *(encode)* budget the opening key frame and recover CBR credit ([#3141](https://github.com/splotlabs/splot/pull/3141))
- *(encode)* keep 8x8 blocks apart in the SSIM-AQ moments on arm64 ([#3163](https://github.com/splotlabs/splot/pull/3163))
- *(recon)* validate bilinear areas and load the nine required samples ([#3397](https://github.com/splotlabs/splot/pull/3397))
- *(recon)* validate MHCCP rows and share widening SIMD terms ([#3394](https://github.com/splotlabs/splot/pull/3394))
- *(recon)* report only present planes after clamped NEON writes ([#3377](https://github.com/splotlabs/splot/pull/3377))
- *(recon)* write scaled predictions beyond either frame edge ([#3188](https://github.com/splotlabs/splot/pull/3188))

### Other

- shrink hot internal structs, skewed enums, and error payloads ([#3406](https://github.com/splotlabs/splot/pull/3406))
- further reduce release binary size across encoder, decoder, CLI, and tables ([#3399](https://github.com/splotlabs/splot/pull/3399))
- reduce release binary size across codec, tables, and structs ([#3375](https://github.com/splotlabs/splot/pull/3375))
- *(encode)* add cross-mode and bd-rate regression gates ([#3313](https://github.com/splotlabs/splot/pull/3313))
- *(encode)* code all frames on one line and delete the sections ([#3146](https://github.com/splotlabs/splot/pull/3146))
- shrink .text and .rodata via de-monomorphization, table compaction, and bounds-check hoisting ([#3408](https://github.com/splotlabs/splot/pull/3408))
- *(simd)* select AArch64 dot product support at startup ([#3384](https://github.com/splotlabs/splot/pull/3384))
- *(decode)* dispatch tracked temporal motion projection on AVX-512 ([#3431](https://github.com/splotlabs/splot/pull/3431))
- *(encode)* speed up coeff_walk/CdfJournal and shrink cold encoder clones ([#3416](https://github.com/splotlabs/splot/pull/3416))
- *(decode)* vectorize the 4:2:0 CfL left column ([#3380](https://github.com/splotlabs/splot/pull/3380))
- *(neon)* AArch64 NEON SIMD parity and optimizations across recon, decode, and encode ([#3340](https://github.com/splotlabs/splot/pull/3340))
- *(encode)* predict each coded intra transform block once ([#3338](https://github.com/splotlabs/splot/pull/3338))
- *(decode)* publish motion bands before the ordered commit ([#3238](https://github.com/splotlabs/splot/pull/3238))
- *(encode)* make the partition shape tasks cheaper ([#3187](https://github.com/splotlabs/splot/pull/3187))
- *(decode)* retain AVX-512 scopes on step-two motion fields ([#3168](https://github.com/splotlabs/splot/pull/3168))
- *(decode)* process sixteen step-one TIP cells per AVX-512 row ([#3166](https://github.com/splotlabs/splot/pull/3166))
- *(encode)* make the first search of a superblock cheaper ([#3167](https://github.com/splotlabs/splot/pull/3167))
- *(decode)* bound TIP vectors before the final Q14 multiply ([#3164](https://github.com/splotlabs/splot/pull/3164))
- *(decode)* interpolate mixed temporal offsets in SIMD row pairs ([#3162](https://github.com/splotlabs/splot/pull/3162))
- *(decode)* interpolate TIP sampling gaps in SIMD row pairs ([#3157](https://github.com/splotlabs/splot/pull/3157))
- *(decode)* keep TIP cross averages inside the SIMD scope ([#3156](https://github.com/splotlabs/splot/pull/3156))
- *(encode)* write signed GDF errors directly into stripes ([#3143](https://github.com/splotlabs/splot/pull/3143))
- *(encode)* use the SIMD SAD kernel for optical flow decisions ([#3435](https://github.com/splotlabs/splot/pull/3435))
- *(encode)* align the RDOQ parity check with the coded block ([#3433](https://github.com/splotlabs/splot/pull/3433))
- *(encode)* inline the first-pass coefficient cost wrapper ([#3428](https://github.com/splotlabs/splot/pull/3428))
- *(encode)* benchmark projected and plain IST scoring ([#3424](https://github.com/splotlabs/splot/pull/3424))
- *(encode)* pass capped energy inputs directly to SIMD kernels ([#3423](https://github.com/splotlabs/splot/pull/3423))
- *(encode)* cover secondary transform ranking at both depths ([#3401](https://github.com/splotlabs/splot/pull/3401))
- *(encode)* reuse the wide SIMD reduction for capped coefficient energy ([#3398](https://github.com/splotlabs/splot/pull/3398))
- *(encode)* keep DCT packing and rounding in the SIMD scope ([#3396](https://github.com/splotlabs/splot/pull/3396))
- *(encode)* cover capped coefficient energy at both depths ([#3395](https://github.com/splotlabs/splot/pull/3395))
- *(encode)* accumulate sixteen four-column SAD offsets on NEON ([#3390](https://github.com/splotlabs/splot/pull/3390))
- *(encode)* use AVX-512 lanes for large forward DCTs ([#3387](https://github.com/splotlabs/splot/pull/3387))
- *(encode)* verify TCQ trellises and level quantization in the kernel suite ([#3385](https://github.com/splotlabs/splot/pull/3385))
- *(encode)* accumulate eight 10-bit SAD offsets together on NEON ([#3372](https://github.com/splotlabs/splot/pull/3372))
- *(encode)* vectorize screen palette loss over histogram bins ([#3374](https://github.com/splotlabs/splot/pull/3374))
- *(encode)* expand Stage 2 rate-control and bd-rate regressions ([#3313](https://github.com/splotlabs/splot/pull/3313)) ([#3373](https://github.com/splotlabs/splot/pull/3373))
- *(encode)* pack FSC coefficient magnitudes with SIMD ([#3371](https://github.com/splotlabs/splot/pull/3371))
- *(encode)* reduce HME block costs in NEON halfwords ([#3362](https://github.com/splotlabs/splot/pull/3362))
- *(encode)* skip unused limit calculations for zero blocks ([#3363](https://github.com/splotlabs/splot/pull/3363))
- *(encode)* keep small DCT and mixed transform passes in SIMD registers ([#3358](https://github.com/splotlabs/splot/pull/3358))
- *(encode)* vectorize screen-content coefficient pricing ([#3347](https://github.com/splotlabs/splot/pull/3347))
- *(encode)* widen partial SAD totals for tall 10-bit blocks ([#3351](https://github.com/splotlabs/splot/pull/3351))
- *(encode)* use trellis quantization in all frames at presets 1 to 4 ([#3349](https://github.com/splotlabs/splot/pull/3349))
- *(encode)* unify constrained base qindex search with CRF fast path ([#3307](https://github.com/splotlabs/splot/pull/3307)) ([#3344](https://github.com/splotlabs/splot/pull/3344))
- *(encode)* fit the new vector of a compound to its other list ([#3342](https://github.com/splotlabs/splot/pull/3342))
- *(encode)* inline small square transforms in the SIMD scope ([#3341](https://github.com/splotlabs/splot/pull/3341))
- *(encode)* group 10-bit SAD candidates in AVX-512 lanes ([#3334](https://github.com/splotlabs/splot/pull/3334))
- *(encode)* average two references in the first partition pass ([#3328](https://github.com/splotlabs/splot/pull/3328))
- *(encode)* pass SAD slices directly into AVX-512 offset kernels ([#3320](https://github.com/splotlabs/splot/pull/3320))
- *(encode)* reconcile committed bits, reservations and retries ([#3303](https://github.com/splotlabs/splot/pull/3303))
- *(encode)* separate rate objective, constraints and evidence ([#3302](https://github.com/splotlabs/splot/pull/3302))
- *(encode)* probe one side per axis in the sub-sample search ([#3286](https://github.com/splotlabs/splot/pull/3286))
- *(encode)* keep the last two base frames after the key frame has left ([#3298](https://github.com/splotlabs/splot/pull/3298))
- *(encode)* code no symbol for inter tools that a row never tries ([#3288](https://github.com/splotlabs/splot/pull/3288))
- *(encode)* choose restoration unit sizes from summed errors ([#3292](https://github.com/splotlabs/splot/pull/3292))
- *(encode)* reject a transform type before its inverse transform ([#3285](https://github.com/splotlabs/splot/pull/3285))
- *(encode)* weigh the blocks of a frame in one pass over its rows ([#3283](https://github.com/splotlabs/splot/pull/3283))
- *(encode)* make the quantizer and transform of a block in place ([#3281](https://github.com/splotlabs/splot/pull/3281))
- *(encode)* keep the forward transform when only TCQ changes ([#3275](https://github.com/splotlabs/splot/pull/3275))
- *(encode)* read the rates of the trellis by vector lookup ([#3271](https://github.com/splotlabs/splot/pull/3271))
- *(encode)* check pixels and threads of random preset overrides ([#3270](https://github.com/splotlabs/splot/pull/3270))
- *(encode)* reuse the inter state of dropped snapshots ([#3263](https://github.com/splotlabs/splot/pull/3263))
- *(encode)* predict the vector probes from the padded planes of the search ([#3262](https://github.com/splotlabs/splot/pull/3262))
- *(encode)* reuse XPSNR row sums on AVX-512 ([#3250](https://github.com/splotlabs/splot/pull/3250))
- *(encode)* batch short 4x4 SAD rows on x86 SIMD ([#3236](https://github.com/splotlabs/splot/pull/3236))
- *(encode)* accumulate XPSNR activity by block ([#3241](https://github.com/splotlabs/splot/pull/3241))
- *(encode)* begin the exact search while the first search runs ([#3239](https://github.com/splotlabs/splot/pull/3239))
- *(encode)* code the frames of every mode on one line ([#3226](https://github.com/splotlabs/splot/pull/3226))
- *(encode)* code film grain frames in the background ([#3200](https://github.com/splotlabs/splot/pull/3200))
- *(encode)* share small nodes while threads lack tasks ([#3196](https://github.com/splotlabs/splot/pull/3196))
- *(encode)* compare small SAD offset rows with AVX-512 ([#3183](https://github.com/splotlabs/splot/pull/3183))
- *(encode)* share the partition shapes of frames without a guide ([#3181](https://github.com/splotlabs/splot/pull/3181))
- *(encode)* search partition shapes of a superblock in parallel ([#3176](https://github.com/splotlabs/splot/pull/3176))
- *(encode)* hash the keys of the search with a fast hasher ([#3171](https://github.com/splotlabs/splot/pull/3171))
- *(encode)* select SSIM-AQ variance ranks with SIMD ([#3170](https://github.com/splotlabs/splot/pull/3170))
- *(encode)* score eight SSIM-AQ blocks per SIMD group ([#3169](https://github.com/splotlabs/splot/pull/3169))
- *(encode)* resolve the SIMD backend outside kernel timings ([#3149](https://github.com/splotlabs/splot/pull/3149))
- *(encode)* reuse SIMD scan ends for sparse inter blocks ([#3147](https://github.com/splotlabs/splot/pull/3147))
- *(parallel)* keep the cores of waiting pool threads out of deep sleep ([#3261](https://github.com/splotlabs/splot/pull/3261))
- *(recon)* specialize AVX-512 CDEF tap loads for four rows ([#3437](https://github.com/splotlabs/splot/pull/3437))
- *(recon)* exercise the AVX-512 CDEF and Wiener production paths ([#3436](https://github.com/splotlabs/splot/pull/3436))
- *(recon)* add 512-bit AVX-512 32-pixel 10/12-bit luma Wiener-NS kernel ([#3429](https://github.com/splotlabs/splot/pull/3429))
- *(recon)* add 512-bit AVX-512 CDEF segment leaf kernels (8-bit + 10/12-bit) ([#3430](https://github.com/splotlabs/splot/pull/3430))
- *(recon)* add 512-bit AVX-512 64-pixel 8-bit luma Wiener-NS kernel ([#3425](https://github.com/splotlabs/splot/pull/3425))
- *(recon)* cover scan and raster inputs to inverse IST ([#3426](https://github.com/splotlabs/splot/pull/3426))
- *(recon)* add 512-bit 2-row AVX-512 GDF kernel ([#3415](https://github.com/splotlabs/splot/pull/3415))
- *(recon)* gather workspace DC edges in groups of four ([#3400](https://github.com/splotlabs/splot/pull/3400))
- *(recon)* sum DC edge samples as the SIMD predictor loads them ([#3392](https://github.com/splotlabs/splot/pull/3392))
- *(recon)* cover directional prediction of complete blocks ([#3393](https://github.com/splotlabs/splot/pull/3393))
- *(recon)* check scaled inverse adds against the scalar transform ([#3391](https://github.com/splotlabs/splot/pull/3391))
- *(recon)* load shifted NEON rows for word interpolation ([#3389](https://github.com/splotlabs/splot/pull/3389))
- *(recon)* cover clamped byte motion and NEON strip outputs ([#3388](https://github.com/splotlabs/splot/pull/3388))
- *(recon)* cover clipped and missing workspace edges ([#3386](https://github.com/splotlabs/splot/pull/3386))
- *(recon)* cover in-frame DC prediction and boundary blending ([#3383](https://github.com/splotlabs/splot/pull/3383))
- *(recon)* use NEON for compound cells at the end of a plane ([#3382](https://github.com/splotlabs/splot/pull/3382))
- *(recon)* cover narrow 10-bit interpolation outputs and one-axis filters ([#3381](https://github.com/splotlabs/splot/pull/3381))
- *(recon)* cover the CDEF segment entry and low-contrast GDF rows ([#3379](https://github.com/splotlabs/splot/pull/3379))
- *(recon)* stream aligned PC-Wiener skip rows through SIMD ([#3376](https://github.com/splotlabs/splot/pull/3376))
- *(recon)* remove unreachable NEON word filter combinations ([#3378](https://github.com/splotlabs/splot/pull/3378))
- *(recon)* filter 8x8 NEON word cells as rows arrive ([#3369](https://github.com/splotlabs/splot/pull/3369))
- *(recon)* select the chroma Wiener output path once ([#3368](https://github.com/splotlabs/splot/pull/3368))
- *(recon)* sum PC-Wiener skip grids in one SIMD scope ([#3364](https://github.com/splotlabs/splot/pull/3364))
- *(recon)* cover 10-bit interpolation cells and clipped corners ([#3365](https://github.com/splotlabs/splot/pull/3365))
- *(recon)* measure GDF row pairs with the production sample scale ([#3360](https://github.com/splotlabs/splot/pull/3360))
- *(recon)* downsample chroma Wiener luma rows in fixed groups ([#3355](https://github.com/splotlabs/splot/pull/3355))
- *(recon)* pack narrow Wiener chroma rows for AVX-512 ([#3350](https://github.com/splotlabs/splot/pull/3350))
- *(recon)* load whole inverse transform rows with SIMD ([#3345](https://github.com/splotlabs/splot/pull/3345))
- *(recon)* reuse narrow Wiener chroma windows ([#3339](https://github.com/splotlabs/splot/pull/3339))
- *(recon)* filter 32 Wiener chroma samples per AVX-512 group ([#3330](https://github.com/splotlabs/splot/pull/3330))
- *(recon)* reuse Wiener chroma rows and vectorize short range checks ([#3295](https://github.com/splotlabs/splot/pull/3295))
- *(recon)* filter scaled subpixel output in 16-lane AVX-512 strips ([#3234](https://github.com/splotlabs/splot/pull/3234))
- *(recon)* reuse bounded rows for scaled subpixel dot products ([#3230](https://github.com/splotlabs/splot/pull/3230))
- *(recon)* pack subpixel output and predictor strips with SIMD ([#3207](https://github.com/splotlabs/splot/pull/3207))
- *(recon)* use AVX-512 on subpixel blocks with tight last rows ([#3206](https://github.com/splotlabs/splot/pull/3206))
- *(recon)* vectorize scaled subpixel planning and filtering ([#3198](https://github.com/splotlabs/splot/pull/3198))
- *(recon)* cover compact and scaled subpixel kernels ([#3201](https://github.com/splotlabs/splot/pull/3201))
- *(recon)* filter compact subpixel rows with x86 SIMD ([#3197](https://github.com/splotlabs/splot/pull/3197))
- *(recon)* average half-pixel strips directly on AVX-512 ([#3193](https://github.com/splotlabs/splot/pull/3193))
- *(recon)* vectorize narrow word adds and pack contiguous DC rows ([#3191](https://github.com/splotlabs/splot/pull/3191))
- *(recon)* reuse packed DC rows for narrow byte blocks ([#3179](https://github.com/splotlabs/splot/pull/3179))
- *(recon)* detect DC-only coefficient prefixes with Fearless SIMD ([#3178](https://github.com/splotlabs/splot/pull/3178))
- *(recon)* check wide transform inputs while packing AVX-512 rows ([#3174](https://github.com/splotlabs/splot/pull/3174))
- *(recon)* check packed transform inputs in complete AVX2 vectors ([#3173](https://github.com/splotlabs/splot/pull/3173))
- *(recon)* reduce setup for inverse transforms with short prefixes ([#3172](https://github.com/splotlabs/splot/pull/3172))
- *(recon)* downsample chroma Wiener byte windows with 32 SIMD lanes ([#3161](https://github.com/splotlabs/splot/pull/3161))
- *(recon)* validate and downsample whole chroma Wiener rows ([#3160](https://github.com/splotlabs/splot/pull/3160))
- *(recon)* bound four SATD tiles before the AVX-512 row loads ([#3158](https://github.com/splotlabs/splot/pull/3158))
- *(recon)* predict wide PAETH rows in unsigned byte lanes ([#3155](https://github.com/splotlabs/splot/pull/3155))
- *(recon)* share SIMD word masks in refine-MV windows ([#3153](https://github.com/splotlabs/splot/pull/3153))
- *(recon)* expand narrow PAETH edges in SIMD lanes ([#3152](https://github.com/splotlabs/splot/pull/3152))
- *(recon)* blend wide angular predictions with AVX-512 ([#3151](https://github.com/splotlabs/splot/pull/3151))
- *(recon)* prepare angular IBP weights at compile time and interleave lanes ([#3150](https://github.com/splotlabs/splot/pull/3150))
- *(recon)* prepare secondary transform inputs in SIMD lanes ([#3140](https://github.com/splotlabs/splot/pull/3140))

## [0.19.0](https://github.com/splotlabs/splot/compare/v0.18.0...v0.19.0) - 2026-12-27

### Added

- *(encode)* add options for scene keys and the content class ([#3005](https://github.com/splotlabs/splot/pull/3005))
- *(encode)* rank secondary transforms by their energy above a level's cost ([#3103](https://github.com/splotlabs/splot/pull/3103))
- *(encode)* choose intra directions from the source gradients ([#3001](https://github.com/splotlabs/splot/pull/3001))
- *(encode)* enable lossless DPCM on natural presets 0 to 6 ([#3124](https://github.com/splotlabs/splot/pull/3124))
- *(encode)* choose the chroma mode by its rate and the source luma ([#3121](https://github.com/splotlabs/splot/pull/3121))
- *(encode)* probe top opfl pairs and price switchable OPFL with adaptive CDF ([#3112](https://github.com/splotlabs/splot/pull/3112))
- *(encode)* price deblocking header bits with lambda in filter search ([#3101](https://github.com/splotlabs/splot/pull/3101))
- *(encode)* re-search inter-intra modes under winning warp wedge at warp_interintra=3 ([#2943](https://github.com/splotlabs/splot/pull/2943))
- *(encode)* find intra angles from the gradients and price the modes ([#3078](https://github.com/splotlabs/splot/pull/3078))
- *(encode)* guide the staged search by the transform pass ([#3059](https://github.com/splotlabs/splot/pull/3059))
- *(encode)* cut squares into halves in the first partition pass ([#3027](https://github.com/splotlabs/splot/pull/3027))
- *(encode)* mini-GOPs up to 32 frames, finer key and base frames ([#3008](https://github.com/splotlabs/splot/pull/3008))
- *(encode)* recognise flashes, fades and dissolves ([#2991](https://github.com/splotlabs/splot/pull/2991))

### Fixed

- *(decode)* capture prediction and residual for every block ([#3131](https://github.com/splotlabs/splot/pull/3131))
- *(encode)* budget VBR and CBR by sample depth and residual activity ([#3126](https://github.com/splotlabs/splot/pull/3126))
- *(encode)* price blocks above 64x64 in the first partition pass ([#3119](https://github.com/splotlabs/splot/pull/3119))
- *(encode)* apply psy_rd AC-energy loss in fast_md leaf trials ([#3102](https://github.com/splotlabs/splot/pull/3102))
- *(encode)* improve screen VBR and CBR rate control to match CRF ([#3094](https://github.com/splotlabs/splot/pull/3094))
- *(encode)* use one distortion reference for both chroma Wiener-NS trials ([#3086](https://github.com/splotlabs/splot/pull/3086))
- *(encode)* disable BAWP and inter IntraBC for restricted switch streams with refinement ([#3085](https://github.com/splotlabs/splot/pull/3085))

### Other

- *(decode)* eliminate hot scalar overhead in bypass, sign pass, palette and warp bank ([#3088](https://github.com/splotlabs/splot/pull/3088))
- *(encode)* use sixteen SIMD lanes for IntraBC gradients ([#3016](https://github.com/splotlabs/splot/pull/3016))
- *(encode)* share leaf mode trials with the idle workers ([#3134](https://github.com/splotlabs/splot/pull/3134))
- *(encode)* accumulate film-grain normal equations in SIMD lanes ([#3135](https://github.com/splotlabs/splot/pull/3135))
- *(encode)* borrow interior rows for PC-Wiener classification ([#3130](https://github.com/splotlabs/splot/pull/3130))
- *(encode)* find coded raster prefixes with SIMD masks ([#3127](https://github.com/splotlabs/splot/pull/3127))
- *(encode)* vectorize TCQ block bounds and prefix distortion ([#3128](https://github.com/splotlabs/splot/pull/3128))
- *(encode)* share SIMD scan ends across coefficient syntax ([#3123](https://github.com/splotlabs/splot/pull/3123))
- *(encode)* sum lookahead luma regions in SIMD lanes ([#3122](https://github.com/splotlabs/splot/pull/3122))
- *(encode)* gather subsampled CCSO luma taps in SIMD lanes ([#3118](https://github.com/splotlabs/splot/pull/3118))
- *(encode)* parallelize leaf mode-decision candidate trials ([#3117](https://github.com/splotlabs/splot/pull/3117))
- *(encode)* skip full-frame workspace and FilterRecorder in Pass-2 replay ([#3114](https://github.com/splotlabs/splot/pull/3114))
- *(encode)* use portable packed products for x86 forward transforms ([#3116](https://github.com/splotlabs/splot/pull/3116))
- *(encode)* clip secondary transform corners in SIMD lanes ([#3111](https://github.com/splotlabs/splot/pull/3111))
- *(encode)* borrow Replay decisions and preserve eob across Recording and Replay ([#3110](https://github.com/splotlabs/splot/pull/3110))
- *(encode)* deduplicate motion seeds and keep winning subpel predictions ([#3109](https://github.com/splotlabs/splot/pull/3109))
- *(encode)* skip CdfJournal logging under frozen RateSink and CdfCoeffRates ([#3108](https://github.com/splotlabs/splot/pull/3108))
- *(encode)* fast-path TCQ coeff coding and reuse CCTX and CCSO stats ([#3100](https://github.com/splotlabs/splot/pull/3100))
- *(encode)* compare RDOQ distortion against a zero reconstruction ([#3107](https://github.com/splotlabs/splot/pull/3107))
- *(encode)* mark the RDOQ grid once per reverse scan ([#3105](https://github.com/splotlabs/splot/pull/3105))
- *(encode)* prepare high-frequency coefficient contexts with SIMD ([#3104](https://github.com/splotlabs/splot/pull/3104))
- *(encode)* reuse scratch buffer for TCQ decoder_quant ([#2932](https://github.com/splotlabs/splot/pull/2932))
- *(encode)* pack 16-bit pairs once per row in forward transform ([#2937](https://github.com/splotlabs/splot/pull/2937))
- *(encode)* batch four rows and specialize width in forward IST ([#2935](https://github.com/splotlabs/splot/pull/2935))
- *(encode)* run the trellis in the full mode trials ([#3095](https://github.com/splotlabs/splot/pull/3095))
- *(encode)* reuse the selected SIMD backend across sequence changes ([#3098](https://github.com/splotlabs/splot/pull/3098))
- *(encode)* use generic SIMD for wide residuals ([#3097](https://github.com/splotlabs/splot/pull/3097))
- *(encode)* avoid zero-level allocations in EstimateResidualCoder ([#3096](https://github.com/splotlabs/splot/pull/3096))
- *(encode)* count coarse palette colors from the SIMD histogram ([#3093](https://github.com/splotlabs/splot/pull/3093))
- *(encode)* clear discarded RDOQ levels in raster groups ([#3090](https://github.com/splotlabs/splot/pull/3090))
- *(encode)* count palette colors in SIMD runs and rank on demand ([#3087](https://github.com/splotlabs/splot/pull/3087))
- *(recon)* widen 8-bit samples in-register in AVX-512 SATD ([#3084](https://github.com/splotlabs/splot/pull/3084))
- *(encode)* pass the sample backend into palette assignment ([#3082](https://github.com/splotlabs/splot/pull/3082))
- *(encode)* find tile coefficient scan ends with SIMD ([#3083](https://github.com/splotlabs/splot/pull/3083))
- *(encode)* reuse the selected backend across resize steps ([#3081](https://github.com/splotlabs/splot/pull/3081))
- *(encode)* reuse the frame backend for decoded frame hashes ([#3080](https://github.com/splotlabs/splot/pull/3080))
- *(encode)* select the SSIM scoring backend once per frame ([#3079](https://github.com/splotlabs/splot/pull/3079))
- *(encode)* reuse quantized spans for parity repair ([#3071](https://github.com/splotlabs/splot/pull/3071))
- *(encode)* reuse the frame backend for intra block copy ([#3076](https://github.com/splotlabs/splot/pull/3076))
- *(encode)* reuse the sequence backend for grain estimation ([#3075](https://github.com/splotlabs/splot/pull/3075))
- *(encode)* reuse the selected backend for block differences ([#3074](https://github.com/splotlabs/splot/pull/3074))
- *(encode)* reuse the lookahead backend when denoising ([#3073](https://github.com/splotlabs/splot/pull/3073))
- *(encode)* reuse the lookahead backend in global motion search ([#3072](https://github.com/splotlabs/splot/pull/3072))
- *(encode)* spend more on the key frames of p5, p6 and p7 ([#3060](https://github.com/splotlabs/splot/pull/3060))
- *(encode)* reuse the tile backend for coefficient parity ([#3070](https://github.com/splotlabs/splot/pull/3070))
- *(encode)* guide the full block search of preset 0 ([#3065](https://github.com/splotlabs/splot/pull/3065))
- *(encode)* reuse the Y4M input backend for frame validation ([#3069](https://github.com/splotlabs/splot/pull/3069))
- *(encode)* select SIMD once for the BRU activity grid ([#3068](https://github.com/splotlabs/splot/pull/3068))
- *(encode)* find the initial RDOQ end position in SIMD strips ([#3067](https://github.com/splotlabs/splot/pull/3067))
- *(encode)* share the SIMD backend across sequence and row setup ([#3066](https://github.com/splotlabs/splot/pull/3066))
- *(encode)* reuse the search backend for reference brightness and scaling ([#3064](https://github.com/splotlabs/splot/pull/3064))
- *(encode)* use the selected backend for CfL filter fitting ([#3063](https://github.com/splotlabs/splot/pull/3063))
- *(encode)* reuse the frame backend in screen detection and hashing ([#3062](https://github.com/splotlabs/splot/pull/3062))
- *(encode)* reuse the selected backend for frame statistics and filtering ([#3061](https://github.com/splotlabs/splot/pull/3061))
- *(encode)* write the winning source residual in SIMD strips ([#3051](https://github.com/splotlabs/splot/pull/3051))
- *(encode)* reuse SIMD uniform masks in screen hash searches ([#3058](https://github.com/splotlabs/splot/pull/3058))
- *(encode)* reuse the reference backend for tile and motion setup ([#3057](https://github.com/splotlabs/splot/pull/3057))
- *(encode)* test every transform type on more frames at presets 4 to 6 ([#3056](https://github.com/splotlabs/splot/pull/3056))
- *(encode)* vectorize grain shrinkage and overlap-add ([#3055](https://github.com/splotlabs/splot/pull/3055))
- *(encode)* reuse the tile backend for filter workspaces ([#3054](https://github.com/splotlabs/splot/pull/3054))
- *(encode)* load and transform grain blocks with the plane backend ([#3053](https://github.com/splotlabs/splot/pull/3053))
- *(encode)* quantize unweighted blocks in 16 AVX-512 lanes ([#3042](https://github.com/splotlabs/splot/pull/3042))
- *(encode)* shrink the lookahead window at the zero vector ([#3049](https://github.com/splotlabs/splot/pull/3049))
- *(encode)* use AVX-512 byte dot products for grain energy ([#3050](https://github.com/splotlabs/splot/pull/3050))
- *(encode)* carry the filter backend through Wiener accumulation ([#3043](https://github.com/splotlabs/splot/pull/3043))
- *(encode)* score three intra predictions in SIMD strips ([#3048](https://github.com/splotlabs/splot/pull/3048))
- *(encode)* measure grain template energy with SIMD ([#3047](https://github.com/splotlabs/splot/pull/3047))
- *(encode)* reuse the lookahead backend for motion pyramids ([#3044](https://github.com/splotlabs/splot/pull/3044))
- *(encode)* reuse the tile backend for cross-chroma rotation ([#3041](https://github.com/splotlabs/splot/pull/3041))
- *(encode)* scan screen colours in strided SIMD blocks ([#3038](https://github.com/splotlabs/splot/pull/3038))
- *(encode)* reuse the tile backend for compound scoring ([#3040](https://github.com/splotlabs/splot/pull/3040))
- *(encode)* reuse SIMD backends for intra analysis and sample moments ([#3039](https://github.com/splotlabs/splot/pull/3039))
- *(encode)* choose TIP output frames before coding them ([#3036](https://github.com/splotlabs/splot/pull/3036))
- *(encode)* reuse the tile backend for TCQ ([#3035](https://github.com/splotlabs/splot/pull/3035))
- *(encode)* apply GDF scales to SIMD sample rows ([#3034](https://github.com/splotlabs/splot/pull/3034))
- *(encode)* retain SIMD target features through quantization ([#3033](https://github.com/splotlabs/splot/pull/3033))
- *(encode)* reuse the tile backend for inverse and secondary transforms ([#3032](https://github.com/splotlabs/splot/pull/3032))
- *(encode)* reuse the frame backend in filter searches ([#3031](https://github.com/splotlabs/splot/pull/3031))
- *(encode)* carry the tile backend through quantization ([#3029](https://github.com/splotlabs/splot/pull/3029))
- *(encode)* use the staged search on preset 1 base frames ([#3026](https://github.com/splotlabs/splot/pull/3026))
- *(encode)* reuse the tile backend for forward transforms ([#3028](https://github.com/splotlabs/splot/pull/3028))
- *(encode)* reuse the tile backend for squared error ([#3025](https://github.com/splotlabs/splot/pull/3025))
- *(encode)* enter SIMD once per motion pyramid plane ([#3024](https://github.com/splotlabs/splot/pull/3024))
- *(encode)* carry the tile backend into residual kernels ([#3023](https://github.com/splotlabs/splot/pull/3023))
- *(encode)* check uniform 4x4 IntraBC cells with SIMD ([#3022](https://github.com/splotlabs/splot/pull/3022))
- *(encode)* vectorize keyframe luma contrast ([#3021](https://github.com/splotlabs/splot/pull/3021))
- *(encode)* vectorize residual energy and reuse the tile backend ([#3019](https://github.com/splotlabs/splot/pull/3019))
- *(encode)* vectorize mean-removed IntraBC error ([#3018](https://github.com/splotlabs/splot/pull/3018))
- *(encode)* keep forward transforms in the selected SIMD scope ([#3015](https://github.com/splotlabs/splot/pull/3015))
- *(encode)* select SIMD once per exact hash plane ([#3014](https://github.com/splotlabs/splot/pull/3014))
- *(encode)* reuse the tile and search backends for SATD ([#3013](https://github.com/splotlabs/splot/pull/3013))
- *(encode)* vectorize coarse and gradient IntraBC hashes ([#3011](https://github.com/splotlabs/splot/pull/3011))
- *(encode)* reuse the motion search backend for block SAD ([#3010](https://github.com/splotlabs/splot/pull/3010))
- *(encode)* reuse the search backend for fractional motion ([#3004](https://github.com/splotlabs/splot/pull/3004))
- *(encode)* bind SIMD once for lookahead scoring ([#3003](https://github.com/splotlabs/splot/pull/3003))
- *(recon)* batch eight horizontal 8x8 SAD offsets on AVX-512 ([#3002](https://github.com/splotlabs/splot/pull/3002))
- *(encode)* score eight byte SAD offsets together on AVX2 ([#3000](https://github.com/splotlabs/splot/pull/3000))
- *(encode)* vectorize luma line sums and palette input ([#2994](https://github.com/splotlabs/splot/pull/2994))
- *(encode)* reuse horizontal sums for diagonal half-pel SAD ([#2999](https://github.com/splotlabs/splot/pull/2999))
- *(encode)* search intra in more leaves of inter frames at presets 3 to 8 ([#2997](https://github.com/splotlabs/splot/pull/2997))
- *(encode)* reuse source vectors across 8x8 SAD candidates ([#2995](https://github.com/splotlabs/splot/pull/2995))
- *(recon)* reuse AVX-512 rows for vertical half-pel SAD ([#2996](https://github.com/splotlabs/splot/pull/2996))
- *(encode)* widen byte taps before bilinear weighting ([#2993](https://github.com/splotlabs/splot/pull/2993))
- *(encode)* use SSE2 byte SAD for eight-sample groups ([#2992](https://github.com/splotlabs/splot/pull/2992))
- *(encode)* dispatch squared error once across image rows ([#2990](https://github.com/splotlabs/splot/pull/2990))
- *(encode)* bind SIMD once for hierarchical motion search ([#2982](https://github.com/splotlabs/splot/pull/2982))
- *(encode)* keep compound prediction costs in SIMD scope ([#2988](https://github.com/splotlabs/splot/pull/2988))
- *(encode)* report the SIMD backend used by each benchmark ([#2986](https://github.com/splotlabs/splot/pull/2986))
- *(encode)* end more partition searches early at presets 4 to 6 ([#2983](https://github.com/splotlabs/splot/pull/2983))
- *(recon)* clip GDF tap pairs with signed SSE2 lanes ([#3138](https://github.com/splotlabs/splot/pull/3138))
- *(recon)* interpolate film-grain scaling points in SIMD lanes ([#3132](https://github.com/splotlabs/splot/pull/3132))
- *(recon)* build film-grain scaling tables in SIMD lanes ([#3125](https://github.com/splotlabs/splot/pull/3125))
- *(recon)* vectorize the one-dimensional inverse transform ([#3120](https://github.com/splotlabs/splot/pull/3120))
- *(recon)* gather CDEF word rows with wider SIMD loads ([#3106](https://github.com/splotlabs/splot/pull/3106))
- *(recon)* gather CDEF chroma pairs and reduce ranges in byte lanes ([#3099](https://github.com/splotlabs/splot/pull/3099))
- *(recon)* load AVX2 transform weights and vectors directly without stack copies ([#2942](https://github.com/splotlabs/splot/pull/2942))
- *(recon)* keep CDEF gather timings in the selected SIMD scope ([#3092](https://github.com/splotlabs/splot/pull/3092))
- *(recon)* filter pairs of fixed word warp rows on AVX-512 ([#3077](https://github.com/splotlabs/splot/pull/3077))
- *(recon)* filter vertical word edges in 32 AVX-512 lanes ([#3045](https://github.com/splotlabs/splot/pull/3045))
- *(recon)* filter 32 horizontal deblock lines on AVX-512 ([#3037](https://github.com/splotlabs/splot/pull/3037))
- *(recon)* share SIMD deblock widths for word samples ([#3030](https://github.com/splotlabs/splot/pull/3030))
- *(recon)* keep word compound masks in the AVX2 scope ([#3020](https://github.com/splotlabs/splot/pull/3020))
- *(recon)* inline full-pixel TIP centre loads ([#3017](https://github.com/splotlabs/splot/pull/3017))
- *(recon)* keep wide full-pel copies in the SIMD scope ([#3009](https://github.com/splotlabs/splot/pull/3009))
- *(recon)* reuse SIMD lanes when resampling atlas rows ([#2989](https://github.com/splotlabs/splot/pull/2989))
- *(recon)* write AVX-512 subpixel rows directly to the output ([#2985](https://github.com/splotlabs/splot/pull/2985))
- *(recon)* pair chroma Wiener taps in the SIMD row loop ([#2984](https://github.com/splotlabs/splot/pull/2984))

## [0.18.0](https://github.com/splotlabs/splot/compare/v0.17.0...v0.18.0) - 2026-12-26

### Added

- *(encode)* [**breaking**] give every pyramid layer the qindex of its importance ([#2971](https://github.com/splotlabs/splot/pull/2971))
- *(encode)* code key-frame sections at the same time ([#2911](https://github.com/splotlabs/splot/pull/2911))
- *(encode)* protect inputs and stage regular output files ([#2838](https://github.com/splotlabs/splot/pull/2838))
- *(cli)* show live progress of encode and decode ([#2774](https://github.com/splotlabs/splot/pull/2774))
- *(encode)* [**breaking**] choose the tile layout from the frame size at presets 8 to 10 ([#2757](https://github.com/splotlabs/splot/pull/2757))
- *(encode)* start a scene at each cut, also near a key frame ([#2974](https://github.com/splotlabs/splot/pull/2974))
- *(encode)* code warp in every inter frame at presets 1 to 6 ([#2969](https://github.com/splotlabs/splot/pull/2969))
- *(encode)* choose the screen row again at each key frame ([#2960](https://github.com/splotlabs/splot/pull/2960))
- *(encode)* give each leaf the lambda of its blocks ([#2957](https://github.com/splotlabs/splot/pull/2957))
- *(encode)* record estimated mode trials of the fast search ([#2946](https://github.com/splotlabs/splot/pull/2946))
- *(encode)* search vectors in fades at equal brightness ([#2939](https://github.com/splotlabs/splot/pull/2939))
- *(encode)* add intra_rate_rank for rate-aware luma and DIP shortlists ([#2941](https://github.com/splotlabs/splot/pull/2941))
- *(encode)* refine CDEF strength sets with coordinate descent and index0 ordering ([#2940](https://github.com/splotlabs/splot/pull/2940))
- *(encode)* add palette_rdo for PaletteCache snapping and full 2..=8 sizes ([#2934](https://github.com/splotlabs/splot/pull/2934))
- *(encode)* add multi-step and high-precision DELTAWARP search at warp=3 ([#2931](https://github.com/splotlabs/splot/pull/2931))
- *(encode)* search filters and more vectors in the single pass ([#2925](https://github.com/splotlabs/splot/pull/2925))
- *(encode)* add cfl_rdo for zero-alpha RD competition and chroma rate ranking ([#2919](https://github.com/splotlabs/splot/pull/2919))
- *(encode)* try the best leaves of the single pass at preset 8 ([#2917](https://github.com/splotlabs/splot/pull/2917))
- *(encode)* evaluate all four scale indices in band-only CCSO mode ([#2916](https://github.com/splotlabs/splot/pull/2916))
- *(encode)* find long motion in the lookahead ([#2915](https://github.com/splotlabs/splot/pull/2915))
- *(encode)* search all active references for Wiener-NS temporal filter reuse ([#2907](https://github.com/splotlabs/splot/pull/2907))
- *(encode)* add DC-invariant morph search and dual whole/subpel IntraBC candidates ([#2912](https://github.com/splotlabs/splot/pull/2912))
- *(encode)* add mrl_modes for expanded rate-aware MRL search ([#2908](https://github.com/splotlabs/splot/pull/2908))
- *(encode)* restore the mid frames of preset 8 ([#2906](https://github.com/splotlabs/splot/pull/2906))
- *(encode)* use the exact 16-point DCT at every preset ([#2902](https://github.com/splotlabs/splot/pull/2902))
- *(encode)* filter the leaf frames of presets 8 to 10 ([#2901](https://github.com/splotlabs/splot/pull/2901))
- *(encode)* try optical flow at preset 8 ([#2899](https://github.com/splotlabs/splot/pull/2899))
- *(encode)* weigh temporal filter neighbours by their rate slope ([#2885](https://github.com/splotlabs/splot/pull/2885))
- *(encode)* weigh superblocks by the quantization noise they pass on ([#2883](https://github.com/splotlabs/splot/pull/2883))

### Fixed

- *(encode)* use the still picture limit in both passes ([#2831](https://github.com/splotlabs/splot/pull/2831))
- *(encode)* repeat required headers at random access switches ([#2815](https://github.com/splotlabs/splot/pull/2815))
- *(encode)* compare references at full size before dropping them ([#2977](https://github.com/splotlabs/splot/pull/2977))
- *(encode)* match lossless intra and inter SATD scales in fast_md ([#2936](https://github.com/splotlabs/splot/pull/2936))
- *(encode)* sync last_qindex after base-layer recode ([#2910](https://github.com/splotlabs/splot/pull/2910))
- *(encode)* code a frame again that VBR cannot repay ([#2896](https://github.com/splotlabs/splot/pull/2896))
- *(encode)* search frames with palettes and IntraBC in the wavefront ([#2877](https://github.com/splotlabs/splot/pull/2877))
- *(encode)* keep the last frames of a VBR screen clip ([#2868](https://github.com/splotlabs/splot/pull/2868))
- *(encode)* pair explicit open-loop keys with a regular output ([#2857](https://github.com/splotlabs/splot/pull/2857))
- *(encode)* declare built-in quantizer matrices at reset points ([#2854](https://github.com/splotlabs/splot/pull/2854))
- *(encode)* code TIP output frames in streams with a cropping window ([#2840](https://github.com/splotlabs/splot/pull/2840))
- *(encode)* preserve the proportions of large first-pass weights ([#2834](https://github.com/splotlabs/splot/pull/2834))
- *(encode)* code the secondary transform of inter blocks ([#2822](https://github.com/splotlabs/splot/pull/2822))
- *(encode)* use the coded superblock grid for intra-only frames ([#2814](https://github.com/splotlabs/splot/pull/2814))
- *(encode)* cost lossless inter predictions in 8x8 units ([#2811](https://github.com/splotlabs/splot/pull/2811))
- *(encode)* hash the cropped output before film grain ([#2810](https://github.com/splotlabs/splot/pull/2810))
- *(encode)* limit temporal blending across color changes ([#2807](https://github.com/splotlabs/splot/pull/2807))
- *(encode)* give screen content its own size model in VBR and CBR ([#2798](https://github.com/splotlabs/splot/pull/2798))
- *(encode)* account for the quantizer in flat frame rate estimates ([#2797](https://github.com/splotlabs/splot/pull/2797))
- *(encode)* search p2 leaves in full and keep TIP costs only on the grid of the TIP units ([#2790](https://github.com/splotlabs/splot/pull/2790))
- *(encode)* let IntraBC copy from every decoded superblock row ([#2791](https://github.com/splotlabs/splot/pull/2791))
- *(encode)* count P6 leaf visits, warp searches and skipped prices ([#2760](https://github.com/splotlabs/splot/pull/2760))
- *(encode)* keep contrast-stretched camera video out of screen mode ([#2771](https://github.com/splotlabs/splot/pull/2771))
- *(parallel)* keep a background wake that the job thread takes ([#2929](https://github.com/splotlabs/splot/pull/2929))
- *(recon)* restore residual-add kernel discovery ([#2959](https://github.com/splotlabs/splot/pull/2959))

### Other

- *(encode)* price coefficients without level grids or level branches ([#2887](https://github.com/splotlabs/splot/pull/2887))
- *(decode)* keep chroma-from-luma rows in SIMD scope ([#2970](https://github.com/splotlabs/splot/pull/2970))
- *(encode)* remove repeated work from the exhaustive search ([#2923](https://github.com/splotlabs/splot/pull/2923))
- *(encode)* share the filter passes of a frame between threads ([#2905](https://github.com/splotlabs/splot/pull/2905))
- *(encode)* keep the vector stacks of a block ([#2894](https://github.com/splotlabs/splot/pull/2894))
- *(decode)* run the block operations of the encoder on both sample types ([#2872](https://github.com/splotlabs/splot/pull/2872))
- *(encode)* [**breaking**] measure blocks in the reconstruction without copies ([#2830](https://github.com/splotlabs/splot/pull/2830))
- *(encode)* run the frame filter stage on u8 and u16 samples ([#2836](https://github.com/splotlabs/splot/pull/2836))
- *(intrabc)* share one reference stack across vector prices ([#2816](https://github.com/splotlabs/splot/pull/2816))
- *(decode)* simplify the temporal motion update for compound blocks ([#2787](https://github.com/splotlabs/splot/pull/2787))
- *(encode)* keep the SATD of each TIP unit in the shortlist ([#2768](https://github.com/splotlabs/splot/pull/2768))
- *(encode)* bind temporal filter SIMD once per frame ([#2979](https://github.com/splotlabs/splot/pull/2979))
- *(encode)* vectorize four-sample screen and intra-copy hashes ([#2976](https://github.com/splotlabs/splot/pull/2976))
- *(encode)* validate and pack source samples in SIMD groups ([#2975](https://github.com/splotlabs/splot/pull/2975))
- *(encode)* keep block SAD and candidate scoring in SIMD scope ([#2972](https://github.com/splotlabs/splot/pull/2972))
- *(encode)* vectorize brightness matching and scaled motion error ([#2967](https://github.com/splotlabs/splot/pull/2967))
- *(encode)* fill AVX-512 lanes for eight-column motion grids ([#2968](https://github.com/splotlabs/splot/pull/2968))
- *(encode)* keep bilinear motion search inside its SIMD scope ([#2962](https://github.com/splotlabs/splot/pull/2962))
- *(encode)* fail ignored AVM tests when SPLOT_AVM_DECODER is unset ([#2945](https://github.com/splotlabs/splot/pull/2945))
- *(encode)* code frames in the background while the encoder plans ([#2954](https://github.com/splotlabs/splot/pull/2954))
- *(encode)* run the trellis in the type search at presets 7 and 8 ([#2956](https://github.com/splotlabs/splot/pull/2956))
- *(encode)* exact lookahead at presets 8 to 10, and no key frames after repeated frames ([#2955](https://github.com/splotlabs/splot/pull/2955))
- *(encode)* test cross-chroma transforms at presets 8 and 9 ([#2952](https://github.com/splotlabs/splot/pull/2952))
- *(encode)* search more luma transform types at presets 1 to 8 ([#2953](https://github.com/splotlabs/splot/pull/2953))
- *(encode)* reference the frames of earlier mini-GOPs again ([#2951](https://github.com/splotlabs/splot/pull/2951))
- *(encode)* use signed path costs in the trellis step ([#2950](https://github.com/splotlabs/splot/pull/2950))
- *(encode)* split a mini-GOP of 8 frames only on screen content ([#2949](https://github.com/splotlabs/splot/pull/2949))
- *(encode)* trellis at every preset, and new rows for presets 9 and 10 ([#2947](https://github.com/splotlabs/splot/pull/2947))
- *(encode)* code the frames of several mini-GOPs in one wave ([#2944](https://github.com/splotlabs/splot/pull/2944))
- *(encode)* widen sad_row_candidates to 16 lanes in u16 accumulators ([#2922](https://github.com/splotlabs/splot/pull/2922))
- *(encode)* fast-path TCQ candidates, zero-cost skip and active diagonals ([#2938](https://github.com/splotlabs/splot/pull/2938))
- *(encode)* choose the group length at preset 0 too ([#2928](https://github.com/splotlabs/splot/pull/2928))
- *(encode)* take the estimated transform type in all preset 10 frames ([#2926](https://github.com/splotlabs/splot/pull/2926))
- *(encode)* take the vectors of a compound from its single lists ([#2924](https://github.com/splotlabs/splot/pull/2924))
- *(encode)* test the transform types of preset 10 inter frames ([#2921](https://github.com/splotlabs/splot/pull/2921))
- *(encode)* widen the partition search of presets 3 and 4 ([#2918](https://github.com/splotlabs/splot/pull/2918))
- *(encode)* plan the next sections while others code ([#2914](https://github.com/splotlabs/splot/pull/2914))
- *(encode)* split preset.rs into preset submodules ([#2909](https://github.com/splotlabs/splot/pull/2909))
- *(encode)* reuse the rate of the RDOQ decisions ([#2904](https://github.com/splotlabs/splot/pull/2904))
- *(encode)* share the residual and the row prices of a type search ([#2903](https://github.com/splotlabs/splot/pull/2903))
- *(encode)* score both half-sample positions of an axis in one pass ([#2900](https://github.com/splotlabs/splot/pull/2900))
- *(encode)* drop repeated and unread work from the motion searches ([#2898](https://github.com/splotlabs/splot/pull/2898))
- *(encode)* share the distortion of a trellis slot between states ([#2895](https://github.com/splotlabs/splot/pull/2895))
- *(encode)* keep the last single predictions of a block ([#2893](https://github.com/splotlabs/splot/pull/2893))
- *(encode)* reuse the storage of tiles and frames ([#2889](https://github.com/splotlabs/splot/pull/2889))
- *(encode)* save only the samples of coded blocks ([#2892](https://github.com/splotlabs/splot/pull/2892))
- *(encode)* measure each prediction of a block once ([#2891](https://github.com/splotlabs/splot/pull/2891))
- *(encode)* speed up the forward transforms and the temporal filter ([#2888](https://github.com/splotlabs/splot/pull/2888))
- *(encode)* generic SIMD kernels for the quantizer, mask moments and coarse search ([#2886](https://github.com/splotlabs/splot/pull/2886))
- *(encode)* use wider, generic SIMD kernels for the transform and search ([#2884](https://github.com/splotlabs/splot/pull/2884))
- *(encode)* time and check kernels with 8-bit samples ([#2882](https://github.com/splotlabs/splot/pull/2882))
- *(encode)* code 8-bit video in 8-bit samples ([#2880](https://github.com/splotlabs/splot/pull/2880))
- *(encode)* keep references and snapshots in the sample owner ([#2879](https://github.com/splotlabs/splot/pull/2879))
- *(encode)* use more threads at presets 1 to 5 ([#2876](https://github.com/splotlabs/splot/pull/2876))
- *(encode)* ask the sample owner about the source ([#2878](https://github.com/splotlabs/splot/pull/2878))
- *(encode)* make preset 1 a full decision on key and base frames ([#2875](https://github.com/splotlabs/splot/pull/2875))
- *(encode)* code BAWP at presets 9 and 10 ([#2874](https://github.com/splotlabs/splot/pull/2874))
- *(encode)* cost inter predictions in the sample owner ([#2848](https://github.com/splotlabs/splot/pull/2848))
- *(encode)* leave rare choices out of the filter search at level 1 ([#2873](https://github.com/splotlabs/splot/pull/2873))
- *(encode)* search small blocks in all frames of screen preset 8 ([#2871](https://github.com/splotlabs/splot/pull/2871))
- *(encode)* use the last frame of the filter search as the output ([#2870](https://github.com/splotlabs/splot/pull/2870))
- *(encode)* tune four constants that cost no work ([#2869](https://github.com/splotlabs/splot/pull/2869))
- *(encode)* find page motion and keep text samples at screen p10 ([#2864](https://github.com/splotlabs/splot/pull/2864))
- *(encode)* keep the frames of the filter search behind one owner ([#2849](https://github.com/splotlabs/splot/pull/2849))
- *(encode)* use the pyramid model at presets 1 and 2 ([#2867](https://github.com/splotlabs/splot/pull/2867))
- *(encode)* code BAWP only in frames that change brightness ([#2866](https://github.com/splotlabs/splot/pull/2866))
- *(encode)* fit the Wiener filters of preset 7 at preset 8 ([#2865](https://github.com/splotlabs/splot/pull/2865))
- *(encode)* give a near copy a full trial against a palette ([#2862](https://github.com/splotlabs/splot/pull/2862))
- *(encode)* choose the partitions of screen inter frames by price ([#2859](https://github.com/splotlabs/splot/pull/2859))
- *(encode)* choose the partition search of p5 and p6 by rate ([#2858](https://github.com/splotlabs/splot/pull/2858))
- *(encode)* choose the partitions of screen key frames by price ([#2843](https://github.com/splotlabs/splot/pull/2843))
- *(encode)* share motion tail coding between pricing and writing ([#2856](https://github.com/splotlabs/splot/pull/2856))
- *(encode)* reuse coefficient buffers across tile trials ([#2851](https://github.com/splotlabs/splot/pull/2851))
- *(encode)* invert each forward transform basis once for both scales ([#2855](https://github.com/splotlabs/splot/pull/2855))
- *(encode)* share SIMD block statistics across grain estimators ([#2852](https://github.com/splotlabs/splot/pull/2852))
- *(encode)* rank wedge masks in 8x8 cells and use them to preset 8 ([#2846](https://github.com/splotlabs/splot/pull/2846))
- *(encode)* vectorize the film grain denoiser's 16x16 DCT ([#2837](https://github.com/splotlabs/splot/pull/2837))
- *(encode)* drop extended partitions and full warp search at preset 2 ([#2847](https://github.com/splotlabs/splot/pull/2847))
- *(encode)* hash and calibrate on native samples ([#2844](https://github.com/splotlabs/splot/pull/2844))
- *(encode)* share the padded source with motion search ([#2845](https://github.com/splotlabs/splot/pull/2845))
- *(encode)* search more on key and leaf frames at preset 7 ([#2842](https://github.com/splotlabs/splot/pull/2842))
- *(encode)* [**breaking**] widen the leaf search of key frames at presets 3 to 5 ([#2841](https://github.com/splotlabs/splot/pull/2841))
- *(encode)* use GDF and key-frame transform partitions at preset 8 ([#2839](https://github.com/splotlabs/splot/pull/2839))
- *(encode)* rank TIP and searched compounds in single-pass leaves ([#2835](https://github.com/splotlabs/splot/pull/2835))
- *(encode)* refine the transform partitions at preset 6 ([#2832](https://github.com/splotlabs/splot/pull/2832))
- *(encode)* filter statistics for u8 and u16 samples ([#2825](https://github.com/splotlabs/splot/pull/2825))
- *(encode)* start no key frame at a flash ([#2833](https://github.com/splotlabs/splot/pull/2833))
- *(encode)* search the temporal prediction at presets 8 and 9 ([#2828](https://github.com/splotlabs/splot/pull/2828))
- *(encode)* split the last frames of a key interval into powers of two ([#2818](https://github.com/splotlabs/splot/pull/2818))
- *(encode)* [**breaking**] search kernels for u8 and u16 samples ([#2829](https://github.com/splotlabs/splot/pull/2829))
- *(encode)* bound the rate control search ([#2826](https://github.com/splotlabs/splot/pull/2826))
- *(encode)* [**breaking**] one bilinear kernel for u8 and u16 samples ([#2824](https://github.com/splotlabs/splot/pull/2824))
- *(encode)* choose transform types by their price at preset 10 ([#2820](https://github.com/splotlabs/splot/pull/2820))
- *(encode)* search the key frame partitions at screen preset 8 ([#2823](https://github.com/splotlabs/splot/pull/2823))
- *(encode)* [**breaking**] one distortion kernel for u8 and u16 samples ([#2804](https://github.com/splotlabs/splot/pull/2804))
- *(encode)* price partitions by one transform at presets 8 to 10 ([#2819](https://github.com/splotlabs/splot/pull/2819))
- *(encode)* price the palette on intra frames of screen content ([#2817](https://github.com/splotlabs/splot/pull/2817))
- *(encode)* search screen references by the hashes of their source ([#2813](https://github.com/splotlabs/splot/pull/2813))
- *(encode)* try tall blocks in the screen partition search ([#2809](https://github.com/splotlabs/splot/pull/2809))
- *(encode)* start preset 1 from the preset 2 row ([#2808](https://github.com/splotlabs/splot/pull/2808))
- *(encode)* pass 8-bit Y4M frames as bytes ([#2805](https://github.com/splotlabs/splot/pull/2805))
- *(encode)* let the first pass know the exact copies of small blocks ([#2806](https://github.com/splotlabs/splot/pull/2806))
- *(encode)* correct the first-pass leaf price of screen content ([#2802](https://github.com/splotlabs/splot/pull/2802))
- *(encode)* search IntraBC copies in decode order and price the vector split ([#2796](https://github.com/splotlabs/splot/pull/2796))
- *(encode)* save less state in the partition search ([#2789](https://github.com/splotlabs/splot/pull/2789))
- *(encode)* [**breaking**] store 8-bit source frames as bytes ([#2801](https://github.com/splotlabs/splot/pull/2801))
- *(encode)* start the screen rows of p0 to p2 from the p3 row ([#2800](https://github.com/splotlabs/splot/pull/2800))
- *(encode)* let preset 10 reference one pyramid layer ([#2799](https://github.com/splotlabs/splot/pull/2799))
- *(encode)* use 64x64 superblocks for screen content at p3 to p5 ([#2795](https://github.com/splotlabs/splot/pull/2795))
- *(encode)* search the second past reference of fast base frames ([#2794](https://github.com/splotlabs/splot/pull/2794))
- *(encode)* remove the Auto search observer and its benchmark tools ([#2793](https://github.com/splotlabs/splot/pull/2793))
- *(encode)* [**breaking**] share the reconstruction of a coded frame ([#2792](https://github.com/splotlabs/splot/pull/2792))
- *(encode)* reuse the transform end when pricing coefficient blocks ([#2788](https://github.com/splotlabs/splot/pull/2788))
- *(encode)* transfer quantized levels without rescanning the block ([#2785](https://github.com/splotlabs/splot/pull/2785))
- *(encode)* choose the parity repair during coefficient pricing ([#2784](https://github.com/splotlabs/splot/pull/2784))
- *(encode)* pick the RDOQ end of block during the reverse scan ([#2783](https://github.com/splotlabs/splot/pull/2783))
- *(encode)* derive the first saturating quantized level directly ([#2773](https://github.com/splotlabs/splot/pull/2773))
- *(encode)* score IST energy directly in the forward kernel ([#2772](https://github.com/splotlabs/splot/pull/2772))
- *(encode)* [**breaking**] merge coded quadrants into binary partitions ([#2761](https://github.com/splotlabs/splot/pull/2761))
- *(encode)* compute hidden parity in one SIMD pass ([#2770](https://github.com/splotlabs/splot/pull/2770))
- *(encode)* score GDF scales in sixteen lanes ([#2769](https://github.com/splotlabs/splot/pull/2769))
- *(encode)* forward the sequence and grain calls in the recording coder ([#2766](https://github.com/splotlabs/splot/pull/2766))
- *(encode)* refine leaves without a full search in inter frames ([#2758](https://github.com/splotlabs/splot/pull/2758))
- *(encode)* merge CCSO classes directly from unit rows ([#2765](https://github.com/splotlabs/splot/pull/2765))
- *(encode)* do not price an inter candidate that cannot win ([#2762](https://github.com/splotlabs/splot/pull/2762))
- *(encode)* score all CfL filters and both planes in one pass ([#2763](https://github.com/splotlabs/splot/pull/2763))
- *(recon)* locate out-of-range samples with SIMD masks ([#2981](https://github.com/splotlabs/splot/pull/2981))
- *(recon)* generate film grain noise in full SIMD groups ([#2980](https://github.com/splotlabs/splot/pull/2980))
- *(recon)* vectorize edge averages for data-driven intra prediction ([#2978](https://github.com/splotlabs/splot/pull/2978))
- *(recon)* score four refinement offsets per AVX-512 vector ([#2973](https://github.com/splotlabs/splot/pull/2973))
- *(recon)* filter two refinement window rows per AVX-512 vector ([#2964](https://github.com/splotlabs/splot/pull/2964))
- *(recon)* measure only the SIMD paths that actually run ([#2963](https://github.com/splotlabs/splot/pull/2963))
- *(recon)* keep guided filter gradients and residuals in SIMD scope ([#2961](https://github.com/splotlabs/splot/pull/2961))
- *(recon)* serve AVX-512 film grain by stripe and bound the 10-bit strip buffer ([#2948](https://github.com/splotlabs/splot/pull/2948))
- *(recon)* share repeated AVX-512 encoder lane operations ([#2860](https://github.com/splotlabs/splot/pull/2860))
- *(recon)* load the CCSO offset table in three chunks ([#2853](https://github.com/splotlabs/splot/pull/2853))
- *(recon)* share inverse transform weights across x86 and NEON ([#2850](https://github.com/splotlabs/splot/pull/2850))
- *(recon)* share the atlas blend across sample depths and SIMD backends ([#2756](https://github.com/splotlabs/splot/pull/2756))

## [0.17.0](https://github.com/splotlabs/splot/compare/v0.16.0...v0.17.0) - 2026-12-23

### Added

- *(validate)* [**breaking**] report reused filters that the reference does not have ([#2730](https://github.com/splotlabs/splot/pull/2730))
- *(decode)* capture the entropy costs of all blocks in one pass ([#2719](https://github.com/splotlabs/splot/pull/2719))
- *(encode)* improve the compression of presets 7 to 10 ([#2748](https://github.com/splotlabs/splot/pull/2748))
- *(encode)* give presets 2 to 10 even speed steps ([#2744](https://github.com/splotlabs/splot/pull/2744))
- *(encode)* measure search work and final syntax internally ([#2677](https://github.com/splotlabs/splot/pull/2677))
- *(encode)* refine the leaves of the chosen partition tree ([#2743](https://github.com/splotlabs/splot/pull/2743))

### Fixed

- *(recon)* [**breaking**] run every sample kernel on the caller's SIMD backend ([#2723](https://github.com/splotlabs/splot/pull/2723))
- *(decode)* correct segment, CDEF, scheduler and input handling bugs ([#2653](https://github.com/splotlabs/splot/pull/2653))
- *(core)* do not complete a frame header without a frame size ([#2753](https://github.com/splotlabs/splot/pull/2753))
- *(core)* [**breaking**] check every requirement on a reused CCSO reference ([#2746](https://github.com/splotlabs/splot/pull/2746))
- *(core)* use the spec's sections and names in the syntax trace ([#2726](https://github.com/splotlabs/splot/pull/2726))
- *(decode)* report missing decoder state instead of default values ([#2717](https://github.com/splotlabs/splot/pull/2717))
- *(decode)* capture coefficients on the session's SIMD backend ([#2724](https://github.com/splotlabs/splot/pull/2724))
- *(decode)* accept padding between tile groups of a frame ([#2709](https://github.com/splotlabs/splot/pull/2709))
- *(encode)* refuse replaced IntraBC buffers at the 4:2:2 frame edge ([#2720](https://github.com/splotlabs/splot/pull/2720))
- *(encode)* score TIP candidates in the staged leaf list ([#2707](https://github.com/splotlabs/splot/pull/2707))
- *(encode)* give the rate control one complexity unit ([#2703](https://github.com/splotlabs/splot/pull/2703))
- *(encode)* select one preset row for the full sequence ([#2689](https://github.com/splotlabs/splot/pull/2689))
- *(simd)* restore the aarch64 build and lints ([#2646](https://github.com/splotlabs/splot/pull/2646))
- *(recon)* remove the test-only GDF row lookup of aarch64 ([#2741](https://github.com/splotlabs/splot/pull/2741))

### Other

- *(core)* [**breaking**] derive the saved reference facts in one place ([#2751](https://github.com/splotlabs/splot/pull/2751))
- *(decode)* [**breaking**] remove diagnostic values that never occur ([#2711](https://github.com/splotlabs/splot/pull/2711))
- *(workspace)* [**breaking**] name the validator records and join the SIMD choice ([#2696](https://github.com/splotlabs/splot/pull/2696))
- *(workspace)* [**breaking**] delete code that no decoder path uses ([#2691](https://github.com/splotlabs/splot/pull/2691))
- close gaps in the tests and gates ([#2687](https://github.com/splotlabs/splot/pull/2687))
- check encoder streams of real clips with AVM ([#2649](https://github.com/splotlabs/splot/pull/2649))
- *(deps)* update fearless_simd to 1.4.0 ([#2647](https://github.com/splotlabs/splot/pull/2647))
- *(core)* propagate decode masks from higher layers in one pass ([#2735](https://github.com/splotlabs/splot/pull/2735))
- *(core)* share the x86 CDF high product through portable SIMD ([#2734](https://github.com/splotlabs/splot/pull/2734))
- *(core)* derive implicit references directly from active slots ([#2725](https://github.com/splotlabs/splot/pull/2725))
- *(core)* [**breaking**] remove header fields and a variant with one value ([#2727](https://github.com/splotlabs/splot/pull/2727))
- *(core)* propagate layer dependencies in packed rows ([#2722](https://github.com/splotlabs/splot/pull/2722))
- *(core)* describe public fields and variants ([#2714](https://github.com/splotlabs/splot/pull/2714))
- *(core)* share native-width rounding across integer sizes ([#2718](https://github.com/splotlabs/splot/pull/2718))
- *(simd)* keep hot closures in their AVX2 scope on generic x86-64 ([#2644](https://github.com/splotlabs/splot/pull/2644))
- *(simd)* optimize AVX-512 (x86-64-v4) SIMD kernels ([#2635](https://github.com/splotlabs/splot/pull/2635))
- *(decode)* optimize symbol lane dispatch, CDF store layout, and lane adaptation ([#2620](https://github.com/splotlabs/splot/pull/2620))
- *(codec)* share CDF averaging and fold wavefront rows in one pass ([#2750](https://github.com/splotlabs/splot/pull/2750))
- *(codec)* share intra mode ordering between encoder and decoder ([#2747](https://github.com/splotlabs/splot/pull/2747))
- *(decode)* [**breaking**] lend TIP rows through the shared band path ([#2705](https://github.com/splotlabs/splot/pull/2705))
- *(decode)* keep the symbol decoder beside the tile parser ([#2701](https://github.com/splotlabs/splot/pull/2701))
- remove repeated work in neighbour, trajectory and chroma filter code ([#2690](https://github.com/splotlabs/splot/pull/2690))
- *(encode)* save and restore less state per trial ([#2651](https://github.com/splotlabs/splot/pull/2651))
- *(decode)* trim warp setup, LinearCfL, intra DC, and residual dispatch ([#2633](https://github.com/splotlabs/splot/pull/2633))
- *(decode)* unlock parallel PROJECT, direct precompute, and non-blocking deblock ([#2632](https://github.com/splotlabs/splot/pull/2632))
- *(decode)* blend MRL and one-sided IBP directly in workspace ([#2630](https://github.com/splotlabs/splot/pull/2630))
- *(splot-decode)* stream SB-row filter state and unlock early FILTER behind ATTACH ([#2628](https://github.com/splotlabs/splot/pull/2628))
- *(decode)* hoist walk LR guard and tighten TIP, optflow, and CfL setup ([#2626](https://github.com/splotlabs/splot/pull/2626))
- *(recon)* biased i16 10-bit compound and 16-col AVX2 subpel MC ([#2625](https://github.com/splotlabs/splot/pull/2625))
- *(decode)* enable direct deblock fact painting for allow_df_sub_pu ([#2623](https://github.com/splotlabs/splot/pull/2623))
- *(parallel)* reduce scheduler HOL blocking, lock churn, and trajectory/wake overhead ([#2622](https://github.com/splotlabs/splot/pull/2622))
- *(recon)* add NEON GDF/WienerNS-chroma and 64-side/NEON fused ITX ([#2619](https://github.com/splotlabs/splot/pull/2619))
- *(recon)* streamline inter MC, warp, blend masks, and MV stack lookup ([#2621](https://github.com/splotlabs/splot/pull/2621))
- *(decode)* simplify inter ReconRow pipeline and move residual on resolve ([#2618](https://github.com/splotlabs/splot/pull/2618))
- *(decode)* read lossless inter tx type and GDF flag directly ([#2616](https://github.com/splotlabs/splot/pull/2616))
- *(decode)* flatten coeff_loop errors, hoist bounds, and pass scratch explicitly ([#2612](https://github.com/splotlabs/splot/pull/2612))
- *(encode)* share direct intra costs with fast mode decision ([#2755](https://github.com/splotlabs/splot/pull/2755))
- *(encode)* share SATD butterflies across tile widths ([#2754](https://github.com/splotlabs/splot/pull/2754))
- *(encode)* overlap mini-GOPs with single-model warp ([#2739](https://github.com/splotlabs/splot/pull/2739))
- *(encode)* reuse luma transform types within a superblock search ([#2737](https://github.com/splotlabs/splot/pull/2737))
- *(encode)* stop the lookahead motion scan at an exact match ([#2728](https://github.com/splotlabs/splot/pull/2728))
- *(encode)* search warp only where the content turns or zooms ([#2721](https://github.com/splotlabs/splot/pull/2721))
- *(encode)* share the fast zero residual gate across planes ([#2710](https://github.com/splotlabs/splot/pull/2710))
- *(encode)* share strided SAD windows across lookahead searches ([#2708](https://github.com/splotlabs/splot/pull/2708))
- *(encode)* share one reverse TPL pass across frame and block costs ([#2706](https://github.com/splotlabs/splot/pull/2706))
- *(encode)* share global motion scoring and refit both models together ([#2704](https://github.com/splotlabs/splot/pull/2704))
- *(encode)* reuse prepared warp prediction for global motion ([#2702](https://github.com/splotlabs/splot/pull/2702))
- *(encode)* share one SIMD variance pass across SSIM and intra partitioning ([#2699](https://github.com/splotlabs/splot/pull/2699))
- *(encode)* share portable SIMD block loads for SAD and SSE ([#2697](https://github.com/splotlabs/splot/pull/2697))
- *(encode)* share one Hadamard transform across lookahead intra modes ([#2695](https://github.com/splotlabs/splot/pull/2695))
- *(encode)* compute fast lookahead intra SADs in one SIMD pass ([#2688](https://github.com/splotlabs/splot/pull/2688))
- *(encode)* share SIMD 8x8 SATD across lookahead and motion search ([#2686](https://github.com/splotlabs/splot/pull/2686))
- *(encode)* share SIMD 8x8 SAD across lookahead and motion search ([#2684](https://github.com/splotlabs/splot/pull/2684))
- *(encode)* share the SIMD box filter across motion pyramids ([#2681](https://github.com/splotlabs/splot/pull/2681))
- *(encode)* share one u8x32 lookahead downscaler ([#2680](https://github.com/splotlabs/splot/pull/2680))
- *(encode)* round lookahead box averages across SIMD paths ([#2679](https://github.com/splotlabs/splot/pull/2679))
- *(encode)* reuse searched quadrants on both binary partition paths ([#2652](https://github.com/splotlabs/splot/pull/2652))
- *(encode)* derive each warp candidate once ([#2650](https://github.com/splotlabs/splot/pull/2650))
- *(encode)* skip repeated work in rate, compound, global motion, warp and TIP search ([#2648](https://github.com/splotlabs/splot/pull/2648))
- *(encode)* improve screen-content partitioning, IntraBC search, and palette pruning ([#2643](https://github.com/splotlabs/splot/pull/2643))
- *(encode)* add class-diverse fast_md=1 shortlist and tune fast_md=2 RD ([#2642](https://github.com/splotlabs/splot/pull/2642))
- *(encode)* align superblock delta_q grid, qindex-aware key/variance AQ, and tighten static segmentation/user QM ([#2641](https://github.com/splotlabs/splot/pull/2641))
- *(encode)* cache loop-filter frames, unit classes, and fit scratch ([#2640](https://github.com/splotlabs/splot/pull/2640))
- *(encode)* speed up fast_md=2 inter/partition search and coeff coding ([#2639](https://github.com/splotlabs/splot/pull/2639))
- *(encode)* add staged MD cache, zero-residual exit, and RD IntraBC search ([#2636](https://github.com/splotlabs/splot/pull/2636))
- *(encode)* retune preset and screen ladders with lambda_pct ([#2634](https://github.com/splotlabs/splot/pull/2634))
- *(encode)* speed up fast_md=1..=2, motion/screen search, and coeff coding ([#2631](https://github.com/splotlabs/splot/pull/2631))
- *(encode)* propagate block TPL across full window and add Lambda scaling helper ([#2627](https://github.com/splotlabs/splot/pull/2627))
- *(encode)* widen key-to-L0 TPL offset spread and penalize unreferenced L0 frames ([#2624](https://github.com/splotlabs/splot/pull/2624))
- *(encode)* speed up fast_md=1..=2 and restore chroma and keyframe quality ([#2617](https://github.com/splotlabs/splot/pull/2617))
- *(encode)* center TPL superblock quant and model concave estimated residual RD ([#2615](https://github.com/splotlabs/splot/pull/2615))
- *(encode)* add screen inter hash search, IntraBC interior probes, and palette k-means ([#2614](https://github.com/splotlabs/splot/pull/2614))
- *(parser)* walk frame access dependencies without temporary vectors ([#2713](https://github.com/splotlabs/splot/pull/2713))
- *(parser)* [**breaking**] remove the unused external configuration flag ([#2700](https://github.com/splotlabs/splot/pull/2700))
- *(recon)* vectorize GDF row tails and simplify tap preparation ([#2745](https://github.com/splotlabs/splot/pull/2745))
- *(recon)* share GDF tap pairs and compact gradient rows ([#2740](https://github.com/splotlabs/splot/pull/2740))
- *(recon)* choose RefineMV offsets while scoring candidates ([#2738](https://github.com/splotlabs/splot/pull/2738))
- *(recon)* share fullpel compound cells across sample widths ([#2736](https://github.com/splotlabs/splot/pull/2736))
- *(recon)* share bilinear filtering and strided SAD in refine-MV ([#2733](https://github.com/splotlabs/splot/pull/2733))
- *(recon)* add AVX2 8-bit 4:2:0 luma downsampler for Wiener-NS chroma ([#2629](https://github.com/splotlabs/splot/pull/2629))

## [0.16.0](https://github.com/splotlabs/splot/compare/v0.15.0...v0.16.0) - 2026-12-20

### Breaking changes in the Rust API

- In `splot-encode`, `PresetParams` adds `fast_me`, `reference_layers`, `tpl_pyramid`, `fast_partition`, `intra_gate`, `chroma_fast`, `estimate_residual` and `fast_md`. Start with `let mut params = *Preset::new(speed)?.params();`. Then set your overrides. For example, use `params.fast_md = splot_encode::preset::Levels::all(0);` to disable fast mode decision at all levels.
- In `splot-recon`, replace `warp_shear_is_valid` with `WarpShear::new(warp_params)`. Handle `None` with your fallback. Replace `PreparedWarpPrediction::with_valid_shear` with `PreparedWarpPrediction::with_shear` and pass the shear from the same parameters.
- For `PlaneSlice::sample(row, col)`, import `splot_recon::ReconSample`. First check that `plane.width()` and `plane.readable_rows()` are positive. Use `i32::from(plane.row(row)[col.min(plane.width() - 1)].to_u16())` to keep the previous edge handling.
- `CurrentFrameWorkspace` no longer lends or swaps intra prediction scratch buffers. Remove calls to `take_intra_prediction_buffer`, `recycle_intra_prediction_buffer` and `swap_intra_prediction_scratch`. Use a caller-owned output slice with the intra prediction functions. The types `IntraPredictionScratch` and `IntraPredictionScratchBuffer` are no longer available.

### Added

- *(encode)* add adaptive mini-GOP and pyramid TPL behind tpl_pyramid ([#2606](https://github.com/splotlabs/splot/pull/2606))
- *(encode)* add fast mode decision and single-pass direct coding behind fast_md ([#2605](https://github.com/splotlabs/splot/pull/2605))
- *(encode)* add open-loop intra PD0 and fast partition search behind fast_partition ([#2432](https://github.com/splotlabs/splot/pull/2432))
- *(encode)* add fast_me hierarchical and sub-pel motion search ([#2597](https://github.com/splotlabs/splot/pull/2597))
- *(parser)* trace effective HDR metadata to its source ([#2611](https://github.com/splotlabs/splot/pull/2611))

### Fixed

- *(encode)* wire chroma lambda and gate screen tools in estimate search ([#2601](https://github.com/splotlabs/splot/pull/2601))

### Other

- *(deps)* trim clap features and move to Rust 1.100.1 ([#2595](https://github.com/splotlabs/splot/pull/2595))
- *(deps)* bump pic-scale from 0.7.15 to 0.7.17 in the cargo group ([#2590](https://github.com/splotlabs/splot/pull/2590))
- *(decode)* streamline temporal MV projection and MV stack lookups ([#2607](https://github.com/splotlabs/splot/pull/2607))
- *(decode)* borrow InterBlock in InterReconCommand and grow ReconRow arenas geometrically ([#2604](https://github.com/splotlabs/splot/pull/2604))
- *(decode)* detach filter, temporal, and superblock Vecs from ReconRow ([#2603](https://github.com/splotlabs/splot/pull/2603))
- *(decode)* replace type-erased scratch pools with concrete typed TLS slots ([#2602](https://github.com/splotlabs/splot/pull/2602))
- *(decode)* unify stripe-filter runner across SplitFrame and FinishFrame ([#2600](https://github.com/splotlabs/splot/pull/2600))
- *(decode)* simplify tile surface pooling and commit-frontier lock ordering ([#2599](https://github.com/splotlabs/splot/pull/2599))
- *(decode)* compact lossless bitmask, single-pass skip grids, and unify deblock facts ([#2598](https://github.com/splotlabs/splot/pull/2598))
- *(decode)* write MRL intra directly and drop workspace intra scratch ([#2596](https://github.com/splotlabs/splot/pull/2596))
- *(encode)* start each frame when its references are coded ([#2593](https://github.com/splotlabs/splot/pull/2593))
- *(decode)* decouple encoder coeff state and avoid outer tx stack zeroing ([#2592](https://github.com/splotlabs/splot/pull/2592))
- *(decode)* drop repeated warp, BAWP and secondary-transform setup ([#2588](https://github.com/splotlabs/splot/pull/2588))
- *(decode)* reuse the CDEF ring for restoration inputs ([#2584](https://github.com/splotlabs/splot/pull/2584))
- *(decode)* transfer stripe fringes and limit extra rows to tile boundaries ([#2583](https://github.com/splotlabs/splot/pull/2583))
- *(encode)* refine TPL clamping, SSIM AQ octiles, and estimated psy_rd ([#2609](https://github.com/splotlabs/splot/pull/2609))
- *(encode)* optimize fast_md=1..=2 speed, BD-rate, and screen tools ([#2608](https://github.com/splotlabs/splot/pull/2608))
- *(encode)* overlap the mini-GOPs at presets 6 to 10 ([#2594](https://github.com/splotlabs/splot/pull/2594))
- *(encode)* trade compression efficiency for speed in presets 6 to 10 ([#2591](https://github.com/splotlabs/splot/pull/2591))
- *(recon)* skip redundant clipping and tap arithmetic in GDF ([#2587](https://github.com/splotlabs/splot/pull/2587))
- *(recon)* keep GDF parameters in worker scratch ([#2585](https://github.com/splotlabs/splot/pull/2585))

## [0.15.0](https://github.com/splotlabs/splot/compare/v0.14.0...v0.15.0) - 2026-12-19

### Added

- *(decode)* record bounded wall times for coded frame tasks ([#2582](https://github.com/splotlabs/splot/pull/2582))

### Fixed

- *(parser)* frame raw input with one framer ([#2568](https://github.com/splotlabs/splot/pull/2568))

### Other

- *(mc)* route 2-wide blocks through the 4-wide kernels ([#2567](https://github.com/splotlabs/splot/pull/2567))
- *(decode)* reuse the parent palette prediction across transforms ([#2577](https://github.com/splotlabs/splot/pull/2577))
- *(decode)* limit segment prediction flags to live rows ([#2575](https://github.com/splotlabs/splot/pull/2575))
- *(decode)* retain only collocated luma mode and FSC ([#2574](https://github.com/splotlabs/splot/pull/2574))
- *(decode)* borrow resolved motion for row reference checks ([#2572](https://github.com/splotlabs/splot/pull/2572))
- *(decode)* reuse the parent residual shape and narrow plane origins ([#2576](https://github.com/splotlabs/splot/pull/2576))
- *(decode)* derive CDEF and Wiener-NS skips in one traversal ([#2573](https://github.com/splotlabs/splot/pull/2573))
- *(decode)* share transform syntax storage in coefficient blocks ([#2571](https://github.com/splotlabs/splot/pull/2571))
- *(decode)* retain compact keys and counts in contiguous motion banks ([#2569](https://github.com/splotlabs/splot/pull/2569))
- *(decode)* reuse tile deblock records for coded luma ([#2565](https://github.com/splotlabs/splot/pull/2565))
- *(decode)* narrow the remaining single-thread gap to dav2d ([#2536](https://github.com/splotlabs/splot/pull/2536))
- *(decode)* narrow motion bank keys and ring positions ([#2564](https://github.com/splotlabs/splot/pull/2564))
- *(decode)* fit two parsed transform units in 64 bytes ([#2563](https://github.com/splotlabs/splot/pull/2563))
- *(decode)* keep compact Wiener unit filters and return their indices ([#2562](https://github.com/splotlabs/splot/pull/2562))
- *(decode)* compact temporal projection targets and share source geometry ([#2561](https://github.com/splotlabs/splot/pull/2561))
- *(decode)* use the first warp model for neighbour motion ([#2560](https://github.com/splotlabs/splot/pull/2560))
- *(decode)* fit four deblock records in 64 bytes ([#2559](https://github.com/splotlabs/splot/pull/2559))
- *(decode)* fit inter and IntraBC leaves in 128-byte slots ([#2556](https://github.com/splotlabs/splot/pull/2556))
- *(decode)* fit Wiener restoration source blocks in 64 bytes ([#2558](https://github.com/splotlabs/splot/pull/2558))
- *(decode)* keep temporal motion metadata on the field ([#2555](https://github.com/splotlabs/splot/pull/2555))
- *(decode)* reuse inter slots for syntax and resolved motion ([#2552](https://github.com/splotlabs/splot/pull/2552))

## [0.14.0](https://github.com/splotlabs/splot/compare/v0.13.0...v0.14.0) - 2026-12-18

### Breaking changes in the Rust API

- In `splot-core`, replace `facts.chroma_ac_deltas()` on `RefSlotFacts` with `[facts.delta_q_u_ac, facts.delta_q_v_ac]`.
- In `splot-recon`, replace `PlaneSlice::readable_spans` with a checked slice of each requested row. In a function that returns `Option`, use `let end = x.checked_add(len)?` and `plane.readable_row(row)?.get(x..end)?`. Check the width even for an empty row list.
- Replace `CurrentFrameSurface::write_u16_rect_with` with `write_rect_with`. Keep the source stride in samples. For a `u16` surface, pass the same slice. For a `u8` surface, convert the samples with `u8::try_from` and handle conversion errors before writing.

### Added

- *(encode)* retain complete prefixes for AV2 diagnostic reproducers ([#2550](https://github.com/splotlabs/splot/pull/2550))

### Other

- *(workspace)* add parser rules, deduplicate tests, and ratchet non-encode LOC below 150k ([#2531](https://github.com/splotlabs/splot/pull/2531))
- *(decode)* reduce per-leaf work in dense intra frames ([#2548](https://github.com/splotlabs/splot/pull/2548))
- *(decode)* compact reconstruction rows and reuse transform geometry ([#2545](https://github.com/splotlabs/splot/pull/2545))
- *(decode)* compact intra residual planes and skip unused chroma setup ([#2542](https://github.com/splotlabs/splot/pull/2542))

## [0.13.0](https://github.com/splotlabs/splot/compare/v0.12.0...v0.13.0) - 2026-12-18

### Added

- *(encode)* extract and verify complete units through a selected output ([#2541](https://github.com/splotlabs/splot/pull/2541))

### Fixed

- *(decode)* report damaged frames in serial decode order ([#2538](https://github.com/splotlabs/splot/pull/2538))
- *(encode)* reject presets that can exhaust GOP reference slots ([#2540](https://github.com/splotlabs/splot/pull/2540))

## [0.12.0](https://github.com/splotlabs/splot/compare/v0.11.0...v0.12.0) - 2026-12-18

### Added

- *(decode)* verify independent starts for read-only extraction plans ([#2535](https://github.com/splotlabs/splot/pull/2535))

### Other

- *(encode)* square quantization errors in signed AVX2 lanes ([#2533](https://github.com/splotlabs/splot/pull/2533))
- *(encode)* select the first HME winner with AVX2 ([#2527](https://github.com/splotlabs/splot/pull/2527))
- *(encode)* fold 8x8 SATD butterflies with AVX2 ([#2528](https://github.com/splotlabs/splot/pull/2528))
- *(encode)* widen squared row differences with AVX2 ([#2524](https://github.com/splotlabs/splot/pull/2524))
- *(encode)* normalize temporal filter sums with AVX2 ([#2522](https://github.com/splotlabs/splot/pull/2522))
- *(encode)* restore quantizer signs with AVX2 ([#2521](https://github.com/splotlabs/splot/pull/2521))
- *(recon)* saturate directional IDIF word lines on AVX2 ([#2534](https://github.com/splotlabs/splot/pull/2534))
- *(recon)* interpolate directional word lines with AVX2 ([#2530](https://github.com/splotlabs/splot/pull/2530))
- *(recon)* pair clamped RefineMV byte taps with AVX2 ([#2529](https://github.com/splotlabs/splot/pull/2529))

## [0.11.0](https://github.com/splotlabs/splot/compare/v0.10.0...v0.11.0) - 2026-12-17

### Added

- *(decode)* map texture and mask inputs for atlas samples ([#2519](https://github.com/splotlabs/splot/pull/2519))

### Fixed

- *(decode)* settle reference entropy products and test feature gates ([#2516](https://github.com/splotlabs/splot/pull/2516))

### Other

- *(decode)* reduce BAWP template statistics together on AVX2 ([#2511](https://github.com/splotlabs/splot/pull/2511))
- *(decode)* widen BAWP template products before reduction on NEON ([#2507](https://github.com/splotlabs/splot/pull/2507))
- *(encode)* accumulate paired motion SADs with AVX2 ([#2520](https://github.com/splotlabs/splot/pull/2520))
- *(encode)* extract paired CfL taps with AVX2 ([#2518](https://github.com/splotlabs/splot/pull/2518))
- *(encode)* accumulate compound mask products with NEON ([#2515](https://github.com/splotlabs/splot/pull/2515))
- *(encode)* round CCTX coefficients with NEON signed shifts ([#2513](https://github.com/splotlabs/splot/pull/2513))
- *(encode)* align CfL taps with a single SIMD lane slide ([#2510](https://github.com/splotlabs/splot/pull/2510))
- *(encode)* accumulate byte differences directly in the motion grid ([#2509](https://github.com/splotlabs/splot/pull/2509))
- *(recon)* sum adjacent unsigned words directly on AVX2 ([#2517](https://github.com/splotlabs/splot/pull/2517))
- *(recon)* clip word residual sums with AVX2 ([#2514](https://github.com/splotlabs/splot/pull/2514))
- *(recon)* reduce the sample maximum directly on NEON ([#2512](https://github.com/splotlabs/splot/pull/2512))
- *(recon)* share the two halves of the GDF rough filter ([#2506](https://github.com/splotlabs/splot/pull/2506))
- *(recon)* sum adjacent sample pairs with NEON widening adds ([#2504](https://github.com/splotlabs/splot/pull/2504))

## [0.10.0](https://github.com/splotlabs/splot/compare/v0.9.0...v0.10.0) - 2026-12-17

### Added

- *(parser)* add splot-parser with incremental temporal unit framing ([#2456](https://github.com/splotlabs/splot/pull/2456))
- *(decode)* map nearest atlas samples to their inputs ([#2485](https://github.com/splotlabs/splot/pull/2485))
- *(encode)* [**breaking**] identify packets and accept key frame requests ([#2461](https://github.com/splotlabs/splot/pull/2461))
- *(validate)* add an incremental session and stream information ([#2460](https://github.com/splotlabs/splot/pull/2460))

### Breaking Rust API changes and migration

`splot-encode` and `splot-recon` callers must update the affected code.

- In `splot-encode`, add `display_index` to `FrameStats` literals. Use the zero-based input index. A repeated PTS can identify several frames. `Packet::display_index` identifies the output. Use `Packet::random_access` to find independent starts. Request a closed-loop key frame with `SourceFrame::with_key_frame`.
- In `splot-validate`, `splot_parser` now defines `EffectiveContentInterpretation`. The `splot_validate::EffectiveContentInterpretation` import remains available through a re-export.
- In `splot-recon`, for `refinemv_search_windows_with`, supply two `SearchPlane` references, two start positions and a size in place of the old views and prediction parameters. Use `refinemv_area_sad_with` for both sample widths. The specialized `subpel_predict_12x12_bilinear_overlap_into_with` helper was removed.
- Pass reference and destination pairs to `ext_warp_predict_block_with`. Use the block API for 4 × 4 units. `ext_warp_predict_unit_with` was removed. Include the borrow lifetime in `PreparedWarpPrediction<'_>` type annotations.
- Use `cdef_gather_rows_with` in place of `cdef_gather_interior_rows`. Omit the border argument to `extend_plane_borders_slice`. The function uses the plane border constant.
- Write the prediction to the destination before calling `InverseTransformAdd::add_with`. The public `add_onto_with`, `put_prediction_with`, `flat_residual` and `PlaneMut::add_block_residual_with` helpers were removed.

The C header and ABI are unchanged.

### Other

- *(inspect)* read streams through splot-parser ([#2462](https://github.com/splotlabs/splot/pull/2462))
- *(validate)* take payload and frame unit facts from splot-parser ([#2458](https://github.com/splotlabs/splot/pull/2458))
- *(decode)* reduce T1 unified pipeline overhead and cross-arch hot-path cost ([#2429](https://github.com/splotlabs/splot/pull/2429))
- *(decode)* deduplicate Annex D.5 atlas composition render across u8/u16 ([#2479](https://github.com/splotlabs/splot/pull/2479))
- *(filters)* deduplicate WienerNS/LR stripe setup and GDF apply_stripe closure ([#2478](https://github.com/splotlabs/splot/pull/2478))
- *(decode)* narrow the single-thread gap to dav2d ([#2433](https://github.com/splotlabs/splot/pull/2433))
- *(decode)* deduplicate SplitFrame scheduler, RowReferenceGate, and scheduled inter parse/resolve ([#2477](https://github.com/splotlabs/splot/pull/2477))
- *(decode)* deduplicate intra staged fallback, MRL IDIF, TIP batch records, blend, and reader unit assembly ([#2475](https://github.com/splotlabs/splot/pull/2475))
- *(recon)* deduplicate loop restoration dispatch and dead cross-type kernels ([#2471](https://github.com/splotlabs/splot/pull/2471))
- *(decode)* deduplicate compound_mask::blend_plane and filters::gdf::apply_stripe ([#2472](https://github.com/splotlabs/splot/pull/2472))
- *(decode)* share the decoder's u16 code with the encoder ([#2434](https://github.com/splotlabs/splot/pull/2434))
- *(encode)* reuse the residual across transform model trials ([#2500](https://github.com/splotlabs/splot/pull/2500))
- *(encode)* reuse eight rows of hashes in intra-block copy search ([#2496](https://github.com/splotlabs/splot/pull/2496))
- *(encode)* accumulate compound search terms in widening pairs ([#2495](https://github.com/splotlabs/splot/pull/2495))
- *(encode)* accumulate squared errors with widening pair sums ([#2494](https://github.com/splotlabs/splot/pull/2494))
- *(encode)* use pairwise maxima for the final SATD butterfly ([#2493](https://github.com/splotlabs/splot/pull/2493))
- *(encode)* sum adjacent bytes directly in motion downscaling ([#2492](https://github.com/splotlabs/splot/pull/2492))
- *(encode)* correct SIMD quantization with one level check ([#2490](https://github.com/splotlabs/splot/pull/2490))
- *(encode)* deduplicate Levels::parse and parse_triple via dynamic element parser ([#2480](https://github.com/splotlabs/splot/pull/2480))
- *(encode)* deduplicate preset::parse_field and parse_encoded_header_in_layers ([#2474](https://github.com/splotlabs/splot/pull/2474))
- *(encode)* add diagonal and recursive symmetric SIMD forward transform ([#2430](https://github.com/splotlabs/splot/pull/2430))
- *(recon)* mask NEON motion search costs after row accumulation ([#2499](https://github.com/splotlabs/splot/pull/2499))
- *(recon)* saturate weighted predictions before clipping the sample range ([#2498](https://github.com/splotlabs/splot/pull/2498))
- *(recon)* fold Wiener chroma center terms into NEON weights ([#2497](https://github.com/splotlabs/splot/pull/2497))
- *(recon)* share four-column NEON byte motion filters ([#2489](https://github.com/splotlabs/splot/pull/2489))
- *(recon)* share NEON word filters across horizontal tap counts ([#2482](https://github.com/splotlabs/splot/pull/2482))
- *(recon)* deduplicate warp prediction over u8/u16 and cold blend_mask tail ([#2473](https://github.com/splotlabs/splot/pull/2473))
- *(recon)* unify GDF window/sink types and deduplicate filter_run ([#2469](https://github.com/splotlabs/splot/pull/2469))
- *(recon)* drop dead width-4 16-bit motion specializations and bilinear wrappers ([#2467](https://github.com/splotlabs/splot/pull/2467))
- *(recon)* deduplicate portable subpel_mc across sample types and tap counts ([#2466](https://github.com/splotlabs/splot/pull/2466))
- *(recon)* deduplicate single-block CDEF filter over sample type ([#2464](https://github.com/splotlabs/splot/pull/2464))
- *(recon)* deduplicate inverse transform fallback and drop neon residual copy ([#2465](https://github.com/splotlabs/splot/pull/2465))
- *(recon)* remove unused output types from the 8-bit motion kernels ([#2457](https://github.com/splotlabs/splot/pull/2457))

## [0.9.0](https://github.com/splotlabs/splot/compare/v0.8.0...v0.9.0) - 2026-12-15

### Added

- `splot_validate::buffer::simulate` reports AV2 coded-data arrival, removal, output times and buffer fullness for one extended layer with in-band timing and immediate output. Group sizes include Annex B length prefixes and exclude IVF headers. The schedule covers part of Annex E ([#2427](https://github.com/splotlabs/splot/pull/2427)).

### Breaking changes in the Rust API

- The AV2 payload writers and OBU round-trip functions moved from `splot_core::write` to `splot_encode::write`. Use `splot_encode::symbol_encoder` for symbol encoding. The bit writer, write errors, OBU header writers and Annex B framing remain in `splot_core::write`.
- Replace `TileGroupStructure::single_tile_first_group()` with `TileGroupStructure::whole_frame(1)`. The type `OpsDecoderModelInfo` now implements `Copy`. Check closures that rely on moving this value.
- `splot-validate` removed `ValidationReport::render_text`. Use `report.write_text(&mut output, &options)` and handle the I/O result. Use a `Vec<u8>` for in-memory output.

These changes come from [#2420](https://github.com/splotlabs/splot/pull/2420). The C header and ABI are unchanged.

### Other

- Consolidate decoder tests and shared code across crates ([#2420](https://github.com/splotlabs/splot/pull/2420)).
- Add crate guides and CI checks for source size and duplication ([#2426](https://github.com/splotlabs/splot/pull/2426)).
- Reuse TIP row masks for prediction and temporal motion ([#2428](https://github.com/splotlabs/splot/pull/2428)).

## [0.8.0](https://github.com/splotlabs/splot/compare/v0.7.0...v0.8.0) - 2026-12-15

### Added

- *(decode)* observe entropy state across each selected read ([#2423](https://github.com/splotlabs/splot/pull/2423))

## [0.7.0](https://github.com/splotlabs/splot/compare/v0.6.0...v0.7.0) - 2026-12-14

### Added

- *(decode)* capture selected reconstruction and CCSO arithmetic ([#2422](https://github.com/splotlabs/splot/pull/2422))
- *(decode)* expose inverse DCT operands for a selected residual sample ([#2421](https://github.com/splotlabs/splot/pull/2421))

### Other

- *(decode)* batch unnumbered superblocks at tile row boundaries ([#2419](https://github.com/splotlabs/splot/pull/2419))
- *(decode)* adopt sentinel-padded MiGrid and unified inline 1T tile execution (Pass 3 Phase 5) ([#2416](https://github.com/splotlabs/splot/pull/2416))

## [0.6.0](https://github.com/splotlabs/splot/compare/v0.5.0...v0.6.0) - 2026-12-14

### Added

- *(decode)* capture selected DC and horizontal prediction operands ([#2415](https://github.com/splotlabs/splot/pull/2415))

### Breaking changes in the Rust API

- `splot-core` removed `SequenceHeader::minimal_intra_single_picture`. For test streams, start with `SequenceHeader::minimal_intra` and set the single-picture flags and tool defaults explicitly. See the [0.5.0 helper](https://github.com/splotlabs/splot/blob/v0.5.0/crates/splot-core/src/headers/sequence.rs#L829-L852) for the previous settings. Replace `layer_config_record::LcrAggregateInfo` with `headers::AggregateInfo`.
- `splot-decode` removed `hash_report`, the `DecodeHash*` types, `DecodeOutputVariant` and the `DECODE_HASH_REPORT_*` constants. Replace `DecodeContext::decode_hash_report_bytes` and `decode_hash_report_reader` with `decode_frame_report_bytes` and `decode_frame_report_reader`. Pass a callback that returns one value per picture. The result is a `DecodeFrameReport<T>` with `DecodeFrameSummary<T>` entries.
- `splot-recon` removed `DecodedFrameHashInput` and `DecodedFrameHash`. Feed `for_each_visible_byte_chunk` to your digest or use `DecodedFrame::write_raw`. The CLI still supports `decode --output-format hash` with the same SHA-256 report format ([#2395](https://github.com/splotlabs/splot/pull/2395)).
- `splot-recon` replaced the geometry and sampling fields of `WienerNsChromaFilter` and its `luma_window` method with the `window` field of type `WienerNsChromaLumaWindow`. Replace `wiener_ns_filter_chroma_block_padded_into_with` with `wiener_ns_chroma_luma_window_with` and `wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with`. Replace `WienerNsLumaFilter::subclasses` with one `u8` subclass per 4 × 4 cell. Pass the slice to `wiener_ns_filter_luma_block_padded_cells_into_with`. Replace `loop_restoration_source_sample` with `LoopRestorationPlaneBounds::new` and `sample`.
- In `splot-recon`, replace `OwnedFrameRect::retarget` with `reshape`. Replace `PlaneBuf::append_strided_rows` with `append_samples` for each active row. Replace `CurrentFrameIntraEdges::as_dc_edges` with `IntraDcEdges::new` using `left_samples()` and `above_samples()`. The rounding and clipping helpers remain available through `splot_recon::math` as re-exports from `splot_core::math`.
- `splot-encode` removed `FrameStats::ssim_y` and `stats::ssim`. Remove the field from struct literals. For output-picture SSIM, decode the stream without film grain and match each picture to its source by presentation time. Compare the luma planes at the same bit depth. The 0.5.0 metric used non-overlapping 8 × 8 windows with smaller windows at the edges. This procedure cannot recover every per-coded-frame value. The encoder does not expose reconstructed planes, and hidden frames may have no corresponding output picture.

The C header and ABI are unchanged. The C decoder shares picture storage when `splot_apply_grain` has no pending grain to apply. Release each returned picture reference as before.

### Other

- simplify AV2 frame state, reconstruction and header handling ([#2381](https://github.com/splotlabs/splot/pull/2381))
- *(decode)* overlap display grain and reduce temporal projection work ([#2376](https://github.com/splotlabs/splot/pull/2376))
- reuse parsed headers and remove redundant mux and validation work ([#2380](https://github.com/splotlabs/splot/pull/2380))
- simplify codec data flow, test fixtures and policy checks ([#2377](https://github.com/splotlabs/splot/pull/2377))
- *(decode)* reuse sequence, input and digest storage across decoder calls ([#2390](https://github.com/splotlabs/splot/pull/2390))
- *(decode)* reuse grain models and display storage ([#2388](https://github.com/splotlabs/splot/pull/2388))
- *(decode)* reuse parsed records, tile spans and frame scratch ([#2384](https://github.com/splotlabs/splot/pull/2384))
- *(recon)* maximize ARM and x86 SIMD kernel speed, deduplicate multi-version kernels ([#2368](https://github.com/splotlabs/splot/pull/2368))
- deep slop, duplication, and wasted-work cleanup ([#2369](https://github.com/splotlabs/splot/pull/2369))
- *(decode)* move pixel filter kernels to splot-recon and adopt rolling loop-filter pipeline (Pass 3 Phase 4) ([#2412](https://github.com/splotlabs/splot/pull/2412))
- *(decode)* simplify reconstruction rows and ordered filter publication ([#2410](https://github.com/splotlabs/splot/pull/2410))
- *(decode)* finish ready reconstruction batches in place and simplify packed rectangles ([#2409](https://github.com/splotlabs/splot/pull/2409))
- *(decode)* reuse the output batch across layers and sequences ([#2408](https://github.com/splotlabs/splot/pull/2408))
- *(decode)* share inter prediction and skip completed replay ranges ([#2406](https://github.com/splotlabs/splot/pull/2406))
- *(decode)* publish motion bands at ordered row boundaries ([#2405](https://github.com/splotlabs/splot/pull/2405))
- *(decode)* reconstruct the next ordered batch directly in the frame ([#2403](https://github.com/splotlabs/splot/pull/2403))
- *(decode)* simplify frame task ownership and reuse TIP band storage ([#2401](https://github.com/splotlabs/splot/pull/2401))
- *(decode)* simplify residual replay and reconstruction row storage ([#2400](https://github.com/splotlabs/splot/pull/2400))
- *(decode)* store record positions in each deferred filter leaf ([#2397](https://github.com/splotlabs/splot/pull/2397))
- *(decode)* keep scheduled rows in reusable batches ([#2396](https://github.com/splotlabs/splot/pull/2396))
- *(decode)* borrow direct tile storage during reconstruction ([#2394](https://github.com/splotlabs/splot/pull/2394))
- *(decode)* transfer filter records without frame capacity hints ([#2393](https://github.com/splotlabs/splot/pull/2393))
- *(decode)* grow spare storage with decoder demand ([#2391](https://github.com/splotlabs/splot/pull/2391))
- *(decode)* reuse reconstruction rows, tile results and scheduler storage ([#2389](https://github.com/splotlabs/splot/pull/2389))
- *(decode)* reduce trajectory scans and motion plane copies ([#2385](https://github.com/splotlabs/splot/pull/2385))
- *(decode)* skip zero GDF corrections and unify CCSO row filtering ([#2383](https://github.com/splotlabs/splot/pull/2383))
- share test builds and parallelize checks and instruction counts ([#2379](https://github.com/splotlabs/splot/pull/2379))
- *(decode)* simplify frame admission and retained byte accounting ([#2378](https://github.com/splotlabs/splot/pull/2378))
- *(recon)* finish missing-docs cleanup; per-file audit ledger ([#2371](https://github.com/splotlabs/splot/pull/2371))
- *(encode)* reuse identical streams and reduce encoder CI work ([#2373](https://github.com/splotlabs/splot/pull/2373))
- *(recon)* keep ext-warp intermediate in SIMD and dedup GDF zero-reach loads ([#2414](https://github.com/splotlabs/splot/pull/2414))
- *(recon)* select the row copy width once per rectangle ([#2402](https://github.com/splotlabs/splot/pull/2402))
- *(recon)* simplify optical flow precision and quotient rounding ([#2387](https://github.com/splotlabs/splot/pull/2387))
- *(recon)* share AVX2 filter setup across paired chroma cells ([#2386](https://github.com/splotlabs/splot/pull/2386))
- *(recon)* share AVX2 motion dispatch and check search windows once ([#2382](https://github.com/splotlabs/splot/pull/2382))

## [0.5.0](https://github.com/splotlabs/splot/compare/v0.4.0...v0.5.0) - 2026-12-10

### Added

- *(perf)* register SIMD kernels for individual verification and measurement ([#2363](https://github.com/splotlabs/splot/pull/2363))
- *(perf)* qualify paired SIMD kernel measurements ([#2333](https://github.com/splotlabs/splot/pull/2333))

### Fixed

- *(decode)* keep TIP chroma deblocking level unclamped above MaxQ ([#2366](https://github.com/splotlabs/splot/pull/2366))
- *(encode)* omit allow_df_sub_pu and CCSO reuse on switch frames ([#2334](https://github.com/splotlabs/splot/pull/2334))

### Other

- *(parallel)* unify runtime without rayon and scale decode/encode ([#2365](https://github.com/splotlabs/splot/pull/2365))
- *(deps)* update locked crates to their newest compatible versions ([#2309](https://github.com/splotlabs/splot/pull/2309))
- *(decode)* address decode-path audit follow-ups ([#2332](https://github.com/splotlabs/splot/pull/2332))
- *(decode)* decode-path audit optimizations (LR, CDEF, deblock, residual, intra, scheduling) ([#2311](https://github.com/splotlabs/splot/pull/2311))

## [0.4.0](https://github.com/splotlabs/splot/compare/v0.3.0...v0.4.0) - 2026-12-09

### Added

- *(encode)* add bridge frame encoding behind Config::bridge_frames ([#2274](https://github.com/splotlabs/splot/pull/2274))
- *(encode)* add per-frame resize schedule with scaled references ([#2258](https://github.com/splotlabs/splot/pull/2258))
- *(encode)* add Backward Reference Update (BRU) encoder support ([#2256](https://github.com/splotlabs/splot/pull/2256))
- *(encode)* add mid-stream sequence change and seq_header_id plumbing ([#2251](https://github.com/splotlabs/splot/pull/2251))
- *(encode)* add multistream Annex B muxer and splot mux CLI ([#2248](https://github.com/splotlabs/splot/pull/2248))
- *(encode)* add frequency-domain Wiener pre-denoiser for film grain ([#2246](https://github.com/splotlabs/splot/pull/2246))
- *(encode)* add single-stream extended_layer and single-mode atlas OBU ([#2245](https://github.com/splotlabs/splot/pull/2245))
- *(encode)* repack temporal-layer hidden frames and widen order_hint_bits ([#2243](https://github.com/splotlabs/splot/pull/2243))
- *(encode)* add per-frame film grain slot updates via fgm_id 0..7 ([#2244](https://github.com/splotlabs/splot/pull/2244))
- *(encode)* add two-layer embedded quality scalability behind embedded_layers ([#2242](https://github.com/splotlabs/splot/pull/2242))
- *(encode)* add film grain block size, overlap and restricted-range modes ([#2240](https://github.com/splotlabs/splot/pull/2240))
- *(encode)* emit local LCR and OPS OBUs behind layer_records ([#2236](https://github.com/splotlabs/splot/pull/2236))
- *(encode)* signal the Annex E decoder model behind Config::decoder_model ([#2100](https://github.com/splotlabs/splot/pull/2100))
- *(encode)* add extended segmentation, SKIP/GLOBALMV, temporal update, and per-segment QM ([#2272](https://github.com/splotlabs/splot/pull/2272))
- *(encode)* emit user quantizer matrices in OBU_QUANTIZATION_MATRIX ([#2247](https://github.com/splotlabs/splot/pull/2247))
- *(encode)* fit the film grain model to the source noise ([#2234](https://github.com/splotlabs/splot/pull/2234))
- *(encode)* code restricted prediction switch frames behind switch_type 2 ([#2233](https://github.com/splotlabs/splot/pull/2233))
- *(encode)* add per-frame fast in-loop filter search behind fast_filter_search ([#2303](https://github.com/splotlabs/splot/pull/2303))
- *(encode)* add open-loop adaptive partition depth floor behind hme_depth_floor ([#2304](https://github.com/splotlabs/splot/pull/2304))
- *(encode)* add early inter-skip breakout behind skip_early_breakout ([#2302](https://github.com/splotlabs/splot/pull/2302))
- *(encode)* enable p0 extended partitions, extended SDP, and intra IST ([#2300](https://github.com/splotlabs/splot/pull/2300))
- *(encode)* skip redundant transform types on zero/DC blocks behind tx_eob_skip ([#2299](https://github.com/splotlabs/splot/pull/2299))
- *(encode)* prune weak inter references using open-loop HME SAD behind hme_ref_prune ([#2294](https://github.com/splotlabs/splot/pull/2294))
- *(encode)* enable p0 batch 3a tools ([#2291](https://github.com/splotlabs/splot/pull/2291))
- *(encode)* add subsampling-aware chroma RD lambda behind chroma_lambda_pct ([#2292](https://github.com/splotlabs/splot/pull/2292))
- *(encode)* enable IntraBC and lossless screen tools in SCREEN_PRESETS ([#2288](https://github.com/splotlabs/splot/pull/2288))
- *(encode)* rank switchable optflow compound variants behind optflow_typed_rank ([#2280](https://github.com/splotlabs/splot/pull/2280))
- *(encode)* add per-frame OPFL refine type choice behind opfl_refine_choose ([#2278](https://github.com/splotlabs/splot/pull/2278))
- *(encode)* add per-frame TIP hole fill choice behind tip_hole_fill_choose ([#2277](https://github.com/splotlabs/splot/pull/2277))
- *(encode)* keep mini-GOPs across repeated frames under sef_repeat ([#2238](https://github.com/splotlabs/splot/pull/2238))

### Fixed

- *(encode)* keep every IST kernel and make InlineVec overflow explicit ([#2308](https://github.com/splotlabs/splot/pull/2308))
- *(encode)* use deblocked stripe borders in loop-restoration search ([#2276](https://github.com/splotlabs/splot/pull/2276))
- *(decode)* preserve superblock band height on bridge motion fields ([#2270](https://github.com/splotlabs/splot/pull/2270))
- *(decode)* read tip_mode before SEG_LVL_SKIP and SEG_LVL_GLOBALMV ([#2266](https://github.com/splotlabs/splot/pull/2266))
- *(encode)* fit Wiener-NS on the decoder's restoration stripe sources ([#2241](https://github.com/splotlabs/splot/pull/2241))
- *(decode)* read lossless_tx_size after palette_tokens per AV2 5.20.4 ([#2260](https://github.com/splotlabs/splot/pull/2260))
- *(decode)* tile bridge frame motion compensation for frames over 256 samples ([#2257](https://github.com/splotlabs/splot/pull/2257))
- *(encode)* rate-aware JMVD dedup and gated same-ref compound search ([#2286](https://github.com/splotlabs/splot/pull/2286))
- *(encode)* search bracketing grid vectors for flex_mvres and adaptive_mvd ([#2285](https://github.com/splotlabs/splot/pull/2285))
- *(encode)* verify quantized global motion models in pixel domain ([#2283](https://github.com/splotlabs/splot/pull/2283))
- *(encode)* count DRL and BVD bits in IntraBC reference vector selection ([#2281](https://github.com/splotlabs/splot/pull/2281))
- *(encode)* preserve lossless_tx_size across chroma intra shortlist ([#2275](https://github.com/splotlabs/splot/pull/2275))
- *(encode)* gate x86_64-only pack_top_u8_8 import in compound kernel ([#2268](https://github.com/splotlabs/splot/pull/2268))

### Other

- *(decode)* switch pic-scale to crates.io 0.7.15 ([#2296](https://github.com/splotlabs/splot/pull/2296))
- *(core)* share unified hls, reference-slot, and layer state machine ([#2290](https://github.com/splotlabs/splot/pull/2290))
- *(decode)* evict encoder facades and feature-gate writers ([#2289](https://github.com/splotlabs/splot/pull/2289))
- *(codec)* simplify codebase and optimize hot paths (pass 2) ([#2287](https://github.com/splotlabs/splot/pull/2287))
- simplify splot codebase and remove redundant work ([#2284](https://github.com/splotlabs/splot/pull/2284))
- *(deps)* bump the cargo group with 2 updates ([#2265](https://github.com/splotlabs/splot/pull/2265))
- *(simd)* audit x86 and ARM kernels in isolation ([#2230](https://github.com/splotlabs/splot/pull/2230))
- *(simd)* optimize encoder and reconstruction kernels ([#2223](https://github.com/splotlabs/splot/pull/2223))
- *(decode)* single-thread decode optimizations, re-validated on main ([#2282](https://github.com/splotlabs/splot/pull/2282))
- *(recon)* add 64-sample padded planes and detriplicate recon kernels ([#2305](https://github.com/splotlabs/splot/pull/2305))
- *(encode)* vectorize TCQ trellis predecessor gather with SIMD swizzles ([#2298](https://github.com/splotlabs/splot/pull/2298))
- *(encode)* reuse wavefront row coders and drain raster commits lock-free ([#2297](https://github.com/splotlabs/splot/pull/2297))
- *(encode)* cache lookahead pyramid levels and parallelize HME pair searches ([#2295](https://github.com/splotlabs/splot/pull/2295))
- *(encode)* parallelize CDEF and deblocking trial search passes ([#2293](https://github.com/splotlabs/splot/pull/2293))
- *(encode)* vectorize residual and distinct block-colour kernels ([#2279](https://github.com/splotlabs/splot/pull/2279))
- *(encode)* isolate global-motion predict bit-savings check from tip_output ([#2273](https://github.com/splotlabs/splot/pull/2273))
- *(encode)* end encoder kernel rows in a final vector group ([#2250](https://github.com/splotlabs/splot/pull/2250))
- *(recon)* filter two LR madd rows per AVX2 call ([#2306](https://github.com/splotlabs/splot/pull/2306))
- *(recon)* vectorize film-grain scale lookups and out-of-range scaling ([#2271](https://github.com/splotlabs/splot/pull/2271))
- *(recon)* vectorize 4:2:2 and 4:4:4 chroma Wiener-NS luma downsample ([#2259](https://github.com/splotlabs/splot/pull/2259))
- *(recon)* cover film-grain row remainders in the SIMD kernels ([#2254](https://github.com/splotlabs/splot/pull/2254))
- *(recon)* restore NEON uaba/uabd in 16-bit RefineMV search_u16 ([#2253](https://github.com/splotlabs/splot/pull/2253))

## [0.3.0](https://github.com/splotlabs/splot/compare/v0.2.0...v0.3.0) - 2026-12-03

### Added

- *(encode)* read Y4M samples with unknown timing (ENC-Y4M-INPUT)

### Fixed

- *(decode)* report frame queue reservation failures ([#2215](https://github.com/splotlabs/splot/pull/2215))
- *(parallel)* wake workers on incomplete scheduler startup ([#2216](https://github.com/splotlabs/splot/pull/2216))
- *(recon)* retire a full pool of undersized frame planes ([#2218](https://github.com/splotlabs/splot/pull/2218))

### Other

- *(decode)* simplify stripe claims and filter preparation ([#2165](https://github.com/splotlabs/splot/pull/2165))
- *(encode)* reuse coefficient records across residual passes ([#2217](https://github.com/splotlabs/splot/pull/2217))

## [0.2.0](https://github.com/splotlabs/splot/compare/v0.1.0...v0.2.0) - 2026-12-03

### Added

- *(release)* publish Windows, Linux and macOS binaries ([#2214](https://github.com/splotlabs/splot/pull/2214))

### Other

- document the first Splot release ([#2212](https://github.com/splotlabs/splot/pull/2212))

## [0.1.0](https://github.com/splotlabs/splot/releases/tag/v0.1.0) - 2026-12-03

Splot 0.1.0 is the first pre-alpha release of the AV2 toolkit.

- `splot encode` reads Y4M input and writes AV2 as IVF or Annex B.
- `splot decode` reads AV2 from IVF or Annex B and can write Y4M, raw planes, or frame hashes. Decoder coverage is still in development.
- `splot validate` reports bitstream findings in text or JSON. Use `splot inspect` to view OBUs and headers. Use `splot explain` to read descriptions of diagnostic rules.
- `splot compose` writes raw planar samples from multistream atlases in modes 3 and 4.
- Rust libraries provide encoding and streaming decoding. The C API exposes the streaming decoder and gives callers access to decoded planes without copying samples. Use `splot.h` and the C library from the same release.

The Linux bundle targets `x86_64-unknown-linux-gnu` and requires an x86-64-v3 CPU. Its build metadata records the Ubuntu and glibc versions used for the native tests.

The archive contains `bin/splot`, `include/splot.h`, `lib/libsplot.so`, and `lib/libsplot.a`. It includes usage instructions, build metadata, SHA-256 checksums, and license notices.
A separate SHA-256 checksum covers the archive.

Splot uses the PolyForm Noncommercial 1.0.0 license. Commercial use requires a separate written license.

## Encoder milestone history

Encoder milestones. Rate points are luma PSNR and kilobits per frame from
`splot encode --stats`; BD-rate is against AVM on the same clip and settings.

- `splot encode` without `--qp`, `--crf` or `--bitrate` codes `--crf 20`
  (8-bit base qindex 80); `--qp 80` keeps the old flat default.
- `Encoder::receive_packet` codes a mini-GOP one wave at a time and returns
  each temporal unit when its frames are coded, not after the whole mini-GOP.
  `Encoder::progress` returns a `Progress` handle that another thread reads
  while a call runs: frames coded, with each frame in coding counted by the
  fraction of its superblocks searched. The stream bytes do not change.
- `Y4mHeader` gains `color_range` (`XCOLORRANGE=`) and `chroma_siting`
  (`420jpeg`, `420mpeg2`, `420paldv`), both `None` when the stream does not
  state them, and reports an absent `I` tag as `?` instead of `p`.
  `Y4mReader::tags` gives every stream header tag as written.
- `Config::content` describes the source: H.273 colour code points, range,
  chroma sample position, sample aspect ratio and timing. The encoder writes
  it as a content interpretation OBU (§ 5.15) on every key frame and never
  converts samples. `splot encode` takes `--color-primaries`,
  `--transfer-characteristics`, `--matrix-coefficients`, `--color-range`,
  `--chroma-sample-position`, `--sar` and `--timing-info`, and passes the Y4M
  `A` tag, `XCOLORRANGE` and the `C420mpeg2` / `C420paldv` siting through. A
  Y4M input with a nonzero `A` tag now codes a few more bytes per key frame.
- `Config::content` takes an HDR mastering display colour volume and a
  content light level (`MasteringDisplay`, `ContentLightLevel`), written as
  metadata OBUs (§ 5.17.5, § 5.17.6) on every key frame. `splot encode` takes
  `--mastering-display "G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)"` and
  `--content-light CLL,FALL`.
- `Encoder::start_decision_trace` captures a bounded trace of the encoder's
  decisions for selected frames, and `Encoder::take_decision_trace` returns
  it with a complete, partial or dropped status. The trace has each coding of
  a frame (quantizer, measured bits, buffer room, re-code or commit),
  partition and mode trials with their rate, distortion and outcome, and the
  committed partition nodes. Block events use the `BlockEvidenceId` of
  decoder block evidence. The stream bytes do not change.

### Encoder 4:2:2 and 4:4:4

- `splot encode` codes 4:2:2 and 4:4:4 Y4M input (`C422`, `C444`, `p10`
  forms) at 8 and 10 bits, key and inter frames. Monochrome input fails with
  `UnsupportedChroma`. 4:2:0 output is byte-identical to before.
- The `encoder_syntax` facade takes the subsampling from the sequence header
  for its frame workspace, `BlockDecoded` state, chroma smooth grid and
  rollback rectangles.
- park_joy 160x90, 10 frames, preset 6, `--qp 120`, `--keyint 30`; `splot
  decode` and `avmdec` outputs are byte-identical:

  | Clip | Bits/frame | PSNR Y / U / V (dB) |
  |---|---|---|
  | 8-bit 4:2:0 (reference) | 6330 | 35.20 / 38.77 / 41.31 |
  | 8-bit 4:2:2 | 6488 | 35.21 / 38.93 / 41.20 |
  | 8-bit 4:4:4 | 7042 | 35.19 / 38.68 / 41.44 |
  | 10-bit 4:2:2 | 23958 | 45.92 / 47.13 / 48.03 |
  | 10-bit 4:4:4 | 28859 | 45.85 / 47.06 / 47.79 |

### Encoder milestone 5: threading, SIMD coverage, perf harness

- Tiles: `--tiles COLSxROWS` codes uniform tiles in parallel, one facade per
  tile. Niklas 720p, preset 8: BD-rate +1.3/+2.5/+3.7% at 2/4/8 tiles.
- Frame waves: frames that read the same references code in parallel and
  commit in coding order. Shown leaf frames are non-reference frames, except
  the last leaf of each mini-GOP (§ 5.18.2 order hints): BD-rate -0.31%.
- Output is byte-identical at every thread count; tests check 1/2/8 threads
  with one and two tiles.
- Fix: encoder grid checkpoints lost the motion records of the best partition
  candidate after a rollback, so later trials read wrong neighbour vectors
  (since milestone 3). Inter frames now use 20-34% fewer bits at equal PSNR.
- Speed: region-local snapshots, less trial waste, and SIMD forms of the
  residual, forward-transform pair sums, directional intra (zone 2, bilinear)
  and CfL prediction. Paris CIF, 17 frames, preset 6, base_q_idx 120:
  milestone 4 took 120 s at 1 and 8 threads; now 90 s at 1 thread, 69 s at
  8 threads, 30 s at 8 threads with 2x2 tiles.
- SIMD: every encoder kernel has a scalar twin under bit-exact property tests;
  93.6% of hot-kernel samples are in SIMD code (`encode-perf --coverage`).
- Harness: `cargo xtask encode-perf` (instruction counts, CI perf job; the
  baseline holds the Linux CI DynamoRIO counts) and `cargo xtask bd-rate`.
- Against AVM `--cpu-used=6`, base_q_idx 85..190, luma BD-rate:

  | Clip | Coding | splot preset | BD-rate |
  |---|---|---|---|
  | park_joy 160x90, 10 frames | intra | 0 / 6 / 10 | -4.7% / +2.6% / +24.9% |
  | paris CIF, 5 frames | intra | 6 / 10 | +10.4% / +52.9% |
  | park_joy 160x90, 10 frames | inter, keyint 30 | 6 | +19.8% (milestone 3: +37.7%) |
  | paris CIF, 10 frames | inter, keyint 30 | 6 | +30.7% |

  Inter AVM runs use `--lag-in-frames=16`; AVM also codes tools splot does
  not code yet (temporal MVs, warped and overlapped motion, optical flow, TIP).

### Encoder milestone 4: lookahead, temporal model and rate control

- A lookahead plans exactly `lookahead_frames` frames, so output ignores the
  call pattern. A frame whose best costs against the previous frame reach 70%
  of its intra costs, 20 points above the previous frame's, and that is a
  mini-GOP past the last key frame, starts a key frame (noise makes none).
- A temporal model propagates block costs back through the planned mini-GOP
  references. Frames that later frames reuse get up to 32 lower qindex, and
  deeper mini-GOP layers get 3 more per layer.
- Rate control: `--crf N` (base qindex `4 * N`, plus 48 at 10 bits, plus the
  offsets), `--bitrate KBPS` with `--rc vbr|cbr`, or a caller's controller.
  VBR and CBR fit a base qindex per window to a learnt model; drift is bounded.
- Rate points, preset 6, 8 threads, keyint 120, luma, CRF 22/30/37/45
  against constant qp 80/110/140/170 at matched average bitrate: park_joy
  160x90 10 frames BD-rate -7.2%; niklas 720p 10 frames BD-rate -8.1%.
  Bitrate accuracy, park_joy 300 kbps: VBR +9.0%, CBR +0.3%.

### Encoder milestone 3: inter coding

- Inter frame headers are parse-backed like key frames; `EncoderReferences`
  wraps the decoder's own reference buffer, so the encoder never re-derives
  § 7.7/§ 7.23 reference state.
- Hierarchical mini-GOPs (preset `mini_gop_size` 8/4/2/1): each mini-GOP codes
  its last frame first as a hidden frame, then the middle frames, and shows
  hidden frames with show-existing frames; each packet is one § 7.3.6
  temporal unit in coding order, and `--keyint` starts key frames.
- Inter-frame leaves RD-compare intra coding with GLOBALMV, NEARMV over the
  DRL, and NEWMV, from every valid reference. NEWMV takes a pyramid
  full-sample search with half- and quarter-sample refinement through the
  decoder's interpolation. `skip_txfm` and the inter transform sets are coded.
- `encoder_syntax` runs the decoder's own MV stack, resolution, motion
  compensation and inter residual reconstruction; publication fails when the
  decoder resolves another vector. A new MV writer inverts `read_mv`.
- Rate points against all-intra inter frames, 10 frames, keyint 30, one
  thread, base_q_idx 80/120/160, luma: park_joy 160x90 preset 6 BD-rate
  -34%, encode time +64..93%; niklas 720p preset 10 BD-rate -43%, encode
  time +26..71%.
- Compound and skip-mode blocks: inter frames set `reference_select` and
  `skip_mode_present` when the preset's `compound_candidates` is nonzero.
  Leaves add skip-mode trials and a SATD-ranked compound shortlist
  (COMPOUND_AVERAGE; NEAR_NEARMV over both DRLs, GLOBAL_GLOBALMV, NEW_NEWMV,
  NEAR_NEWMV, NEW_NEARMV, JOINT_NEWMV) over the pairs of the three closest
  references, seeded by the single-reference search. The facade writes
  `comp_ref`, the modes and the DRLs by answering the decoder's own reads.
- Rate points against single-reference only, preset 6, 10 frames, keyint 30,
  mini-GOP 4, base_q_idx 80/120/160/200, luma: niklas 720p BD-rate -4.5%,
  encode time +8..17%; park_joy 160x90 BD-rate -0.2%, encode time +1..22%.
- Against AVM `--cpu-used=6 --kf-max-dist=30 --lag-in-frames=16`, park_joy
  160x90, 10 frames, base_q_idx 85..190, preset 6: luma BD-rate +37.7%;
  splot 0.6-3.8 fps, AVM 0.12-0.23 fps. AVM also uses temporal MVs, warped
  and overlapped motion, optical flow and TIP, which splot does not code yet.

### Encoder milestone 2: full intra coding

- Every AV2 intra mode: all 61 luma mode and angle-delta pairs, every chroma
  mode, explicit and derived CFL. Prediction and reconstruction run the
  decoder's own per-transform-block code through `encoder_syntax`.
- RD search: a recursive partition search, luma mode shortlist by SATD then
  full RD trials, chroma and CFL, transform partitions (TX_MODE_SELECT) and
  luma transform types of the selected set, RDOQ with CDF-backed rates.
  Trials run the tile writer's own syntax walk into a rate sink and roll
  back with a facade snapshot; no second syntax walk exists.
- Loop filters: deblocking, CDEF strength sets and luma PC-Wiener are searched
  on the reconstruction and coded in a second pass.
- Presets gate mode shortlists, transform-type depth, full trials, partition
  early exit and filter search from the preset table.
- Rate points (paris CIF, 5 frames, all-intra, base_q_idx 85..185, AVM
  `--cpu-used=6`), luma BD-rate: preset 0 -1.9%, preset 6 +10.3%, preset 10
  +54.1% (milestone 1: +66.9%). Speed, CIF, one thread: preset 0 0.03 fps,
  preset 6 0.27 fps, preset 10 2.3 fps; speed is milestone 5 work.

### Encoder milestone 1: intra-only DC stream

- `splot encode <in.y4m> -o <out.ivf>` with `--qp`, `--preset`, `--limit`,
  `--keyint`, `--stats`, `--threads`.
- `splot_encode::Encoder` (`send_frame`, `flush`, `receive_packet`), `Config`,
  speed presets 0-10 as one data table, `RateController` (constant QP),
  per-frame bits, PSNR and SSIM, Y4M reader and IVF writer.
- Every frame is a closed-loop key frame of any size, 8- or 10-bit 4:2:0,
  with `DC_PRED`, `DCT_DCT` and a variance-driven partition choice.
- The key-frame tile writer uses the decoder's CDF rows, contexts and partition
  rules through `splot_decode::encoder_syntax`. Tests require the encoder
  reconstruction to equal `splot-decode` output; AVM decodes the same samples.
- Forward transforms, the quantizer and SAD/SSE/SATD have scalar and
  `std::simd` versions behind one trait, compared by property tests.
- The symbol encoder streams in O(1) per symbol (1M symbols: 64 s -> 25 ms).
- Rate points, `paris_352_288` (CIF), 5 frames, all-intra, preset 6 against
  AVM `--cpu-used=6 --kf-max-dist=0` at the same base_q_idx 85..185:
  BD-rate +66.9% (luma; splot codes DC only, AVM all intra tools).
  Speed: splot 100-200 fps CIF and 25 fps 720p on one thread; AVM 0.07 fps CIF.
