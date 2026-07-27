# Plan: make publishing a provider to the registries trivial

Goal: an author who wrote a provider with this SDK (Rust **or** TypeScript) can
publish it to the **Terraform Registry** and the **OpenTofu Registry** by adding
a ~10-line workflow, setting one secret, and pushing a `vX.Y.Z` tag. Plus a
local/off-CI path and guided one-time registration.

This doc is self-contained — a fresh session (or future me) can execute it cold.

## Settled decisions

- **Both frontends** (Rust + TS) are in scope.
- **Native matrix runners** — one GitHub-hosted runner per target OS, each builds
  its own artifact natively. **Never cross-compile native code.**
- **No npm.** The TS napi addon is built **from source on each runner** (same
  native-per-runner principle as Rust). Publishing `@tofu-sdk/core` to npm with
  prebuilt per-platform addons is a *future speed optimization*, explicitly out
  of scope — it needs an npm scope + token and buys nothing but faster CI.
- **Shared engine, swappable build layer.** One frontend-/registry-agnostic
  engine (package → sign → release) fed by a per-frontend build step. The engine
  is the only place the artifact contract lives; the build step is the only place
  frontends differ.
- **Sequencing:** Rust path first, TS immediately after (TS is not gated on
  anything external now that npm is out).
- **Dogfood both:** in-repo (example-aws, TS cloudflare example) for iteration +
  one throwaway external `terraform-provider-*` repo once to prove the cross-repo
  `workflow_call`.

## Open decisions (confirm when starting the relevant phase)

1. **TS + Windows** is deferred in the MVP — a tsdown bundle is a shebang'd Node
   script, not a native `.exe`. So **Rust ships 5 targets, TS ships the 4 Unix
   targets.** Revisit only if Windows-for-TS is required (needs Node SEA to emit a
   real `.exe`). *(Confirm at P2.)*
2. **CLI distribution to author CI** via `cargo install --git … --tag` for the
   MVP (~1–2 min cold, cached). Swap to a prebuilt-binary download later. *(P1.)*
3. **linux arm64 runner** = `ubuntu-24.04-arm` (GitHub-hosted, free for public
   repos). Fallback = `cross`/QEMU for that one target if unavailable. *(P1.)*

## The artifact contract (source of truth — both registries ingest this)

Verified 2026-07-27 (Terraform Registry publishing docs + `opentofu/registry`).
Both registries consume the **same** GitHub release. For short-name `NAME`,
bare semver `VERSION`, target `OS_ARCH` (Go `GOOS`/`GOARCH`:
`linux|darwin|windows` × `amd64|arm64`):

| artifact | name |
|---|---|
| zip (one per target) | `terraform-provider-NAME_VERSION_OS_ARCH.zip` |
| binary inside the zip | `terraform-provider-NAME_vVERSION` (`.exe` on windows) |
| checksums | `terraform-provider-NAME_VERSION_SHA256SUMS` (sha256 of each **zip + the manifest**) |
| signature | `terraform-provider-NAME_VERSION_SHA256SUMS.sig` (**binary**, not armored, detached GPG) |
| manifest | `terraform-provider-NAME_VERSION_manifest.json` = `{"version":1,"metadata":{"protocol_versions":["6.0"]}}` |

- `manifest.version` is always `1` (format version). `protocol_versions` is
  `["6.0"]` because this SDK is tfplugin6 (`APP_PROTOCOL_VERSION = 6`,
  `crates/terraform-runtime/src/handshake.rs`).
- Tag: `vVERSION` (semver, `v`-prefixed; `-pre` prereleases allowed).
- Repo: named `terraform-provider-NAME`, **public, lowercase**.
- GPG key: **RSA or DSA — ECC is rejected.** (Common footgun; preflight it.)

## Registration is one-time and manual (we guide, never automate)

- **Terraform:** sign in via GitHub → **Publish → Provider** → pick org/repo;
  upload armored public key under **User Settings → Signing Keys**. A `release`
  webhook then ingests future tags.
