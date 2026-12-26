"""Ranking (port of shared/shared-detector.ts `rankSharedNumbers`, `baseline`, `nearest`, `calibrateRanking`)."""

from __future__ import annotations

import math
from collections.abc import Sequence
from typing import Any

import numpy as np

from ._features import (
    POSITIONAL_WEIGHTS,
    frequency_features,
    positional_features,
)
from ._rerank import Shortlist
from ._sequence import padded

Vector = np.ndarray

_BLOCK_SCALES = (math.sqrt(0.75), math.sqrt(0.25))
_NEAREST = 7


def _norm(a: Vector) -> Vector:
    return a / max(math.sqrt(a @ a), 1e-12)


def _z(a: Vector, axis: int = -1) -> Vector:
    """Standardizes along `axis` with the population deviation."""
    m = a.mean(axis=axis, keepdims=True)
    s = np.maximum(np.sqrt(((a - m) ** 2).mean(axis=axis, keepdims=True)), 1e-12)
    return (a - m) / s


def _subtract(v: Vector, basis: np.ndarray) -> Vector:
    """Projects out every basis row, with all coefficients taken from the original `v`."""
    return v - (basis @ v) @ basis


def _matrix(rows: Sequence[Vector]) -> np.ndarray:
    return np.array(rows, dtype=np.float64).reshape(len(rows), -1)


def _params(params: Sequence[dict[str, Any]]) -> list[tuple[Vector, Vector]]:
    return [(np.asarray(p["mean"]), np.asarray(p["scale"])) for p in params]


def _calibration_tau(detector: dict[str, Any]) -> float | None:
    """The ranking temperature when the calibration is bound to this ranker, else None."""
    head = detector.get("calibration")
    binding = head.get("binding") if isinstance(head, dict) else None
    if not isinstance(binding, dict):
        return None
    shortlist_tau = "transition_tau" if detector.get("rerank_version") == 2 else "rerank_tau"
    tau = head.get(shortlist_tau if "rerank" in detector else "tau")
    model_ids = detector.get("model_ids")
    bound_ids = binding.get("model_ids")
    if (head.get("schema") != "shared-confidence-v2" or head.get("method") != "ranking-temperature"
            or not isinstance(tau, (int, float)) or isinstance(tau, bool) or not math.isfinite(tau)
            or tau < 0.001 or tau > 1000
            or binding.get("base_sha256") != detector.get("base_sha256")
            or binding.get("reference_sha256") != detector.get("source_reference_sha256")
            or not isinstance(bound_ids, list) or not isinstance(model_ids, list)
            or len(bound_ids) != len(model_ids) or bound_ids != model_ids):
        return None
    return tau


