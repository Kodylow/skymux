# The image that an AWS Nitro Enclave runs for sealed Express, and its hashes for devices. The same
# source gives everyone the same image, byte for byte, so anyone can check which program a hash
# stands for. Build it with: nix build .#sealed-express-image
{ lib, pkgs, skymux, extraArgs ? [ ], extraFiles ? { } }:
let
  # Amazon's kernel configuration and first program for enclaves.
  awsBootstrap = pkgs.fetchFromGitHub {
    owner = "aws";
    repo = "aws-nitro-enclaves-sdk-bootstrap";
    rev = "f718dea60a9d9bb8b8682fd852ad793912f3c5db";
    hash = "sha256-DmNnH6lqweRz1u8nza6FvgJFvDGPactpHruyq0SYkp8=";
  };
  kernel = pkgs.callPackage ./kernel.nix { inherit awsBootstrap; };
  init = pkgs.pkgsStatic.callPackage "${awsBootstrap}/init/init.nix" { };

  # Amazon's tool that puts an image together. It needs neither Docker nor an AWS server.
  eifBuild = pkgs.rustPlatform.buildRustPackage rec {
    pname = "eif_build";
    version = "0.2.1";
    src = pkgs.fetchCrate {
      inherit pname version;
      hash = "sha256-2KI0l7Su7oj+Ap0VK0F+EJbEK/8ZLX6mzMBX0xgGXkM=";
    };
    cargoHash = "sha256-8MIIPdNqXwINNT0Jn94+yqUdy6HuWztOa4w8C+n4NCs=";
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ pkgs.openssl ];
  };

  # The build of Chromium that starts inside SkyMux's jail.
  browser = pkgs.playwright-driver.components.chromium-headless-shell;
  fonts = pkgs.makeFontsConf { fontDirectories = [ pkgs.dejavu_fonts.minimal ]; };

  command = [
    "${skymux}/bin/skymux"
    "sealed-express"
    "--express-browser"
    "${browser}/chrome-headless-shell-linux64/chrome-headless-shell"
  ] ++ extraArgs;

  # The first program reads one value per line.
  lines = name: values: pkgs.writeText name (lib.concatStringsSep "\n" values);
  closure = pkgs.closureInfo { rootPaths = [ skymux browser ]; };

  archive = name: fill: pkgs.runCommand "${name}.cpio.gz" { nativeBuildInputs = [ pkgs.cpio ]; } ''
    mkdir root && cd root
    ${fill}
    chmod -R u+w .
    find . -exec touch -h -d @1 {} +
    find . -mindepth 1 -printf '%P\0' | LC_ALL=C sort -z \
      | cpio --null -o -H newc -R +0:+0 --reproducible --quiet | gzip -n > $out
  '';
  boot = archive "boot" ''
    mkdir dev
    cp ${init}/init init
  '';
  system = archive "system" ''
    mkdir -p rootfs/{dev,etc/fonts,nix/store,proc,run,sys,tmp}
    cp ${lines "command" command} cmd
    cp ${lines "environment" [ "RUST_LOG=info" "HOME=/tmp" ]} env
    cp ${fonts} rootfs/etc/fonts/fonts.conf
    # Some computers store equal files once, as links. The image must not depend on that.
    xargs cp -a --no-preserve=links -t rootfs/nix/store < ${closure}/store-paths
    ${lib.concatStrings (lib.mapAttrsToList (to: from: "install -D ${from} rootfs${to}\n") extraFiles)}
  '';
in
pkgs.runCommand "sealed-express-image" {
  nativeBuildInputs = [ eifBuild pkgs.jq ];
  passthru = { inherit kernel skymux; };
} ''
  mkdir $out
  eif_build \
    --kernel ${kernel}/bzImage \
    --kernel_config ${kernel}/config \
    --cmdline "$(cat ${awsBootstrap}/kernel/cmdline/x86_64.cmdline)" \
    --ramdisk ${boot} \
    --ramdisk ${system} \
    --name sealed-express \
    --version ${skymux.version} \
    --build-time 1970-01-01T00:00:00Z \
    --output $out/sealed-express.eif | tee log
  # The trust file for `skymux connect --sealed-express`.
  sed -n '/^{/,/^}/p' log | jq '{ images: [{ PCR0, PCR1, PCR2 }] }' > $out/trust.json
  jq -e '.images[0] | [.[]] | all(test("^[0-9a-f]{96}$"))' $out/trust.json
''