- **OpenTofu:** **GitHub issue forms only** — the repo forbids PRs / `gh` / API
  submission. Two forms, with these exact field ids:
  - `provider.yml` → `repository` = `OWNER/terraform-provider-NAME`.
  - `provider_key.yml` → `namespace` (owner), `providername` (optional, no
    prefix), `gpgkey` (armored key), `public_membership` (checkbox).
  - Prefill URL shape:
    `https://github.com/opentofu/registry/issues/new?template=provider.yml&title=Provider:+OWNER/terraform-provider-NAME&repository=OWNER/terraform-provider-NAME`
    (key form analogous; armored key best-effort in the query param, else print
    it to paste; tick `public_membership` by hand).

## Architecture

```
                 build layer (per-frontend, native)         engine (uniform)
 vX.Y.Z tag ──►  matrix job × target ──► raw binary  ──►  release job
                   Rust: cargo build --release              tofu-sdk publish
                   TS:   napi build (from source)+tsdown    (package/manifest/
                                                             checksums/sign/release)
                                                          ──► GitHub release
```

## Phase 0 — the engine: `tofu-sdk` CLI (`crates/tofu-sdk-cli`)

New workspace crate, `[[bin]] name = "tofu-sdk"`. **Dependency-light** so
`cargo install` is fast and needs no `protoc`: `clap` (derive), `zip`, `sha2`,
`hex`, `facet` + `facet-json` (manifest JSON — repo no-serde rule). **Must not**
depend on `terraform-tfplugin6`/tonic/protoc.

- [ ] `Target { os, arch }` type: total mapping — `From` Rust target triples and
      Node `platform/arch`; `goos_goarch()` → `"linux_amd64"`; `exe_suffix()`.
      Unit-tested (this is the fiddly bit).
- [ ] `package --name --version --os --arch --binary [--out]` → zip with binary
      renamed to `terraform-provider-NAME_vVERSION[.exe]` inside.
- [ ] `manifest --name --version [--protocol 6.0] [--out]`.
- [ ] `checksums --dir --name --version` → SHA256SUMS over `*.zip` + manifest.
- [ ] `sign --file [--key] [--passphrase-env]` → shell `gpg --detach-sign`
      (binary; `--pinentry-mode loopback --passphrase` when passphrase given);
      clear error if `gpg` missing.
- [ ] `release --tag --dir [--repo] [--draft] [--notes]` → shell
      `gh release create` uploading all assets; clear error if `gh` missing/unauth.
- [ ] `publish --name --version --repo --bin-dir` → discover per-target binaries
      (`OS_ARCH/<binary>` layout), run package×N + manifest + checksums + sign +
      release. The standalone/laptop path.
- [ ] `register --name --repo [--namespace] [--key]` + **preflight**: print the
      Terraform steps + prefilled OpenTofu issue-form URLs; assert repo
      name/lowercase/public, tag shape, and **GPG key is RSA/DSA not ECC**.

Signing/releasing shell out to `gpg`/`gh` (both on GH runners; `gh` authed
locally) — same as GoReleaser. Self-contained PGP (`sequoia`/`pgp`) is a noted
heavier alternative, not chosen.

**Acceptance:** unit tests green for naming/manifest/checksums/target-mapping;
`tofu-sdk publish` produces a contract-valid release from a dir of fake binaries
(verify locally with `sha256sum -c` + `gpg --verify`).

## Phase 1 — Rust release path + reusable workflow

Reusable workflow `.github/workflows/release.yml` (`on: workflow_call`) — a
workflow, not a composite action (only workflows define a matrix). Inputs:
`name`, `frontend` (`rust|ts|auto`=auto), `cargo-bin?`, `targets?`. Secrets:
`gpg_private_key` (req), `gpg_passphrase?`.

Matrix (native):

| triple | runner | GOOS_GOARCH | frontends |
|---|---|---|---|
| x86_64-unknown-linux-gnu | ubuntu-latest | linux_amd64 | rust, ts |
| aarch64-unknown-linux-gnu | ubuntu-24.04-arm | linux_arm64 | rust, ts |
| x86_64-apple-darwin | macos-13 | darwin_amd64 | rust, ts |
| aarch64-apple-darwin | macos-latest | darwin_arm64 | rust, ts |
| x86_64-pc-windows-msvc | windows-latest | windows_amd64 | rust only |

- [ ] `build` job (matrix) — **Rust preset**: `cargo build --release --target
      <triple>` (opt `--bin`); upload `target/<triple>/release/<bin>[.exe]` as
      artifact `OS_ARCH/<bin>`. Auto-detect via `Cargo.toml` `[[bin]]`.
