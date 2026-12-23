# Contributing to SkyMux

Thanks for helping. Bug reports from real flights are as useful as code: say which airline, which
app and what you saw, using the [bug report form](https://github.com/Kodylow/skymux/issues/new/choose).

Found a security problem? Please don't open an issue. Follow [SECURITY.md](SECURITY.md).

## Set up

You need Rust 1.88 or newer and a C compiler. Nothing else is required for the command line, relay
and engine:

```bash
git clone https://github.com/Kodylow/skymux
cd skymux
cargo build
```

`nix develop` gives you the same tools without installing them. The Android app also needs the
Android SDK and NDK, and the Mac and iPhone apps need Xcode.

## Make a change

1. For anything larger than a fix, open an issue first so we can agree on the approach.
2. Add a test that fails without your change.
3. Run the full check, which is what CI expects to pass:

   ```bash
   ./scripts/gate.sh
   ```

   While editing, `./scripts/gate.sh --fast` takes seconds. It tests only the crates your change
   can affect.

4. If people using SkyMux will notice the change, add a line under the unreleased version in
   [CHANGELOG.md](CHANGELOG.md).
5. Open a pull request that says what was wrong and what is different now.

Two rules are strict:

- **Speed claims need evidence.** Give the exact command and the numbers before and after, usually
  from `./target/release/skymux-dev eval-geo`.
- **Website encryption stays end to end.** The relay must not see inside HTTPS, and it must keep
  refusing private network addresses. [threat_model.md](threat_model.md) explains why.

## Add a dependency

Prefer not to. When it is worth it, check the licence and known vulnerabilities, then refresh the
notices that ship with every download:

```bash
cargo deny --locked check
./scripts/third-party-licenses.sh
```

## Licence

SkyMux is [MIT licensed](LICENSE). By contributing, you agree that your contribution is too.

Maintainers: the release steps are in [RELEASING.md](RELEASING.md).
