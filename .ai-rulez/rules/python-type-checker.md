---
type: Decision
title: Python Type Checker
x-ai-rulez:
  kind: rule
  id: python-type-checker
  metadata:
    priority: high
---

Python type checking in this repository is **pyrefly**. Do not use, install, configure, or add CI steps for `mypy` — this overrides the `mypy --strict` phrasing inherited from the built-in Python conventions baseline, which names its type checker only as an example.

Invoke pyrefly directly (`pyrefly check -p strict`), not through `poly lint`: since poly 0.39.0 its only Python type checker is ty.

Use the `strict` preset. Under pyrefly's default `basic` preset a wrong return-type annotation goes unreported, which was confirmed by injecting one into generated output; `-p strict` catches it. A type-check step running under `basic` is close enough to no step at all to be misleading.

The rest of the built-in Python conventions are unchanged: `ruff` for formatting and linting at zero warnings, `bandit` for SAST, `pytest` with `pytest-cov`, `uv` with a committed `uv.lock`, and `pip-audit` for dependency CVEs.
