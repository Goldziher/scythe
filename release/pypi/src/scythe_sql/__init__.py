"""PyPI package for the scythe CLI.

Each platform wheel carries the prebuilt ``scythe`` binary and its PostgreSQL
parser helpers; the ``py3-none-any`` fallback wheel downloads the binary on
first run. See :mod:`scythe_sql.cli` for the entry point.
"""

__version__ = "0.0.0"
