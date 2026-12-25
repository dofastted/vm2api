"""Native NumPy implementation of the shortlist kernel in sdk/rust/src/rerank."""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
from threading import Lock

import numpy as np

from . import _context, _sequence
from ._features import positional_features

Blocks = list[np.ndarray]


def _features(x: np.ndarray, n: np.ndarray, positional: Blocks, transitions: bool) -> Blocks:
    """Return one (groups, rows, features) tensor per block. Each group has three replies."""
    occ = _sequence.Occurrences(x, n)
    rows = positional.copy()
    rows.extend(
        [
            occ.recurrence(),
            _sequence.direction(x, n),
            _sequence.ranks(occ.rank, n),
            occ.coverage(x),
            _sequence.placement(x, n),
            _sequence.arithmetic(x, n),
            _sequence.motion(x, occ.midrank, n),
            _sequence.neighborhood(x, n),
            occ.novelty(),
            _sequence.variation(x, n),
            _sequence.summary(x, n),
        ]
    )
    blocks = [r.reshape(len(n) // 3, 3, -1) for r in rows]
    blocks.extend([_context.overlap(x, n), _context.describe(x, n)])
    if transitions:
        blocks.extend(r.reshape(len(n) // 3, 3, -1) for r in _sequence.transitions(x, n))
    return blocks


def _unpack(words: np.ndarray) -> list[np.ndarray]:
    """Decode the count followed by length-prefixed triples from the detector."""
    values = np.asarray(words)
    if values.ndim != 1 or not len(values) or not 1 <= values[0] <= 1024 or not np.isfinite(values).all():
        raise ValueError("Invalid shortlist reference groups.")
    numbers = values.astype(np.int64)
    if not np.array_equal(values, numbers):
        raise ValueError("Invalid shortlist reference groups.")
    answers = []
    pos = 1
    for _ in range(3 * numbers[0]):
        if pos >= len(numbers) or not 80 <= numbers[pos] <= len(numbers) - pos - 1:
            raise ValueError("Invalid shortlist answer length.")
        end = pos + 1 + numbers[pos]
        x = numbers[pos + 1 : end]
        if x.min() < 1 or x.max() > 355:
            raise ValueError("Invalid shortlist answer.")
        answers.append(x)
        pos = end
    if pos != len(numbers):
        raise ValueError("Trailing shortlist reference data.")
    return answers


def _pool(values: np.ndarray, center: np.ndarray, scale: np.ndarray) -> np.ndarray:
    z = (values - center) * scale
    norm = np.sqrt(np.einsum("ijk,ijk->ij", z, z))
    z /= np.maximum(norm[:, :, None], 1e-12)
    return z.mean(1)


@dataclass
class _Block:
    center: np.ndarray
    scale: np.ndarray
    pooled: np.ndarray
    weight: float
    radial: bool


class _Fit:
    """Only the cross-kernel vector depends on the query. Cache the reference solve."""

    def __init__(self, candidates: list[Blocks], transitions: bool):
        counts = np.array([len(c[0]) for c in candidates])
        n = int(counts.sum())
        weights = np.repeat(1 / counts, counts)
        self.mass = weights / len(counts)
        normalizer = weights / weights.sum() if transitions else np.full(n, 1 / n)
        prior = np.zeros((n, n))
        local = np.zeros_like(prior)
        self.blocks: list[_Block] = []
        for i, parts in enumerate(zip(*candidates)):
            a = np.concatenate(parts)
            w = normalizer[:, None, None] / a.shape[1]
            center = (w * a).sum((0, 1))
            sd = np.sqrt((w * (a - center) ** 2).sum((0, 1)))
            scale = 1 / np.where(sd < 1e-10, 1, sd)
            p = _pool(a, center, scale)
            radial = 10 <= i <= 14
            if radial:
                weight = 0.2
                local += weight * (p @ p.T)
            else:
                weight = 0.6 * (0.48, 0.12, 0.1, 0.1, 0.2)[i] if i < 5 else 0.4 / (10 if transitions else 7)
                prior += weight * (p @ p.T)
            self.blocks.append(_Block(center, scale, p, weight, radial))
        self.norms = local.diagonal().copy()
        k = 0.75 * prior + 0.25 * np.exp(-np.maximum(0, self.norms[:, None] + self.norms - 2 * local))
        self.center = k @ self.mass
        self.grand = self.center @ self.mass
        root = np.sqrt(weights)
        gram = (k - self.center[:, None] - self.center + self.grand) * root[:, None] * root
        gram.flat[:: n + 1] += 0.1 * gram.trace() / n
        # Solve once for the class indicators instead of once per query.
        labels = np.repeat(np.eye(len(counts)), counts, axis=0)
        try:
            self.coef = root[:, None] * np.linalg.solve(gram, labels * root[:, None])
        except np.linalg.LinAlgError:
            self.coef = np.zeros_like(labels)

    def predict(self, query: Blocks) -> np.ndarray:
        prior = np.zeros_like(self.norms)
        local = np.zeros_like(self.norms)
        norm = 0.0
        for block, values in zip(self.blocks, query):
            x = _pool(values, block.center, block.scale)[0]
            part = block.weight * (block.pooled @ x)
            if block.radial:
                local += part
                norm += block.weight * (x @ x)
            else:
                prior += part
        k = 0.75 * prior + 0.25 * np.exp(-np.maximum(0, self.norms + norm - 2 * local))
        return (k - self.center - k @ self.mass + self.grand) @ self.coef


class Shortlist:
    def __init__(self, references: list[np.ndarray], transitions: bool):
        self.transitions = transitions

        # Both caches are scoped to this detector. Never cache submitted replies.
        cached: dict[int, Blocks] = {}
        lock = Lock()

        def reference(i: int) -> Blocks:
            answers = _unpack(references[i])
            x, n = _sequence.padded(answers)
            return _features(x, n, positional_features(x, n), transitions)

        @lru_cache(maxsize=1)
        def fit(top: tuple[int, ...]) -> _Fit:
            if not 2 <= len(top) <= 4 or any(not len(references[i]) for i in top):
                raise ValueError("Invalid shortlist reference groups.")
            if sum(references[i][0] for i in top) > 1024:
                raise ValueError("Too many shortlist reference groups.")
            with lock:
                missing = [i for i in top if i not in cached]
                # Local deployment runs inside a single-threaded, process-isolated
                # scorer. Use the SDK's serial path for every shortlist size.
                for i in missing:
                    cached[i] = reference(i)
                candidates = [cached[i] for i in top]
            return _Fit(candidates, transitions)

        self._fit = fit

    def adjust(self, scores: np.ndarray, x: np.ndarray, n: np.ndarray, positional: Blocks) -> None:
        top = np.argsort(-scores, kind="stable")[:4]
        fitted = self._fit(tuple(top))
        scores[top] += fitted.predict(_features(x, n, positional, self.transitions))
