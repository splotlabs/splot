# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Check the frozen #3209 corpus metadata. Only --verify-media opens Y4M files."""

import argparse
import hashlib
import json
import re
import sys
import tomllib
import unicodedata
from pathlib import Path
from urllib.parse import unquote

HISTORY = Path(__file__).with_name("history.json")
HISTORY_SHA256 = "b20f616dff9e409f5a0e69dc33ea1035944ac55095e60594c50abcae1b92f3bb"
CLASSES = ("camera", "grain", "animation", "screen", "mixed")
SIZES = {720: (1280, 500), 1080: (1920, 1000), 2160: (3840, 4000)}
CHROMA = {8: ("420", "420jpeg", "420mpeg2"), 10: ("420p10",)}
IDENTITY = {
    "title_id",
    "original_id",
    "aliases",
    "source",
    "rights",
    "provenance",
    "raw_master",
    "input_sha256",
    "chroma",
    "full_range",
}


def cells():
    for suite, seconds in (("main", 30), ("short", 2), ("long", 300)):
        for kind in CLASSES:
            for h, (w, low) in SIZES.items():
                for depth in CHROMA:
                    if suite == "short" and h != 720:
                        continue
                    if suite == "long" and (kind, h, depth) != ("camera", 1080, 10):
                        continue
                    high = (h == 1080) != (depth == 10)
                    num = 60000 if high else 30000
                    start = 2 * low if high else low
                    yield {
                        "split": "sealed",
                        "suite": suite,
                        "class": kind,
                        "width": w,
                        "height": h,
                        "depth": depth,
                        "sdr": True,
                        "fps": f"{num}/1001",
                        "frames": (seconds * num + 1000) // 1001,
                        "targets_kbps": [start * i for i in (1, 2, 4, 8)],
                    }


def template():
    entries = [dict.fromkeys(sorted(IDENTITY)) | cell | {"aliases": []} for cell in cells()]
    return {"schema": 1, "titles": entries}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def unique(pairs):
    values = {}
    for key, value in pairs:
        require(key not in values, f"duplicate JSON key {key!r}")
        values[key] = value
    return values


def compact(value):
    decomposed = unicodedata.normalize("NFKD", value.casefold())
    return "".join(c for c in decomposed if c.isalnum())


def identity(value):
    """Fold common source prefixes, format suffixes and crop/scale labels."""
    label = re.sub(r"\.(y4m|ivf|yuv|obu|av2)$", "", unicodedata.normalize("NFKC", value.casefold()))
    label = re.sub(
        r"^(?:(?:netflix|vertical|noise|mixedcoding|shaky|720p50|raw|crop|cropped|scaled|resized|xiph)[ _.-]+)+",
        "",
        label,
    )
    label = re.split(
        r"[ _.-]+(?:\d{2,5}x\d+(?:p\d*)?|\d{3,5}p\d*|1920|360|2398|2997|5994|\d+(?:fps|bit|f|b|k)|qp\d+|sdr|hdr10|"
        r"screen|(?:\d+|q)?cif|sif|mono|4[24][024]|crop(?:ped)?|resiz(?:e|ed)|scale[d]?|"
        r"version\d+|v\d+|remaster(?:ed)?|excerpt|uhd|hd|proxy|trim(?:med)?|variant)(?:[ _.-]|$)",
        label,
        maxsplit=1,
    )[0]
    name = compact(label)
    if name in {"bridgeclose", "bridgefar"}:
        return "bridge"
    for prefix in ("netflix", "vertical", "noise", "mixedcoding", "shaky"):
        if name.startswith(prefix) and len(name) > len(prefix):
            name = name[len(prefix) :]
    for family in (
        "bigbuckbunny",
        "cosmos",
        "meridian",
        "missioncontrol",
        "newsintro",
        "scenecomposition",
        "sollevante",
        "sparks",
        "worldcup",
    ):
        if name.startswith(family):
            return family
    return name


def exclusions(repo, history_path=HISTORY):
    data = history_path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == HISTORY_SHA256, "changed development history")
    history = json.loads(data, object_pairs_hook=unique)
    names = set()
    hashes = set()
    for key in ("issue3136", "development", "patterns", "raw_planes"):
        names.update(identity(name) for name in history[key])
        hashes.update(history[key].values())
    for name, digest in history["catalogues"].items():
        raw = (repo / name).read_bytes()
        require(
            hashlib.sha256(raw).hexdigest() == digest, f"changed catalogue {name}, use frozen base"
        )
        text = raw.decode("utf-8")
        hashes.update(re.findall(r"(?<![a-f0-9])[a-f0-9]{64}(?![a-f0-9])", text.lower()))
        catalogue = tomllib.loads(text)
        for group in ("stream", "fixture", "vector"):
            for entry in catalogue.get(group, []):
                for key in ("path", "name", "id"):
                    if key in entry:
                        names.add(identity(Path(entry[key]).name))
    names.update({"parkrun", "mobile", "bus", "slides", "vidyo", "dinnerscene", "mixedcoding"})
    return names, hashes


