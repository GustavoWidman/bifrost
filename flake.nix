{
  description = "Public previews of local ports, over your own tailnet and your own proxy";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
    flake-parts.url = "github:hercules-ci/flake-parts";
    devshell.url = "github:numtide/devshell";
    # the proxy the keeper runs. with its own nixpkgs, which is what
    # cache.r3dlust.com holds a build of
    upstreamer.url = "github:GustavoWidman/upstreamer/stable";
  };

  outputs =
    inputs@{
      flake-parts,
      crane,
      devshell,
      upstreamer,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } (
      { self, flake-parts-lib, ... }:
      let
        inherit (flake-parts-lib) importApply;
        client = importApply ./nix/modules/client.nix { inherit self; };
        keeper = importApply ./nix/modules/keeper.nix { inherit self upstreamer; };
      in
      {
        systems = [
          "aarch64-darwin"
          "aarch64-linux"
          "x86_64-linux"
        ];
        imports = [ devshell.flakeModule ];

        flake = {
          nixosModules.default.imports = [
            client
            ./nix/modules/client-nixos.nix
            keeper
          ];
          darwinModules.default = client;
        };

        perSystem =
          {
            pkgs,
            lib,
            system,
            ...
          }:
          let
            proxy = upstreamer.packages.${system}.default;
            bifrost = pkgs.callPackage ./nix/package.nix {
              craneLib = crane.mkLib pkgs;
              upstreamer = proxy;
            };
          in
          {
            packages.default = bifrost;

            checks = {
              inherit bifrost;
            }
            // bifrost.passthru.checks
            // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
              nixos = pkgs.testers.runNixOSTest (import ./nix/test.nix { inherit self upstreamer; });
            };

            devshells.default = {
              packages = [
                pkgs.cargo
                pkgs.rustc
                pkgs.clippy
                pkgs.rustfmt
                pkgs.rust-analyzer
                proxy
              ];
              env = [
                {
                  name = "RUST_SRC_PATH";
                  value = "${pkgs.rustPlatform.rustLibSrc}";
                }
              ];
              motd = "";
            };
          };
      }
    );
}