- [ ] `release` job (ubuntu): download all artifacts; `cargo install --git … --tag
      <pinned> tofu-sdk-cli` (cached); import `gpg_private_key`; run
      `tofu-sdk publish`. Packaging never runs on win/mac.
- [ ] Author caller example (~10 lines) in docs:
      ```yaml
      on: { push: { tags: ['v*'] } }
      jobs:
        release:
          uses: cramt/tofu-sdk-rs/.github/workflows/release.yml@v1
          with: { name: aws }
          secrets: { gpg_private_key: ${{ secrets.GPG_PRIVATE_KEY }} }
          permissions: { contents: write }
      ```
- [ ] In-repo dogfood on `example-aws`: drive the preset + `tofu-sdk publish`,
      assert the contract, run the **install smoke test** (below).
- [ ] Docs: README "Publishing your provider" + registration walkthrough (both
      registries, the ECC footgun, `tofu-sdk register`). Update README/ROADMAP in
      the same commit.

**Acceptance:** tagging a Rust example yields a green release with all 5 zips +
SHA256SUMS + .sig + manifest, correctly named; the smoke test `init`+`apply`s the
packaged binary.

## Phase 2 — TS release path

- [ ] **TS preset** in the matrix (4 Unix targets): on each runner install Rust
      toolchain + `protoc` + Node/pnpm; build the napi addon **from source**
      (`napi build` against `packages/tofu-sdk/native/`) so the runner-correct
      `.node` exists; `npx tsdown` (the `defineProviderBundle` preset) inlines it
      and emits `dist/terraform-provider-NAME`; upload as the binary. Auto-detect
      via a `package.json` using the tsdown preset.
- [ ] Harden `packages/tofu-sdk/ts/tsdown.ts`: inline the addon napi actually
      resolved for the current platform, not "first `*.node` in `binding/`" (so a
      future multi-addon `binding/` can't mis-inline). Native-per-runner already
      yields the right one; this is defense-in-depth.
- [ ] Dogfood on the TS cloudflare example (`packages/tofu-sdk/examples/`).

**Acceptance:** tagging the TS example yields a green release with 4 Unix zips +
sums + sig + manifest; smoke test runs the bundled provider.

## Phase 3 — external-repo proof + polish

- [ ] One throwaway public `terraform-provider-*` repo with only the caller
      workflow → tag → green release with correct assets (proves cross-repo
      `workflow_call` ergonomics).
- [ ] Optional: replace `cargo install` with a prebuilt-CLI download (this repo
      cuts `tofu-sdk` CLI releases — same machinery, dogfood).

## Verification strategy (honest bounds)

CI can't assert "it's in the registry" (manual registration). Verify the
**contract** + a **real install**:

1. **Contract:** exact filenames present; `sha256sum -c SHA256SUMS` passes;
   `gpg --verify SHA256SUMS.sig SHA256SUMS` passes against the public key;
   manifest JSON matches. Naming/manifest/checksums unit-tested in the crate.
2. **Install smoke test (the "observe it working" gate):** stand up a Terraform
   CLI **`filesystem_mirror`** laid out `HOST/NS/NAME/VERSION/…` from the built
   zips + generated index, point `TF_CLI_CONFIG_FILE`, and `init`+`apply` a tiny
   config with real `tofu`/`terraform` (dev shell ships both). Distinct from the
   existing `dev_overrides` tests — those bypass zips/checksums; this proves the
   *packaged* artifact installs and runs.

Full registry ingestion stays a documented manual step, not a CI assertion.

## File / symbol anchors

- Protocol version → manifest `"6.0"`: `crates/terraform-runtime/src/handshake.rs`
  (`APP_PROTOCOL_VERSION`).
- TS bundling/addon-inline/executable-emit: `packages/tofu-sdk/ts/tsdown.ts`;
  napi build + `napi.targets`: `packages/tofu-sdk/package.json`; addon crate:
  `packages/tofu-sdk/native/` (`tofu-sdk-napi`, cdylib).
- Existing engine-test / dev_overrides plumbing to extend for the mirror smoke
  test: `crates/example-aws/tests/common/mod.rs`, the `tofu test` runner,
  `harness/src/harness.ts`.
- New: `crates/tofu-sdk-cli/`, `.github/workflows/release.yml`,
  README "Publishing your provider" + registration walkthrough.
