# scythe-cli

npm package for [scythe](https://github.com/Goldziher/scythe), the polyglot SQL-to-code generator.

```bash
pnpm add --save-dev scythe-cli
pnpm exec scythe --version
```

## How the binary gets here

1. **Platform package (primary).** Each release publishes one package per platform with the full
   release archive inside -- the `scythe` binary, the `scythe-pg15-parser`/`scythe-pg18-parser`
   helpers, `pg-parser-manifest.json` and the notices. `scythe-cli` pulls exactly one of them
   through `optionalDependencies`, so installation needs no download beyond the npm registry, works
   offline and behind a mirror, and the registry's integrity hash covers the binaries:

   | Platform | Package |
   | --- | --- |
   | macOS (Apple silicon) | `scythe-cli-darwin-arm64` |
   | Linux arm64 (glibc) | `scythe-cli-linux-arm64-gnu` |
   | Linux x64 (glibc) | `scythe-cli-linux-x64-gnu` |
   | Windows x64 | `scythe-cli-windows-x64` |

2. **Download (fallback).** On a host no platform package covers -- musl Linux, Windows arm64 --
   the postinstall script downloads the matching archive from the GitHub release, verifies its
   SHA-256 checksum and caches the binary under `~/.cache/scythe/<version>/`
   (`%LOCALAPPDATA%\scythe\cache` on Windows). A failed fallback download never fails `npm install`;
   the `scythe` command then prints how to install the binary.

The `scythe` bin shim execs the resolved binary, forwarding arguments and the exit code. The parser
helpers sit beside the binary, because `scythe audit --cluster-scope` finds them there.

## Supported platforms

- Linux x64 / arm64 (glibc only -- musl/Alpine is not supported; use `cargo install scythe-cli`)
- macOS arm64 (Apple silicon). Intel Macs have no prebuilt binary since 0.23.0; use `cargo install scythe-cli`
- Windows x64 (Windows on ARM64 falls back to the x64 binary via emulation)

## Environment variables

- `SCYTHE_BINARY` -- absolute path to a `scythe` binary to use instead of the packaged or downloaded
  one.
- `SCYTHE_SKIP_DOWNLOAD=1` -- skip the postinstall download entirely.
- `SCYTHE_CACHE_DIR` -- override the cache root used by the download fallback.
- `HTTPS_PROXY` / `npm_config_https_proxy` / `npm_config_proxy` / `NO_PROXY` -- proxy configuration
  for the download fallback.
- `npm_config_cafile` / `NODE_EXTRA_CA_CERTS` -- custom CA bundle for the download fallback.

## Docker

The platform package is installed from the registry like any other dependency, so no separate warm-up
step is needed:

```dockerfile
RUN corepack enable && corepack prepare pnpm@12.16.1 --activate \
    && pnpm add --save-dev scythe-cli && pnpm exec scythe --version
```
