# Releases

Versions are managed with [Intentional](https://github.com/wyrd-company/intentional). The day-to-day commands are in the project README; this page explains the setup.

## Configuration

`.intentional/config.yml` uses `contract-2` and defines two release units:

- **`xolotl`:** covers the repository root (`.`), with committed version projections into `Cargo.toml` and `docs/user/docs.yml` (`/products/xolotl/version`). Its tag template is `{version}`, giving plain tags like `0.5.0`.
- **`xolotl-docs`:** covers `docs/user`, with a committed version projection into `docs.yml` (`/products/xolotl/docs-version`). Its tag template is `{id}@{version}`, giving tags like `xolotl-docs@0.1.0`. It depends on `xolotl`, with a `patch` internal dependency bump.

Bumps describe change significance. Before 1.0, `major` increments the minor version, while `minor` and `patch` increment the patch version. Reaching 1.0.0 requires a `major` intent with `graduate: true`.

Existing release tags supply the current versions. Run `intentional status` and `intentional check` to verify version authority and committed projections before preparing a release.

## Release tags

`intentional tag --plan` creates an **annotated** tag whose message is a release record:

```
intentional release record
contract: …
generator: …
plan-digest: …
tag-id: release-unit/xolotl/primary
version: 0.1.0
baseline: false
```

The baseline tag carries a record with `baseline: true`.

Intentional finds tags by name, so the release history survives a squash merge of this branch.

`intentional apply` updates `Cargo.toml`, `docs/user/docs.yml`, `CHANGELOG.md` and `docs/user/CHANGELOG.md` but not `Cargo.lock`, so `version.yml` runs `cargo update --workspace` (`after-apply`) before committing. Otherwise `--locked` builds fail.

## CI (`.github/workflows/ci.yml`)

On pushes to `main` and on pull requests:
- `cargo fmt --check`, `clippy -D warnings` and `cargo test`;
- the web UI: `pnpm test` and `pnpm build` (which type-checks);
- a Docker build per architecture, each on a native runner (`amd64` on `ubuntu-latest`, `arm64` on `ubuntu-24.04-arm`), with a separate build cache per architecture;
- a build of the binary on `macos-latest` and `ubuntu-24.04-arm`, the targets only the release uses otherwise;
- `brand/published-copies.sh check`, which fails when a logo, dark logo or favicon in `docs/user/assets` differs from its source.

Intentional is not checked here. Instead, `version.yml` cuts releases with `intentional plan` and `intentional apply`, and `build.yml` (via `describe.sh`) gates the build on `intentional verify`. A malformed intent therefore shows up when a release is cut, not on the PR that added it.

## Release chain (`.github/workflows/version.yml`, `.github/workflows/release.yml`, `.github/workflows/abandon.yml`, `.github/workflows/rehearse.yml`)

The release pipeline is rendered from Intentional Release's `release-chain` template (`.toha.json`, `.github/intentional/plan.json`).

### Automated cut (`.github/workflows/version.yml`)

`version.yml` runs after `ci` succeeds on a push to `main`, or when dispatched at the end of a previous release or by `abandon.yml`. When no release is in flight and intents are pending, its `cut` job applies the intents, runs `cargo update --workspace`, commits the version projections and changelogs directly to `main`, tags the landed commit with `intentional tag --plan`, and pushes the tags together with the in-flight mark (`intentional-release/in-flight`). Its `start` job then dispatches `release.yml` at the first release unit's version tag with the release plan. While a release is in flight, `version.yml` tags nothing and leaves newly merged intents for the next release.

### Release execution (`.github/workflows/release.yml`)

`release.yml` is triggered only by `workflow_dispatch` (at the tagged commit, never by a tag push). It claims the release and runs the stages required by the plan. When the plan includes the `xolotl` code release, it runs:

- **Build (`build.yml`):** builds the binary archives on native runners for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `aarch64-apple-darwin` (`.github/actions/build-release`), collects the three `.tar.gz` archives into a draft GitHub Release with a single combined `SHA256SUMS` manifest and provenance attestations, and builds and pushes a multi-architecture (`linux/amd64`, `linux/arm64`) candidate image tagged `candidate-<commit>` to `ghcr.io/wyrd-company/xolotl` (`.github/actions/build-image`), which `stage-image.sh` verifies against the digest used for smoke testing and promotion;
- **Smoke tests (`smoke.yml`):** verifies each target in the plan before publishing — the staged binary archives (`.github/actions/smoke-release`), the generated Homebrew formula (`.github/actions/homebrew-formula`), and the candidate container image by digest (`.github/actions/smoke-image`);
- **Publish:** publishes the GitHub Release (`publish-github-release.yml`, with the three archives, `SHA256SUMS`, and CHANGELOG notes), updates `Formula/xolotl.rb` in `wyrd-company/homebrew-tools` using the org secret `FORMULAE_PUBLISH_KEY` (`publish-homebrew.yml`), and tags the verified container digest on GHCR with `X.Y.Z`, moving floating tags (`X.Y`, `latest`, and the major tag `X` starting at `1.0`) only for eligible stable releases (`publish-ghcr.yml`);
- **Docs hooks:** `hook-product-page` (for `xolotl`) and `hook-docs` (for `xolotl-docs`) call `.github/workflows/publish-docs.yml` after `publish-github-release` and `publish-homebrew` succeed, passing each unit's tag as `ref` and using the org secrets `WYRD_TOOLS_DOCS_PUBLISHER_APP_ID` and `WYRD_TOOLS_DOCS_PUBLISHER_PRIVATE_KEY`. A docs-only release (`xolotl-docs` alone) has no build or publish targets and runs only `hook-docs` before publishing notes, without binary, Homebrew, or image publication;
- **End (`end`):** deletes the in-flight mark and claim, then dispatches `version.yml` on `main` so any queued intents cut next.

### Retry, abandon, and rehearsal

- **Retry:** if a `Release` run fails, re-run its failed jobs from the GitHub Actions UI. Only the failed jobs and downstream jobs run again, reusing the already-built staged artifacts.
- **Abandon:** to give up on an in-flight release and unblock future cuts, run **Actions → Abandon release → Run workflow** (`.github/workflows/abandon.yml`) on `main` with any version tag of that release.
- **Rehearsal (`.github/workflows/rehearse.yml`):** runs on same-repository pull requests (fork builds are skipped) and pushes to `main` touching release-relevant paths, weekly on Mondays, and by hand. It rehearses the binary builds, `SHA256SUMS` collection, smoke tests, and Homebrew formula install/test without cutting a release (formula audit runs separately in `ci.yml` via `test-release-scripts.sh`).
- **Local tests:** `.github/scripts/test-release-scripts.sh` and `cargo test --locked --test release_targets` verify `.github/actions/homebrew-formula/formula.sh` against sample `SHA256SUMS` inputs and check the release target list.

## Docs publish workflow (`.github/workflows/publish-docs.yml`)

Called by `release.yml` as a reusable `workflow_call` hook (`hook-product-page` for `xolotl`, `hook-docs` for `xolotl-docs`) after the GitHub Release and Homebrew formula are published when `xolotl` is in the plan (or directly before publishing notes for a docs-only `xolotl-docs` release), and available for manual `workflow_dispatch` runs. It does not trigger on tag pushes or pushes to `main`.

The workflow delegates to `wyrd-company/wyrd.foo/.github/workflows/publish-docs.yml@v2` with `ref` (tag or commit) and the optional `feature*` inputs. To publish again without a new release, run it by hand: **Actions → Publish to wyrd.foo → Run workflow** with the tag, or `gh workflow run publish-docs.yml -f ref=<tag>`.
