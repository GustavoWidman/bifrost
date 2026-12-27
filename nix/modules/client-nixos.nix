# what programs.bifrost needs of nixos beyond the command: the firewall lets
# the tailnet reach the ports relays listen on. a relay itself takes
# connections from the keeper only.
{ config, lib, ... }:
let
  cfg = config.programs.bifrost;
in
{
  config = lib.mkIf cfg.enable {
    networking.firewall.interfaces.${config.services.tailscale.interfaceName}.allowedTCPPortRanges = [
      cfg.relayPorts
    ];
  };
}
