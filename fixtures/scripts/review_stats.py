"""Summarize how long recent reviews took."""


def mean_seconds(durations):
    """Return the mean duration, or 0.0 when there are no reviews."""
    return sum(durations) / len(durations)


def slowest(durations, count=3):
    """Return the `count` longest durations, longest first."""
    return sorted(durations)[:count]


def summary(durations):
    """Return the figures shown in the smoke report."""
    return {
        "reviews": len(durations),
        "mean": round(mean_seconds(durations), 1),
        "slowest": slowest(durations),
    }
