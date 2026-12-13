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
      workspaceCargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      version = workspaceCargoToml.workspace.package.version;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter =
              path: type:
              let
                base = baseNameOf path;
              in
              !(
                base == "target"
                || base == "__pycache__"
                || pkgs.lib.hasPrefix "result" base
              )
              && pkgs.lib.cleanSourceFilter path type;
          };
          sisyphus = pkgs.rustPlatform.buildRustPackage {
            pname = "sisyphus";
            inherit version src;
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
              homepage = "https://git.a-stable.com/SJTUG/sisyphus";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "sisyphus";
            };
          };
          sisyphus-lsp = pkgs.rustPlatform.buildRustPackage {
            pname = "sisyphus-lsp";
            inherit version src;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [
              "--package"
              "sisyphus-lsp"
            ];
            cargoTestFlags = [
              "--package"
              "sisyphus-lsp"
            ];
            meta = {
              description = "Language Server Protocol (LSP) server for Sisyphus KDL v2.0.0 configurations";
              homepage = "https://git.a-stable.com/SJTUG/sisyphus";
              license = pkgs.lib.licenses.asl20;
              mainProgram = "sisyphus-lsp";
            };
          };
          sisyphus-schema-python = pkgs.python3Packages.buildPythonPackage {
            pname = "sisyphus-schema";
            inherit version src;
            pyproject = true;
            buildAndTestSubdir = "crates/sisyphus-schema-python";
            cargoDeps = pkgs.rustPlatform.importCargoLock {
              lockFile = ./Cargo.lock;
            };
            nativeBuildInputs = [
              pkgs.rustPlatform.cargoSetupHook
              pkgs.rustPlatform.maturinBuildHook
            ];
            nativeCheckInputs = [ pkgs.python3Packages.pytestCheckHook ];
            enabledTestPaths = [ "crates/sisyphus-schema-python/tests/test_sisyphus_schema.py" ];
            pythonImportsCheck = [ "sisyphus_schema" ];
          };
        in
        {
          default = sisyphus;
          inherit sisyphus sisyphus-lsp sisyphus-schema-python;
        }
      );

      checks = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          inherit (self.packages.${system}) sisyphus sisyphus-lsp sisyphus-schema-python;
          fmt = pkgs.runCommand "sisyphus-fmt" { nativeBuildInputs = [ pkgs.rustfmt ]; } ''
            cargo fmt --manifest-path ${./Cargo.toml} --all -- --check || rustfmt --check --edition 2024 $(find ${./.} -name '*.rs' -not -path '*/target/*')
            touch $out
          '';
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
              pkgs.maturin
              pkgs.python3
              pkgs.python3Packages.pytest
            ];
          };
        }
      );
    };
}
