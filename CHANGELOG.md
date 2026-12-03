# Changelog

Encoder milestones. Rate points are luma PSNR and kilobits per frame from
`splot encode --stats`; BD-rate is against AVM on the same clip and settings.

## Unreleased

## [0.1.0](https://github.com/splotlabs/splot/releases/tag/v0.1.0) - 2026-12-03

### Added

- *(decode)* support selectable atlas resampling filters via pic-scale pass-through ([#2143](https://github.com/splotlabs/splot/pull/2143))
- *(encode)* code a single-picture stream behind Config::single_picture ([#2096](https://github.com/splotlabs/splot/pull/2096))
- *(encode)* code a requested seq_level_idx and seq_tier ([#2081](https://github.com/splotlabs/splot/pull/2081))
- *(encode)* write the MD5 decoded frame hash of every output frame ([#2063](https://github.com/splotlabs/splot/pull/2063))
- *(encode)* code a requested seq_profile_idc ([#2066](https://github.com/splotlabs/splot/pull/2066))
- *(encode)* keep the in-loop filters inside their tile ([#2058](https://github.com/splotlabs/splot/pull/2058))
- *(encode)* write per-frame timecode, presentation time, scan type and banding metadata ([#2045](https://github.com/splotlabs/splot/pull/2045))
- *(decode)* compose multistream atlas pictures with explicit rendering policy ([#1982](https://github.com/splotlabs/splot/pull/1982))
- *(decode)* resolve scoped atlas metadata on decoded pictures ([#1981](https://github.com/splotlabs/splot/pull/1981))
- *(decode)* implement MSDO multistream lifecycle, operating points, and random-access state (D-4.2) ([#1974](https://github.com/splotlabs/splot/pull/1974))
- *(decode)* route multiple extended layers with independent decode state (D-4.1) ([#1970](https://github.com/splotlabs/splot/pull/1970))
- *(decode)* support embedded layers with cross-layer references ([#1965](https://github.com/splotlabs/splot/pull/1965))
- *(decode)* decode temporal enhancement layers with selection parity ([#1962](https://github.com/splotlabs/splot/pull/1962))
- *(decode)* enter typed backend lifetimes once ([#1953](https://github.com/splotlabs/splot/pull/1953))
- *(encode)* write ICC profile, T.35 and user data metadata per key frame ([#1918](https://github.com/splotlabs/splot/pull/1918))
- *(encode)* code explicit tile sizes behind --tile-widths and --tile-heights ([#1905](https://github.com/splotlabs/splot/pull/1905))
- *(cli)* write raw Annex B with encode --output-format annexb ([#1899](https://github.com/splotlabs/splot/pull/1899))
- *(encode)* split the tiles of a frame into tile groups behind --tile-groups ([#1895](https://github.com/splotlabs/splot/pull/1895))
- *(encode)* code a multi-frame header behind --multi-frame-header ([#1880](https://github.com/splotlabs/splot/pull/1880))
- *(encode)* pad CBR temporal units where the decoder buffer would overflow ([#1879](https://github.com/splotlabs/splot/pull/1879))
- *(encode)* code frame-level lossless frames at qp 0 ([#1868](https://github.com/splotlabs/splot/pull/1868))
- *(encode)* code a cropping window from Config::crop and --crop ([#1877](https://github.com/splotlabs/splot/pull/1877))
- *(encode)* write HDR mastering display and content light level metadata ([#1847](https://github.com/splotlabs/splot/pull/1847))
- *(encode)* code implicit output frames behind the implicit_output field ([#1861](https://github.com/splotlabs/splot/pull/1861))
- *(encode)* write a content interpretation OBU from Config::content ([#1839](https://github.com/splotlabs/splot/pull/1839))
- *(decode)* skip film grain synthesis and apply it on request ([#1822](https://github.com/splotlabs/splot/pull/1822))
- *(cli)* code CRF 20 when no rate-control flag is given ([#1755](https://github.com/splotlabs/splot/pull/1755))
- *(encode)* cap CRF with a maximum bitrate ([#1754](https://github.com/splotlabs/splot/pull/1754))
- *(encode)* add in-process two-pass VBR ([#1687](https://github.com/splotlabs/splot/pull/1687))
- *(encode)* set the CBR buffer size and initial level ([#1683](https://github.com/splotlabs/splot/pull/1683))
- *(encode)* add --tune psnr, ssim and vq ([#1678](https://github.com/splotlabs/splot/pull/1678))
- *(encode)* code mini-GOPs of 8 at every preset ([#1677](https://github.com/splotlabs/splot/pull/1677))
- *(encode)* add a fast-decode mode ([#1676](https://github.com/splotlabs/splot/pull/1676))
- *(encode)* read preset fields per frame context ([#1672](https://github.com/splotlabs/splot/pull/1672))
- *(encode)* estimate and signal film grain ([#1627](https://github.com/splotlabs/splot/pull/1627))
- *(encode)* add fixed-ratio resize ([#1625](https://github.com/splotlabs/splot/pull/1625))
- *(cli)* add --low-delay encode mode ([#1624](https://github.com/splotlabs/splot/pull/1624))
- *(encode)* code monochrome sequences ([#1622](https://github.com/splotlabs/splot/pull/1622))
- *(encode)* override any preset field from the command line ([#1606](https://github.com/splotlabs/splot/pull/1606))
- *(encode)* code 4:2:2 and 4:4:4 input ([#1558](https://github.com/splotlabs/splot/pull/1558))
- *(encode)* threading, SIMD coverage, perf harness and AVM BD-rate (milestone 5) ([#1557](https://github.com/splotlabs/splot/pull/1557))
- *(encode)* lookahead, temporal model, CRF/VBR/CBR rate control and scene cuts (milestone 4) ([#1555](https://github.com/splotlabs/splot/pull/1555))
- *(encode)* inter coding with mini-GOPs, motion search, compound and skip mode (milestone 3) ([#1554](https://github.com/splotlabs/splot/pull/1554))
- *(encode)* intra-only AV2 encoder with splot encode (milestone 1) ([#1551](https://github.com/splotlabs/splot/pull/1551))
- *(decode)* replace the admission scheduler with a dav2d-shaped row scheduler ([#1545](https://github.com/splotlabs/splot/pull/1545))
- *(decode)* [**breaking**] streaming Decoder, zero-copy pictures and a C ABI ([#1540](https://github.com/splotlabs/splot/pull/1540))
- *(cli)* stream decode output to stdout and pipes ([#1539](https://github.com/splotlabs/splot/pull/1539))
- *(decode)* support inter segmentation maps ([#1312](https://github.com/splotlabs/splot/pull/1312))
- *(decode)* support Annex B Y4M frame rates ([#1200](https://github.com/splotlabs/splot/pull/1200))
- *(cli)* add null decode output mode ([#1196](https://github.com/splotlabs/splot/pull/1196))
- *(decode)* frame pipelining with --frame-delay (auto = threads) ([#1125](https://github.com/splotlabs/splot/pull/1125))
- *(decode)* close validated AV2 decoder gaps ([#967](https://github.com/splotlabs/splot/pull/967))
- *(decode)* support CCSO inter reference reuse ([#613](https://github.com/splotlabs/splot/pull/613))
- *(decode)* close a batch of intra decode xfails byte-exact; unify on decode_frame + retire frontier taxonomy ([#602](https://github.com/splotlabs/splot/pull/602))
- *(conformance)* AVM decode-output oracle + chroma non-DCT unlock + capability coverage ([#592](https://github.com/splotlabs/splot/pull/592))
- *(decode)* implement decoder mission plumbing ([#590](https://github.com/splotlabs/splot/pull/590))
- *(decode)* warp family, BAWP, ref-MV bank, and display-order output ([#579](https://github.com/splotlabs/splot/pull/579))
- *(decode)* interintra prediction and per-transform-unit intra prediction ([#578](https://github.com/splotlabs/splot/pull/578))
- *(decode)* run the in-loop filter pipeline on inter frames ([#577](https://github.com/splotlabs/splot/pull/577))
- *(decode)* decode flex-mvres inter frames bit-exact to AVM ([#576](https://github.com/splotlabs/splot/pull/576))
- advance AV2 inter decode frontier ([#574](https://github.com/splotlabs/splot/pull/574))
- implement final reconstruction filter pipeline ([#571](https://github.com/splotlabs/splot/pull/571))
- *(xtask)* add check-ai-slop comment gate and codify the AI-slop policy ([#564](https://github.com/splotlabs/splot/pull/564))
- *(validate)* stream Read-based input, bounding peak memory to one temporal unit ([#543](https://github.com/splotlabs/splot/pull/543))
- *(xtask)* dupehound duplicate-code gate (production ratchet) + dedup ([#492](https://github.com/splotlabs/splot/pull/492))
- *(decode)* advance ac0ej3 intrabc prediction frontier
- *(decode)* hand off ac0ej3 intrabc records
- *(decode)* advance ac0ej3 fsc transform records
- *(decode)* retain ac0ej3 active mrl metadata
- *(decode)* advance ac0ej3 selectable narrow records
- *(decode)* hand off ac0ej3 luma tx type residual ([#484](https://github.com/splotlabs/splot/pull/484))
- *(decode)* align ac0ej3 transform-record context ([#483](https://github.com/splotlabs/splot/pull/483))
- *(decode)* hand off ac0ej3 chroma cctx syntax
- *(decode)* advance ac0ej3 transform frontiers
- *(decode)* hand off LR transform records
- *(decode)* allocate ac0ej3 lr live storage shells
- *(decode)* add ac0ej3 LR runtime storage retention
- *(decode)* add ac0ej3 classified Wiener storage frontier
- *(decode)* add ac0ej3 classified Wiener value frontier
- *(decode)* advance ac0ej3 classified Wiener frontier ([#470](https://github.com/splotlabs/splot/pull/470))
- *(decode)* add ac0ej3 LR source-read frontier
- *(decode)* derive ac0ej3 LR source bounds ([#466](https://github.com/splotlabs/splot/pull/466))
- *(decode)* detect active ac0ej3 Wiener NS LR units ([#461](https://github.com/splotlabs/splot/pull/461))
- *(decode)* consume ac0ej3 Wiener NS LR unit syntax ([#460](https://github.com/splotlabs/splot/pull/460))
- *(decode)* parse ac0ej3 Wiener NS filter bank
- *(decode)* decode two-reference compound average
- *(decode)* decode a frame selecting among two valid references (§7.7/§7.23/single_ref) ([#447](https://github.com/splotlabs/splot/pull/447))
- *(decode)* decode a 2-D-grid inter frame bit-exact (cross-SB-row MV prediction) ([#440](https://github.com/splotlabs/splot/pull/440))
- *(encode)* single fixed-quantizer (qp) config source ([#437](https://github.com/splotlabs/splot/pull/437))
- *(decode)* decode a multi-superblock (SB-row) inter frame bit-exact ([#438](https://github.com/splotlabs/splot/pull/438))
- *(decode)* decode a multi-block inter frame with neighbour-predicted MVs (§7.12.2 find_mv_stack) ([#436](https://github.com/splotlabs/splot/pull/436))
- *(decode)* decode the first inter frame with a residual bit-exact (skip=0) ([#433](https://github.com/splotlabs/splot/pull/433))
- *(decode)* decode the first inter frame bit-exact (zero-MV NEARMV skip) ([#427](https://github.com/splotlabs/splot/pull/427))
- *(decode)* multi-frame inter runtime loop + non-follow H_PRED chroma ([#423](https://github.com/splotlabs/splot/pull/423))
- *(decode)* commit the verified first-inter decode target + pin the honest rejection ([#418](https://github.com/splotlabs/splot/pull/418))
- *(encode)* public Context emits a real packet (Milestone A keystone) ([#409](https://github.com/splotlabs/splot/pull/409))
- *(encode)* emit the first 2-D intra reconstruction ([#407](https://github.com/splotlabs/splot/pull/407))
- *(encode)* emit the first eob>2 intra frame (eob_extra) ([#404](https://github.com/splotlabs/splot/pull/404))
- *(encode)* emit the first two-nonzero-coefficient intra block ([#401](https://github.com/splotlabs/splot/pull/401))
- *(encode)* emit the first visibly non-flat intra reconstruction ([#399](https://github.com/splotlabs/splot/pull/399))
- *(encode)* emit the first multi-coefficient (eob>1) intra frame ([#398](https://github.com/splotlabs/splot/pull/398))
- *(encode)* emit the all-planes-coded intra frame ([#387](https://github.com/splotlabs/splot/pull/387))
- *(encode)* emit the decodable coded-V intra frame ([#386](https://github.com/splotlabs/splot/pull/386))
- *(encode)* emit the first decodable coded-chroma intra frame ([#384](https://github.com/splotlabs/splot/pull/384))
- *(encode)* emit the first decodable coded-DC intra frame ([#382](https://github.com/splotlabs/splot/pull/382))
- *(encode)* emit the first decodable minimal intra skip IVF ([#381](https://github.com/splotlabs/splot/pull/381))
- *(decode)* reconstruct the full general intra frame bit-exact to AVM ([#365](https://github.com/splotlabs/splot/pull/365))
- *(decode)* decode general intra luma transform-block coefficients ([#358](https://github.com/splotlabs/splot/pull/358))
- *(decode)* decode general intra block mode info ([#354](https://github.com/splotlabs/splot/pull/354))
- *(decode)* add general intra frame decode frontier ([#348](https://github.com/splotlabs/splot/pull/348))
- *(encode)* add speed preset runtime policy
- *(encoder)* add context state machine
- *(encoder)* add borrowed frame input views
- *(decode)* add minimal raw output
- *(recon)* add cardinal directional intra prediction
- *(core)* surface ccso_offset_idx in the model ([#158](https://github.com/splotlabs/splot/pull/158))
- *(decode)* add minimal Y4M output ([#147](https://github.com/splotlabs/splot/pull/147))
- add minimal decoder hash runtime
- *(cli)* add splot explain backed by a doc-generated diagnostic registry ([#128](https://github.com/splotlabs/splot/pull/128))
- *(validate)* add --max-diagnostics and --summary-only output controls ([#126](https://github.com/splotlabs/splot/pull/126))
- *(xtask)* add fixture manifest and check-fixtures gate ([#124](https://github.com/splotlabs/splot/pull/124))
- *(decode)* route cli through byte planner ([#116](https://github.com/splotlabs/splot/pull/116))
- *(infra)* add rayon concurrency policy
- *(decoder)* move unsupported diagnostic to decode crate ([#95](https://github.com/splotlabs/splot/pull/95))
- *(cli)* add decode hash output format ([#92](https://github.com/splotlabs/splot/pull/92))
- *(cli)* add decode unsupported diagnostic
- *(conformance)* targeted negative-mutation diagnostic harness ([#73](https://github.com/splotlabs/splot/pull/73))
- *(conformance)* committed AV2 vector corpus with an AVM-free runner ([#71](https://github.com/splotlabs/splot/pull/71))
- *(validate)* validate §5.20.1 tile-payload framing boundaries ([#68](https://github.com/splotlabs/splot/pull/68))
- *(core)* dispatch frame-carrying OBU payloads honestly ([#67](https://github.com/splotlabs/splot/pull/67))
- *(core)* parse the §5.18.2 inter/TIP/bridge/switch control region ([#63](https://github.com/splotlabs/splot/pull/63))
- *(core)* complete the §5.19 tile-group structure on intra paths ([#61](https://github.com/splotlabs/splot/pull/61))
- *(validate)* model frame_header_copy and NumFrameHeaderBits ([#60](https://github.com/splotlabs/splot/pull/60))
- *(core)* complete the intra frame-header tail ([#59](https://github.com/splotlabs/splot/pull/59))
- *(core)* parse loop-restoration and CCSO frame-header params ([#58](https://github.com/splotlabs/splot/pull/58))
- *(core)* parse deblocking, GDF, and CDEF frame-header params ([#57](https://github.com/splotlabs/splot/pull/57))
- *(core)* thread multi-frame-header state into the frame-header parse ([#54](https://github.com/splotlabs/splot/pull/54))
- *(validate)* enforce §7.3.6 CELU constraints and §7.3.7 DOH order hints ([#53](https://github.com/splotlabs/splot/pull/53))
- add IVF container support ([#37](https://github.com/splotlabs/splot/pull/37))
- parse frame-header tiling, quantization, and segmentation structures (§5.18.6/§5.18.7) ([#29](https://github.com/splotlabs/splot/pull/29))
- parse frame-header core fields and add §6.17 diagnostics ([#27](https://github.com/splotlabs/splot/pull/27))
- parse padding and metadata OBUs with HLS validation ([#25](https://github.com/splotlabs/splot/pull/25))
- parse quantizer matrix and film grain OBUs with HLS validation ([#22](https://github.com/splotlabs/splot/pull/22))
- parse OPS and buffer removal timing OBUs with HLS validation ([#21](https://github.com/splotlabs/splot/pull/21))
- parse seg_info and sequence tile_params ([#17](https://github.com/splotlabs/splot/pull/17))
- add frame activation + HLS reference skeleton ([#16](https://github.com/splotlabs/splot/pull/16))
- parse content interpretation OBU and check cross-embedded-layer timing ([#13](https://github.com/splotlabs/splot/pull/13))
- complete sequence-header child parsers and HLS validator foundations ([#12](https://github.com/splotlabs/splot/pull/12))

### Fixed

- *(decode)* prove bru_inactive copy, state propagation and reference reuse ([#1950](https://github.com/splotlabs/splot/pull/1950))
- *(validate)* report a temporal unit with no coded extended layer unit ([#1820](https://github.com/splotlabs/splot/pull/1820))
- *(decode)* apply film grain in null decode output ([#1745](https://github.com/splotlabs/splot/pull/1745))
- *(decode)* fix MFH inter default size, LCR OBUs, and uncap default decode limits ([#1743](https://github.com/splotlabs/splot/pull/1743))
- *(decode)* fix global motion compound resolution, uncap default input bytes, and verify all 88 EwoutH AV2 streams in CI ([#1690](https://github.com/splotlabs/splot/pull/1690))
- *(decode)* align intra superblock scheduling ([#1438](https://github.com/splotlabs/splot/pull/1438))
- *(decode)* stream decoded raw and Y4M output ([#1189](https://github.com/splotlabs/splot/pull/1189))
- *(cli)* support decode output to the null device ([#1188](https://github.com/splotlabs/splot/pull/1188))
- *(decode)* close remaining decoder xfails ([#614](https://github.com/splotlabs/splot/pull/614))
- *(decode)* admit §7.13.2.1 partial-edge cardinal fallback from the origin-adjacent orthogonal sample ([#563](https://github.com/splotlabs/splot/pull/563))
- *(decode)* clamp §5.20.6.1 IntrABC record_block per-MI fill to the frame edge; advance ac0ej3 past intrabc_block_bounds ([#548](https://github.com/splotlabs/splot/pull/548))
- *(decode)* clamp §5.20.7.27 coeff context write to frame edge (AVM av2_set_entropy_contexts) ([#542](https://github.com/splotlabs/splot/pull/542))
- *(decode)* model §5.20.4.1 SDP chroma-reference MI-size geometry; clear MI(240,240) do_split desync ([#541](https://github.com/splotlabs/splot/pull/541))
- *(decode)* fail closed on §8.2.4 exit-budget desync in the live LR tx-record walk ([#539](https://github.com/splotlabs/splot/pull/539))
- *(decode)* select ac0ej3 IntrABC BV from the REAL §7.12.2 stack; admit reordered-bank block ([#518](https://github.com/splotlabs/splot/pull/518))
- *(decode)* decode ac0ej3 §5.20.7.23 non-skip IntrABC residual (inter tx-type); advance frontier ([#517](https://github.com/splotlabs/splot/pull/517))
- *(decode)* build §7.12.2 IntrABC ref-MV-stack; advance ac0ej3 frontier to non-skip residual ([#516](https://github.com/splotlabs/splot/pull/516))
- *(decode)* advance ac0ej3 walk past the first (skip) IntrABC block ([#515](https://github.com/splotlabs/splot/pull/515))
- *(decode)* anchor active LR gate to selection frontier ([#463](https://github.com/splotlabs/splot/pull/463))
- *(decode)* report ac0ej3 Wiener NS frontier
- *(decode)* advance ac0ej3 past sequence CFL gate
- *(decode)* advance ac0ej3 past 10-bit sequence gate ([#455](https://github.com/splotlabs/splot/pull/455))
- *(decode)* advance ac0ej3 leading payload gate ([#454](https://github.com/splotlabs/splot/pull/454))
- *(decode)* advance ac0ej3 runtime frame gate ([#453](https://github.com/splotlabs/splot/pull/453))
- *(decode)* advance ac0ej3 traversal gates
- *(decode)* correct inverted all_zero/txb_skip skip polarity ([#414](https://github.com/splotlabs/splot/pull/414))
- tolerate trailing partial IVF frame header ([#70](https://github.com/splotlabs/splot/pull/70))

### Other

- *(release)* maintain release PRs for shipped product changes ([#2207](https://github.com/splotlabs/splot/pull/2207))
- *(cli)* reuse parsed OBU payloads in inspection reports ([#2171](https://github.com/splotlabs/splot/pull/2171))
- *(validate)* reuse parsed frame headers for tile group checks ([#2174](https://github.com/splotlabs/splot/pull/2174))
- *(recon)* one SIMD backend value with AVX-512 kernels selected at decoder start ([#2102](https://github.com/splotlabs/splot/pull/2102))
- remove slop, duplication and unused code across the workspace ([#1933](https://github.com/splotlabs/splot/pull/1933))
- *(cli)* link the release binary without unwind tables on Linux ([#1927](https://github.com/splotlabs/splot/pull/1927))
- *(decode)* add a 10-bit inter film grain vector to the AVM oracle ([#1826](https://github.com/splotlabs/splot/pull/1826))
- drop unused tracing and zerocopy dependencies ([#1746](https://github.com/splotlabs/splot/pull/1746))
- *(decode)* faster 8-bit and 10-bit decode, one kernel per stage, no scalar paths ([#1709](https://github.com/splotlabs/splot/pull/1709))
- *(encode)* shrink the slowest encoder tests and keep line tables only in the codec crates ([#1569](https://github.com/splotlabs/splot/pull/1569))
- drop encoder tests from coverage and run the release decode test in parallel ([#1564](https://github.com/splotlabs/splot/pull/1564))
- *(decode)* cut decoder RSS below dav2d at 4 and 10 threads ([#1529](https://github.com/splotlabs/splot/pull/1529))
- *(decode)* bring steady-state allocation below dav2d at every thread count ([#1525](https://github.com/splotlabs/splot/pull/1525))
- simplify decoder paths, tooling, and repository documentation ([#1500](https://github.com/splotlabs/splot/pull/1500))
- *(decode)* hold the decoder's per-frame buffers in fixed slots ([#1499](https://github.com/splotlabs/splot/pull/1499))
- *(decode)* unify scheduler execution paths ([#1497](https://github.com/splotlabs/splot/pull/1497))
- remove obsolete runtime paths ([#1496](https://github.com/splotlabs/splot/pull/1496))
- remove obsolete fallback APIs ([#1492](https://github.com/splotlabs/splot/pull/1492))
- *(decode)* compact decoder data layouts ([#1466](https://github.com/splotlabs/splot/pull/1466))
- *(decode)* type the canonical storage plan; measure and close the safe-ownership architecture ([#1464](https://github.com/splotlabs/splot/pull/1464))
- *(conformance)* make decoder oracle pass-only ([#1456](https://github.com/splotlabs/splot/pull/1456))
- remove obsolete code paths ([#1313](https://github.com/splotlabs/splot/pull/1313))
- simplify AV2 semantics and remove redundant code ([#1291](https://github.com/splotlabs/splot/pull/1291))
- *(decode)* improve multithreaded scaling ([#1198](https://github.com/splotlabs/splot/pull/1198))
- *(decode)* floor the auto frame-delay depth at three frames ([#1148](https://github.com/splotlabs/splot/pull/1148))
- *(conformance)* gate the decoder oracle at serial and 8-thread pools ([#1128](https://github.com/splotlabs/splot/pull/1128))
- *(decode)* beat dav2d with portable SIMD
- *(core)* store inter reference map in a fixed-capacity buffer ([#1072](https://github.com/splotlabs/splot/pull/1072))
- *(decode)* reduce decoder pipeline complexity ([#858](https://github.com/splotlabs/splot/pull/858))
- *(cli)* share encode roundtrip decode setup ([#836](https://github.com/splotlabs/splot/pull/836))
- *(cli)* share encode rejection checks ([#833](https://github.com/splotlabs/splot/pull/833))
- *(cli)* remove stale oracle state ([#832](https://github.com/splotlabs/splot/pull/832))
- *(cli)* share inspect JSON test setup ([#831](https://github.com/splotlabs/splot/pull/831))
- *(cli)* avoid cloning inspected OBUs ([#830](https://github.com/splotlabs/splot/pull/830))
- *(cli)* simplify decode output metadata ([#829](https://github.com/splotlabs/splot/pull/829))
- slim down docs, audits, and CI guidance
- *(decode)* cut first-frame latency 3.2x via filter hot-path optimization ([#581](https://github.com/splotlabs/splot/pull/581))
- reduce implementation comment density
- *(cli)* fold inspect view re-parsers onto a generic reparse_view helper; ratchet dupehound 6764->6728 ([#540](https://github.com/splotlabs/splot/pull/540))
- *(cli)* share one inspect frame-header parse via FrameInspectCache ([#526](https://github.com/splotlabs/splot/pull/526))
- *(lint)* enforce clippy::pedantic minus a noise allow-list ([#509](https://github.com/splotlabs/splot/pull/509))
- *(decode)* pin §7.12.2 MV-stack ordering with a distinct-neighbour-MV fixture ([#442](https://github.com/splotlabs/splot/pull/442))
- *(cli)* snapshot validate/inspect --help and inspect text output ([#122](https://github.com/splotlabs/splot/pull/122))
- *(cli)* freeze splot inspect output with insta golden snapshots ([#97](https://github.com/splotlabs/splot/pull/97))
- *(license)* name Bartosz Tomczyk as the noncommercial licensor ([#56](https://github.com/splotlabs/splot/pull/56))
- add validator coverage roadmap ([#10](https://github.com/splotlabs/splot/pull/10))
- scaffold splot AV2 toolkit ([#1](https://github.com/splotlabs/splot/pull/1))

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
