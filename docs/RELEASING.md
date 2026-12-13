# Releasing

`.github/workflows/publish.yml` publishes every package whose version on
`main` is not on its registry yet. A release is a pull request that raises
the version; merging it publishes. The workflow's header comment describes
its jobs; this file is the procedure around them.

## The packages

| Group | Registry | Packages | Version lives in |
|---|---|---|---|
| `rust` | crates.io | `hoie-database-protocol`, `hoie-database-client`, `hoie-database-engine`, `hoie-database` | `Cargo.toml` (`workspace.package.version`) |
| `typescript` | npm | `@hoie/database-client` | `clients/typescript/package.json` |
| `python` | PyPI | `hoie-database-client` | `clients/python/pyproject.toml` |
| `embedded-node` | npm | `@hoie/database`, and `@hoie/database-<platform>` for `linux-x64-gnu`, `linux-arm64-gnu`, `darwin-x64` and `darwin-arm64` | `bindings/node/package.json` |
| `embedded-python` | PyPI | `hoie-database` | `bindings/python/pyproject.toml` |
| `docker` | Docker Hub | `database:<version>`, `database:<version>-tls` and `database:<version>-cluster` | `Cargo.toml` (`workspace.package.version`) |

All twelve registry packages and the three Docker images move together, on one
version.

The clients in Go, Java, C#, C++ and Swift, the packages that hold the
database under them (`bindings/c`, `bindings/go`, `bindings/java`,
`bindings/csharp`, `bindings/cpp`, `bindings/swift`) and
`@hoie/database-wasm` (`bindings/wasm`) are on the same version, and a
release raises theirs with the rest, but `publish.yml` does not publish
them yet: each is built from the repository, as its README says.

A version has three parts: npm takes no fourth. A prerelease such as
`0.1.1-1` sorts before `0.1.1`, so a range such as `^0.1.1` never picks it,
and npm drops build metadata such as `0.1.1+1`, which then collides with
`0.1.1`.

`.github/workflows/cd.yml` continues to push the floating `:latest`,
`:latest-tls`, `:latest-cluster`, `:sha-<7>`, `:sha-<7>-tls` and
`:sha-<7>-cluster` tags after `ci` passes on `main` whenever a server
build input (`Dockerfile`, `.dockerignore`, `Cargo.toml`, `Cargo.lock`,
`LICENSE`, `bench/Cargo.toml`, `protocol/`, `engine/`, `clients/rust/`,
`server/`, or `.github/workflows/cd.yml`) changed since the revision
carried by the published images; changes outside those paths skip the
image push and deploy. `publish.yml` publishes the immutable semver tags `:<version>`,
`:<version>-tls` and `:<version>-cluster` once per version. The `-cluster`
image is built with `tls,cluster,objects`: one image for a cluster's
servers and routers, whether what they share is a directory or an object
store. It begins with the first version released after it was added: a
version already out, as `0.1.4` was, is not given one from a later commit,
and `:<version>` is pushed last so that a version is out only when all
three of its images are. Both workflows stamp
each image with OCI `org.opencontainers.image.version` and
`org.opencontainers.image.revision` labels.

## Cutting a release

Raise the version from `X` to `Y` in these files:

- `Cargo.toml`: `workspace.package.version`.
- `clients/rust/Cargo.toml`, `engine/Cargo.toml` and `server/Cargo.toml`:
  the `version` of each dependency on another crate of this workspace.
- `bindings/Cargo.toml`: its own version.
- `clients/typescript/package.json`, `bindings/node/package.json`, and the
  four `bindings/node/npm/<platform>/package.json`.
- `clients/python/pyproject.toml`, `__version__` in
  `clients/python/hoie_database_client/__init__.py`, and
  `bindings/python/pyproject.toml`: its version and its
  `hoie-database-client ~= X` dependency.
- `bindings/wasm/package.json`.
- `Version` in `clients/go/doc.go`, and in `bindings/go/go.mod` the
  version of `github.com/hoiekim/database/clients/go` it requires.
- `clients/java/pom.xml`, and `bindings/java/pom.xml`: its version and
  that of the `database-client` it depends on.
- `<Version>` in `clients/csharp/src/Hoie.Database.Client/Hoie.Database.Client.csproj`
  and `bindings/csharp/src/Hoie.Database/Hoie.Database.csproj`.
- The `project(... VERSION X ...)` of `clients/cpp/CMakeLists.txt` and
  `bindings/cpp/CMakeLists.txt`.
- The version in the examples of how to depend on the package, in
  `clients/java/README.md`, `bindings/java/README.md`,
  `clients/swift/README.md` and `bindings/swift/README.md`.

Then regenerate the five lockfiles rather than editing them:

```sh
cargo update --workspace --offline
cargo update --workspace --offline --manifest-path bindings/Cargo.toml
(cd clients/typescript && npm install --package-lock-only --ignore-scripts)
(cd bindings/node && npm install --package-lock-only --ignore-scripts)
(cd bindings/wasm && npm install --package-lock-only --ignore-scripts)
```

