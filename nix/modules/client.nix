# programs.bifrost: the command, and where it finds the keeper. nixos and
# nix-darwin share this file.
{ self }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;

  cfg = config.programs.bifrost;
in
{
  options.programs.bifrost = {
    enable = lib.mkEnableOption "bifrost, which makes a port of this machine public for a while";

    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalMD "the package of bifrost's own flake";
      description = "The bifrost package to install.";
    };

    url = mkOption {
      type = types.str;
      example = "http://100.64.0.1:45733";
      description = ''
        Where the keeper answers, on the tailnet. Its host is an IP address, a single label or a
        name under ts.net, since the keeper refuses every other one.
      '';
    };

    relayPorts = {
      from = mkOption {
        type = types.port;
        default = 45740;
        description = "The first TCP port a relay may listen on. Every open bridge of this machine takes one.";
      };
      to = mkOption {
        type = types.port;
        default = 45839;
        description = "The last TCP port a relay may listen on.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    # a file and not a variable, since agents also start outside of a shell
    environment.etc."bifrost/config.toml".source = (pkgs.formats.toml { }).generate "bifrost.toml" {
      inherit (cfg) url;
      relay-ports = "${toString cfg.relayPorts.from}-${toString cfg.relayPorts.to}";
    };
  };
}
