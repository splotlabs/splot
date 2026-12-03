#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Build and check the Splot Linux CLI and C SDK archive."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib

TARGET = "x86_64-unknown-linux-gnu"
CPU = "x86-64-v3"
HEADER = "crates/splot-capi/include/splot.h"
EXAMPLE = "crates/splot-capi/examples/decode.c"
VECTOR = "tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal"
NOTICE = "docs/references/THIRD-PARTY-NOTICES.md"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def output(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).strip()


def sha256(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def extract_source(root, source, commit):
    sha = output("git", "rev-parse", "HEAD", cwd=root)
    require(sha == commit, "Check out the specified full source SHA.")
    status = output("git", "status", "--porcelain=v1", "--untracked-files=all", cwd=root)
    require(not status, "Use a clean source checkout.")
    with subprocess.Popen(["git", "archive", commit], cwd=root, stdout=subprocess.PIPE) as git:
        with git.stdout, tarfile.open(fileobj=git.stdout, mode="r|") as archive:
            archive.extractall(source, filter="data")
        require(git.wait() == 0, "Read the exact source tree from Git.")


def dependency_notices(source, cargo, toolchain, env):
    graph = json.loads(output(*cargo, "metadata", "--format-version", "1", "--locked",
                              "--filter-platform", TARGET, cwd=source, env=env))
    packages = {package["id"]: package for package in graph["packages"]}
    nodes = {node["id"]: node for node in graph["resolve"]["nodes"]}
    pending = [package["id"] for package in packages.values()
               if package["name"] in {"splot-cli", "splot-capi"} and package["source"] is None]
    seen = set()
    notices = {}
    pattern = re.compile(r"^(licen[cs]e|unlicense|copyright|notice|copying)([._-]|$)", re.IGNORECASE)
    while pending:
        package_id = pending.pop()
        if package_id in seen:
            continue
        seen.add(package_id)
        pending.extend(dep["pkg"] for dep in nodes[package_id]["deps"]
                       if any(edge["kind"] != "dev" for edge in dep["dep_kinds"]))
        package = packages[package_id]
        if package["source"] is None:
            continue
        crate = f"{package['name']}-{package['version']}"
        root = Path(package["manifest_path"]).parent.resolve()
        files = {path for path in root.iterdir() if path.is_file() and pattern.match(path.name)}
        if package["license_file"]:
            files.add(root / package["license_file"])
        require(files, f"Find the upstream license files for {crate}.")
        for path in files:
            require(path.resolve().is_relative_to(root), f"Use a license file inside {crate}.")
            name = f"licenses/cargo/{crate}/{path.relative_to(root)}"
            require(name not in notices, f"Use a unique archive path for {crate} licenses.")
            notices[name] = path

    sysroot = Path(output("rustup", "run", toolchain, "rustc", "--print=sysroot", cwd=source, env=env))
    rust_docs = sysroot / "share/doc/rust"
    license_texts = sorted((rust_docs / "licenses").glob("*.txt"))
    require(license_texts, "Find the pinned Rust toolchain license texts.")
    for path in [rust_docs / "COPYRIGHT-library.html", *license_texts]:
        notices[f"licenses/rust/{path.relative_to(rust_docs)}"] = path
    return notices


def build(source, version):
    manifest = tomllib.loads((source / "Cargo.toml").read_text())
    require(manifest["workspace"]["package"]["version"] == version,
            "Use the version in the workspace manifest.")
    lock = source / "Cargo.lock"
    packages = tomllib.loads(lock.read_text())["package"]
    for name in ("splot-cli", "splot-capi"):
        require(any(p["name"] == name and p["version"] == version and "source" not in p
                    for p in packages), f"Use the candidate version of {name} in Cargo.lock.")

    require(platform.system() == "Linux" and platform.machine() == "x86_64",
            "Build the bundle on native x86_64 Linux.")
    os_release = platform.freedesktop_os_release()
    require(os_release["ID"] == "ubuntu" and os_release["VERSION_ID"] == "24.04",
            "Build the bundle on Ubuntu 24.04.")
    loader = "/lib64/ld-linux-x86-64.so.2"
    require(f"{CPU} (supported, searched)" in output(loader, "--help"),
            f"Use a host that supports {CPU}.")

    toolchain = tomllib.loads((source / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
    env = {key: value for key, value in os.environ.items()
           if key in {"HOME", "PATH", "CARGO_HOME", "RUSTUP_HOME", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"}}
    env["LC_ALL"] = "C"
    env["CARGO_INCREMENTAL"] = "0"
    config = tomllib.loads((source / ".cargo/config.toml").read_text())["target"]
    rustflags = (config['cfg(target_arch = "x86_64")']["rustflags"]
                 + config['cfg(all(target_os = "linux", target_env = "gnu"))']["rustflags"])
    require(rustflags == ["-C", f"target-cpu={CPU}", "-C", "link-arg=-Wl,-z,pack-relative-relocs"],
            "Review the bundle flags and CPU requirements for the new build policy.")
    homes = {"cargo": "CARGO_HOME", "rustup": "RUSTUP_HOME"}
    path_remaps = {"source": "/splot", "cargo": "/cargo", "rustup": "/rustup"}
    build_paths = {name: Path(env.get(key, Path.home() / f".{name}")).resolve()
                   for name, key in homes.items()}
    build_paths["source"] = source
    remap_flags = [f"--remap-path-prefix={path}={path_remaps[name]}"
                   for name, path in build_paths.items()]
    rustflags.append("--print=native-static-libs")
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join([*rustflags, *remap_flags])
    rustc = output("rustup", "run", toolchain, "rustc", "-vV", cwd=source, env=env)
    require(f"host: {TARGET}" in rustc.splitlines(), "Use the native GNU Rust toolchain.")
    cargo = ["rustup", "run", toolchain, "cargo"]
    notices = dependency_notices(source, cargo, toolchain, env)
    flags = ["--release", "--locked", "--target", TARGET, "--target-dir", str(source / "target")]
    native_libs = []
    command = [*cargo, "build", *flags, "-p", "splot-cli", "-p", "splot-capi"]
    with subprocess.Popen(command, cwd=source, env=env, text=True, stderr=subprocess.PIPE) as build:
        prefix = "note: native-static-libs: "
        for line in build.stderr:
            print(line, end="", file=sys.stderr, flush=True)
            if line.startswith(prefix):
                native_libs.append(line.removeprefix(prefix))
        require(build.wait() == 0, "Build the CLI and C SDK with Cargo.")
    require(len(native_libs) == 1, "Read the native static link flags from rustc.")
    return {
        "version": version,
        "target": TARGET,
        "cpu_baseline": CPU,
        "rust_toolchain": toolchain,
        "rustc": rustc,
        "cargo": output(*cargo, "--version", cwd=source, env=env),
        "cargo_lock_sha256": sha256(lock),
        "profile": "release",
        "features": "Cargo defaults for splot-cli and splot-capi",
        "rustflags": rustflags,
        "rust_path_remaps": path_remaps,
        "c_compiler": output("cc", "--version", env=env).splitlines()[0],
        "static_link_flags": shlex.split(native_libs[0]),
        "tested_os": os_release["PRETTY_NAME"],
        "tested_libc": output("getconf", "GNU_LIBC_VERSION", env=env),
    }, env, notices


def elf_requirements(path, env):
    dynamic = output("readelf", "-W", "-d", path, env=env)
    require("(RPATH)" not in dynamic and "(RUNPATH)" not in dynamic,
            f"Remove the embedded library search path from {path.name}.")
    versions = output("readelf", "-W", "--version-info", path, env=env)
    needs = versions.partition("Version needs section")[2]
    return {
        "libraries": re.findall(r"\(NEEDED\).*\[(.*?)\]", dynamic),
        "symbol_versions": sorted(set(re.findall(r"Name: (\S+)", needs))),
    }


def write_readme(package, metadata):
    static_flags = shlex.join(metadata["static_link_flags"])
    (package / "README.md").write_text(f"""# Splot {metadata['version']} for Linux x86_64

Use a CPU and operating system that support x86-64-v3.
The CLI and both C link modes passed smoke tests on {metadata['tested_os']} ({metadata['tested_libc']}).
See `BUILD-METADATA.json` for the CLI loader, required ELF libraries, and symbol versions.
The ELF requirements give lower bounds. Other distributions need separate qualification.

From the extracted directory, check the files and run the CLI.

```sh
sha256sum --check SHA256SUMS
./bin/splot --version
./bin/splot --help
```

Include `splot.h` in your C program. Link the shared library with these options.

```sh
cc -I include consumer.c -Llib -lsplot -o consumer
LD_LIBRARY_PATH="$PWD/lib" ./consumer
```

For static linking of Splot, select the archive and its native dependencies.

```sh
cc -I include consumer.c lib/libsplot.a {static_flags} -o consumer
```

See `LICENSE.md` and `docs/references/THIRD-PARTY-NOTICES.md` for Splot terms and notices.
See `licenses/cargo/` for the Cargo dependency notices.
See `licenses/rust/COPYRIGHT-library.html` for the Rust standard-library notices.
The Rust inventory identifies the applicable terms in `licenses/rust/licenses/`.
""")


def checksum_lines(directory, files):
    return "".join(f"{sha256(directory / file)}  {file}\n" for file in sorted(files))


def write_archive(package, archive_path, files):
    with archive_path.open("wb") as raw:
        with gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w|", format=tarfile.USTAR_FORMAT) as archive:
                for name, mode in sorted(files.items()):
                    path = package / name
                    entry = tarfile.TarInfo(f"{package.name}/{name}")
                    entry.mode = mode
                    entry.size = path.stat().st_size
                    with path.open("rb") as file:
                        archive.addfile(entry, file)


def check_archive(archive_path, scratch, name, files, metadata):
    expected = {f"{name}/{file}": mode for file, mode in files.items()}
    with tarfile.open(archive_path) as archive:
        members = archive.getmembers()
        require(len(members) == len(expected)
                and all(member.isfile() for member in members)
                and {member.name: member.mode for member in members} == expected,
                "Check the archive file names, types, and permissions.")
        archive.extractall(scratch, filter="data")
    bundle = scratch / name
    require(json.loads((bundle / "BUILD-METADATA.json").read_text()) == metadata,
            "Check the archive build metadata.")
    checked = set(files) - {"SHA256SUMS"}
    require((bundle / "SHA256SUMS").read_text() == checksum_lines(bundle, checked),
            "Check the archive payload checksums.")
    return bundle


def smoke(bundle, source, metadata, env):
    scratch = bundle.parent
    cli = bundle / "bin/splot"
    version = metadata["version"]
    require(output(cli, "--version", cwd=scratch, env=env) == f"splot {version}",
            "Check the shipped CLI version.")
    vector = source / VECTOR
    input_path = vector.with_suffix(".ivf")
    expected = vector.with_suffix(".raw").read_bytes()
    decoded = scratch / "cli.raw"
    subprocess.run([cli, "decode", "--threads=1", "--output-format=raw",
                    f"--output={decoded}", input_path], cwd=scratch, env=env, check=True)
    require(decoded.read_bytes() == expected, "Check the CLI output against the committed AVM output.")
    print(f"CLI {version} decoded the committed vector.", flush=True)

    example = scratch / "decode.c"
    shutil.copyfile(source / EXAMPLE, example)
    variants = {
        "shared": ["-L", str(bundle / "lib"), "-lsplot", "-Wl,-rpath,$ORIGIN/" + bundle.name + "/lib"],
        "static": [bundle / "lib/libsplot.a", *metadata["static_link_flags"]],
    }
    for variant, link_flags in variants.items():
        consumer = scratch / f"decode-{variant}"
        decoded = scratch / f"{variant}.raw"
        subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-I", bundle / "include",
                        example, *link_flags, "-o", consumer], cwd=scratch, env=env, check=True)
        if variant == "shared":
            interpreter = metadata["elf"]["bin/splot"]["interpreter"]
            loaded = output(interpreter, "--list", consumer, cwd=scratch, env=env)
            require(f"libsplot.so => {bundle / 'lib/libsplot.so'} (" in loaded,
                    "Load the shared library from the extracted archive.")
        result = subprocess.run([consumer, input_path, decoded], cwd=scratch, env=env, text=True,
                                stderr=subprocess.PIPE, check=True)
        require(result.stderr.startswith(f"splot {version}: "), f"Check the {variant} C library version.")
        require(decoded.read_bytes() == expected, f"Check the {variant} C output against the AVM output.")
        print(f"The {variant} C consumer decoded the committed vector with Splot {version}.", flush=True)


def package_bundle(root, version, commit, dest):
    require(re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)(?:-[0-9A-Za-z.-]+)?", version),
            "Specify a product version without the v prefix.")
    require(re.fullmatch(r"[0-9a-f]{40}", commit), "Specify the full, lowercase Git source SHA.")
    require(not dest.exists() or dest.is_dir() and not any(dest.iterdir()),
            "Specify an absent or empty output directory.")
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="splot-bundle-", dir=dest.parent) as temporary:
        scratch = Path(temporary)
        source = scratch / "source"
        extract_source(root, source, commit)
        metadata, env, notices = build(source, version)
        metadata["source_sha"] = commit
        artifacts = source / "target" / TARGET / "release"
        package = scratch / f"splot-{version}-{TARGET}"
        payload = {
            "bin/splot": artifacts / "splot",
            "lib/libsplot.so": artifacts / "libsplot_capi.so",
            "lib/libsplot.a": artifacts / "libsplot_capi.a",
            "include/splot.h": source / HEADER,
            "LICENSE.md": source / "LICENSE.md",
            NOTICE: source / NOTICE,
            **notices,
        }
        for name, src in payload.items():
            require(src.is_file() and src.stat().st_size > 0, f"Build or restore {src.name} before packaging.")
            path = package / name
            path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(src, path)
        metadata["elf"] = {name: elf_requirements(package / name, env)
                           for name in ("bin/splot", "lib/libsplot.so")}
        segments = output("readelf", "-W", "-l", package / "bin/splot", env=env)
        interpreter = re.search(r"Requesting program interpreter: ([^\]]+)", segments)
        require(interpreter is not None, "Check the CLI program interpreter.")
        metadata["elf"]["bin/splot"]["interpreter"] = interpreter[1]
        write_readme(package, metadata)
        (package / "BUILD-METADATA.json").write_text(json.dumps(metadata, indent=2, sort_keys=True) + "\n")
        files = dict.fromkeys([*payload, "BUILD-METADATA.json", "README.md"], 0o644)
        files["bin/splot"] = 0o755
        (package / "SHA256SUMS").write_text(checksum_lines(package, files))
        files["SHA256SUMS"] = 0o644
        assets = scratch / "assets"
        assets.mkdir()
        archive_path = assets / f"{package.name}.tar.gz"
        write_archive(package, archive_path, files)
        bundle = check_archive(archive_path, scratch / "unpacked", package.name, files, metadata)
        print(f"Smoke host: {metadata['tested_os']} ({metadata['tested_libc']}).", flush=True)
        smoke(bundle, source, metadata, env)
        checksum = checksum_lines(assets, [archive_path.name])
        (assets / f"{archive_path.name}.sha256").write_text(checksum)
        assets.rename(dest)
    print(f"Verified {dest / archive_path.name}")
    print(checksum, end="")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version")
    parser.add_argument("source_sha")
    parser.add_argument("output_directory", type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    try:
        package_bundle(root, args.version, args.source_sha, args.output_directory.resolve())
    except (ValueError, OSError, subprocess.CalledProcessError, tarfile.TarError) as error:
        raise SystemExit(f"Linux release bundle failed. {error}") from error


if __name__ == "__main__":
    main()
