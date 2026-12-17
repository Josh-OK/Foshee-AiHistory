# Desktop release and updater

[Branch strategy](../../CLAUDE.md#branch-strategy) · [Changelog](../../CHANGELOG.md) · [Release workflow](../../.github/workflows/updater-release.yml)

Omnilogue ships through GitHub Releases. The version in
[package.json](../../package.json) drives both Rust and Tauri. Run the checks
below when preparing a release. Publishing starts when a `v*` tag is pushed.

## Quality gate

Run from the repository root with the pinned pnpm version. Fix failures and
rerun the affected checks before publishing.

```sh
pnpm install
pnpm exec tsc --build .
pnpm exec vitest run --reporter=verbose
pnpm lint
pnpm run i18n:validate
```

Run the Rust checks in `src-tauri/`. Settings tests change the process-wide
`HOME`, so use a single test thread. The root recipe `just rust-check-all`
also runs all three checks.

```sh
cargo test -- --test-threads=1
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

[Desktop CI](../../.github/workflows/rust-tests.yml) launches the binary on
Ubuntu and Windows. Check the [window tests](window-state-smoke-checklist.md)
and [native menu tests](native-menu-smoke-checklist.md) when those areas change.
If the [release gate agent](../../.claude/agents/release-gate-runner.md) runs
the frontend checks, verify the Rust jobs separately in CI.

## Choose and synchronize the version

1. Review changes on `develop` since the previous release. Use
   `git describe --tags --abbrev=0 --match 'v*'` to identify the tag and
   `git log <previous-tag>..HEAD --oneline` to inspect changes.
2. Choose a patch for fixes, a minor version for compatible features or a
   major version for breaking changes. Edit `package.json` directly or use
   `npm version <version> --no-git-tag-version` to change the number without
   creating a commit or tag. For a beta increment, use
   `npm version prerelease --preid=beta --no-git-tag-version`.
3. Run `just sync-version`. The [sync script](../../scripts/sync-version.cjs)
   updates [Cargo.toml](../../src-tauri/Cargo.toml) and
   [tauri.conf.json](../../src-tauri/tauri.conf.json). Run the checks again
   after the bump and review the package version in
   [Cargo.lock](../../src-tauri/Cargo.lock) as well.
4. Add a dated `## [x.y.z]` changelog entry. The [release notes helper](../../.github/scripts/release-notes.cjs)
   reads the tagged file, prioritizes breaking changes and surfaces up to
   three highlights. Keep the summaries brief. Check README files,
   screenshots and version badges against the release.

## Publish and verify

Promote the tested changes from `develop` to `main` for the release. Recent
releases use a `release/vX.Y.Z` branch from `develop` for the version commit
and a release PR into `main`. Tag the resulting release commit on `main` as
`vX.Y.Z`, push that tag and merge the release back into `develop`.

The [updater workflow](../../.github/workflows/updater-release.yml) creates
or reuses the GitHub release, builds installers, uploads signed update
metadata and publishes the release. Leave release creation to the workflow.
From the tagged commit, check the run and its assets.

```sh
tag=$(git describe --tags --exact-match --match 'v*')
gh run list --workflow=updater-release.yml --limit 1
gh release view "$tag"
```

- Check the universal macOS DMG and updater archive, Windows x64 setup EXE,
  Linux x64 AppImage and the corresponding updater signatures.
- Verify `latest.json` contains a URL and nonempty signature for each of
  `darwin-aarch64`, `darwin-x86_64`, `linux-x86_64` and `windows-x86_64`.
  Both macOS entries use the universal build.
- Check release highlights against the tagged changelog. If the tag exists
  but the push event was missed, the workflow accepts the existing tag as a
  manual input. To correct published copy, use
  `gh release edit <tag> --notes-file <file>`.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| CI selects conflicting pnpm versions | Let `pnpm/action-setup` read the `packageManager` field from `package.json`. |
| Imports fail after a dependency change | Check the pnpm version, lockfile and installed packages, then reinstall from the repository root. |
| Settings tests pass only in isolation | Confirm the Rust test invocation includes `--test-threads=1`. |
| Update dialog flashes an error at restart | Inspect the [updater hook](../../src/hooks/useUpdater.ts) and [Rust update commands](../../src-tauri/src/commands/update.rs). The hook sets `isRestarting` and allows 500 ms for the overlay to paint before relaunch. |
