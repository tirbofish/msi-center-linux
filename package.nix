# Build with: nix-build -E '(import <nixpkgs> {}).callPackage ./package.nix {}'
{ lib, rustPlatform }:

rustPlatform.buildRustPackage {
  pname = "msi-center-linux";
  version = "0.1.0";

  src = lib.cleanSourceWith {
    src = ./.;
    filter = path: _: !(lib.elem (baseNameOf path) [ "target" "result" ]);
  };
  cargoLock.lockFile = ./Cargo.lock;

  postInstall = ''
    install -Dm644 msi-center.desktop -t $out/share/applications
  '';

  meta = {
    description = "Lightweight MSI Center for Linux: performance modes, GPU mode and battery limit from the tray";
    mainProgram = "msi-center";
    platforms = lib.platforms.linux;
  };
}