def text_field(value, key):
    require(
        isinstance(value, str)
        and value == value.strip()
        and value.isprintable()
        and compact(value)
        not in {
            "",
            "na",
            "none",
            "null",
            "unknown",
            "unverified",
            "unlicensed",
            "pending",
            "missing",
            "todo",
            "tbd",
            "false",
            "denied",
            "placeholder",
        },
        f"missing or invalid {key}",
    )
    return value


def safe_path(value):
    path = text_field(value, "source")
    require(
        path.endswith(".y4m")
        and all(
            re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._ -]*", part) and not part.endswith((".", " "))
            for part in path.split("/")
        ),
        "expected portable relative Y4M path",
    )
    return Path(path)


def cell_key(row):
    return row["suite"], row["class"], row["height"], row["depth"]


def check_titles(plan, excluded_names, excluded_hashes):
    require(
        isinstance(plan, dict)
        and set(plan) == {"schema", "titles"}
        and type(plan["schema"]) is int
        and plan["schema"] == 1,
        "invalid manifest schema",
    )
    expected = {cell_key(cell): cell for cell in cells()}
    rows = plan["titles"]
    require(isinstance(rows, list) and len(rows) == len(expected), "expected 41 distinct titles")
    keys = set(next(iter(expected.values()))) | IDENTITY
    used_names, origins, hashes = set(), set(), set()
    for index, row in enumerate(rows, 1):
        try:
            require(isinstance(row, dict) and set(row) == keys, "wrong title fields")
            for key in ("width", "height", "depth", "frames"):
                require(type(row[key]) is int, f"invalid {key}")
            require(
                isinstance(row["targets_kbps"], list)
                and all(type(rate) is int for rate in row["targets_kbps"]),
                "invalid rates",
            )
            require(isinstance(row["suite"], str) and isinstance(row["class"], str), "invalid cell")
            cell = expected.pop(cell_key(row), None)
            require(cell is not None, "duplicate or unexpected matrix cell")
            for field, value in cell.items():
                require(
                    type(row[field]) is type(value) and row[field] == value, f"incorrect {field}"
                )
            require(
                row["chroma"] in CHROMA[row["depth"]] and type(row["full_range"]) is bool,
                "invalid chroma or range",
            )
            require(row["raw_master"] is True, "a raw master is required")
            rights = text_field(row["rights"], "rights")
            require(
                not re.search(
                    r"\b(pending|unknown|denied|awaiting|not cleared|not licensed|unapproved|todo|tbd)\b",
                    rights.casefold(),
                ),
                "missing rights clearance",
            )
            ref = text_field(row["provenance"], "provenance")
            ref = unquote(re.split("[?#]", ref)[0]).rstrip("/")
            require(compact(ref) and compact(ref) not in origins, "duplicate or missing provenance")
            origins.add(compact(ref))
            path = safe_path(row["source"])
            require(isinstance(row["aliases"], list), "aliases must be a list")
            labels = [row["title_id"], row["original_id"], *row["aliases"], path.name]
            names = {identity(text_field(name, "identity")) for name in labels}
            require(
                "" not in names and not names.intersection(used_names), "duplicate title or alias"
            )
            used_names.update(names)
            names.add(identity(re.split(r"[:/]", ref)[-1]))
            require(not names.intersection(excluded_names), "previously used title or alias")
            sha = row["input_sha256"]
            require(
                isinstance(sha, str) and re.fullmatch("[a-f0-9]{64}", sha) and len(set(sha)) > 1,
                "invalid input_sha256",
            )
            require(sha not in hashes and sha not in excluded_hashes, "reused input digest")
            hashes.add(sha)
        except ValueError as exc:
            raise ValueError(f"title {index}: {exc}") from exc
    require(not expected, "incomplete matrix")
    return rows


