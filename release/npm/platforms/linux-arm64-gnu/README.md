# scythe-cli-linux-arm64-gnu

The prebuilt `scythe` binary and its PostgreSQL parser helpers for **Linux arm64 (glibc)**
(`aarch64-unknown-linux-gnu`).

This package exists only so that [`scythe-cli`](https://www.npmjs.com/package/scythe-cli) can pull
exactly one platform binary through `optionalDependencies`. Install that package instead; it is what
puts the `scythe` command on your `PATH`:

```sh
pnpm add --save-dev scythe-cli
```
