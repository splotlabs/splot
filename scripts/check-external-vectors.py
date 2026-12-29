# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Check complete external streams against recorded oracle hashes (CONF-PUBLIC-VECTORS)."""

import argparse
import asyncio
import concurrent.futures
import contextlib
import hashlib
import http.client
import json
import pathlib
import re
import subprocess
import tempfile
import time
import tomllib
import urllib.error
import urllib.request

TWELVE_BIT_NAME_RE = re.compile(r"(?:^|[._-])12bit(?:[._-]|$)")
DOWNLOAD_ATTEMPTS = 3
DOWNLOAD_IDLE_SECONDS = 30
DOWNLOAD_RETRY_DELAY_SECONDS = 2
DOWNLOAD_TIMEOUT_SECONDS = 300
DECODE_TIMEOUT_SECONDS = 600
PARALLEL_STREAM_CHECKS = 3


def verify_input(source, expected):
    with source.open("rb") as file:
        actual = hashlib.file_digest(file, "sha256").hexdigest()
    if actual != expected:
        raise SystemExit(f"{source.name}: input SHA-256 differs: {actual}.")


def download(url, partial, deadline, size=None):
    headers = {"Range": f"bytes=0-{size - 1}"} if size else {}
    request = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(request, timeout=DOWNLOAD_IDLE_SECONDS) as response, partial.open("wb") as file:
        if size and response.status != http.HTTPStatus.PARTIAL_CONTENT:
            raise ValueError("the server ignored the byte range")
        while chunk := response.read1(1024 * 1024):
            if time.monotonic() >= deadline:
                raise TimeoutError("transfer deadline exceeded")
            file.write(chunk)
        length = response.getheader("Content-Length")
        if length is not None and file.tell() != int(length):
            raise OSError(f"expected {length} bytes, received {file.tell()}")


def retryable_http_status(error):
    return isinstance(error, urllib.error.HTTPError) and (error.code == 429 or 500 <= error.code <= 599)


def prepare_sample(root, manifest, stream):
    path = root / stream["path"]
    expected = stream["input_sha256"]
    if path.exists():
        verify_input(path, expected)
        return
    if "folder" in stream:
        source = stream["folder"]
    else:
        source = f"releases/download/{stream['release']}" if "release" in stream else f"raw/{manifest['revision']}/samples"
    url = f"{manifest['source']}/{source}/{stream['path']}"
    print(f"{path.name}: starting download.", flush=True)
    deadline = time.monotonic() + DOWNLOAD_TIMEOUT_SECONDS
    for attempt in range(1, DOWNLOAD_ATTEMPTS + 1):
        try:
            with tempfile.TemporaryDirectory(dir=path.parent) as temp:
                partial = pathlib.Path(temp) / (path.name + ".part")
                download(url, partial, deadline, stream.get("bytes"))
                verify_input(partial, expected)
                partial.replace(path)
        except (OSError, http.client.HTTPException, ValueError) as error:
            reason = error.reason if isinstance(error, urllib.error.URLError) else error
            retry_http = retryable_http_status(error)
            if isinstance(reason, TimeoutError):
                message = f"{path.name}: download timed out on attempt {attempt} ({reason})."
            elif retry_http:
                message = f"{path.name}: download failed on attempt {attempt} ({error})."
            else:
                raise SystemExit(f"{path.name}: download failed ({error}).") from error
            remaining = deadline - time.monotonic()
            if attempt == DOWNLOAD_ATTEMPTS or remaining <= 0:
                raise SystemExit(message) from error
            print(f"{message} Retrying.", flush=True)
            if retry_http:
                time.sleep(min(DOWNLOAD_RETRY_DELAY_SECONDS * attempt, remaining))
        else:
            print(f"{path.name}: download verified.", flush=True)
            return


def prepare_samples(root, manifest):
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=8)
    try:
        jobs = [pool.submit(prepare_sample, root, manifest, stream) for stream in manifest["stream"]]
        for job in concurrent.futures.as_completed(jobs):
            job.result()
    finally:
        pool.shutdown(cancel_futures=True)


def rejection_diagnostic(splot, source, width, output):
    result = subprocess.run(
        [str(splot), "decode", "--json", f"--threads={width}",
         "--output-format=raw", f"--output={output}", source],
        capture_output=True,
        text=True,
        timeout=DECODE_TIMEOUT_SECONDS,
    )
    if result.returncode == 0:
        raise SystemExit(
            f"{source.name}, {width} threads: expected decode to reject the stream."
        )
    try:
        diagnostic = json.loads(result.stdout)
    except json.JSONDecodeError as exc:
        raise SystemExit(
            f"{source.name}, {width} threads: failed to parse rejection JSON (exit {result.returncode}): "
            f"{exc}; stdout={result.stdout!r}, stderr={result.stderr!r}"
        ) from exc
    if output.exists() or not isinstance(diagnostic, dict):
        raise SystemExit(f"{source.name}, {width} threads: expected a diagnostic and no output file.")
    return diagnostic


