{
  lib,
  rustPlatform,
  versionCheckHook,
}:

let
  manifest = (lib.importTOML ../Cargo.toml).package;
in
rustPlatform.buildRustPackage {
  pname = manifest.name;
  inherit (manifest) version;

  src = lib.cleanSource ../.;

  cargoLock.lockFile = ../Cargo.lock;

  # Keep rusqlite's bundled SQLite, as in every other build of latchrun. Since
  # 26.11, nixpkgs otherwise makes Rust crates link system libraries.
  dontCargoUseSystemLibs = true;

  # CI runs the full suite; the package build only proves the binary starts.
  doCheck = false;
  doInstallCheck = true;
  nativeInstallCheckInputs = [ versionCheckHook ];

  meta = {
    inherit (manifest) description;
    homepage = manifest.repository;
    license = lib.licenses.mit;
    mainProgram = "latchrun";
    platforms = lib.platforms.unix;
  };
}
