# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

"""Shared JSON and file identity for kernel evidence."""

import hashlib
import json


def file_digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def dump(value):
    return json.dumps(value, allow_nan=False, sort_keys=True)


def load(text):
    def pairs(fields):
        value = dict(fields)
        if len(value) != len(fields):
            raise ValueError("JSON object contains duplicate fields.")
        return value

    def constant(name):
        raise ValueError(f"Invalid JSON number {name}.")

    return json.loads(text, object_pairs_hook=pairs, parse_constant=constant)
