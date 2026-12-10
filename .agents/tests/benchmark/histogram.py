"""微秒级对数分桶直方图 (支持跨进程无损合并)."""

from __future__ import annotations

import math

# 1.05 倍指数边界覆盖 1us ~ 10s
_RATIO = 1.05
_MAX_BUCKETS = 320


def _build_bounds() -> tuple[int, ...]:
    bounds: list[int] = []
    cur = 1.0
    prev = 0
    for _ in range(_MAX_BUCKETS):
        val = max(prev + 1, int(math.ceil(cur)))
        bounds.append(val)
        prev = val
        cur = val * _RATIO
        if val >= 10_000_000:
            break
    return tuple(bounds)


BOUNDS_US: tuple[int, ...] = _build_bounds()
NUM_BUCKETS = len(BOUNDS_US) + 1


class LogHistogram:
    """低开销对数分桶微秒直方图."""

    def __init__(self, buckets: list[int] | None = None, count: int = 0, sum_us: int = 0, max_us: int = 0) -> None:
        self.buckets: list[int] = buckets if buckets is not None else [0] * NUM_BUCKETS
        self.count = count
        self.sum_us = sum_us
        self.max_us = max_us

    def record_us(self, us: int) -> None:
        us = max(1, us)
        lo, hi = 0, len(BOUNDS_US)
        while lo < hi:
            mid = (lo + hi) // 2
            if BOUNDS_US[mid] < us:
                lo = mid + 1
            else:
                hi = mid
        self.buckets[lo] += 1
        self.count += 1
        self.sum_us += us
        if us > self.max_us:
            self.max_us = us

    def avg_us(self) -> float:
        return (self.sum_us / self.count) if self.count > 0 else 0.0

    def percentile(self, q: float) -> float:
        if self.count == 0:
            return 0.0
        target = max(1, int(math.ceil(self.count * min(1.0, max(0.0, q)))))
        acc = 0
        for idx, cnt in enumerate(self.buckets):
            acc += cnt
            if acc >= target:
                upper = BOUNDS_US[idx] if idx < len(BOUNDS_US) else self.max_us
                return float(min(upper, self.max_us))
        return float(self.max_us)

    @classmethod
    def merge(cls, items: list[LogHistogram]) -> LogHistogram:
        merged = cls()
        for h in items:
            merged.count += h.count
            merged.sum_us += h.sum_us
            if h.max_us > merged.max_us:
                merged.max_us = h.max_us
            for i, v in enumerate(h.buckets):
                merged.buckets[i] += v
        return merged
