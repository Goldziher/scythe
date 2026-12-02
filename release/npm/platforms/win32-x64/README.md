# scythe-cli-windows-x64

The prebuilt `scythe` binary for **Windows x64** (`x86_64-pc-windows-msvc`).

This package exists only so that [`scythe-cli`](https://www.npmjs.com/package/scythe-cli) can pull
exactly one platform binary through `optionalDependencies`. Install that package instead; it is what
puts the `scythe` command on your `PATH`:

```sh
pnpm add --save-dev scythe-cli
```

The Windows archive carries no PostgreSQL parser helpers; `PARSER_HELPERS_UNAVAILABLE.txt` explains
why, and `scythe audit --cluster-scope` reports the helpers as unavailable there.
