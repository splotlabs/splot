# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Checkpoints for a serial native stage. Never join samples across an interruption."""

import fcntl
import json
import signal
import time
from contextlib import contextmanager
from pathlib import Path

import frozen
import host
from native import campaign, digest, load, now


def options(cli):
    cli.add_argument("--resume", action="store_true", help="recheck and continue this stage")
    cli.add_argument("--restart-interrupted", metavar="UNIT", help="archive one unfinished unit")


@contextmanager
def lock():
    """Let campaign.run reap its process group on ordinary termination."""

    def interrupt(*_):
        raise KeyboardInterrupt

    with Path(__file__).with_name("native.py").open() as file:
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        saved = {s: signal.signal(s, interrupt) for s in (signal.SIGTERM, signal.SIGHUP)}
        try:
            yield
        finally:
            for sig, old in saved.items():
                signal.signal(sig, old)


def equal(a, b):
    return json.dumps(a, sort_keys=True, allow_nan=False) == json.dumps(
        b, sort_keys=True, allow_nan=False
    )


def retain(path, value):
    if path.exists():
        if not equal(load(path), value):
            raise ValueError(f"{path}: archived receipt changed")
    else:
        campaign.write_json(path, value)


class Journal:
    def __init__(self, args, folder, stage, info, **extra):
        self.base = folder
        self.root = folder / f".{stage}-checkpoints"
        self.stage = stage
        self.restart = args.restart_interrupted
        if self.restart and not args.resume:
            raise ValueError("--restart-interrupted requires --resume")
        state = host.conditions()
        if host.drift(state, state):
            raise ValueError("power or thermal limit at stage start")
        identity = dict(
            schema=1,
            stage=stage,
            hardware=info,
            plan_sha256=args.plan_sha256,
            harness=frozen.sources(),
            policy={k: state.get(k) for k in ("ac", "limits", "governor", "no_turbo")},
            **extra,
        )
        request = self.root / "request.json"
        if args.resume:
            if not request.is_file() or not equal(load(request), identity):
                raise ValueError(f"{stage}: no matching checkpoint lock")
            if any(self.root.glob("*.failed.json")):
                raise ValueError(f"{stage}: cannot resume a failed unit")
            if self.restart and not any(
                p.name == f"{self.restart}.open.json"
                and not (self.root / f"{self.restart}.done.json").exists()
                for p in self.root.glob("*.open.json")
            ):
                raise ValueError("restart requires the exact unfinished unit name")
        else:
            self.root.mkdir()
            campaign.write_json(request, identity)
        campaign.write_json(
            self.root / f"launch-{time.time_ns()}.json",
            {"at": now(), "state": state, "resume": args.resume, "restart": self.restart},
        )

    def files(self, roots):
        for root in roots:
            if root.is_symlink():
                raise ValueError("symlink in measurement evidence")
            if not root.exists():
                continue
            for path in sorted(root.rglob("*")) if root.is_dir() else [root]:
                if self.stage == "score" and path.relative_to(root).parts[0] in (
                    "latency.raw",
                    "latency.json",
                ):
                    continue
                if path.is_symlink():
                    raise ValueError("symlink in measurement evidence")
                if path.is_file():
                    yield path

    def pending(self, key, receipt):
        return (
            (self.root / f"{key}.open.json").is_file()
            and not (self.root / f"{key}.done.json").exists()
            and not receipt.exists()
        )

    def archive(self, key, roots, opened):
        if self.restart != key:
            raise ValueError(
                f"review unfinished work and confirm --resume --restart-interrupted {key}"
            )
        for path in self.files(roots):
            if path.suffix == ".json":
                row = load(path)
                if isinstance(row, dict) and (
                    row.get("exit", 0) != 0 or "error" in row or "blocked" in row
                ):
                    raise ValueError("explicit failure in unfinished evidence")
        archive = self.root / f"interrupted-{key}-{time.time_ns()}"
        archive.mkdir()
        for root in roots:
            if root.exists():
                dest = archive / root.relative_to(self.base)
                dest.parent.mkdir(parents=True, exist_ok=True)
                root.rename(dest)
        opened.rename(archive / opened.name)

    @contextmanager
    def unit(self, key, roots, receipt):
        """Yield True to run fresh work, False to audit a recorded result."""
        opened = self.root / f"{key}.open.json"
        sealed = self.root / f"{key}.done.json"
        paths = [str(p.relative_to(self.base)) for p in roots]

        def hashes():
            return {str(p.relative_to(self.base)): digest(p) for p in self.files(roots)}

        if opened.exists():
            if load(opened)["paths"] != paths:
                raise ValueError("changed checkpoint paths")
            if sealed.exists():
                if not receipt.is_file() or load(sealed) != hashes():
                    raise ValueError(f"{key}: changed checkpoint evidence")
                yield False
                return
            if receipt.is_file():
                # Publication can precede the digest by one write. Revalidate it first.
                yield False
                campaign.write_json(sealed, hashes())
                return
            self.archive(key, roots, opened)
        if sealed.exists() or any(p.exists() or p.is_symlink() for p in roots):
            raise ValueError(f"{key}: untracked or stale evidence")
        campaign.write_json(opened, {"started": now(), "paths": paths})
        try:
            yield True
            if not receipt.is_file():
                raise ValueError(f"{key}: no successful receipt")
        except Exception as error:
            campaign.write_json(
                self.root / f"{key}.failed.json", {"at": now(), "error": str(error)}
            )
            raise
        campaign.write_json(sealed, hashes())