class Ranker:
    """The decoded ranker as NumPy matrices, with the reference row norms precomputed."""

    def __init__(self, detector: dict[str, Any]):
        r = detector["ranker"]
        self.model_ids: list[str] = detector["model_ids"]
        self.head_params = _params(r["head_params"])
        self.full_params = _params(r["full_params"])
        self.lda_weights = _matrix(r["lda_weights"])
        self.lda_bias = np.asarray(r["lda_bias"])
        # All references in one matrix. `slots[m, j]` is the row of the model's j-th reference; models with fewer
        # references than the largest pad with row 0 and are masked out.
        references = [_matrix(rows) for rows in r["references"]]
        self.references = np.concatenate(references)
        self.reference_norms = np.einsum("ij,ij->i", self.references, self.references)
        sizes = np.array([len(rows) for rows in references])
        offsets = np.concatenate([[0], np.cumsum(sizes)[:-1]])
        columns = np.arange(sizes.max())
        self.valid = columns < sizes[:, None]
        self.slots = np.where(self.valid, offsets[:, None] + columns, 0)
        self.nearest_counts = np.minimum(_NEAREST, sizes)
        h, o = r["bank"]["hellinger"], r["bank"]["ordered_blocks"]
        self.h = (np.asarray(h["feature_mean"]), np.asarray(h["feature_scale"]), _matrix(h["nuisance_basis"]),
                  _matrix(h["centroids"]))
        self.o = (np.asarray(o["feature_mean"]), np.asarray(o["feature_scale"]), _matrix(o["nuisance_basis"]),
                  _matrix(o["centroids"]))
        self.environment_centroids = np.stack([_matrix(rows) for rows in o["environment_centroids"]])
        self.blend = (r["blend"]["frequency"], r["blend"]["positional"])
        positional = r["positional"]
        self.positional_params = _params(positional["params"])
        self.positional_scales = np.sqrt(POSITIONAL_WEIGHTS)
        self.positional_weights = _matrix(positional["weights"])
        self.positional_bias = np.asarray(positional["bias"])
        self.tau = _calibration_tau(detector)
        refs = detector.get("rerank")
        self.shortlist = Shortlist(refs, detector.get("rerank_version") == 2) if refs is not None else None

    @staticmethod
    def _project(parts: list[np.ndarray], params, weights) -> np.ndarray:
        projected = []
        for block, (mean, scale), weight in zip(parts, params, weights):
            z = (block - mean) / scale
            length = np.maximum(np.linalg.norm(z, axis=1, keepdims=True), 1e-12)
            projected.append(z / length * weight)
        return np.hstack(projected)

    def _nearest(self, x: np.ndarray) -> np.ndarray:
        """For each row of `x` and each model, the mean of the 7 smallest squared distances to its references."""
        xx = np.einsum("ij,ij->i", x, x)
        distances = np.maximum(0, xx[:, None] + self.reference_norms - 2 * (x @ self.references.T))
        padded = np.where(self.valid, distances[:, self.slots], np.inf)
        if padded.shape[-1] > _NEAREST:
            padded = np.partition(padded, _NEAREST - 1, axis=-1)[..., :_NEAREST]
        return np.where(np.isfinite(padded), padded, 0).sum(axis=-1) / self.nearest_counts

    def _baseline(self, h: np.ndarray, o: np.ndarray) -> Vector:
        h_mean, h_scale, h_basis, h_centroids = self.h
        o_mean, o_scale, o_basis, o_centroids = self.o
        h_unit = _norm(_subtract((h - h_mean) / h_scale, h_basis))
        marginal = h_centroids @ h_unit
        o_centered = (o - o_mean) / o_scale
        templates = (self.environment_centroids @ _norm(o_centered)).max(axis=0)
        nuisance = o_centroids @ _norm(_subtract(o_centered, o_basis))
        ordered = _z(0.5 * _z(templates) + 0.5 * _z(nuisance))
        return 0.5 * _z(marginal) + 0.5 * ordered

    def rank(self, replies: Sequence[Sequence[int]]) -> Vector:
        # The result is checked for non-finite values below. Some NumPy builds on macOS Accelerate also raise
        # spurious floating-point warnings in matmul.
        with np.errstate(all="ignore"):
            x, n = padded(replies)
            positional = positional_features(x, n)
            heads = frequency_features(x[:, :128], np.minimum(n, 128))
            ranking = self._rank(heads, positional)
            if self.shortlist is not None and len(n) == 3 and n.min() >= 80:
                self.shortlist.adjust(ranking, x, n, positional)
        if not np.isfinite(ranking).all():
            raise ValueError("The ranking produced a non-finite value.")
        return ranking

    def _rank(self, prefixes: list[np.ndarray], parts: list[np.ndarray]) -> Vector:
        heads = self._project(prefixes, self.head_params, _BLOCK_SCALES)
        lda = _z(heads @ self.lda_weights.T + self.lda_bias)
        l = _z(lda.mean(axis=0))
        full = self._project(parts[:2], self.full_params, _BLOCK_SCALES)
        near = _z(np.median(-self._nearest(full), axis=0))
        base = _z(np.mean([self._baseline(h, o) for h, o in zip(*parts[:2])], axis=0))
        frequency = _z(0.5 * l + 0.25 * near + 0.25 * base)
        features = self._project(parts, self.positional_params, self.positional_scales)
        positional = _z(_z(features @ self.positional_weights.T + self.positional_bias).mean(axis=0))
        return self.blend[0] * frequency + self.blend[1] * positional

    def calibrate(self, ranking: Vector) -> Vector | None:
        """Closed-set probabilities from the calibration bound to this ranker; None when none matches."""
        if self.tau is None or len(ranking) != len(self.model_ids):
            return None
        logits = self.tau * ranking
        weights = np.exp(logits - logits.max())
        return weights / weights.sum()
