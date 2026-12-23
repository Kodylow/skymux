# The Linux kernel inside the enclave: Amazon's configuration for enclaves, without what sealed
# Express does not use, and with Landlock, which the page browser's jail needs. Amazon's own kernel
# image has no Landlock.
{ stdenv, linux, bc, bison, cpio, elfutils, flex, gawk, openssl, perl, python3, awsBootstrap }:
stdenv.mkDerivation {
  pname = "skymux-enclave-kernel";
  inherit (linux) version src;

  nativeBuildInputs = [ bc bison cpio elfutils flex gawk openssl perl python3 ];
  enableParallelBuilding = true;
  # The kernel is not a program: the compiler flags that Nix adds would break it.
  hardeningDisable = [ "all" ];

  configurePhase = ''
    runHook preConfigure
    patchShebangs scripts
    cat ${awsBootstrap}/kernel/microvm-kernel-config-x86_64 ${./kernel.config} > .config
    make olddefconfig
    # `olddefconfig` silently drops an option whose requirements are missing.
    while read -r line; do
      case "$line" in
        CONFIG_*=n) ! grep -q "^''${line%=n}=" .config ;;
        CONFIG_*) grep -qx "$line" .config ;;
      esac || { echo "the kernel did not take $line"; exit 1; }
    done < ${./kernel.config}
    runHook postConfigure
  '';

  # Otherwise the image would hold the time and the computer it was built on.
  KBUILD_BUILD_TIMESTAMP = "@1";
  KBUILD_BUILD_USER = "skymux";
  KBUILD_BUILD_HOST = "skymux";
  buildFlags = [ "bzImage" ];

  installPhase = ''
    install -Dm644 arch/x86/boot/bzImage $out/bzImage
    install -m644 .config $out/config
  '';
  dontFixup = true;
}
