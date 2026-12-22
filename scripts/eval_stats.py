#!/usr/bin/env python3
"""Shared statistics for the eval scans (gap G7): flip rate, exact McNemar,
and the `--repeats` validator.

Stdlib-only by construction — both scan scripts (run_eval.py, judge_openjev.py)
are stdlib-only (host rule: nothing installs), so the exact two-sided binomial
is computed from `math.comb`, never scipy. Imported the same way the scans
import each other (`from judge_openjev import resolve_api_key` in run_eval.py):
when run as a script, `sys.path[0]` is `scripts/`; test files insert the
scripts dir into `sys.path` before exec'ing the modules.

Definitions pinned by the test suites:

- flip_rate: `1 - max(count(v)) / len(verdicts)`. All runs agreeing (any
  value) => 0.0 = stable (pass^k: all-runs-agree); empty input => None.
- mcnemar_exact: exact two-sided p = `2 * P(X >= max(b, c))` with
  `X ~ Binomial(b + c, 0.5)`, capped at 1.0; (0, 0) => 1.0. The tail is a
  SUM: e.g. (2, 2) => 2 * 11/16 = 1.375 -> capped 1.0 (symmetric
  discordance is no evidence of change), NOT 2 * C(4,2)/2^4 = 0.75.
"""

import argparse
import math

REPEATS_MIN = 1
REPEATS_MAX = 10
DEFAULT_REPEATS = 3


def flip_rate(verdicts):
    """1 - max(count(v) for v in set(verdicts)) / len(verdicts).

    All runs agreeing (any value) => 0.0 = stable; empty input => None.
    """
    if not verdicts:
        return None
    counts = {}
    for v in verdicts:
        counts[v] = counts.get(v, 0) + 1
    return 1.0 - max(counts.values()) / len(verdicts)


def mcnemar_exact(b, c):
    """Exact two-sided McNemar p-value.

    X ~ Binomial(b + c, 0.5); p = 2 * P(X >= max(b, c)), capped at 1.0.
    (0, 0) => 1.0. Integer arithmetic throughout (math.comb + int/int
    true division), so large case counts neither overflow nor lose
    precision.
    """
    n = b + c
    if n == 0:
        return 1.0
    k = max(b, c)
    tail = sum(math.comb(n, i) for i in range(k, n + 1))
    return min(2 * tail / 2 ** n, 1.0)


def repeat_count(spec):
    """argparse validator for `--repeats`: int in 1..10; 3-5 is the
    measurement band (the course's repeat-scoring prescription)."""
    try:
        value = int(spec)
    except (TypeError, ValueError):
        raise argparse.ArgumentTypeError("--repeats expects an integer")
    if not REPEATS_MIN <= value <= REPEATS_MAX:
        raise argparse.ArgumentTypeError(
            "--repeats must be %d-%d (3-5 is the measurement band)"
            % (REPEATS_MIN, REPEATS_MAX))
    return value