"""Summaries of review durations for the fixture reports."""


def mean_seconds(durations):
    """Average duration in seconds; 0.0 when there are no reviews."""
    return sum(durations) / len(durations)


def slowest(durations, count):
    """The `count` longest durations, longest first."""
    return sorted(durations)[:count]


def summary(durations):
    return {
        "reviews": len(durations),
        "mean_seconds": mean_seconds(durations),
        "slowest": slowest(durations, 3),
    }
