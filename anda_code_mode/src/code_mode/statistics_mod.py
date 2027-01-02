"""Statistics functions backed by native Rust `_stats` numeric fast paths."""

from collections import Counter, namedtuple
import _stats
import math


class StatisticsError(ValueError):
    pass


LinearRegression = namedtuple("LinearRegression", ("slope", "intercept"))


def _require_non_empty(data, name):
    items = data if isinstance(data, (list, tuple)) else list(data)
    if not items:
        raise StatisticsError(f"{name} requires at least one data point")
    return items


def fmean(data, weights=None):
    items = _require_non_empty(data, "fmean")
    if weights is None:
        fast = _stats.mean_fast(items)
        if fast is not None:
            return fast
        return math.fsum(items) / len(items)
    w = weights if isinstance(weights, (list, tuple)) else list(weights)
    if len(w) != len(items):
        raise StatisticsError("all data points must have a weight")
    fast = _stats.fmean_weighted_fast(items, w)
    if fast is not None:
        return fast
    denom = math.fsum(w)
    if denom <= 0:
        raise StatisticsError("total weight must be positive")
    return math.sumprod(items, w) / denom


def mean(data):
    items = _require_non_empty(data, "mean")
    fast = _stats.mean_fast(items)
    if fast is not None:
        return fast
    return math.fsum(items) / len(items)


def geometric_mean(data):
    items = _require_non_empty(data, "geometric_mean")
    logs = []
    for x in items:
        if x <= 0.0 or math.isnan(x):
            raise StatisticsError("geometric mean requires a non-empty dataset containing positive numbers")
        logs.append(math.log(x))
    return math.exp(math.fsum(logs) / len(logs))


def harmonic_mean(data, weights=None):
    items = _require_non_empty(data, "harmonic_mean")
    w = [1.0] * len(items) if weights is None else list(weights)
    if len(w) != len(items):
        raise StatisticsError("all data points must have a weight")
    for x, weight in zip(items, w):
        if x < 0 or weight < 0:
            raise StatisticsError("harmonic mean does not support negative values")
    total_w = math.fsum(w)
    if total_w <= 0:
        raise StatisticsError("Sum of weights must be greater than zero")
    if any(x == 0 and weight > 0 for x, weight in zip(items, w)):
        return 0
    return total_w / math.fsum(weight / x for x, weight in zip(items, w) if weight > 0)


def median(data):
    items = _require_non_empty(data, "median")
    fast = _stats.median_fast(items, 0)
    if fast is not None:
        return fast
    items = sorted(items)
    n = len(items)
    mid = n // 2
    return items[mid] if n % 2 == 1 else (items[mid - 1] + items[mid]) / 2


