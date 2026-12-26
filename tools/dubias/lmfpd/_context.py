"""Cross-answer descriptors shared by all candidates in a shortlist."""

from __future__ import annotations

import numpy as np
from numpy.lib.stride_tricks import sliding_window_view as windows

from ._sequence import avg, hist, mask, std, turns, window_stats


def _shape(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    d = np.diff(x, axis=1)
    a, t = abs(d), turns(d)
    unique = (hist(x, 356)[:, 1:] > 0).sum(1)
    return np.column_stack(
        [
            avg(x, n),
            std(x, n),
            avg(x <= 22, n),
            avg(x >= 334, n),
            avg(x < 100, n),
            avg(x % 2 == 1, n),
            avg(x % 10 == 0, n),
            avg(x % 10 == 5, n),
            (n - unique) / n,
            avg(a, n - 1),
            std(a, n - 1),
            avg(a <= 20, n - 1),
            avg(a >= 200, n - 1),
            avg(a >= 280, n - 1),
            avg(t, n - 2),
            avg(t[:, :-1] * t[:, 1:] > 0, n - 3),
            avg(a % 10 == 0, n - 1),
            avg(a % 2 == 0, n - 1),
        ]
    )


def describe(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    """Variation in shape, quantiles, spacing and drift across three answers."""
    out = [_shape(x, n)]
    ordered = np.sort(np.where(x, x, 356), axis=1)
    q = np.array([0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 0.75, 0.90, 0.95, 0.975, 0.99])
    loc = (n[:, None] - 1) * q
    lower = np.take_along_axis(ordered, loc.astype(int), axis=1)
    upper = np.take_along_axis(ordered, np.ceil(loc).astype(int), axis=1)
    out.append(lower + (loc % 1) * (upper - lower))
    for k in (5, 10, 20, 40, 80):
        out.extend([avg(x <= k, n), avg(x > 355 - k, n)])
    out.extend([std(x, n), avg(abs(x - 178), n), avg((x - 178.0) ** 4, n)])
    small = x.astype(np.int16)
    for w in (2, 4, 8, 16, 32):
        z = windows(small, w + 1, axis=1)
        delta = np.subtract(z[:, :, :w].transpose(2, 0, 1), small[:, w:], order="C")
        near = np.minimum(50, abs(delta).min(0))
        means, spread = window_stats(x, w + 1)
        gaps = np.diff(np.sort(z, axis=2), axis=2)
        m = n - w
        out.extend(
            [
                avg(near, m),
                std(near, m),
                avg(near <= 2, m),
                avg(near <= 10, m),
                avg(near <= 20, m),
                avg(gaps.min(2), m),
                avg(gaps.max(2), m),
                avg(spread, m),
                std(means, m),
            ]
        )

    # Four consecutive ranges. Short sequences use quarters instead.
    cuts = [
        np.where(n >= 163, bound, i * (n // 4) + np.minimum(i, n % 4))
        for i, bound in enumerate((32, 96, n - 64), 1)
    ]
    segments = []
    for left, right in zip([np.zeros_like(n), *cuts], [*cuts, n]):
        length = right - left
        pos = np.arange(length.max())
        part = x[np.arange(len(n))[:, None], np.minimum(left[:, None] + pos, x.shape[1] - 1)]
        segments.append(_shape(np.where(mask(length, len(pos)), part, 0), length))
    out.extend([segments[0] - segments[3], segments[1] - segments[2]])
    return np.column_stack(out).reshape(-1, 3, 123).std(1, keepdims=True)


def overlap(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    """Compare all three pairs of prefixes without comparing padding."""
    left = np.arange(len(n))
    right = (left // 3) * 3 + np.tile([1, 2, 0], len(n) // 3)
    out = []
    for k in (16, 48, 96, 160, 999):
        a = x[:, :k]
        b = a[right]
        u = np.minimum(n, k)
        v = u[right]
        m = np.minimum(u, v)
        f = hist(a, 356)[:, 1:]
        g = f[right]
        out.extend(
            [
                avg(a == b, m),
                avg(abs(a - b) <= 20, m),
                (f * g).sum(1) / (u * v),
                np.minimum(f, g).sum(1) / m,
                ((f > 0) & (g > 0)).sum(1) / ((f + g) > 0).sum(1),
            ]
        )
    return np.column_stack(out).reshape(-1, 3, 25)
