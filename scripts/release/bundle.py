#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Build and check the native Splot CLI and C SDK archive."""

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
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile

LINUX = "x86_64-unknown-linux-gnu"
MACOS = "aarch64-apple-darwin"
WINDOWS = "x86_64-pc-windows-msvc"
X86_CPU = "x86-64-v3"
HOST_TARGETS = {
    ("Linux", "x86_64"): LINUX,
    ("Darwin", "arm64"): MACOS,
    ("Windows", "amd64"): WINDOWS,
}
ARTIFACTS = {
    LINUX: {
        "bin/splot": "splot",
        "lib/libsplot.so": "libsplot_capi.so",
        "lib/libsplot.a": "libsplot_capi.a",
    },
    MACOS: {
        "bin/splot": "splot",
        "lib/libsplot.dylib": "libsplot_capi.dylib",
        "lib/libsplot.a": "libsplot_capi.a",
    },
    WINDOWS: {
        "bin/splot.exe": "splot.exe",
        "bin/splot_capi.dll": "splot_capi.dll",
        "lib/splot_capi.lib": "splot_capi.lib",
        "lib/splot_capi.dll.lib": "splot_capi.dll.lib",
    },
}
MACOS_INSTALL_NAME = "@rpath/libsplot.dylib"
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
            # `tarfile` can stop before the last padding block. Without a reader, Git fails.
            git.stdout.read()
        require(git.wait() == 0, "Read the exact source tree from Git.")


def dependency_notices(source, cargo, toolchain, target, env):
    graph = json.loads(output(*cargo, "metadata", "--format-version", "1", "--locked",
                              "--filter-platform", target, cwd=source, env=env, encoding="utf-8"))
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
            name = f"licenses/cargo/{crate}/{path.relative_to(root).as_posix()}"
            require(name not in notices, f"Use a unique archive path for {crate} licenses.")
            notices[name] = path

    sysroot = Path(output("rustup", "run", toolchain, "rustc", "--print=sysroot",
                          cwd=source, env=env, encoding="utf-8"))
    rust_docs = sysroot / "share/doc/rust"
    license_texts = sorted((rust_docs / "licenses").glob("*.txt"))
    require(license_texts, "Find the pinned Rust toolchain license texts.")
    for path in [rust_docs / "COPYRIGHT-library.html", *license_texts]:
        notices[f"licenses/rust/{path.relative_to(rust_docs).as_posix()}"] = path
    return notices