def verify_non_normative_12bit_rejection(splot, source, width, output):
    diagnostic = rejection_diagnostic(splot, source, width, output)
    if (
        diagnostic.get("rule_id") != "decode/malformed-source"
        or diagnostic.get("source_issue_kind") != "sequence_header_parse_error"
        or "bit_depth_idc must be less than or equal to 1" not in diagnostic.get("parser_message", "")
    ):
        raise SystemExit(
            f"{source.name}, {width} threads: expected bit_depth_idc rejection, got {diagnostic!r}."
        )
    print(f"{source.name}, {width} threads: rejected (non-normative 12-bit)", flush=True)


def verify_timing_info2(splot, source, threads, output):
    data = source.read_bytes()
    if hashlib.sha256(data).hexdigest() != "712aff94509ad7c79a8afa7424b6da523418d5ebd4edd0b11b7bbc5696f4d9f1":
        return source
    for width in threads:
        output.unlink(missing_ok=True)
        diagnostic = rejection_diagnostic(splot, source, width, output)
        if (diagnostic.get("rule_id"), diagnostic.get("parser_rule_id"), diagnostic.get("byte_offset")) != (
            "decode/malformed-source", "unexpected_leading_obu_after_key", 883
        ):
            raise SystemExit(f"{source.name}: unexpected metadata order diagnostic {diagnostic!r}.")

    # Set metadata_is_suffix on the five temporal point OBUs (AV2 § 7.3.3).
    corrected = bytearray(data)
    for offset in (884, 1094, 1152, 1165, 1179):
        corrected[offset] |= 0x80
    corrected_path = output.with_name("timing-info2-suffix.obu")
    corrected_path.write_bytes(corrected)
    return corrected_path


def decode_command(splot, source, width, output):
    return [str(splot), "decode", f"--threads={width}", "--output-format=raw", f"--output={output}", source]


def verify_digest(source, width, stream, actual, raw_bytes):
    if actual != stream["digest"]:
        raise SystemExit(f"{source.name}, {width} threads: expected {stream['digest']}, got {actual}.")
    if "raw_bytes" in stream and raw_bytes != stream["raw_bytes"]:
        raise SystemExit(f"{source.name}: decoded output size differs.")
    print(f"{source.name}, {width} threads: {actual}", flush=True)


async def verify_streamed_output(splot, source, width, stream):
    command = decode_command(splot, source, width, "-")
    chunk_size = 1024 * 1024
    process = await asyncio.create_subprocess_exec(*command, stdout=asyncio.subprocess.PIPE, limit=chunk_size)
    digest = hashlib.sha256()
    raw_bytes = 0
    try:
        async with asyncio.timeout(DECODE_TIMEOUT_SECONDS):
            while chunk := await process.stdout.read(chunk_size):
                digest.update(chunk)
                raw_bytes += len(chunk)
            status = await process.wait()
    except TimeoutError as error:
        raise subprocess.TimeoutExpired(command, DECODE_TIMEOUT_SECONDS) from error
    finally:
        if process.returncode is None:
            with contextlib.suppress(ProcessLookupError):
                process.kill()
            await process.communicate()
    if status != 0:
        raise subprocess.CalledProcessError(status, command)
    verify_digest(source, width, stream, digest.hexdigest(), raw_bytes)


async def verify_parallel_samples(splot, root, streams, threads):
    pending = iter(sorted(streams, key=lambda stream: stream["raw_bytes"], reverse=True))

    async def verify_streams():
        for stream in pending:
            source = root / stream["path"]
            for width in threads:
                await verify_streamed_output(splot, source, width, stream)

    async with asyncio.TaskGroup() as group:
        for _ in range(PARALLEL_STREAM_CHECKS):
            group.create_task(verify_streams())


