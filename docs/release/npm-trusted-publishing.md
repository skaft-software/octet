# npm trusted publishing

**The octet 0.10.10 npm CLI is published.** npm is a separate channel from
native GitHub releases and needs its own approval and provenance verification.
See [installation](../installation.md) for native and source-build routes. This maintainer reference describes packaging,
protected publication, and recovery for the five immutable packages. The
source/release repository is `skaft-software/octet`; npm releases use
trusted publishers for that identity. The already-published native v0.7.0
signatures retain `skaft-software/ygg`.

The source contract defines five immutable packages:

- `@skaft/octet`: a Node launcher with no network or lifecycle hooks.
- `@skaft/octet-darwin-arm64`, `@skaft/octet-darwin-x64`,
  `@skaft/octet-linux-x64-gnu`, and `@skaft/octet-win32-x64`: the native runtime
  and packaged docs.

The npm scope remains `@skaft`. The GitHub repository rename does not change
these package names or the Rust CLI crate (`octet-coding-agent`).

All five versions must equal the canonical `vX.Y.Z` release tag's version. The
launcher has no npm lifecycle hook. It resolves only the installed optional
platform package before spawning `octet` or `octet-host`; it never downloads a
runtime. Linux musl and unsupported CPUs fail closed. Bun is unqualified.

## Local release gate

Package only verified native release assets. Never build from a mutable checkout
or read `Cargo.toml` to choose the release version:

```sh
scripts/package-octet-npm.sh VERSION release-assets npm-assets \
  release-assets/OCTET_SHA256SUMS
python3 scripts/create-octet-npm-manifest.py VERSION vVERSION \
  SOURCE_COMMIT WORKFLOW_COMMIT release-assets/OCTET_RELEASE_METADATA.json \
  npm-assets npm-assets/OCTET_NPM_MANIFEST.json npm-assets/OCTET_NPM_SHA256SUMS \
  --core-workflow-commit CORE_WORKFLOW_COMMIT
python3 scripts/verify-octet-npm.py VERSION npm-assets
```

`OCTET_RELEASE_METADATA.json` is generated from the signed native checksum
manifest and records the tag, source commit, release-workflow identity, pinned
URLs, and SHA-256 values. The protected release job verifies its Sigstore
bundle and regenerates the document before packaging. The npm manifest records
the metadata digest and every tarball's SHA-256/SHA-512 digests. Local scripts
check deterministic packing, tarball/path/lifecycle/secret handling, and an
offline install; they do **not** prove registry publication or macOS acceptance.

Both the native archive reader and npm verifier cap individual members at 64 MiB,
except for the Windows MSVC `octet.exe` (80 MiB). The platform archive still
must fit 128 MiB compressed and 160 MiB expanded.

All files in the [public documentation inventory](../package-assets.txt) are
retained byte-for-byte from the verified native assets. The 0.8.1 npm publication
followed the signed native release, so its bundled docs are that release-time
snapshot and may still describe npm as unpublished. That historical publication
does not qualify the 0.10.10 release. Do not rewrite or republish immutable 0.8.1
packages to refresh docs; a later native release can carry updated documentation.
Packing restores files that npm's ignore rules would omit before final checksums
and provenance are computed; it never substitutes checkout documentation.
Ordinary npm installation renames `.gitignore` metadata to `.npmignore`. Its
bytes are verified at that installed name; other inventoried paths remain
unchanged. This is documentation, not a Git checkout: use the version-pinned
source checkout for benchmark reproduction and its original Git ignore rules.
No lifecycle hook repairs files.

The protected job downloads a fixed npm CLI tarball, verifies its recorded
SHA-512 integrity, and installs it with lifecycle scripts, audit, and funding
disabled. After publication, verification checks registry package integrity and
requires a provenance attestation binding the same artifact digest, repository,
release workflow, and source/workflow identity. A non-empty provenance field
alone is insufficient.

## Protected publication