def build_environment():
    keys = {"HOME", "PATH", "CARGO_HOME", "RUSTUP_HOME", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"}
    if os.name == "nt":
        keys.update({
            "APPDATA", "COMSPEC", "LOCALAPPDATA", "SYSTEMDRIVE", "SYSTEMROOT", "TEMP", "TMP",
            "USERPROFILE", "WINDIR", "INCLUDE", "LIB", "LIBPATH", "VCINSTALLDIR",
            "VCTOOLSINSTALLDIR", "VSCMD_ARG_TGT_ARCH", "WINDOWSSDKDIR",
        })
    env = {key: value for key, value in os.environ.items() if key in keys}
    env.update(LC_ALL="C", CARGO_INCREMENTAL="0", VSLANG="1033")
    return env


def host_metadata(target, rust, env):
    if target == LINUX:
        os_release = platform.freedesktop_os_release()
        require(os_release["ID"] == "ubuntu" and os_release["VERSION_ID"] == "24.04",
                "Build the Linux bundle on Ubuntu 24.04.")
        loader = "/lib64/ld-linux-x86-64.so.2"
        require(f"{X86_CPU} (supported, searched)" in output(loader, "--help", env=env),
                f"Use a host that supports {X86_CPU}.")
        return {
            "tested_os": os_release["PRETTY_NAME"],
            "tested_libc": output("getconf", "GNU_LIBC_VERSION", env=env),
            "c_compiler": output("cc", "--version", env=env).splitlines()[0],
        }
    if target == MACOS:
        return {
            "tested_os": "macOS " + output("sw_vers", "-productVersion", env=env),
            "c_compiler": output("cc", "--version", env=env).splitlines()[0],
        }
    require(env.get("VSCMD_ARG_TGT_ARCH") == "x64", "Start the x64 MSVC developer environment.")
    native = output(*rust, "--print", "cfg", "-C", "target-cpu=native", env=env)
    baseline = output(*rust, "--print", "cfg", "-C", f"target-cpu={X86_CPU}", env=env)
    features = re.findall(r'^target_feature=".*"$', baseline, re.MULTILINE)
    require(set(features).issubset(native.splitlines()), f"Use a host that supports {X86_CPU}.")
    compiler = output("cl.exe", "/?", env=env, stderr=subprocess.STDOUT)
    return {
        "tested_os": f"Windows {platform.release()} ({platform.version()})",
        "c_compiler": compiler.splitlines()[0],
    }


def build(source, version, target):
    manifest = tomllib.loads((source / "Cargo.toml").read_text(encoding="utf-8"))
    require(manifest["workspace"]["package"]["version"] == version,
            "Use the version in the workspace manifest.")
    lock = source / "Cargo.lock"
    packages = tomllib.loads(lock.read_text(encoding="utf-8"))["package"]
    for name in ("splot-cli", "splot-capi"):
        require(any(p["name"] == name and p["version"] == version and "source" not in p
                    for p in packages), f"Use the candidate version of {name} in Cargo.lock.")

    toolchain = tomllib.loads((source / "rust-toolchain.toml").read_text(encoding="utf-8"))["toolchain"]["channel"]
    env = build_environment()
    rust = ["rustup", "run", toolchain, "rustc"]
    rustc = output(*rust, "-vV", cwd=source, env=env)
    require(f"host: {target}" in rustc.splitlines(), f"Use the native {target} Rust toolchain.")
    host = host_metadata(target, rust, env)

    config = tomllib.loads((source / ".cargo/config.toml").read_text(encoding="utf-8"))["target"]
    x86_config = 'cfg(target_arch = "x86_64")'
    gnu_config = 'cfg(all(target_os = "linux", target_env = "gnu"))'
    require(config == {
        x86_config: {"rustflags": ["-C", f"target-cpu={X86_CPU}"]},
        gnu_config: {"rustflags": ["-C", "link-arg=-Wl,-z,pack-relative-relocs"]},
    },
            "Review the bundle flags and CPU requirements for the new build policy.")
    rustflags = []
    if target != MACOS:
        rustflags.extend(config[x86_config]["rustflags"])
    if target == LINUX:
        rustflags.extend(config[gnu_config]["rustflags"])
    homes = {"cargo": "CARGO_HOME", "rustup": "RUSTUP_HOME"}
    path_remaps = {"source": "/splot", "cargo": "/cargo", "rustup": "/rustup"}
    build_paths = {name: Path(env.get(key, Path.home() / f".{name}")).resolve()
                   for name, key in homes.items()}
    build_paths["source"] = source
    remap_flags = [f"--remap-path-prefix={path}={path_remaps[name]}"
                   for name, path in build_paths.items()]
    rustflags.append("--print=native-static-libs")
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join([*rustflags, *remap_flags])
    cargo = ["rustup", "run", toolchain, "cargo"]
    notices = dependency_notices(source, cargo, toolchain, target, env)
    flags = ["--release", "--locked", "--target", target, "--target-dir", str(source / "target")]
    extra = {}
    if target == MACOS:
        subprocess.run([*cargo, "build", *flags, "-p", "splot-cli"], cwd=source, env=env, check=True)
        capi_flags = ["-C", f"link-arg=-Wl,-install_name,{MACOS_INSTALL_NAME}"]
        command = [*cargo, "rustc", *flags, "-p", "splot-capi", "--", *capi_flags]
        extra["capi_rustflags"] = capi_flags
    else:
        command = [*cargo, "build", *flags, "-p", "splot-cli", "-p", "splot-capi"]
    native_libs = []
    with subprocess.Popen(command, cwd=source, env=env, encoding="utf-8", stderr=subprocess.PIPE) as build:
        prefix = "note: native-static-libs: "
        for line in build.stderr:
            print(line, end="", file=sys.stderr, flush=True)
            if line.startswith(prefix):
                native_libs.append(line.removeprefix(prefix))
        require(build.wait() == 0, "Build the CLI and C SDK with Cargo.")
    require(len(native_libs) == 1, "Read the native static link flags from rustc.")
    return {
        "version": version,
        "target": target,
        "cpu_baseline": "arm64" if target == MACOS else X86_CPU,
        "rust_toolchain": toolchain,
        "rustc": rustc,
        "cargo": output(*cargo, "--version", cwd=source, env=env),
        "cargo_lock_sha256": sha256(lock),
        "profile": "release",
        "features": "Cargo defaults for splot-cli and splot-capi",
        "rustflags": rustflags,
        "rust_path_remaps": path_remaps,
        "static_link_flags": shlex.split(native_libs[0], posix=target != WINDOWS),
        **host,
        **extra,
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


def macho_libraries(path, env):
    dependencies = output("otool", "-L", path, env=env)
    return re.findall(r"^\s+(.*?) \(compatibility version ", dependencies, re.MULTILINE)


def macho_requirements(path, shared, env):
    libraries = macho_libraries(path, env)
    if shared:
        require(libraries and libraries.pop(0) == MACOS_INSTALL_NAME,
                "Use the relocatable install name for the shared library.")
    require(all(library.startswith(("/usr/lib/", "/System/Library/")) for library in libraries),
            f"Link {path.name} only to macOS system libraries.")
    commands = output("otool", "-l", path, env=env)
    minos = re.search(r"^\s+minos (\S+)$", commands, re.MULTILINE)
    sdk = re.search(r"^\s+sdk (\S+)$", commands, re.MULTILINE)
    require(minos and sdk, f"Read the macOS deployment target and SDK for {path.name}.")
    return {"libraries": libraries, "minimum_macos": minos[1], "sdk": sdk[1]}


def windows_libraries(path, env):
    dependencies = output("dumpbin.exe", "/DEPENDENTS", path, env=env)
    require("Image has the following dependencies:" in dependencies,
            f"Read the imported DLL names for {path.name}.")
    return re.findall(r"^    (\S+\.dll)$", dependencies, re.IGNORECASE | re.MULTILINE)


def write_readme(package, metadata):
    target = metadata["target"]
    cpu = metadata["cpu_baseline"]
    os_name = metadata["tested_os"]
    static_flags = shlex.join(metadata["static_link_flags"])
    if target == LINUX:
        instructions = f"""Use a CPU and operating system that support {cpu}.

The CLI and both C link modes passed smoke tests on {os_name} ({metadata['tested_libc']}).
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
"""
    elif target == MACOS:
        instructions = f"""Use an Apple Silicon Mac.

The CLI and both C link modes passed smoke tests on {os_name}.
See `BUILD-METADATA.json` for the Mach-O deployment targets, SDK and system libraries.

From the extracted directory, check the files and run the CLI.

```sh
shasum -a 256 -c SHA256SUMS
./bin/splot --version
./bin/splot --help
```

Include `splot.h` in your C program. Link the shared library with these options.

```sh
cc -I include consumer.c -Llib -lsplot -Wl,-rpath,@loader_path/lib -o consumer
./consumer
```

For static linking of Splot, select the archive and its native dependencies.

```sh
cc -I include consumer.c lib/libsplot.a {static_flags} -o consumer
```
"""
    else:
        static_flags = subprocess.list2cmdline(metadata["static_link_flags"])
        instructions = rf"""Use a CPU and operating system that support {cpu}.

The CLI and both C link modes passed smoke tests on {os_name}.
See `BUILD-METADATA.json` for the required DLLs.
If Windows reports a missing Visual C++ runtime DLL, install the x64 Visual C++ Redistributable.

Run the CLI from the extracted directory.

```cmd
bin\splot.exe --version
bin\splot.exe --help
```

In the x64 MSVC developer command prompt, include `splot.h` in your C program.
Link with the import library. Put the executable next to `splot_capi.dll`.

```cmd
cl /std:c11 /MD /I include consumer.c lib\splot_capi.dll.lib /Febin\consumer.exe
bin\consumer.exe
```

For static linking of Splot, select the archive and its native dependencies.

```cmd
cl /std:c11 /MD /I include consumer.c lib\splot_capi.lib {static_flags} /Feconsumer.exe
```
"""
    (package / "README.md").write_text(f"""# Splot {metadata['version']} for {target}

{instructions}
See `LICENSE.md` and `docs/references/THIRD-PARTY-NOTICES.md` for Splot terms and notices.
See `licenses/cargo/` for the Cargo dependency notices.
See `licenses/rust/COPYRIGHT-library.html` for the Rust standard-library notices.
The Rust inventory identifies the applicable terms in `licenses/rust/licenses/`.
""", encoding="utf-8", newline="\n")


def checksum_lines(directory, files):
    return "".join(f"{sha256(directory / file)}  {file}\n" for file in sorted(files))


def write_archive(package, archive_path, files):
    if archive_path.suffix == ".zip":
        with zipfile.ZipFile(archive_path, "w") as archive:
            for name, mode in sorted(files.items()):
                entry = zipfile.ZipInfo(f"{package.name}/{name}")
                entry.create_system = 3
                entry.external_attr = (stat.S_IFREG | mode) << 16
                entry.compress_type = zipfile.ZIP_DEFLATED
                with (package / name).open("rb") as file, archive.open(entry, "w") as member:
                    shutil.copyfileobj(file, member)
        return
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
    error = "Check the archive file names, types, and permissions."
    if archive_path.suffix == ".zip":
        with zipfile.ZipFile(archive_path) as archive:
            members = archive.infolist()
            require(len(members) == len(expected) and {
                member.filename: member.external_attr >> 16 for member in members
            } == {name: stat.S_IFREG | mode for name, mode in expected.items()}, error)
            archive.extractall(scratch)
    else:
        with tarfile.open(archive_path) as archive:
            members = archive.getmembers()
            require(len(members) == len(expected)
                    and all(member.isfile() for member in members)
                    and {member.name: member.mode for member in members} == expected, error)
            archive.extractall(scratch, filter="data")
    bundle = scratch / name
    require(json.loads((bundle / "BUILD-METADATA.json").read_text(encoding="utf-8")) == metadata,
            "Check the archive build metadata.")
    checked = set(files) - {"SHA256SUMS"}
    require((bundle / "SHA256SUMS").read_bytes() == checksum_lines(bundle, checked).encode(),
            "Check the archive payload checksums.")
    return bundle


def smoke(bundle, source, metadata, env):
    scratch = bundle.parent
    target = metadata["target"]
    cli = bundle / ("bin/splot.exe" if target == WINDOWS else "bin/splot")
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
    if target == WINDOWS:
        compiler = ["cl.exe", "/nologo", "/std:c11", "/MD", "/W4", "/WX",
                    "/D_CRT_SECURE_NO_WARNINGS", f"/I{bundle / 'include'}", example]
        shared_lib = bundle / "lib/splot_capi.dll.lib"
        static_lib = bundle / "lib/splot_capi.lib"
    else:
        compiler = ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-I", bundle / "include", example]
        loader_path = "@loader_path" if target == MACOS else "$ORIGIN"
        shared_flags = ["-L", bundle / "lib", "-lsplot", f"-Wl,-rpath,{loader_path}/{bundle.name}/lib"]
        static_lib = bundle / "lib/libsplot.a"
    for shared in (True, False):
        variant = "shared" if shared else "static"
        decoded = scratch / f"{variant}.raw"
        if target == WINDOWS:
            directory = bundle / "bin" if shared else scratch
            consumer = directory / f"decode-{variant}.exe"
            libraries = [shared_lib] if shared else [static_lib, *metadata["static_link_flags"]]
            command = [*compiler, *libraries, f"/Fe{consumer}"]
        else:
            consumer = scratch / f"decode-{variant}"
            libraries = shared_flags if shared else [static_lib, *metadata["static_link_flags"]]
            command = [*compiler, *libraries, "-o", consumer]
        subprocess.run(command, cwd=scratch, env=env, check=True)
        if target == WINDOWS:
            imports = [library.lower() for library in windows_libraries(consumer, env)]
            require(("splot_capi.dll" in imports) == shared, f"Check the {variant} C consumer linkage.")
        elif target == MACOS:
            imports = macho_libraries(consumer, env)
            require((MACOS_INSTALL_NAME in imports) == shared, f"Check the {variant} C consumer linkage.")
        else:
            interpreter = metadata["elf"]["bin/splot"]["interpreter"]
            loaded = output(interpreter, "--list", consumer, cwd=scratch, env=env)
            require((f"libsplot.so => {bundle / 'lib/libsplot.so'} (" in loaded) == shared,
                    f"Check the {variant} C consumer linkage.")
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
    target = HOST_TARGETS.get((platform.system(), platform.machine().lower()))
    require(target, "Use native x86_64 Linux, arm64 macOS or x64 Windows.")
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="splot-bundle-", dir=dest.parent) as temporary:
        scratch = Path(temporary)
        source = scratch / "source"
        extract_source(root, source, commit)
        metadata, env, notices = build(source, version, target)
        metadata["source_sha"] = commit
        vector = source / VECTOR
        metadata["smoke_vector"] = {
            "path": VECTOR + ".ivf",
            "input_sha256": sha256(vector.with_suffix(".ivf")),
            "avm_output_sha256": sha256(vector.with_suffix(".raw")),
        }
        artifacts = source / "target" / target / "release"
        package = scratch / f"splot-{version}-{target}"
        payload = {
            **{name: artifacts / file for name, file in ARTIFACTS[target].items()},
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
        if target == LINUX:
            metadata["elf"] = {name: elf_requirements(package / name, env)
                               for name in ("bin/splot", "lib/libsplot.so")}
            segments = output("readelf", "-W", "-l", package / "bin/splot", env=env)
            interpreter = re.search(r"Requesting program interpreter: ([^\]]+)", segments)
            require(interpreter is not None, "Read the CLI program interpreter.")
            metadata["elf"]["bin/splot"]["interpreter"] = interpreter[1]
        elif target == MACOS:
            metadata["mach_o"] = {
                name: macho_requirements(package / name, name.endswith(".dylib"), env)
                for name in ("bin/splot", "lib/libsplot.dylib")
            }
        else:
            metadata["pe"] = {
                name: {"libraries": windows_libraries(package / name, env)}
                for name in ("bin/splot.exe", "bin/splot_capi.dll")
            }
        write_readme(package, metadata)
        (package / "BUILD-METADATA.json").write_text(
            json.dumps(metadata, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n"
        )
        files = dict.fromkeys([*payload, "BUILD-METADATA.json", "README.md"], 0o644)
        files["bin/splot.exe" if target == WINDOWS else "bin/splot"] = 0o755
        (package / "SHA256SUMS").write_bytes(checksum_lines(package, files).encode())
        files["SHA256SUMS"] = 0o644
        assets = scratch / "assets"
        assets.mkdir()
        suffix = ".zip" if target == WINDOWS else ".tar.gz"
        archive_path = assets / f"splot-{target}{suffix}"
        write_archive(package, archive_path, files)
        bundle = check_archive(archive_path, scratch / "unpacked", package.name, files, metadata)
        print(f"Run smoke tests on {metadata['tested_os']}.", flush=True)
        smoke(bundle, source, metadata, env)
        checksum = checksum_lines(assets, [archive_path.name])
        (assets / f"{archive_path.name}.sha256").write_bytes(checksum.encode())
        if os.name == "nt" and dest.is_dir():
            dest.rmdir()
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
    except (ValueError, OSError, subprocess.CalledProcessError, tarfile.TarError, zipfile.BadZipFile) as error:
        raise SystemExit(f"Release bundle failed. {error}") from error


if __name__ == "__main__":
    main()
