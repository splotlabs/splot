<p align="center">
  <img src="./docs/assets/hero.svg" alt="splot — AV2. Encode it. Decode it. Trust it." width="100%">
</p>

<p align="center">
  <b>The complete AV2 toolkit.</b><br>
  An encoder, a decoder and a validator for the next-generation video codec.<br>
  One binary. Safe Rust. Built from the spec.
</p>

<p align="center">
  <a href="#watch-instantly">Watch</a> ·
  <a href="#encode-beautifully">Encode</a> ·
  <a href="#decode-every-frame">Decode</a> ·
  <a href="#validate-with-proof">Validate</a> ·
  <a href="#embed-in-a-few-lines">Embed</a> ·
  <a href="#install-from-source">Install</a> ·
  <a href="./docs/README.md">Developers</a>
</p>

<p align="center">
  <a href="https://github.com/splotlabs/splot/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/splotlabs/splot/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://av2.aomedia.org/v1.0.0/index.html"><img alt="AV2 spec v1.0.0" src="https://img.shields.io/badge/AV2%20spec-v1.0.0-blueviolet"></a>
  <a href="./LICENSE.md"><img alt="License: PolyForm Noncommercial 1.0.0" src="https://img.shields.io/badge/license-PolyForm%20Noncommercial-blue"></a>
</p>

---

## Three commands. Your first AV2 video.

```bash
splot encode clip.y4m -o clip.ivf      # make it
splot validate clip.ivf                # prove it
splot decode clip.ivf -o - | ffplay -  # watch it
```

That is the whole loop: from raw video to a conformant AV2 stream and back to
your screen.

## Watch. Instantly.

Decode to Y4M on standard output and pipe it into any player that reads Y4M.
No temporary files.

```bash
splot decode -o - movie.ivf | ffplay -i -
```

The decoder uses every core by default. 10-bit, 4:2:2 and 4:4:4 streams play
the same way. To send the video to a different tool, change the pipe:

```bash
splot decode -o - movie.ivf | ffmpeg -i - movie.mp4
splot decode -o - movie.ivf | mpv -
```

## Encode. Beautifully.

Give it a Y4M file, or `-` for standard input. Get an AV2 IVF file.

```bash
splot encode input.y4m -o output.ivf
```

The first six rows are modes. Choose one: two modes together are an error.

| You want                | Use                                |
| ----------------------- | ---------------------------------- |
| Constant quality        | `--crf 20` (the default; 1–63, higher is smaller) |
| … with a bitrate limit  | `--crf 20 --max-bitrate 4000` (kbit/s) |
| An average bitrate, VBR | `--bitrate 2000`, with `--two-pass` for a file |
| A steady bitrate, CBR   | `--bitrate 2000 --rc cbr` for live streams |
| A fixed quantizer       | `--qp 80` (every frame)            |
| An exact copy           | `--lossless`                       |
| More speed              | `--preset 10` (0 is best, 10 is fastest, 5 is the default) |
| Low latency             | `--low-delay` (one packet per frame) |
| Natural film look       | `--film-grain`                     |
| HDR and colour tags     | `--color-primaries 9 --transfer-characteristics 16 --matrix-coefficients 9` |
| HDR10 static metadata   | `--mastering-display "G(8500,39850)B(6550,2300)R(35400,14600)WP(15635,16450)L(10000000,1)" --content-light 1000,400` (chromaticity in 0.00002, luminance in 0.0001 cd/m²) |
| More cores in parallel  | `--tiles 2x2 --threads 8`; presets 8 to 10 choose the tiles themselves, `--tiles 1x1` codes one |
| Per-frame quality data  | `--stats` (CSV with bits, PSNR and XPSNR) |
| Full control            | `--preset-set FIELD=VALUE`; `splot encode presets 5` lists each field and its value |

`splot encode -h` shows the options for daily use, and `--help` shows them all.

8-bit and 10-bit input, 4:2:0, 4:2:2, 4:4:4 and monochrome all just work. The
encoder reads the format from the Y4M header. The header must specify a positive frame rate.

```bash
ffmpeg -v error -i camera.mov -f yuv4mpegpipe - | splot encode - --crf 28 -o camera.ivf
```

On a terminal, `encode` and `decode` show a live status line on standard error:
time, progress, speed, time left and bitrate, and for `encode` the mean quantizer
and XPSNR. `--progress off` hides it. `--progress on` shows it always, also in a
log file or when `decode` writes the video to standard output.