Trusted publishers for all five packages must target the repository's
`release-octet.yml` workflow and `stable-release-publish` environment. The
workflow uses GitHub OIDC with `npm publish --provenance`, never `NPM_TOKEN`,
`NODE_AUTH_TOKEN`, a checked-in `.npmrc`, or another long-lived registry
credential. The environment is the human approval boundary.

Normal releases use `scripts/release.py ship X.Y.Z`: candidate tarballs are
packed before ship and verified against the receipt before publication. npm and
all platform installation/provenance gates must succeed before GitHub Latest
moves. Only `--skip-npm --reason 'reviewed incident'` exempts npm, with the reason
frozen in the receipt and job summaries. No tarball is rebuilt at ship.

For an existing release's separate npm recovery, dispatch `release-octet.yml`
from protected `main` with `release_tag=vX.Y.Z` and `publish_npm=true`. This
npm-only path verifies and smokes the existing immutable native release; it does
not rebuild or re-sign its assets. The npm manifest binds the publication
workflow commit while separately checking the original native signer commit
recorded in `OCTET_RELEASE_METADATA.json`. The signer can be the canonical tag,
whose workflow commit must equal the source commit, or the legacy
`octet-binaries-vX.Y.Z` tag; the recorded identity is verified against the
corresponding tag and Sigstore signature. A release-environment approval may be
required.

The publication job pins npm CLI `11.5.1` (or a later explicitly reviewed version
supporting trusted publishing) before requesting OIDC provenance. It:

1. verifies the signed GitHub binary release and published installer smoke;
2. verifies immutable release metadata and builds/validates all five tarballs in
   an unprivileged job;
3. preflights each `name@version` and continues only if an existing package's
   integrity matches exactly;
4. publishes all four platform packages before the launcher, with provenance
   and scripts disabled; and
5. waits for all five exact versions' `dist.integrity` values to become visible,
   then verifies registry integrity and provenance and runs version/help/host
   handshake/uninstall smokes on GNU/Linux, macOS Intel, Apple silicon, and Windows x86-64.

Registry visibility waits poll every 15 seconds with one 15-minute deadline for
all five packages and a 16-minute step limit. Each query disables npm's internal
retries and has a 10-second fetch timeout. Both verification jobs and every npm
smoke wait independently because registry propagation can differ by runner.
Smokes keep a 10-minute installation step limit and retry an installation at most
three times only when the launcher reports a missing selected platform runtime;
each retry uninstalls first, waits 15 seconds and fetches fresh metadata.
Integrity, provenance, version, help and host-handshake checks remain mandatory.

npm versions are immutable. After an upload timeout, inspect
`npm view name@version dist.integrity` and the provenance field. Never blindly
republish or overwrite a version. Re-running the job converges: already
published packages are verified against the candidate integrity and skipped, and
uploaded evidence is verified rather than replaced.

## Partial publication recovery

Stop if any package is missing, has a different integrity, lacks provenance, or
fails a host smoke. Preserve signed release evidence and the failed package
name/version. Never use `npm unpublish` as automatic repair or reuse the version.

An authorized maintainer should deprecate the affected version with a short
failure message, record the registry response, and cut a new canonical octet
patch release. Publish platform-first, verify all five packages, and announce
the replacement. Leave a pending GitHub/npm release untouched until its
provenance is understood; revocation or closure is an explicit maintainer action.

## Installation and updates

The published CLI is `@skaft/octet@0.10.10`. Install with
`npm install -g @skaft/octet@0.10.10`, pinning the exact version rather than following
the `latest` dist-tag. Publication alone does not prove every platform smoke passed;
consult the release's registry provenance and public-install receipts. The
[installation guide](../installation.md) includes native and source-build alternatives.

`octet update` offers npm automatically only for a physically validated global
layout. Local project and `npx` layouts get a manual command instead, so an octet
process never mutates a project's dependencies implicitly.
