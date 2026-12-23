# Releasing SkyMux

For maintainers. The version is written once, in the root `Cargo.toml`. A tag that doesn't match it
is rejected.

## Prepare

1. Set the version, unless `Cargo.toml` already has the one you want. A patch release fixes things;
   before 1.0, anything that changes options, the relay protocol or the C interface is a minor one.

   ```bash
   scripts/version.sh --set 0.7.0
   ```

2. In `CHANGELOG.md`, check that every change people will notice is listed. Replace `Unreleased` with
   today's date, and point the version's link at the tag instead of `main`.
3. Refresh the licence notices, then run the checks:

   ```bash
   scripts/third-party-licenses.sh
   cargo deny --locked --all-features check
   scripts/gate.sh --release
   cargo publish --workspace --dry-run --locked
   ```

4. Merge that as a pull request.
5. Before other work lands on main, move main to the next version with `scripts/version.sh --set` and
   start an `Unreleased` section for it. Then a tag can't pick up a commit from after the release.

## Apple signing, once

Without these repository secrets the release still builds, but Macs block the app's first launch.
Set all five. They need a paid Apple Developer account.

| Secret | Where it comes from |
| --- | --- |
| `APPLE_CERTIFICATE_BASE64` | A "Developer ID Application" certificate with its key, exported from Keychain Access as a `.p12`, then `base64 -i certificate.p12` |
| `APPLE_CERTIFICATE_PASSWORD` | The password chosen for that export |
| `NOTARY_KEY_BASE64` | An API key from App Store Connect, under Users and Access > Integrations, then `base64 -i AuthKey_*.p8` |
| `NOTARY_KEY_ID`, `NOTARY_ISSUER_ID` | Shown beside that key |

## Publish

Do these in order. A crates.io version can't be replaced or deleted, so it comes last.

1. Tag the merged commit, by its hash if main has moved on since. The release workflow builds the
   apps, archives and relay image, creates the GitHub release, then publishes the image as
   `ghcr.io/kodylow/skymux-relay`. After the first release only, make that package public in its
   settings on GitHub, or `deploy/install.sh` can't download it.

   ```bash
   git fetch origin && git switch --detach <commit>
   scripts/version.sh --check-tag v0.7.0
   git tag v0.7.0 && git push origin v0.7.0
   ```

2. Install each download on a real device and check that it shows the new version.
3. Update Homebrew. Put the release's four `skymux-v*.tar.gz.sha256` files in `dist/`, then commit
   the formula to the tap repository, `Kodylow/homebrew-tap`:

   ```bash
   gh release download v0.7.0 --pattern 'skymux-v*.tar.gz.sha256' --dir dist
   packaging/homebrew/render.sh > ../homebrew-tap/Formula/skymux.rb
   brew install kodylow/tap/skymux && brew test skymux
   ```

4. Publish the seven crates. Cargo works out the order and waits for each one:

   ```bash
   cargo publish --workspace --locked
   ```

   To rehearse, add `--dry-run` and set `CARGO_TARGET_DIR` to a new empty folder. Cargo otherwise
   reuses crates it unpacked in an earlier try and fails with misleading errors.

## If something goes wrong

- **A Mac job was cancelled with "not acquired by Runner":** GitHub had no free Mac. Nothing has been
  published yet. Open the run and choose **Re-run failed jobs**.
- **Before crates.io:** fix it, then release the next patch version. Don't move a tag that people may
  have downloaded.
- **After crates.io:** `cargo yank skymux@0.7.0` stops new installs of a bad version. Then release
  a patch.
