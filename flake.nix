{
  description = "Sisyphus — SJTUG mirror synchronization manager";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = self.packages.${system}.sisyphus;
          sisyphus = pkgs.rustPlatform.buildRustPackage {
            pname = "sisyphus";
            version = "0.1.0";
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "--package"
              "sisyphus"
            ];
            cargoTestFlags = [
              "--workspace"
              "--exclude"
              "sisyphus-schema-python"
            ];
            meta = {
              description = "Mirror synchronization manager for SJTUG";
              homepage = "https://github.com/sjtug/sisyphus";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "sisyphus";
            };
          };
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc
              pkgs.cargo
              pkgs.rustfmt
              pkgs.clippy
            ];
          };
        }
      );
    };
}
