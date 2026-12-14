{
  lib,
  rustPlatform,
  runCommand,
  evdi,
}:

let
  # libevdi's SONAME is libevdi.so.1, but evdi installs only libevdi.so: give the loader that
  # name next to it.
  libevdi = runCommand "libevdi-${evdi.version}" { } ''
    mkdir -p $out/lib
    ln -s ${evdi}/lib/libevdi.so $out/lib/libevdi.so
    ln -s ${evdi}/lib/libevdi.so $out/lib/libevdi.so.1
  '';
in
rustPlatform.buildRustPackage {
  pname = "hardcore_benz";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../kernel
      ../vino
      ../hardcore_benz
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  env.EVDI_LIB_DIR = "${libevdi}/lib";

  cargoBuildFlags = [ "--package=hardcore_benz" ];
  cargoTestFlags = [ "--workspace" ];

  meta = {
    description = "Userspace video driver for a USB dock";
    homepage = "https://github.com/phonkd/hardcore_benz";
    license = lib.licenses.gpl2Only;
    platforms = [ "x86_64-linux" ];
    mainProgram = "hardcore_benz";
  };
}
