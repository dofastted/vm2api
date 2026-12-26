"""Number parsing and feature blocks (port of shared/fingerprint-core.js and shared/positional.ts)."""

from __future__ import annotations

import re
from functools import lru_cache

import numpy as np
from numpy.lib.stride_tricks import sliding_window_view

from ._sequence import avg, hist, mask

VALUE_MIN = 1
VALUE_MAX = 355
DIMENSION = VALUE_MAX - VALUE_MIN + 1
ALPHA = 0.5

# ASCII digits only: `\d` is Unicode in Python `re`.
_DIGITS = re.compile(r"[0-9]+")
_SIGNED = re.compile(r"-?[0-9]+")


def _value(digits: str) -> int:
    """The numeric value of a digit run, or -1 when it has more than three significant digits."""
    if len(digits) > 3:
        digits = digits.lstrip("0")
        if len(digits) > 3:
            return -1
    return int(digits) if digits else 0


@lru_cache(maxsize=4096)
def _has_letter(separator: str) -> bool:
    # Replies reuse a few separators, so the per-character test is cached.
    return any(c.isalpha() for c in separator)


def parse_numbers(text: str) -> list[int]:
    """The numbers 1 to 355 of the longest run in a reply; letters between numbers split runs."""
    text = str(text)
    best: list[int] = []
    current: list[int] = []
    previous_end = 0
    for match in _DIGITS.finditer(text):
        start = match.start()
        if current and start > previous_end and _has_letter(text[previous_end:start]):
            if len(current) > len(best):
                best = current
            current = []
        value = _value(match.group())
        if VALUE_MIN <= value <= VALUE_MAX:
            current.append(value)
        previous_end = match.end()
    return current if len(current) > len(best) else best


def raw_out_of_range_count(text: str) -> int:
    count = 0
    for match in _SIGNED.finditer(text):
        digits = match.group()
        if digits[0] == "-":
            count += 1
        else:
            value = _value(digits)
            if value == 0 or value < 0 or value > VALUE_MAX:
                count += 1
    return count


Vector = np.ndarray


def frequency_features(x: np.ndarray, n: np.ndarray) -> list[Vector]:
    """Smoothed Hellinger histograms for each full reply, its quarters and last digits."""
    h = hist(x, DIMENSION + 1)[:, 1:] + ALPHA
    base, extra = np.divmod(n, 4)
    sizes = base[:, None] + (np.arange(4) < extra[:, None])
    cuts = sizes.cumsum(1)
    pos = np.arange(x.shape[1])
    quarter = sum(pos >= stop[:, None] for stop in cuts[:, :3].T)
    bins = 16 * quarter + np.maximum(x - 1, 0) * 16 // DIMENSION
    blocks = hist(bins, 64, x > 0).reshape(len(n), 4, 16) + ALPHA
    digits = hist(x % 10, 10, x > 0) + ALPHA
    blocks /= blocks.sum(2, keepdims=True)
    digits /= digits.sum(1, keepdims=True)
    ordered = np.column_stack([blocks.reshape(len(n), -1), digits])
    return [np.sqrt(h / h.sum(1, keepdims=True)), np.sqrt(ordered)]


# Positional features. Block order is part of the detector format.
POSITIONAL_WEIGHTS = (0.6, 0.15, 0.125, 0.125)
_CENTRES = 1 + np.arange(24) * 354 / 23
_LAGS = (1, 2, 3, 5, 8, 13, 21, 34)


# Cache the basis values for all 355 integers. Row zero is padding.
_VALUES = np.arange(1, 356)
_POSITION_BASIS = np.vstack(
    [
        np.zeros(34),
        np.column_stack(
            [
                np.exp(-0.5 * ((_VALUES[:, None] - _CENTRES) / 20) ** 2),
                _VALUES[:, None] % 10 == np.arange(10),
            ]
        ),
    ]
)


def _position_kernel(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    t = (np.arange(x.shape[1]) + 0.5) * 2 / n[:, None] - 1
    basis = np.stack([t, 0.5 * (3 * t * t - 1), 0.5 * (5 * t * t * t - 3 * t)], axis=2)
    # Sum weights by value first to avoid materializing 34 kernels per position.
    weights = np.stack([hist(x, 356, col) for col in basis.transpose(2, 0, 1)], axis=2)
    projected = _POSITION_BASIS.T @ weights
    return projected.reshape(len(n), -1) / n[:, None]


def _centred_transitions(symbols: np.ndarray, n: np.ndarray, bins: int) -> np.ndarray:
    cells = symbols[:, :-1] * bins + symbols[:, 1:]
    counts = hist(cells, bins * bins, mask(n - 1, cells.shape[1])) + 0.5
    joint = (counts / (n[:, None] - 1 + 0.5 * bins * bins)).reshape(len(n), bins, bins)
    return (joint - joint.sum(2)[:, :, None] * joint.sum(1)[:, None, :]).reshape(len(n), -1)


def _sequence_features(x: np.ndarray, n: np.ndarray) -> np.ndarray:
    centered = x - avg(x, n)[:, None]
    s = centered / np.maximum(np.sqrt(avg(centered * centered, n)), 1)[:, None]
    out = []
    for lag in _LAGS:
        d = x[:, lag:] - x[:, :-lag]
        a = abs(d)
        out.extend(avg(v, n - lag) for v in (s[:, lag:] * s[:, :-lag], a / 355, d > 0, d == 0, a <= 5, a <= 20))
    out.append(_centred_transitions(np.maximum(x - 1, 0) * 8 // 355, n, 8))
    out.append(_centred_transitions(x % 10, n, 10))
    delta = np.diff(x, axis=1)
    step = abs(np.diff(s, axis=1))
    out.extend(
        [
            avg(np.sign(delta[:, 1:]) == np.sign(delta[:, :-1]), n - 2),
            avg(delta[:, 1:] == delta[:, :-1], n - 2),
            avg(delta % 10 == 0, n - 1),
            avg(step > 1, n - 1),
            avg(step > 2, n - 1),
        ]
    )
    buckets = np.maximum(x - 1, 0) * 16 // 355
    for width in (4, 8, 16):
        z = np.sort(sliding_window_view(buckets, width, axis=1), axis=2)
        distinct = 1 + np.count_nonzero(np.diff(z, axis=2), axis=2)
        out.append(avg(distinct / width, n - width + 1))
    return np.column_stack(out)


def positional_features(x: np.ndarray, n: np.ndarray) -> list[Vector]:
    """Compute the four positional blocks for a batch of variable-length replies."""
    return [*frequency_features(x, n), _position_kernel(x, n), _sequence_features(x, n)]
