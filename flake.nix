{
  description = "SkyMux — Rust-native in-flight satellite Wi-Fi accelerator (CLI, relay, C-FFI)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/1d060086d60cb76a40cf37109f979d88a5bd6396";
    rust-overlay = {
      url = "github:oxalica/rust-overlay/74cebce67ef6671ea48fda353a5be2d229bd2920";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane/fe2df77bce0b8c492a09e34d281f0fb62d1bea43";
  };

  outputs = { self, nixpkgs, crane, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      each = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      }));

      toolchain = pkgs: pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

      version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

      # Same revision as scripts/replit-env.sh, which says why it is pinned.
      cargoGc = pkgs:
        let
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain pkgs;
            rustc = toolchain pkgs;
          };
          src = pkgs.fetchFromGitHub {
            owner = "leostera";
            repo = "cargo-gc";
            rev = "d7a3f3ee0a58355f3446161ddebbf3750f772c83";
            hash = "sha256-lwP3irWKrquUF62sEuT5IRA4HmdyTA+HCjrWyTnwKMA=";
          };
        in rustPlatform.buildRustPackage {
          pname = "cargo-gc";
          version = "0.2.0";
          inherit src;
          cargoLock.lockFile = "${src}/Cargo.lock";
          doCheck = false;
        };

      # Explicit Rust source filter so docs/eval/mobile edits never invalidate Crane builds.
      # Includes embedded assets (flight_deck.html) and C-FFI headers (skymux.h).
      source = pkgs: builtins.path {
        path = ./.;
        name = "skymux-rust-source";
        filter = path: _type:
          let
            rel = pkgs.lib.removePrefix (toString ./. + "/") (toString path);
            parts = pkgs.lib.splitString "/" rel;
          in rel == "Cargo.toml"
            || rel == "Cargo.lock"
            || rel == "deny.toml"
            || rel == ".cargo"
            || rel == ".cargo/config.toml"
            || ((rel == "crates" || pkgs.lib.hasPrefix "crates/" rel)
              && !(builtins.any (part: builtins.elem part [
                "target" ".git" ".cache" "node_modules" "pki"
              ]) parts));
      };

      rust = pkgs:
        let
          craneLib = (crane.mkLib pkgs).overrideToolchain (toolchain pkgs);
          common = {
            pname = "skymux";
            inherit version;
            src = source pkgs;
            strictDeps = true;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = pkgs.lib.optionals pkgs.stdenv.isDarwin [
              pkgs.apple-sdk_15
            ];
            cargoExtraArgs = "--locked --workspace";
            CARGO_PROFILE = "release";
          };
          native-deps = craneLib.buildDepsOnly common;
          skymux = craneLib.buildPackage (common // {
            cargoArtifacts = native-deps;
            doCheck = true;
          });
          clippy = craneLib.cargoClippy (common // {
            cargoArtifacts = native-deps;
            cargoClippyExtraArgs = "--all-targets -- -D warnings";
          });
          fmt = craneLib.cargoFmt {
            inherit (common) pname version src;
          };
          # The program alone, for an image that devices know by its hash.
          sealed-express = craneLib.buildPackage (common // {
            pname = "skymux-sealed-express";
            cargoArtifacts = native-deps;
            cargoExtraArgs = "--locked --package skymux";
            doCheck = false;
          });
        in {
          inherit native-deps skymux clippy fmt sealed-express;
        };
    in {
      packages = each (pkgs:
        let r = rust pkgs;
        in {
          default = r.skymux;
          skymux = r.skymux;
        } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
          inherit (r) sealed-express;
          sealed-express-image = pkgs.callPackage ./deploy/enclave/image.nix {
            skymux = r.sealed-express;
          };
        });

      checks = each (pkgs:
        let r = rust pkgs;
        in {
          inherit (r) skymux clippy fmt;
        });

      devShells = each (pkgs: {
        default = pkgs.mkShell {
          packages = [
            (toolchain pkgs)
            (cargoGc pkgs)
            pkgs.pkg-config
            pkgs.cargo-deny
            pkgs.python3
            pkgs.curl
            pkgs.openssl
          ];
          shellHook = ''
            echo "SkyMux devShell ready. While editing: ./scripts/gate.sh --fast. Before a pull request: ./scripts/gate.sh"
          '';
        };
      });
    };
}