## Decode. Every frame.

```bash
splot decode movie.ivf -o movie.y4m                        # Y4M video
splot decode movie.ivf -o movie.yuv --output-format raw    # raw planes
splot decode movie.ivf --output-format hash                # frame hashes
splot decode movie.ivf --output-format null --threads 8    # speed test
splot decode movie.ivf --output-format null --verify       # check the MD5 hashes in the stream
splot decode movie.ivf -o first.y4m --limit 10             # first 10 frames
splot decode movie.ivf -o clean.y4m --skip-film-grain      # no film grain
```

The decoder reads IVF files and raw Annex B streams. A raw stream has no frame
rate, so give one for Y4M output: `--frame-rate 30:1`. `splot decode -h` shows the
options for daily use, and `--help` shows them all, also those for layers.

`--verify` stops with an error at the first frame that differs from the decoded frame
hash in its metadata, such as one from `splot encode --frame-hash frame`. If all match,
standard error gets the number of verified frames, and of unchecked ones with the reason.

### Compose a multistream atlas

```bash
splot compose atlas.obu -o canvas.yuv
splot compose atlas.obu --filter lanczos3 -o canvas.yuv
splot compose atlas.obu --filter spline36 -o canvas.yuv
```

For atlas modes 3 and 4, this command writes raw Y, U and V planes in display order.
Ten-bit samples use little-endian 16-bit words. Use `-o -` for standard output.
Splot uses limited-range BT.709 color and defaults to nearest-neighbor scaling.
Use `--filter <FILTER>` to select nearest-neighbor (`nearest`) or any `pic-scale` resampling algorithm (e.g. `bilinear`, `lanczos3` / `lanczos`, `spline36`, `mitchell-netravalli`, `catmull-rom`).
AV2 § 7.3.1 gives all extended layers in one temporal unit the same output time.
The command groups pictures by their input temporal unit and checks its active global atlas.
Use `--atlas-id ID` to select a layout when several global atlases apply.
At a random access point, use `--external-atlas FILE` to supply a missing atlas OBU with its Annex B length prefix. Repeat the option for each atlas.

`--max-bytes` sets three separate limits, each 256 MiB by default.
They apply to one decoded frame, the sample storage of all pending pictures, and the compositor's workspace (canvas, temporary planes, resampling scratch, and cached filter plans).
The command accepts pictures within a window of 32 input temporal units. It reports late, missing, or duplicate contributions.

## Validate. With proof.

Find out if a stream is correct, and if not, exactly where and why.

```bash
splot validate movie.ivf                 # human-readable report
splot validate movie.ivf --json          # for scripts and CI
splot validate movie.ivf --strict        # warnings fail too
splot inspect movie.ivf --headers        # every OBU and header
splot explain obu-header/global-xlayer-required
```

Each finding has a stable rule id, a severity, the AV2 spec section and a byte
offset. Exit codes are stable too: `0` is clean, `1` means findings or an unsupported
feature, and `2` means a usage or I/O error. `validate` does not decode samples, so
use `splot decode --verify` to check decoded frame hashes.

## Embed. In a few lines.

**Rust.** Encode frames and decode them back in a few lines:

```rust
use splot_decode::{DataProps, Decoder, DecoderSettings, PlaneId, SendStatus};
use splot_encode::{Config, Encoder, SourceFrame};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Encode one second of 640×360 video.
    let mut encoder = Encoder::new(Config::new(640, 360))?;
    let (y, uv) = (vec![128u8; 640 * 360], vec![128u8; 320 * 180]);
    for pts in 0..30 {
        let frame = SourceFrame::from_u8(encoder.config(), pts, [(&y, 640), (&uv, 320), (&uv, 320)])?;
        encoder.send_frame(frame)?;
    }
    encoder.flush()?;

    // Decode every packet straight back into pictures.
    let mut decoder = Decoder::new(DecoderSettings::default())?;
    while let Some(packet) = encoder.receive_packet()? {
        while decoder.send_data(&packet.data, DataProps::default())? == SendStatus::Full {
            show(&mut decoder)?;
        }
        show(&mut decoder)?;
    }
    decoder.drain();
    Ok(show(&mut decoder)?)
}

fn show(decoder: &mut Decoder) -> splot_decode::Result<()> {
    while let Some(picture) = decoder.get_picture()? {
        let luma = picture.plane(PlaneId::Y);
        println!("{}x{} luma: {}", picture.width(), picture.height(), luma.is_some());
    }
    Ok(())
}
```

