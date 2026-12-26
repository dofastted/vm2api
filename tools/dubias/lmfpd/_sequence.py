"""Sequence descriptors in the block order of sdk/rust/src/rerank/sequence.rs.

A batch holds different-length replies, right padded with zero. Counts and
window reductions only include valid positions. Values 1..355 never use bin 0.
"""

from __future__ import annotations

from collections.abc import Sequence

import numpy as np
from numpy.lib.stride_tricks import sliding_window_view as windows


def padded(answers: Sequence[Sequence[int] | np.ndarray]) -> tuple[np.ndarray, np.ndarray]:
    n = np.array([len(a) for a in answers])
    x = np.zeros((len(answers), n.max()), dtype=np.int32)
    for row, answer in zip(x, answers):
        row[: len(answer)] = answer
    return x, n


def mask(n: np.ndarray, width: int) -> np.ndarray:
    return np.arange(width) < n[:, None]


def avg(a: np.ndarray, n: np.ndarray) -> np.ndarray:
    return (a * mask(n, a.shape[1])).sum(1) / np.maximum(n, 1)


def std(a: np.ndarray, n: np.ndarray) -> np.ndarray:
    return np.sqrt(avg((a - avg(a, n)[:, None]) ** 2, n))


def hist(x: np.ndarray, bins: int, weights: np.ndarray | None = None) -> np.ndarray:
    """One bincount for the entire batch, with disjoint bins for each row."""
    positions = x + bins * np.arange(len(x))[:, None]
    counts = np.bincount(positions.ravel(), None if weights is None else weights.ravel(), minlength=len(x) * bins)
    return counts.reshape(len(x), bins)


def window_stats(x: np.ndarray, width: int) -> tuple[np.ndarray, np.ndarray]:
    """Sliding means and population deviations for integer-valued windows."""

    def sums(v: np.ndarray) -> np.ndarray:
        p = np.empty((len(v), v.shape[1] + 1))
        p[:, 0] = 0
        np.cumsum(v, axis=1, out=p[:, 1:])
        return p[:, width:] - p[:, :-width]

    mean = sums(x) / width
    return mean, np.sqrt(np.maximum(0, sums(x * x) / width - mean * mean))


def turns(d: np.ndarray) -> np.ndarray:
    return (d[:, :-1] * d[:, 1:] < 0).astype(np.float64)


