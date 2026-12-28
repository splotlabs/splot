# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
"""Arbitrary precision reference for the rolling allocation test, independent of AV2 encoding."""

import argparse
import itertools
import random
from fractions import Fraction
from pathlib import Path

CAP = 1 << 40


def target(kbps, count, num, den):
    value = Fraction(kbps * 1000 * count * den, num)
    return int(value + Fraction(1, 2))


def allocate(funds, weights, minimum, cap=CAP):
    if len(weights) != len(minimum) or not all(0 <= v <= cap for v in minimum):
        raise ValueError("invalid floor")
    if any(w < 0 for w in weights):
        raise ValueError("negative weight")
    left = min(max(funds, 0), cap * len(weights))
    for i, cost in enumerate(minimum):
        floor = sum(minimum[i:])
        weight = sum(weights[i:])
        count = len(weights) - i
        if left < floor:
            grant = int(Fraction(cost, floor) * left)
        else:
            fraction = Fraction(weights[i], weight) if weight else Fraction(1, count)
            grant = cost + int(fraction * (left - floor))
        grant = max(left - (count - 1) * cap, min(grant, cap))
        left -= grant
        yield grant
    if left:
        raise ArithmeticError("unused funds")


def fixtures(path, count):
    rng = random.Random(3208)

    def draw(bound):
        return rng.choice([0, 1, 2, 40, bound - 1, bound, rng.randrange(bound)])

    with path.open("x") as out:
        for i in range(count):
            n = rng.randrange(1, 17)
            weights = [draw((1 << 64) - 1) for _ in range(n)]
            floors = [draw(CAP) for _ in range(n)]
            cash = rng.choice(
                [rng.randrange(2 * CAP * n), sum(floors), max(sum(floors) - 1, 0), draw(CAP), 0]
            )
            grants = list(allocate(cash, weights, floors))
            print(
                cash,
                n,
                *itertools.chain.from_iterable(zip(weights, floors, grants, strict=True)),
                file=out,
            )
        for i in range(count):
            args = [
                rng.randint(1, 10**6),
                draw((1 << 64) - 1),
                rng.randint(1, (1 << 32) - 1),
                rng.randint(1, (1 << 32) - 1),
            ]
            print("r", *args, target(*args), file=out)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("out", type=Path)
    cli.add_argument("--count", type=int, default=2000)
    args = cli.parse_args()
    fixtures(args.out, args.count)