def check_header(line, row):
    fields = line.rstrip(b"\n").decode("ascii").split()
    require(fields[:1] == ["YUV4MPEG2"], "expected Y4M")
    pairs = []
    for field in fields[1:]:
        require(
            not re.fullmatch(
                r"X(?:TRANSFER|TRANSFERCHARACTERISTICS|COLORTRC)=(16|18|HLG|PQ|SMPTE2084|ARIB-STD-B67)",
                field.upper(),
            ),
            "HDR source conflicts with SDR requirement",
        )
        if field.startswith("XCOLORRANGE="):
            pairs.append(("range", field.split("=", 1)[1]))
        elif field[0] in "WHFCI":
            pairs.append((field[0], field[1:]))
    tags = unique(pairs)
    require(
        tags.get("W") == str(row["width"]) and tags.get("H") == str(row["height"]),
        "Y4M dimensions differ",
    )
    require(tags.get("I", "p") in ("p", "?"), "interlaced Y4M")
    cadence = re.fullmatch(r"([0-9]+):([0-9]+)", tags.get("F", ""))
    require(cadence, "missing or invalid cadence")
    numerator, denominator = map(int, cadence.groups())
    num, den = map(int, row["fps"].split("/"))
    require(
        0 < numerator <= 0xFFFF_FFFF
        and 0 < denominator <= 0xFFFF_FFFF
        and numerator * den == denominator * num,
        "Y4M cadence differs",
    )
    fmt = tags.get("C", "420")
    require(
        fmt == row["chroma"] and fmt in CHROMA.get(row["depth"], ()), "Y4M chroma or depth differs"
    )
    require(
        tags.get("range", "LIMITED") == ("FULL" if row["full_range"] else "LIMITED"),
        "Y4M range differs",
    )


def frame_size(row):
    return row["width"] * row["height"] * 3 // 2 * (1 if row["depth"] == 8 else 2)


def verify_media(root, row):
    """Stream a single file, hashing both the complete bytes and the unframed planes."""
    path = root
    for part in safe_path(row["source"]).parts:
        path = path / part
        require(not path.is_symlink(), "symlink in staging path")
    require(path.is_file(), "missing regular file")
    whole, planes = hashlib.sha256(), hashlib.sha256()
    size = frame_size(row)
    with path.open("rb") as file:

        def line():
            data = file.readline(4097)
            require(len(data) <= 4096 and data.endswith(b"\n"), "truncated or long Y4M line")
            whole.update(data)
            return data

        check_header(line(), row)
        for _ in range(row["frames"]):
            fields = line().split()
            require(
                fields[:1] == [b"FRAME"]
                and all(
                    f.startswith(b"X") and not f.startswith((b"XCOLOR", b"XTRANSFER", b"XYSCSS"))
                    for f in fields[1:]
                ),
                "invalid frame marker or format override",
            )
            remaining = size
            while remaining:
                data = file.read(min(remaining, 1024 * 1024))
                require(data, "truncated Y4M planes")
                whole.update(data)
                planes.update(data)
                remaining -= len(data)
        require(not file.read(1), "extra frames or trailing bytes")
    require(whole.hexdigest() == row["input_sha256"], "input SHA-256 differs")
    return planes.hexdigest()


def check_files(media, rows, excluded_hashes):
    hashes = excluded_hashes.union(r["input_sha256"] for r in rows)
    for index, row in enumerate(rows, 1):
        try:
            payload = verify_media(media, row)
            require(payload not in hashes, "reused plane digest")
            hashes.add(payload)
        except (OSError, ValueError) as exc:
            raise ValueError(f"title {index}: {exc}") from exc


def validate(manifest, repo, expect=None, media=None):
    with manifest.open("rb") as file:
        raw = file.read(1_048_577)
    require(len(raw) <= 1_048_576, "manifest exceeds 1 MiB")
    digest = hashlib.sha256(raw).hexdigest()
    require(expect is None or expect == digest, "manifest SHA-256 differs")
    names, hashes = exclusions(repo)
    plan = json.loads(raw, object_pairs_hook=unique)
    rows = check_titles(plan, names, hashes)
    if media is not None:
        require(expect is not None, "--verify-media requires the frozen --expect digest")
        check_files(media, rows, hashes)
    return {
        "manifest_sha256": digest,
        "history_sha256": HISTORY_SHA256,
        "suites": {"main": 30, "short": 10, "long": 1},
        "titles": len(rows),
        "expected_frames": sum(row["frames"] for row in rows),
        "expected_plane_bytes": sum(row["frames"] * frame_size(row) for row in rows),
        "verified_y4m": len(rows) if media is not None else 0,
    }


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("manifest", type=Path)
    cli.add_argument("--repo", type=Path, required=True, help="frozen stock checkout")
    cli.add_argument("--expect", help="expected SHA-256 of exact manifest bytes")
    cli.add_argument(
        "--verify-media", type=Path, metavar="ROOT", help="verify staged Y4M files locally"
    )
    args = cli.parse_args()
    try:
        result = validate(args.manifest, args.repo, args.expect, args.verify_media)
    except (OSError, ValueError, RecursionError) as error:
        sys.exit(f"Rejected: {error}")
    print(json.dumps(result, sort_keys=True))
