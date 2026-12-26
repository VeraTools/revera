"""Summaries of review durations for the fixture reports."""


def mean_seconds(durations):
    """Average duration in seconds; 0.0 when there are no reviews."""
    count = len(durations)
    return sum(durations) / count if count else 0.0


def slowest(durations, count):
    """The `count` longest durations, longest first."""
    return sorted(durations, reverse=True)[:count]


def summary(durations):
    return {
        "reviews": len(durations),
        "mean_seconds": mean_seconds(durations),
        "slowest": slowest(durations, 3),
    }