That is 32 files, and in the lockfiles only this repository's own packages
change version. `bindings/node` takes the TypeScript client from
`file:../../clients/typescript`, so its lockfile regenerates before the new
client is on npm.

Check before opening the pull request, with the change committed:

```sh
git grep -nF "X" -- ':!*.lock' ':!*package-lock.json' ':!docs/RELEASING.md'   # nothing
cargo metadata --locked --format-version 1 > /dev/null
cargo metadata --locked --format-version 1 --manifest-path bindings/Cargo.toml > /dev/null
cargo publish --dry-run --locked -p hoie-database-protocol -p hoie-database-client -p hoie-database-engine -p hoie-database
```

The last is what the workflow's `rust-test` job runs before anything is
uploaded.

The pull request is also the one the benchmark regression guard runs on
(`.github/workflows/bench.yml`): it sees the version raised in
`Cargo.toml` and measures what is about to be released against
`bench/thresholds.json`, which it does on no other pull request unless
that one is labelled `bench`, and against the last release, built from
its tag beside it. A breach that fails it is of something merged since
the last release; the nightly runs on `main` say which night it came in: each
measures what that day merged, and one after a day that merged nothing
measures `main` against the last release.
A breach of a rival's limit whose figure against the last release is
within the runner's band, what identical builds differ by on CI, is
listed as the runner's, and does not fail it; so is a rate the
runner's disk stalled too unevenly to measure
(`docs/PERFORMANCE.md`, "Running it").

## After the merge

The run on the merge commit starts with `plan`, which prints each group's
version and whether it will publish: every group should say `true`. Each
group then publishes, and the `tag` job tags the commit
`<group>-v<version>` (`rust-v0.1.3`, `embedded-node-v0.1.3`, `docker-v0.1.3`, ...).

**A green run does not prove trusted publishing.** npm and the `rust-publish`
job both fall back to the token without failing when the trusted exchange
doesn't work. Check what each registry recorded for the new version `Y`:

```sh
# npm, for each of the six packages: a trustedPublisher field, not a user account
curl -s https://registry.npmjs.org/@hoie%2fdatabase/Y | jq ._npmUser

# crates.io, for each of the four crates: trustpub_data names this repository and the run
curl -s -A "database release check" https://crates.io/api/v1/crates/hoie-database/Y | jq .version.trustpub_data

# PyPI, for each file: the publisher names publish.yml and its environment
curl -s -H "Accept: application/vnd.pypi.integrity.v1+json" \
  https://pypi.org/integrity/hoie-database/Y/<file>/provenance | jq '.attestation_bundles[0].publisher'

# Docker Hub, for Y, Y-tls and Y-cluster: each tag exists and carries matching OCI labels
curl -s https://hub.docker.com/v2/repositories/<user>/database/tags/Y | jq .name
docker pull <user>/database:Y && docker inspect -f '{{index .Config.Labels "org.opencontainers.image.version"}} {{index .Config.Labels "org.opencontainers.image.revision"}}' <user>/database:Y
```

A PyPI file's name is in `curl -s https://pypi.org/pypi/hoie-database/Y/json | jq -r '.urls[].filename'`.

**A job that never got a runner.** The macOS jobs sometimes end
*cancelled*, annotated "The job was not acquired by Runner of type hosted
even after multiple attempts", and everything that needs them is skipped.
Re-run the failed jobs: "Re-run failed jobs" on the run, or
`gh run rerun <run-id> --failed`. That is safe to repeat. Jobs that
succeeded don't run again, `rust-publish`, `embedded-node-publish` and
`docker-publish` skip a version their registry already has, the PyPI uploads
skip files already there, and `tag` skips a tag that exists.

## Adding a package

- **crates.io and npm** set up trusted publishing only on a package that
  exists, so a new package's first version goes up with the token the
  publish job reads: `CARGO_REGISTRY_TOKEN` for `rust-publish`, `NPM_TOKEN`
  for the npm jobs. Then add a trusted publisher in the package's settings:
  GitHub Actions, repository `hoiekim/database`, workflow `publish.yml`
  (the file name alone), and the environment its publish job names
  (`crates-io` or `npm`). Compare it field by field with a package that
  already works: a mismatch fails as quietly as a missing one.
- **npm** shows a new trusted publisher as "pending validation" until a
  publish goes through it, and one not validated within 48 hours of its
  creation expires. Release within 48 hours of adding one, and check
  `_npmUser` on that release as above.
- **PyPI** takes a project's first upload from a pending publisher, added
  before the first release. It refuses two pending publishers with the
  same repository, workflow and environment, so each PyPI project
  publishes from its own environment: `hoie-database-client` from
  `pypi-client`, `hoie-database` from `pypi`.
