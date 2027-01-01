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
| `wasm` | npm | `@hoie/database-wasm` | `bindings/wasm/package.json` |
| `embedded-c` | GitHub release `embedded-c-v<version>` | `hoie-database-embedded-<version>-<platform>.tar.gz` for the same four platforms: the C library of `bindings/c`, static, and its header | `bindings/Cargo.toml` (`workspace.package.version`) |
| `java` | Maven Central | `kim.hoie:database-client`, `kim.hoie:database` (with the JNI library of each platform inside) | `clients/java/pom.xml`, `bindings/java/pom.xml` |
| `csharp` | NuGet | `Hoie.Database.Client`, `Hoie.Database` (with the C library of each platform under `runtimes/<rid>/native`) | the `<Version>` of each `.csproj` |
| `go` | tags | `github.com/hoiekim/database/clients/go` and `.../bindings/go`, at the tags `clients/go/v<version>` and `bindings/go/v<version>` | `Version` in `clients/go/doc.go` |
| `swift` | a tag | the package of `Package.swift`, at the tag `<version>` | `Cargo.toml` (`workspace.package.version`) |
| `cpp` | a tag | `clients/cpp` and `bindings/cpp`, fetched from the source at the tag `cpp-v<version>` | `clients/cpp/CMakeLists.txt`, `bindings/cpp/CMakeLists.txt` |

Every package moves together, on one version.

Go and SwiftPM take a version from a tag, and the C++ packages are built
from their source at theirs, so for those three the tag is the
publication: `publish.yml` pushes it once the tests pass and the release
`embedded-c-v<version>` is up, and never moves one that is there. Go's
database module, Swift's `HoieDatabase` and `bindings/cpp` link the C
library, which an application takes from that release, as each README
says.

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
- The version in the examples of how to depend on or download the
  package, in the READMEs of `clients/java`, `bindings/java`,
  `clients/swift`, `bindings/swift`, `clients/cpp`, `bindings/cpp`,
  `bindings/go` and `bindings/c`.
- `docs/UPGRADING.md`, where it has a section "The next release": that
  heading, and that name in its table, become `Y`.

Then regenerate the five lockfiles rather than editing them:

```sh
cargo update --workspace
cargo update --workspace --manifest-path bindings/Cargo.toml
(cd clients/typescript && npm install --package-lock-only --ignore-scripts)
(cd bindings/node && npm install --package-lock-only --ignore-scripts)
(cd bindings/wasm && npm install --package-lock-only --ignore-scripts)
```

That is 36 files, and `docs/UPGRADING.md` where it had that section. In
the lockfiles only this repository's own packages change version.
`bindings/node` takes the TypeScript client from
`file:../../clients/typescript`, so its lockfile regenerates before the
new client is on npm.

Check before opening the pull request, with the change committed:

```sh
git grep -nF "X" -- ':!*.lock' ':!*package-lock.json' ':!docs/RELEASING.md' ':!docs/UPGRADING.md'   # nothing
cargo metadata --locked --format-version 1 > /dev/null
cargo metadata --locked --format-version 1 --manifest-path bindings/Cargo.toml > /dev/null
cargo publish --dry-run --locked -p hoie-database-protocol -p hoie-database-client -p hoie-database-engine -p hoie-database
```

The last is what the workflow's `rust-test` job runs before anything is
uploaded.

Then build and test an application that uses the clients against the
branch and a server built from it: the Rust client by a
`[patch.crates-io]` entry with the path of `clients/rust`, the
TypeScript one from what `npm pack` makes of `clients/typescript`. What
the application has to change goes into `docs/UPGRADING.md` before the
merge, since a version that is out cannot be changed.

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
Go's, Swift's and C++'s tags, and the release `embedded-c-v<version>`, are
made by their own jobs: they are the publication, and have no record
besides.

A pull request that changes `publish.yml` runs it too, with every group
`true` whatever the registries have: each package is built, tested and
packed as a release would be, and nothing is published or tagged. Its
run is where a change to the workflow is seen to work before it is
merged.

**A green run does not prove trusted publishing.** The `rust-publish`
job falls back to a token without failing when the trusted exchange
doesn't work. (The npm jobs and `csharp-publish` have no token to fall
back on, so they fail instead.) Check what each registry recorded for the
new version `Y`:

```sh
# npm, for each of the seven packages: a trustedPublisher field, not a user account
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

The groups added after those:

```sh
# Maven Central, for each of the two (some minutes after the run, while Central copies it out)
curl -s -o /dev/null -w '%{http_code}\n' https://repo1.maven.org/maven2/kim/hoie/database/Y/database-Y.pom

