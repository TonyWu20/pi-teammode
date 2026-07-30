{
  description = "pi-teammode — collaborative multi-agent discussion with Rust core";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, fenix, flake-utils, ... }:
    flake-utils.lib.eachDefaultSystem (system: let
      pkgs = import nixpkgs { inherit system; };
      rust-toolchain = fenix.packages.${system}.fromToolchainFile {
        file = ./rust-toolchain.toml;
        sha256 = "sha256-A1abGIbOtcBSdrUMhDGrER3pRM1hQP4fp9gh3Y4PKc8=";
      };
      rustPlatform = pkgs.makeRustPlatform {
        cargo = rust-toolchain;
        rustc = rust-toolchain;
      };
    in {
      devShells.default = pkgs.mkShell {
        buildInputs = [
          rust-toolchain
          pkgs.nodejs
        ];
        shellHook = ''
          echo "pi-teammode dev: rustc $(rustc --version) | node $(node --version)"
        '';
      };

      packages.pi-teammode-core = rustPlatform.buildRustPackage {
        pname = "pi-teammode-core";
        version = "0.1.0";
        src = ./pi-teammode-core;
        cargoHash = "sha256-is1ZZ+quUoFs5QqkC1sBTIcZjW+qIWSFhbfLHC2U2v0=";
        meta.platforms = pkgs.lib.platforms.unix;
      };

      packages.default = self.packages.${system}.pi-teammode-core;
    });
}
