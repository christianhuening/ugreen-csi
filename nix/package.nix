# The ugreen-csi program. Called with `pkgsStatic.callPackage`, it becomes a static binary.
{
  lib,
  rustPlatform,
  # Adds the programs that VM tests use to call parts of the driver:
  #   self.packages.x86_64-linux.default.override { testSupport = true; }
  testSupport ? false,
}:

let
  manifest = (lib.importTOML ../Cargo.toml).package;
in
rustPlatform.buildRustPackage {
  pname = manifest.name;
  inherit (manifest) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.lock
      ../Cargo.toml
      ../build.rs
      ../src
      (lib.fileset.fileFilter (file: file.hasExt "proto") ../proto)
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  buildFeatures = lib.optional testSupport "test-support";

  # `cargo test` runs in CI. Here it would build everything a second time.
  doCheck = false;

  meta = {
    inherit (manifest) description;
    homepage = manifest.repository;
    license = lib.licenses.asl20;
    mainProgram = "ugreen-csi";
    platforms = lib.platforms.linux;
  };
}