def check(corpus, root, splot, thread_override=None, fetch=None, parallel=False, shard=None):
    if corpus == "dav2d":
        entries = [
            (name, f"{suite.parent.name}/{path}", digest)
            for suite in sorted(root.glob("avm*/meson.build"))
            for name, path, digest in re.findall(
                r"\['([^']+)',\s*files\('([^']+)'\),\s*'([0-9a-f]{32})'(?:,\s*\[[^\]]*\])?,?\s*\]",
                suite.read_text(),
            )
        ]
        streams = [
            dict(
                path=path,
                digest=digest,
                expect_12bit_rejection=bool(TWELVE_BIT_NAME_RE.search(pathlib.Path(path).name)),
            )
            for _, path, digest in entries
        ]
        listed = {path for _, path, _ in entries}
        names = [name for name, _, _ in entries]
        if len(names) != len(set(names)):
            raise SystemExit("The upstream AVM manifest contains duplicate test names.")
        algorithm, threads, extension = "md5", [1], "*.obu"
    else:
        manifest_path = pathlib.Path(__file__).resolve().parents[1] / f"tests/conformance/{corpus}.toml"
        with manifest_path.open("rb") as file:
            manifest = tomllib.load(file)
        if manifest["schema_version"] != 1:
            raise SystemExit("The sample manifest schema is unsupported.")
        if corpus == "ewouth-av2" and manifest["threads"] != [1, 7]:
            raise SystemExit("The sample manifest must specify thread counts 1 and 7.")
        if (root / ".git").exists():
            revision = subprocess.check_output(["git", "-C", root, "rev-parse", "HEAD"], text=True).strip()
            if revision != manifest["revision"]:
                raise SystemExit(f"The sample revision differs: expected {manifest['revision']}, got {revision}.")
        if not fetch and (root / "samples").is_dir():
            root = root / "samples"
        if fetch:
            by_path = {s["path"]: s for s in manifest["stream"]}
            if unknown := sorted(set(fetch) - by_path.keys()):
                raise SystemExit(f"No stream in the manifest for {unknown}.")
            manifest["stream"] = [by_path[path] for path in fetch]
        listed = {stream["path"] for stream in manifest["stream"]}
        if shard:
            by_size = sorted(manifest["stream"], key=lambda stream: stream["raw_bytes"], reverse=True)
            manifest["stream"] = by_size[shard[0] - 1::shard[1]]
        prepare_samples(root, manifest)
        if fetch or corpus == "aom-ctc":
            print(f"Verified {len(manifest['stream'])} fetched files.")
            return
        streams = [dict(path=stream["path"], digest=stream["avm_raw_sha256"],
                        raw_bytes=stream["raw_bytes"])
                   for stream in manifest["stream"]]
        algorithm, threads, extension = "sha256", manifest["threads"], "*.ivf"
    if thread_override is not None:
        if thread_override not in threads:
            raise SystemExit(f"Unsupported thread override {thread_override}; expected one of {threads}.")
        threads = [thread_override]

    paths = [stream["path"] for stream in streams]
    if not paths or len(paths) != len(set(paths)):
        raise SystemExit("The corpus manifest is empty or contains duplicate paths.")
    present = {path.relative_to(root).as_posix() for path in root.rglob(extension)}
    missing, unlisted = sorted(set(paths) - present), sorted(present - listed)
    if missing or unlisted:
        raise SystemExit(f"The corpus files differ from the manifest: missing={missing}, unlisted={unlisted}.")

    ordered_streams = sorted(streams, key=lambda stream: stream["path"])
    if parallel and corpus == "ewouth-av2":
        asyncio.run(verify_parallel_samples(splot, root, ordered_streams, threads))
        print(f"Verified all {len(ordered_streams)} {corpus} streams.")
        return

    verified = 0
    rejected = 0
    corrected = 0
    with tempfile.TemporaryDirectory() as temp:
        output = pathlib.Path(temp) / "decoded.raw"
        for stream in ordered_streams:
            source = root / stream["path"]
            if stream.get("expect_12bit_rejection"):
                for width in threads:
                    output.unlink(missing_ok=True)
                    verify_non_normative_12bit_rejection(splot, source, width, output)
                rejected += 1
                continue
            if corpus == "dav2d" and source.name == "avm.bus.64x64.l5.timing-info2.obu":
                checked_source = verify_timing_info2(splot, source, threads, output)
                if checked_source != source:
                    corrected += 1
                    source = checked_source
            for width in threads:
                output.unlink(missing_ok=True)
                subprocess.run(decode_command(splot, source, width, output), check=True, timeout=DECODE_TIMEOUT_SECONDS)
                with output.open("rb") as file:
                    actual = hashlib.file_digest(
                        file, lambda: hashlib.new(algorithm, usedforsecurity=False)
                    ).hexdigest()
                verify_digest(source, width, stream, actual, output.stat().st_size)
            verified += 1
    if rejected or corrected:
        print(f"{corpus} hash matches: {verified - corrected} original, {corrected} corrected. "
              f"Expected rejections: {rejected} non-normative 12-bit, {corrected} misplaced metadata.")
    else:
        print(f"Verified all {verified} {corpus} streams.")


def parse_shard(value):
    index, count = (int(part) for part in value.split("/"))
    if not 1 <= index <= count:
        raise ValueError(value)
    return index, count


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("corpus", choices=["dav2d", "ewouth-av2", "aom-ctc"])
    parser.add_argument("root", type=pathlib.Path)
    parser.add_argument("--splot", type=pathlib.Path, default=pathlib.Path("target/release/splot"))
    parser.add_argument("--threads", type=int, default=None)
    parser.add_argument("--parallel", action="store_true",
                        help="verify multiple EwoutH streams concurrently")
    parser.add_argument("--shard", type=parse_shard, metavar="I/N",
                        help="check part I of N equal parts of the EwoutH streams")
    parser.add_argument("--fetch", action="append", metavar="PATH",
                        help="download this stream to ROOT and verify it; no decode")
    args = parser.parse_args()
    if args.shard and (args.corpus != "ewouth-av2" or args.fetch):
        parser.error("--shard needs the ewouth-av2 corpus and excludes --fetch")
    check(args.corpus, args.root, args.splot.resolve(), args.threads, args.fetch, args.parallel, args.shard)
