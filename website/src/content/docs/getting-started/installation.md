---
title: Installation
description: Install scythe via cargo, npm, pip, Homebrew, from source, or as a pre-commit hook.
---

## Cargo (Rust)

```bash
cargo install scythe-cli
```

`cargo-binstall` is also supported and downloads the prebuilt binary instead of compiling from source:

```bash
cargo binstall scythe-cli
```

## npm (Node.js)

For Node.js projects, install scythe as a pinned dev dependency -- no Rust toolchain required. npm installs the
platform package that matches your host (`scythe-cli-darwin-arm64`, `scythe-cli-linux-x64-gnu`, ...) through
`optionalDependencies`; it contains the prebuilt binary and its parser helpers, so nothing is downloaded at install
time.

```bash
pnpm add --save-dev scythe-cli
pnpm exec scythe --version
```

Supports Linux (x64/arm64, glibc 2.28 or newer), macOS (Apple silicon), and Windows (x64, with x64 emulation on ARM64).
Hosts without a platform package (musl Linux, Windows arm64) fall back to a verified download.
Intel Macs have no prebuilt binary since 0.23.0; use `cargo install scythe-cli` there. See the
[scythe-cli README](https://github.com/Goldziher/scythe/tree/main/release/npm) for supported environment variables
(proxy configuration, `SCYTHE_BINARY`, `SCYTHE_CACHE_DIR`).

## pip (Python)

```bash
pip install scythe-sql
scythe --version
```

pip installs the platform wheel whose tag matches your host; it carries the prebuilt binary and its parser helpers,
so nothing is downloaded. On a host with no matching wheel pip picks the pure-Python fallback wheel, which downloads
the release binary (and verifies its checksum) on the first invocation and caches it. See the
[scythe-sql README](https://github.com/Goldziher/scythe/tree/main/release/pypi) for supported environment variables.

## Homebrew (macOS)

```bash
brew install Goldziher/tap/scythe
```

The formula installs the pre-built Apple silicon binary; no Rust toolchain needed. On an Intel Mac it refuses to
install, so use `cargo install scythe-cli` there.

## From Source

```bash
git clone https://github.com/Goldziher/scythe.git
cd scythe
cargo install --path crates/scythe-cli
```

## GitHub Actions

Use the moving `v0` action to install the latest scythe release, verify its checksum, and add it to
`PATH`:

```yaml
steps:
  - uses: actions/checkout@v4
  - name: Install scythe
    id: scythe
    uses: Goldziher/scythe@v0
  - run: scythe --version
```

`v0` tracks the latest compatible action implementation. By default, the action resolves the latest
scythe GitHub release using `github.token` and caches the installed binary by version, operating
system, and runner architecture. Pin the CLI version independently when reproducibility matters:

```yaml
- name: Install scythe 0.20.1 without caching
  id: scythe
  uses: Goldziher/scythe@v0
  with:
    version: 0.20.1
    cache: false
- run: scythe check
```

The `version` input accepts `0.20.1` or `v0.20.1`; omit it or pass `latest` to resolve the latest
release. Set `github-token` only when the default workflow token cannot read release metadata.

Every download is checked against the release's SHA-256 checksum file before installation. The
action supports native x64 and ARM64 Linux runners and ARM64 macOS runners; on Intel macOS runners it installs only releases before 0.23.0. Windows x64 and ARM64 runners install
the x64 Windows binary; Windows ARM64 therefore requires x64 emulation.

The step exposes these outputs:

| Output | Value |
| --- | --- |
| `version` | Installed version without the `v` prefix |
| `target` | Installed Rust target triple |
| `install-dir` | Directory added to `PATH` |

Reference them through the step id, for example `${{ steps.scythe.outputs.version }}`.

## Prebuilt archives

Every release publishes four archives plus `scythe_<version>_checksums.txt`, which lists the SHA-256
of each one. `cargo binstall`, the npm package, the PyPI package and the GitHub Action all install
from these assets.

| Archive | Platform |
| --- | --- |
| `scythe-x86_64-unknown-linux-gnu.tar.gz` | Linux x64, glibc 2.28 or newer |
| `scythe-aarch64-unknown-linux-gnu.tar.gz` | Linux arm64, glibc 2.28 or newer |
| `scythe-aarch64-apple-darwin.tar.gz` | macOS Apple silicon |
| `scythe-x86_64-pc-windows-msvc.zip` | Windows x64 |

Each archive is built natively on its own runner for its own target. There are no musl, 32-bit, Intel
macOS or Windows ARM64 builds (on an Intel Mac, use `cargo install scythe-cli`); Windows ARM64 runs the x64 zip under emulation.

```bash
version=0.20.1
base="https://github.com/Goldziher/scythe/releases/download/v${version}"
curl -fsSLO "${base}/scythe-x86_64-unknown-linux-gnu.tar.gz"
curl -fsSLO "${base}/scythe_${version}_checksums.txt"
# --ignore-missing: the checksum file covers all four archives, only one was downloaded
sha256sum --check --ignore-missing "scythe_${version}_checksums.txt"
tar -xzf scythe-x86_64-unknown-linux-gnu.tar.gz
./scythe --version
```

The Linux and macOS archives contain, flat at the root: `scythe`, `scythe-pg15-parser`,
`scythe-pg18-parser`, `pg-parser-manifest.json`, `THIRD_PARTY_LICENSES.txt`, `PARSER_PROTOCOL.md`,
`CHANGELOG.md`, `LICENSE` and `README.md`. The two parser helpers are the pinned PostgreSQL 15 and
PostgreSQL 18 grammars that `scythe audit --cluster-scope` executes; keep them in the same directory
as `scythe`, or point `SCYTHE_PG_PARSER_DIR` at them. See the
[cluster-scope gate](/scythe/guide/audit/#cluster-scope-gate).

The Windows zip carries `scythe.exe` and, in place of the two helpers, a
`PARSER_HELPERS_UNAVAILABLE.txt` notice, because upstream libpg_query needs POSIX socket headers
Windows does not provide. Every command works there except `scythe audit --cluster-scope`, which
exits 1 with a missing-helper error instead of running an unchecked gate.

## Pre-commit / prek

If you only need scythe for pre-commit hooks, add it directly to your `.pre-commit-config.yaml`:

```yaml
repos:
  - repo: https://github.com/Goldziher/scythe
    rev: v0.23.0
    hooks:
      - id: scythe-fmt
      - id: scythe-lint
```

See [Pre-commit Hooks](/scythe/guide/pre-commit-hooks/) for all available hooks and configuration.

## Verify Installation

```bash
scythe --version
```