# NuGet, for each of the two: the version is listed
curl -s https://api.nuget.org/v3-flatcontainer/hoie.database/index.json | jq .versions

# Go's module proxy, for each module
curl -s https://proxy.golang.org/github.com/hoiekim/database/bindings/go/@v/vY.info

# The release of the C library: four archives
gh release view embedded-c-vY --json assets --jq '.assets[].name'

# Swift's and C++'s tags
git ls-remote --tags origin Y cpp-vY
```

**A tag GitHub refused.** GitHub refuses the run's token a tag on a
commit whose workflow files differ from the branch's, as when `main`
moved on while the run queued. A record tag then is a warning; a Go,
Swift or C++ tag, which is the publication, fails its job, which says the
command that adds the tag by hand.

**A job that never got a runner.** The macOS jobs sometimes end
*cancelled*, annotated "The job was not acquired by Runner of type hosted
even after multiple attempts", and everything that needs them is skipped.
Re-run the failed jobs: "Re-run failed jobs" on the run, or
`gh run rerun <run-id> --failed`. That is safe to repeat. Jobs that
succeeded don't run again, `rust-publish`, `embedded-node-publish`,
`wasm-publish`, `java-publish`, `csharp-publish` and `docker-publish` skip
a version their registry already has, the PyPI uploads skip files already
there, `embedded-c-publish` uploads only the archives its release lacks
(and publishes a release an earlier run left a draft), and `tag`,
`go-publish`, `swift-publish` and `cpp-publish` skip a tag that exists.

## Adding a package

- **crates.io and npm** set up trusted publishing only on a package that
  exists. A new crate's first version goes up with the token
  `rust-publish` reads, `CARGO_REGISTRY_TOKEN`. The npm jobs read no
  token, since npm keeps a token that can publish for 90 days at most: a
  new npm package's first version is published by hand, from the tarball
  the run built and tested (its artifact, as `npm-wasm` is for
  `@hoie/database-wasm`), its job then failing:

  ```sh
  gh run download <run-id> -n <artifact> -D first
  npm login
  npm publish ./first/<file>.tgz --access public
  ```

  npm may list a `0.0.0-stage` version beside it; that is npm's own
  placeholder, and installs take the version published. Re-running the
  failed job then skips the version and tags it. Then add a trusted
  publisher in the package's settings: GitHub Actions, repository
  `hoiekim/database`, workflow `publish.yml` (the file name alone), and
  the environment its publish job names (`crates-io` or `npm`). Compare it
  field by field with a package that already works: in `rust-publish` a
  mismatch fails as quietly as a missing one, since the job falls back to
  its token, and in an npm job either fails the job.
- **npm** shows a new trusted publisher as "pending validation" until a
  publish goes through it, and one not validated within 48 hours of its
  creation expires. Release within 48 hours of adding one, and check
  `_npmUser` on that release as above; one that expired is added again,
  on the day of the next release.
- **PyPI** takes a project's first upload from a pending publisher, added
  before the first release. It refuses two pending publishers with the
  same repository, workflow and environment, so each PyPI project
  publishes from its own environment: `hoie-database-client` from
  `pypi-client`, `hoie-database` from `pypi`.
- **NuGet** takes trusted publishing from a policy on nuget.org, under
  the account that owns the packages: GitHub Actions, owner `hoiekim`,
  repository `database`, workflow `publish.yml`, environment `nuget`.
  The secret `NUGET_USER` is that account's name (its profile's name, not
  its email address). There is no API key: the policy has to allow new
  packages as well as new versions, since the first version of each ID
  comes by trusted publishing too, and a push it doesn't take fails
  `csharp-publish`.
- **Maven Central** has no trusted publishing. The namespace `kim.hoie`
  is verified on central.sonatype.com by a DNS TXT record on `hoie.kim`:
  the namespace is added there, and then a TXT record on `hoie.kim`
  itself, whose value is the verification key Central shows, before
  Central is asked to verify it, since a lookup that finds nothing is
  cached for a while. `java-publish` uploads with a user token made there
  (`MAVEN_CENTRAL_USERNAME` and `MAVEN_CENTRAL_PASSWORD`, the token's two
  halves). Central takes only files signed with a key whose public half is
  on a public key server (`keyserver.ubuntu.com` or `keys.openpgp.org`):
  `MAVEN_GPG_PRIVATE_KEY` is the private key, ASCII-armored (`gpg
  --armor --export-secret-keys <key>`), and `MAVEN_GPG_PASSPHRASE` its
  passphrase, left unset for a key without one. Each may be a secret of
  the repository or of the job's environment, `maven-central`.
- **A tag or a release on GitHub** needs nothing set up: the jobs that
  make them have the run's own token.
