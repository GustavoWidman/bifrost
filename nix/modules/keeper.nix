# services.bifrostd: the keeper. it holds the bridges, and runs an upstreamer of
# its own that carries them. another proxy in front takes 443 and the wildcard
# certificate and hands `*.<zone>` to `proxyPort`. nixpkgs has a
# services.bifrost, which is something else.
{ self, upstreamer }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  inherit (pkgs.stdenv.hostPlatform) system;

  cfg = config.services.bifrostd;
  tailscale = config.services.tailscale;
in
{
  options.services.bifrostd = {
    enable = lib.mkEnableOption "the keeper of bifrost's bridges";

    package = mkOption {
      type = types.package;
      default = self.packages.${system}.default;
      defaultText = lib.literalMD "the package of bifrost's own flake";
      description = "The bifrost package to run.";
    };

    upstreamer = mkOption {
      type = types.package;
      default = upstreamer.packages.${system}.default;
      defaultText = lib.literalMD "the upstreamer that bifrost's flake locks and tests with";
      description = "The upstreamer the keeper runs to carry the bridges.";
    };

    zone = mkOption {
      type = types.str;
      example = "preview.example.com";
      description = ''
        The domain bridges get their names under. `*.<zone>` has to lead to the proxy in front,
        and that proxy needs a certificate for it.
      '';
    };

    tailnetZone = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "tail.preview.example.com";
      description = ''
        A second domain for the same bridges, whose `*.<tailnetZone>` record leads to the proxy's
        tailnet address. A device of the tailnet that opens `*.<zone>` arrives with the address of
        its router, so `bifrost open --tailscale` needs this zone to know it. The proxy in front
        needs a certificate for it too, and hands it to `proxyPort` as well.
      '';
    };

    address = mkOption {
      type = types.str;
      example = "100.64.0.1";
      description = "This machine's tailnet address. The keeper listens on it alone.";
    };

    port = mkOption {
      type = types.port;
      default = 45733;
      description = "The port machines of the tailnet reach the keeper on.";
    };

    proxyPort = mkOption {
      type = types.port;
      default = 45734;
      description = "The port on 127.0.0.1 where the proxy in front hands over the requests for bridges, as plain HTTP with the client's address in X-Real-IP.";
    };

    allow = mkOption {
      type = types.nonEmptyListOf types.str;
      example = [
        "tag:fleet"
        "you@example.com"
      ];
      description = ''
        Who may open bridges and see, extend and close every bridge there is: nodes with one of
        these tailscale tags, and nodes that belong to one of these users.
      '';
    };

    maxLease = mkOption {
      type = types.str;
      default = "48h";
      example = "ever";
      description = ''
        The longest a bridge may stay open, like `12h` or `7d`. With `ever`, a machine may open
        one that stays until it's closed. A bridge that is opened without a time gets two days,
        or this if it's shorter.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    networking.firewall.interfaces.${tailscale.interfaceName}.allowedTCPPorts = [ cfg.port ];

    systemd.services.bifrostd = {
      description = "The keeper of bifrost's bridges";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ] ++ lib.optional tailscale.enable "tailscaled.service";
      after = [ "network-online.target" ] ++ lib.optional tailscale.enable "tailscaled.service";
      # the address may come minutes late, and the keeper is to be there once it does
      unitConfig.StartLimitIntervalSec = 0;

      serviceConfig = {
        # the tailnet address exists only once tailscaled has brought its interface up, seconds
        # after it starts. `tailscale wait` asks the kernel over netlink, which the sandbox
        # refuses, so it runs outside of it
        ExecStartPre = lib.optional tailscale.enable "+${lib.getExe tailscale.package} wait";
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.package)
            "serve"
            "--zone"
            cfg.zone
            "--listen"
            "${if lib.hasInfix ":" cfg.address then "[${cfg.address}]" else cfg.address}:${toString cfg.port}"
            "--proxy-port"
            (toString cfg.proxyPort)
            "--max"
            cfg.maxLease
            "--state"
            "/var/lib/bifrostd"
            "--runtime"
            "/run/bifrostd"
            "--upstreamer"
            (lib.getExe cfg.upstreamer)
          ]
          ++ lib.optionals (cfg.tailnetZone != null) [
            "--tailnet-zone"
            cfg.tailnetZone
          ]
          ++ lib.concatMap (who: [
            "--allow"
            who
          ]) cfg.allow
        );
        Restart = "on-failure";
        RestartSec = "1s";
        # a request that crosses takes two
        LimitNOFILE = 65536;

        DynamicUser = true;
        StateDirectory = "bifrostd";
        StateDirectoryMode = "0700";
        RuntimeDirectory = "bifrostd";
        RuntimeDirectoryMode = "0700";
        UMask = "0077";

        CapabilityBoundingSet = "";
        DevicePolicy = "closed";
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        NoNewPrivileges = true;
        PrivateDevices = true;
        PrivateTmp = true;
        PrivateUsers = true;
        ProcSubset = "pid";
        ProtectClock = true;
        ProtectControlGroups = true;
        ProtectHome = true;
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectProc = "invisible";
        ProtectSystem = "strict";
        RemoveIPC = true;
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
          "AF_UNIX"
        ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        # without ~@resources: upstreamer pins its workers to their cores
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
        ];
      };
    };
  };
}
