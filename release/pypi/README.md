# scythe-sql

PyPI package for [scythe](https://github.com/Goldziher/scythe), the polyglot SQL-to-code generator.

```bash
pip install scythe-sql
scythe --version
```

## How the binary gets here

1. **Platform wheel (primary).** Each release publishes one wheel per platform with the full release
   archive inside -- the `scythe` binary, the `scythe-pg15-parser`/`scythe-pg18-parser` helpers,
   `pg-parser-manifest.json` and the notices. pip installs it with no further download (it works
   offline and in sandboxes), and the wheel hash pip verifies covers the binaries:

   | Platform | Wheel tag |
   | --- | --- |
   | macOS (Apple silicon) | `macosx_11_0_arm64` |
   | Linux arm64 (glibc 2.28+) | `manylinux_2_28_aarch64` |
   | Linux x64 (glibc 2.28+) | `manylinux_2_28_x86_64` |
   | Windows x64 | `win_amd64` |

   The helpers sit beside the binary inside the wheel, because
   `scythe audit --cluster-scope` locates them there.

2. **Download (fallback).** On any other host pip picks the pure-Python `py3-none-any` wheel, which
   carries no binary: the first run downloads the release archive for the host from GitHub
   (verifying its SHA-256 checksum) into `~/.cache/scythe/<version>/`. Set `SCYTHE_BINARY` to use a
   binary you already have.

There is no source distribution. The console script never writes into `site-packages`, so the
fallback works under read-only installs, containers, and `pip install --user`.

## Supported platforms

- Linux x64 / arm64 (glibc only -- musl/Alpine is not supported; use `cargo install scythe-cli`)
- macOS arm64 (Apple silicon). Intel Macs have no prebuilt binary since 0.23.0; use `cargo install scythe-cli`
- Windows x64 (Windows on ARM64 falls back to the x64 binary via emulation)

## Environment variables

- `SCYTHE_BINARY` -- absolute path to a `scythe` binary to use instead of the packaged or downloaded
  one.
- `SCYTHE_SKIP_DOWNLOAD=1` -- never download; fail if no cached or PATH binary is available.
- `SCYTHE_CACHE_DIR` -- override the cache root used by the download fallback.
- `PIP_CERT` / `REQUESTS_CA_BUNDLE` / `SSL_CERT_FILE` -- custom CA bundle for the download fallback.

Proxy configuration (`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`) is honoured natively via
`urllib.request`.