class Occurrences:
    def __init__(self, x: np.ndarray, n: np.ndarray):
        self.n = n
        counts = hist(x, 356)
        counts[:, 0] = 0
        self.count = counts
        self.k = (counts > 0).sum(1)
        self.first = np.full_like(counts, x.shape[1])
        self.last = np.full_like(counts, -1)
        indices = (np.arange(len(x))[:, None], x)
        pos = np.arange(x.shape[1])
        np.minimum.at(self.first, indices, pos)
        np.maximum.at(self.last, indices, pos)
        self.first[:, 0], self.last[:, 0] = x.shape[1], -1
        self.repeated = (pos > self.first[indices]) & (x > 0)
        self.midrank = (counts.cumsum(1) - counts * 0.5)[indices] / n[:, None]
        # Stable ties identify previous copies and give each copy a unique rank.
        order = np.argsort(np.where(x, x, 356), axis=1, kind="stable")
        self.rank = np.empty(x.shape)
        np.put_along_axis(self.rank, order, (pos + 0.5) / n[:, None], axis=1)
        repeated = np.take_along_axis(self.repeated, order, axis=1)[:, 1:]
        self.gaps = np.where(repeated, np.diff(order, axis=1) / n[:, None], 0.0)

    def recurrence(self) -> np.ndarray:
        n, count = self.n, self.count
        pos = np.arange(self.repeated.shape[1])
        first = np.where(self.repeated, pos, n[:, None]).min(1)
        out = [(n - self.k) / n, first / n]
        out.extend((count == j).sum(1) / n for j in range(1, 4))
        out.append((count >= 4).sum(1) / n)
        quarter = pos * 4 // n[:, None]
        out.extend((self.repeated & (quarter == j)).sum(1) / n for j in range(4))
        for limit in (0.05, 0.1, 0.25, 0.5, 0.75, 1.0):
            out.append(((self.gaps > 0) & (self.gaps <= limit)).sum(1) / n)
        out.extend([self.gaps.sum(1) / np.maximum(n - self.k, 1), (count * (count - 1)).sum(1) / n])
        return np.column_stack(out)

    def coverage(self, x: np.ndarray) -> np.ndarray:
        out = []
        for frac in (0.125, 0.25, 0.5, 0.75):
            m = np.rint(self.n * frac).astype(int)
            front = self.first < m[:, None]
            out.extend(
                [
                    front.sum(1) / self.k,
                    (front & (self.count > 1)).sum(1) / self.k,
                    ((front * self.count).sum(1) - m) / (self.n - m),
                    avg(x % 5 == 0, m),
                    avg(x % 10 == 0, m),
                    std(x, m),
                    avg(x < 100, m),
                ]
            )
        for shift in (0, 8, 16, 32):
            bins = hist((x + shift) // 32, 13, x > 0)
            used = (bins > 0).sum(1)
            compact = np.zeros_like(bins)
            rows, cols = np.nonzero(bins)
            compact[rows, (bins > 0).cumsum(1)[rows, cols] - 1] = bins[rows, cols]
            out.extend([std(compact, used), avg(np.abs(np.diff(compact, axis=1)), used - 1), bins.max(1) / self.n])
        return np.column_stack(out)

    def novelty(self) -> np.ndarray:
        n, k = self.n, self.k
        out = []
        repeated = self.count > 1
        # Probability of observing no copy in a prefix of a shuffled reply.
        copies = np.arange(self.count.max())
        for eighth in range(1, 8):
            m = np.rint(n * eighth / 8).astype(int)
            front, end = self.first < m[:, None], self.last >= (n - m)[:, None]
            miss = np.maximum((n - m)[:, None] - copies, 0) / np.maximum(n[:, None] - copies, 1)
            miss = np.pad(miss.cumprod(1), ((0, 0), (1, 0)), constant_values=1)
            expected = (1 - np.take_along_axis(miss, self.count, axis=1)).sum(1)
            out.extend(
                [
                    (front.sum(1) - expected) / n,
                    (end.sum(1) - expected) / n,
                    (front & repeated).sum(1) / k,
                    (end & repeated).sum(1) / k,
                    (front & end).sum(1) / k,
                    (front & ~repeated).sum(1) / k,
                ]
            )
        t = self.first / n[:, None]
        v = np.arange(356)
        for selected in (self.count == 1, repeated):
            out.extend(
                (selected * z).sum(1) / n for z in (1, abs(v - 178), v % 5 == 0, t, (t - 0.5) ** 2, (v - 178) * t)
            )
        return np.column_stack(out)


def direction(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    d = np.diff(x, axis=1)
    a, s, t = np.abs(d), np.sign(d), turns(d)
    out = []
    tendency = avg(t, n - 2)
    prefix = np.pad(t.cumsum(1), ((0, 0), (1, 0)))
    for w in (2, 3, 4, 6, 9):
        runs = (prefix[:, w:] - prefix[:, :-w]) / w
        length = n - 1 - w
        all_turns = avg(runs == 1, length)
        out.extend([all_turns, all_turns - tendency**w, avg(runs == 0, length), std(runs, length)])
    centered = a - avg(a, n - 1)[:, None]
    for lag in (1, 2, 3, 4, 6, 8):
        out.extend(avg(v[:, :-lag] * v[:, lag:], n - 1 - lag) for v in (s, centered))
    for lo, hi in ((0, 50), (50, 100), (100, 200), (200, 356)):
        hit = (a[:, :-1] >= lo) & (a[:, :-1] < hi) & mask(n - 2, t.shape[1])
        out.extend(
            [
                ((hit * t).sum(1) + 0.5) / (hit.sum(1) + 1),
                (hit & (a[:, 1:] < hi)).sum(1) / (n - 2),
                (hit & (abs(x[:, 2:] - x[:, :-2]) <= 20)).sum(1) / (n - 2),
            ]
        )
    return np.column_stack(out)


def ranks(v: np.ndarray, n: np.ndarray) -> np.ndarray:
    out = []
    for lag in (1, 2, 3, 4, 5, 8, 10, 16):
        delta = abs(v[:, lag:] - v[:, :-lag])
        m = n - lag
        out.extend([avg(delta, m), std(delta, m), avg(delta < 0.05, m), avg(delta > 0.5, m), avg(delta > 0.8, m)])
    # Reuse extrema from two adjacent half-windows to get the next range.
    low = high = v
    for w in (2, 4, 8, 16, 32):
        half = w // 2
        low = np.minimum(low[:, :-half], low[:, half:])
        high = np.maximum(high[:, :-half], high[:, half:])
        if w == 2:
            continue
        width = high - low
        m = n - w + 1
        moving, spread = window_stats(v, w)
        out.extend([std(moving, m), avg(width, m), std(spread, m), std(width, m)])
    return np.column_stack(out)


def arithmetic(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    delta = abs(np.diff(x, axis=1))
    sums = x[:, 1:] + x[:, :-1]
    diff = np.diff(delta, axis=1)
    out = []
    for m in (2, 3, 5, 7, 10, 20, 25, 50, 100):
        out.extend(
            [avg(delta % m == 0, n - 1), avg(sums % m == 0, n - 1), avg(x % m == 0, n), avg(diff % m == 0, n - 2)]
        )
    for lag in (1, 2, 3, 5, 10):
        left, right = x[:, :-lag], x[:, lag:]
        out.extend(avg(left // m == right // m, n - lag) for m in (10, 100))
        out.extend(avg(left % m == right % m, n - lag) for m in (10, 100))
    return np.column_stack(out)


def placement(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    t = 2 * np.arange(x.shape[1]) / (n[:, None] - 1) - 1
    return np.hstack([hist(x, 356, v * (x > 0)) for v in (t, 1.5 * t * t - 0.5)])


def motion(x: np.ndarray, midrank: np.ndarray, n: np.ndarray) -> np.ndarray:
    """Reversals and step sizes relative to a fresh draw at the middle position."""
    out = []
    length = n - 2
    for v in (midrank, (x - 1) / 354):
        prev, middle, end = v[:, :-2], v[:, 1:-1], v[:, 2:]
        d, step = middle - prev, end - middle
        turn = (d * step < 0).astype(np.float64)
        residual = turn - np.where(d > 0, middle, 1 - middle)
        size = abs(step) - (0.5 - middle + middle * middle)
        for z in (residual, size):
            out.extend([avg(z, length), std(z, length)])
            out.extend(avg(z * a, length) for a in (abs(d), abs(middle - 0.5), d > 0, middle, abs(d) < 0.25))
        out.extend(
            avg(a, length)
            for a in (
                abs(end - prev) < abs(d),
                (prev - end) * np.sign(d),
                turn * abs(step),
                (1 - turn) * abs(step),
                abs(step + d),
                abs(step) - abs(d) * turn,
            )
        )
        for lag in (1, 2, 3, 5, 10):
            out.extend(
                avg(a[:, lag:] * b[:, :-lag], length - lag)
                for a, b in ((residual, residual), (size, size), (size, residual))
            )
    return np.column_stack(out)


def neighborhood(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    out = []
    for w in (3, 6, 12, 24, 48):
        y = x[:, w:]
        past = windows(x, w + 1, axis=1)[:, :, :w].transpose(2, 0, 1)
        delta = np.subtract(past, y, dtype=np.int16, order="C")
        # Shift positive gaps down by one. In unsigned order, all zero and
        # negative gaps then sort above any real distance in the 1..355 range.
        lower = np.minimum(y, (-1 - delta).view(np.uint16).min(0).astype(np.int32) + 1)
        upper = np.minimum(356 - y, (delta - 1).view(np.uint16).min(0).astype(np.int32) + 1)
        rank = (delta < 0).mean(0)
        p = lower / (lower + upper)
        m, s = window_stats(x, w)
        deviation = abs(y - m[:, :-1]) / np.maximum(s[:, :-1], 1)
        out.append(std(rank, n - w))
        out.extend(
            avg(a, n - w)
            for a in (
                rank == 0,
                rank == 1,
                abs(rank - 0.5),
                abs(p - 0.5),
                p < 0.1,
                p > 0.9,
                (lower + upper) * w / 355,
                np.minimum(lower, upper) * w / 355,
                (delta == 0).any(0),
                deviation,
                deviation > 1,
            )
        )
    return np.column_stack(out)


def variation(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    out = []
    d = abs(np.diff(x, axis=1))
    turn = turns(np.diff(x, axis=1))
    for w in (16, 48):
        _, deviation = window_stats(x, w)
        columns = [deviation[:, ::4]]
        for values, width in (
            (d, w - 1),
            (d <= 20, w - 1),
            (turn, w - 2),
            (x % 5 == 0, w),
            (x < 100, w),
            ((x <= 22) | (x >= 334), w),
        ):
            columns.append(windows(values, width, axis=1)[:, ::4].mean(2))
        z = np.stack(columns, axis=2)
        count = (n - w) // 4 + 1
        valid = mask(count, z.shape[1])
        front = mask(count // 2, z.shape[1])
        totals = (z * valid[:, :, None]).sum(1)
        early = (z * front[:, :, None]).sum(1)
        slope = (totals - early) / ((count + 1) // 2)[:, None] - early / (count // 2)[:, None]
        means = totals / count[:, None]
        centered = (z - means[:, None, :]) * valid[:, :, None]
        cov = centered.transpose(0, 2, 1) @ centered
        sd = np.sqrt(cov.diagonal(axis1=1, axis2=2) / count[:, None])
        span = z[np.arange(len(n)), count - 1] - z[:, 0]
        for i in range(7):
            out.extend([means[:, i], sd[:, i], span[:, i], slope[:, i]])
            out.extend(cov[:, i, j] / (count - 1) for j in range(i + 1, 7))
    return np.column_stack(out)


def summary(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    u = (x - 178) / 177
    q = abs(u)
    d = np.diff(x, axis=1)
    a, t = abs(d), turns(d)
    return np.column_stack(
        [
            avg(u, n),
            std(u, n),
            avg(q, n),
            avg(q**3, n),
            avg(q**6, n),
            avg(q > 0.75, n),
            avg(q > 0.9, n),
            avg(x % 2 == 1, n),
            avg(x % 5 == 0, n),
            avg(x % 10 == 0, n),
            avg(t, n - 2),
            avg(t[:, :-1] * t[:, 1:] > 0, n - 3),
            avg(a, n - 1) / 355,
            avg(a <= 20, n - 1),
            avg(a > 200, n - 1),
            avg(a > 280, n - 1),
        ]
    )


def transitions(x: np.ndarray, n: np.ndarray) -> list[np.ndarray]:
    bins = np.maximum(x - 1, 0) // 71
    pairs = []
    for lag in range(2, 6):
        pair = 5 * bins[:, :-lag] + bins[:, lag:]
        pairs.append(hist(pair, 25, x[:, lag:] > 0) / (n[:, None] - lag))
    triples = 25 * bins[:, :-2] + 5 * bins[:, 1:-1] + bins[:, 2:]
    d = np.diff(x, axis=1)
    turn = d[:, :-1] * d[:, 1:] < 0
    moves = 6 * (abs(d[:, :-1]) * 4 // 355) + 3 * turn + abs(d[:, 1:]) * 3 // 355
    valid = x[:, 2:] > 0
    return [
        np.hstack(pairs),
        hist(triples, 125, valid) / (n[:, None] - 2),
        hist(np.where(valid, moves, 0), 24, valid) / (n[:, None] - 2),
    ]