`Picture::provenance()` identifies the OBU that coded the samples, the OBU
that caused display, and the sequence header in effect when the frame was
coded. Each location contains the `DataProps::user_data` token and the byte
offset of the OBU header within its submitted temporal unit.

`Picture::decoded_frame()` borrows the samples and geometry. To match the CLI hash, enable
`skip_film_grain` and feed the chunks from `PictureFrame::for_each_visible_byte_chunk`, run on
`Picture::simd_backend()`, to SHA-256 in order. For batches, `DecodeContext::decode_frame_report_bytes`
and `decode_frame_report_reader` skip film grain and store each callback result in `frame.value`.

**Parser only.** [`splot-parser`](./crates/splot-parser/src/lib.rs) finds temporal units and
reads headers, stream information and random access points, without the decoder or the
validator. Its [examples](./crates/splot-parser/examples) are complete programs.

**C.** The decoder exposes a C API with zero-copy visible plane views
(`splot_open`, `splot_send_data`, `splot_get_picture`,
`splot_wait_picture`, `splot_flush`, `splot_drain`, `splot_close`, plus
`splot_picture_ref`, `splot_picture_plane_storage`, `splot_strerror`, and
`splot_decoder_error`). Before Splot 1.0, C declarations and struct layouts
may change in a minor release.
The generated header is [`crates/splot-capi/include/splot.h`](./crates/splot-capi/include/splot.h)
and documents streaming progress, blocking, ownership, and recovery rules;
[`examples/decode.c`](./crates/splot-capi/examples/decode.c) is a complete IVF
decoder using it. `SplotPicture.provenance` gives the same input locations
inline as the Rust picture API.

```bash
cargo build --release -p splot-capi
cc crates/splot-capi/examples/decode.c -I crates/splot-capi/include \
   -L target/release -lsplot_capi -o decode
```

## Install. From source.

You need [rustup](https://rustup.rs). The repository pins its Rust toolchain,
and rustup installs it for you.

```bash
git clone https://github.com/splotlabs/splot && cd splot
cargo install --path crates/splot-cli --locked
splot --help
```

> **CPU requirements.** Release builds from this checkout target x86-64-v3 by
> default, and use AVX-512 kernels where the CPU has them. AArch64 uses NEON.
> Generic x86-64 is supported too: build with `RUSTFLAGS="-C target-cpu=x86-64"`
> for older CPUs, and the decoder selects SSE2, AVX2 or AVX-512 kernels at
> startup.

Download the CLI and C SDK from the [latest stable release](https://github.com/splotlabs/splot/releases/latest).
The release page lists the archives available for each version. Windows (MSVC) and Linux (GNU) builds require
an x86-64-v3 CPU. The macOS build runs on Apple silicon. Each archive includes
the C header, shared and static libraries, runtime requirements, and link examples.
Use the matching `.sha256` file to verify the download.

## Where it stands.

splot is pre-alpha and moves fast. The encoder, decoder and validator work end
to end today, and their output is checked against the AV2 reference decoder
(AVM). Expect sharp edges, and please report them.

## For developers.

Architecture, crate layout, testing, conformance and contribution rules are in
the **[developer guide](./docs/README.md)**.

## License.

[PolyForm Noncommercial 1.0.0](./LICENSE.md). Uses outside that license, which
includes typical commercial deployments, need a separate written license from
Bartosz Tomczyk (bartekplus@gmail.com). SplotLabs and splot are project names
he uses, not a separate company. Third-party material is listed in
[THIRD-PARTY-NOTICES](./docs/references/THIRD-PARTY-NOTICES.md) and keeps its
own terms.

## Contributing.

Read the [contribution policy](https://github.com/splotlabs/.github/blob/main/CONTRIBUTING.md)
first. Other people's contributions are licensed by their authors under the
unmodified MIT No Attribution License (MIT-0), through the
[SplotLabs Contribution Terms](https://github.com/splotlabs/.github/blob/main/CLA.md).
You keep your copyright. MIT-0 lets everyone who receives your contribution
reuse it, including commercially. It covers only your own original material.
The rest of splot, including the file you edit, keeps its license.

A contribution is merged only after each rights holder's acceptance of the
approved terms is recorded. This link, a ticked box in a pull request and a
green CI run are not that acceptance.
