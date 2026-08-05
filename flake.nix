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
          # Round 2 (contract 3): the built binary on PATH inside `nix
          # develop` — the extension's `which pi-teammode-core` discovery
          # tier works for nix users without any cargo build ceremony.
          self.packages.${system}.pi-teammode-core
        ];
        shellHook = ''
          echo "pi-teammode dev: rustc $(rustc --version) | node $(node --version) | core $(pi-teammode-core --version)"
        '';
      };

      packages.pi-teammode-core = rustPlatform.buildRustPackage {
        pname = "pi-teammode-core";
        version = "0.1.0";
        src = ./pi-teammode-core;
        # Round 2 (contract 3): RECOMPUTED 2026-08-05 — the 10-dep
        # Cargo.lock's vendor hash (verified via the nix build flow).
        cargoHash = "sha256-EzwoF2mJe9SrRhklGTp3CLLsV0BELn8Pnu0DARMrx40=";
        # The check gate runs INSIDE the package's checkPhase — the only
        # sandbox context with the vendored deps available (a bare
        # runCommand check has no cargo registry; `--offline` then fails
        # to resolve). Every `nix build` therefore runs the tests.
        checkPhase = ''
          cargo test --locked --offline
          cargo clippy --all-targets -- -D warnings
          cargo fmt --check
        '';
        meta.platforms = pkgs.lib.platforms.unix;
      };

      packages.default = self.packages.${system}.pi-teammode-core;

      # Round 2 (contract 3): the reproducible test gate — `nix flake
      # check` builds the package, which runs the checkPhase (cargo test +
      # clippy -D warnings + fmt --check). The durable fix for the
      # recurring cargoHash breakage: a dependency change now fails the
      # gate loudly instead of silently breaking `nix build`.
      checks.default = self.packages.${system}.pi-teammode-core;
    });
}
