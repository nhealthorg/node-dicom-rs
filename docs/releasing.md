# Releasing

Releases use Yarn and GitHub Actions. Each release builds and tests the native
bindings for the five targets in `package.json` before publishing the platform
packages and the root package to npm.

## Prepare

- Commit the intended changes and verify `git status`; do not include unrelated
  staged changes in a release.
- Run `yarn build` and `yarn test` locally. CI runs the cross-platform builds
  and tests.
- Confirm the intended root and platform package versions do not already exist
  on npm. Published npm versions cannot be overwritten.
- Ensure the GitHub Actions `NPM_TOKEN` secret has publish access to the root
  package and all five platform packages.

## Release

Run `yarn bumpp --no-push` and select the new version. It updates the root and
platform manifests and creates a release commit and `v<version>` tag locally.

Inspect the resulting tag before publishing:

```sh
git show --stat v<VERSION>
```

The tag must contain `package.json` and all five `npm/*/package.json` updates.
Push the commit and the specific tag to start GitHub Actions:

```sh
git push origin main v<VERSION>
```

GitHub Actions checks the artifacts and publishes prereleases under their
prerelease tag (for example `beta`), or stable releases under `latest`. Monitor
the run and verify the root and platform packages on npm.

For a packaging preview, use `npm pack --dry-run --ignore-scripts`. Do not use
`npm publish --dry-run` as a safe preview: its lifecycle scripts may publish
real platform packages.

If publishing fails, first check which root and platform versions already exist
on npm. Publishing is not atomic; retain the original artifacts and follow the
[napi-rs recovery procedure](https://napi.rs/docs/deep-dive/release#recover-from-a-partial-release)
before retrying or bumping the version.