def median_low(data):
    items = _require_non_empty(data, "median_low")
    fast = _stats.median_fast(items, 1)
    if fast is not None:
        return fast
    items = sorted(items)
    n = len(items)
    return items[n // 2] if n % 2 == 1 else items[n // 2 - 1]


def median_high(data):
    items = _require_non_empty(data, "median_high")
    fast = _stats.median_fast(items, 2)
    if fast is not None:
        return fast
    items = sorted(items)
    return items[len(items) // 2]


def multimode(data):
    counts = Counter(data).most_common()
    if not counts:
        return []
    top = counts[0][1]
    return [val for val, count in counts if count == top]


def mode(data):
    modes = multimode(data)
    if not modes:
        raise StatisticsError("no mode for empty data")
    return modes[0]


def _ss(items, mu=None):
    fast = _stats.ss_fast(items, mu)
    if fast is not None:
        return fast
    if mu is None:
        c = mean(items)
        total = math.fsum((x - c) ** 2 for x in items)
        err = math.fsum(x - c for x in items)
        return max(0.0, total - (err * err) / len(items))
    # Explicit mu/xbar: never subtract the sample-mean compensation term.
    return max(0.0, math.fsum((x - mu) ** 2 for x in items))


def pvariance(data, mu=None):
    items = _require_non_empty(data, "pvariance")
    return _ss(items, mu) / len(items)


def variance(data, xbar=None):
    items = data if isinstance(data, (list, tuple)) else list(data)
    if len(items) < 2:
        raise StatisticsError("variance requires at least two data points")
    return _ss(items, xbar) / (len(items) - 1)


def pstdev(data, mu=None):
    return math.sqrt(pvariance(data, mu))


def stdev(data, xbar=None):
    return math.sqrt(variance(data, xbar))


def quantiles(data, *, n=4, method="exclusive"):
    if n < 1:
        raise StatisticsError("n must be at least 1")
    items = data if isinstance(data, (list, tuple)) else list(data)
    ld = len(items)
    if ld < 2:
        raise StatisticsError("must have at least two data points")
    if method not in ("inclusive", "exclusive"):
        raise ValueError(f"unknown method: {method!r}")
    fast = _stats.quantiles_fast(items, n, method == "inclusive")
    if fast is not None:
        return fast
    items = sorted(items)
    if method == "inclusive":
        m = ld - 1
        result = []
        for i in range(1, n):
            j, delta = divmod(i * m, n)
            result.append((items[j] * (n - delta) + items[j + (1 if delta else 0)] * delta) / n)
        return result
    m = ld + 1
    result = []
    for i in range(1, n):
        j = i * m // n
        j = 1 if j < 1 else ld - 1 if j > ld - 1 else j
        delta = i * m - j * n
        result.append((items[j - 1] * (n - delta) + items[j] * delta) / n)
    return result


def covariance(x, y):
    xs = x if isinstance(x, (list, tuple)) else list(x)
    ys = y if isinstance(y, (list, tuple)) else list(y)
    if len(xs) != len(ys):
        raise StatisticsError("covariance requires that both inputs have same number of data points")
    if len(xs) < 2:
        raise StatisticsError("covariance requires at least two data points")
    fast = _stats.bivariate_fast(xs, ys)
    if fast is not None:
        _, _, _, _, sxy, n = fast
        return sxy / (n - 1)
    xbar, ybar = mean(xs), mean(ys)
    return math.fsum((xi - xbar) * (yi - ybar) for xi, yi in zip(xs, ys)) / (len(xs) - 1)


def correlation(x, y):
    xs = x if isinstance(x, (list, tuple)) else list(x)
    ys = y if isinstance(y, (list, tuple)) else list(y)
    if len(xs) != len(ys):
        raise StatisticsError("correlation requires that both inputs have same number of data points")
    if len(xs) < 2:
        raise StatisticsError("correlation requires at least two data points")
    fast = _stats.bivariate_fast(xs, ys)
    if fast is not None:
        _, _, sxx, syy, sxy, _ = fast
        if sxx == 0 or syy == 0:
            raise StatisticsError("at least one of the inputs is constant")
        return max(-1.0, min(1.0, sxy / math.sqrt(sxx * syy)))
    xbar, ybar = mean(xs), mean(ys)
    sxx = _ss(xs, xbar)
    syy = _ss(ys, ybar)
    if sxx == 0 or syy == 0:
        raise StatisticsError("at least one of the inputs is constant")
    sxy = math.fsum((xi - xbar) * (yi - ybar) for xi, yi in zip(xs, ys))
    return max(-1.0, min(1.0, sxy / math.sqrt(sxx * syy)))


def linear_regression(x, y, *, proportional=False):
    xs = x if isinstance(x, (list, tuple)) else list(x)
    ys = y if isinstance(y, (list, tuple)) else list(y)
    if len(xs) != len(ys):
        raise StatisticsError("linear regression requires that both inputs have same number of data points")
    if len(xs) < 2:
        raise StatisticsError("linear regression requires at least two data points")
    if proportional:
        sxx = math.fsum(xi * xi for xi in xs)
        if sxx == 0:
            raise StatisticsError("x is constant")
        slope = math.sumprod(xs, ys) / sxx
        return LinearRegression(slope, 0.0)
    fast = _stats.bivariate_fast(xs, ys)
    if fast is not None:
        xbar, ybar, sxx, _, sxy, _ = fast
        if sxx == 0:
            raise StatisticsError("x is constant")
        slope = sxy / sxx
        return LinearRegression(slope, ybar - slope * xbar)
    xbar, ybar = mean(xs), mean(ys)
    sxx = _ss(xs, xbar)
    if sxx == 0:
        raise StatisticsError("x is constant")
    sxy = math.fsum((xi - xbar) * (yi - ybar) for xi, yi in zip(xs, ys))
    slope = sxy / sxx
    return LinearRegression(slope, ybar - slope * xbar)
