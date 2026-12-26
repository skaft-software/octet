{
  description = "Fast rust coding agent, extensible in any language, multimodal inputs, deep provider integrations";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;

      # nix run/build will go without check phase
      # nix flake check will have check phase
      checks = forAllSystems (system: {
        test = self.packages.${system}.octet.overrideAttrs {
          doCheck = true;
        };
      });
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          cargoToml = pkgs.lib.importTOML ./Cargo.toml;
          version =
            cargoToml.package.version
              or (cargoToml.workspace.package.version
              or (self.shortRev or self.dirtyShortRev or "dev"));
        in
        rec {
          octet = pkgs.rustPlatform.buildRustPackage {
            pname = "octet";
            inherit version;
            __structuredAttrs = true;

            src = ./.;

            cargoLock.lockFile = ./Cargo.lock;

            # skip check phase
            doCheck = false;

            nativeBuildInputs = with pkgs; [
              pkg-config
            ];

            buildInputs = with pkgs; [
              sqlite
              zstd
            ];

            env = {
              LIBSQLITE3_SYS_USE_PKG_CONFIG = true;
              ZSTD_SYS_USE_PKG_CONFIG = true;
            };

            meta = {
              description = "Fast rust coding agent, extensible in any language, multimodal inputs, deep provider integrations";
              homepage = "https://github.com/skaft-software/octet";
              changelog = "https://github.com/skaft-software/octet/blob/main/CHANGELOG.md";
              license = pkgs.lib.licenses.mit;
              mainProgram = "octet";
            };
          };

          default = octet;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            # Uncomment to also put the Nix-built octet binary on PATH inside `nix develop`:
            # packages = [ self.packages.${system}.octet ];

            nativeBuildInputs = with pkgs; [
              pkg-config
              rustc
              cargo
              rust-analyzer
              clippy
              rustfmt
            ];

            buildInputs = with pkgs; [
              sqlite
              zstd
            ];

            env = {
              LIBSQLITE3_SYS_USE_PKG_CONFIG = true;
              ZSTD_SYS_USE_PKG_CONFIG = true;
            };
          };
        }
      );
    };
}
