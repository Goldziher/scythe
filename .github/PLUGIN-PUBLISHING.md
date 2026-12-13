# Plugin distribution

The `publish.yaml` release workflow distributes the plugins once the GitHub release is complete, on a tag push and on a dispatch for an existing tag. The plugin jobs check out the workflow's own commit and require its plugin version to match the release tag. GitHub marketplace indexes pin that commit; archives attach to the release. To publish missing plugin versions of an existing release, dispatch `publish.yaml` with its tag: channels that already carry the version are skipped. For an older tag, dispatch from a ref whose plugin version matches that tag; the release verification also runs from the workflow's commit, so a tag that predates the current release scripts still completes.

Three distribution jobs must succeed: GitHub archives, npm OpenCode/Pi, and a Hermes wheel on PyPI. Each registry job checks versions, public exports and native plugin freshness before invoking the idempotent publisher. Published versions are skipped by the shared publisher; they are never overwritten. The workflow's channel check rejects failed, cancelled or skipped plugin jobs.

| Distribution | Package | Required GitHub trusted-publisher claims |
| --- | --- | --- |
| npm | `@goldziher/opencode-scythe` | Owner `Goldziher`, repository `scythe`, workflow `publish.yaml`, environment unset |
| PyPI | `scythe-hermes-plugin` | Owner `Goldziher`, repository `scythe`, workflow `publish.yaml`, environment `pypi` |

Both registry jobs use GitHub-hosted runners and `id-token: write`; credentials are obtained through OIDC. Configure the `pypi` GitHub environment and the registry-side trust records before dispatching publication. The workflow verifies actual npm tarball resources and builds the wheel with the normalized PEP 440 version derived from the release tag.

The registry APIs returned HTTP 404 for both package names on 2026-10-14. This means the packages are not currently available from those public endpoints; it does not prove their names are reserved for this account. Use the verified local generated packages until registry enrollment and the first publication are complete.

For npm, an authorized maintainer must establish ownership of the package/scope and configure its package-settings trusted publisher with the exact claims above; confirm the initial package-creation/authentication procedure in the current account before the first dispatch. This audit does not publish an initial version or configure a registry account. [npm trusted-publishing documentation](https://docs.npmjs.com/trusted-publishers/) describes the claims and supported runners.

For the new PyPI project, register a pending trusted publisher under the account's Publishing page using the project name and claims above. It creates the project on first authorized publication and does not reserve the name beforehand. [PyPI pending-publisher documentation](https://docs.pypi.org/trusted-publishers/creating-a-project-through-oidc/) explains that setup.

Do not manually modify generated npm or wheel manifests. Change native `plugin/.ai-rulez` authoring, regenerate and export with `mise run plugin:generate`, then verify and review the resulting committed artifacts before dispatching.
