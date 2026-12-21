# Opt-in NixOS module: announce local nixdeploy publications over UDP datagrams.
#
# Watches a local signed channel file via systemd.paths PathChanged and triggers
# a hardened oneshot service running the bash-builtin sender from lib/nudge-send.nix.
{ config, lib, pkgs, ... }:
let
  cfg = config.nixdeploy.nudge.sender;
  mkSender = import ../lib/nudge-send.nix { inherit lib pkgs; };
in
{
  options.nixdeploy.nudge.sender = {
    enable = lib.mkEnableOption "announcing local nixdeploy publications over UDP datagrams";

    channel = lib.mkOption {
      type = lib.types.str;
      default = "";
      example = "/var/lib/nixdeploy-publisher/origin/channels/stable.json";
      description = "Local signed channel file watched via systemd.paths PathChanged.";
    };

    port = lib.mkOption {
      type = lib.types.port;
      example = 47314;
      description = "UDP destination port on the receiving hosts.";
    };

    addresses = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "192.0.2.10" "198.51.100.10" ];
      description = "IP addresses that receive the advisory UDP datagram on each publication.";
    };

    payload = lib.mkOption {
      type = lib.types.str;
      default = "published";
      description = "Data-free advisory payload bytes sent in each UDP datagram.";
    };

    unitName = lib.mkOption {
      type = lib.types.str;
      default = "nixdeploy-nudge";
      description = "Base name of the systemd path and oneshot service units.";
    };

    package = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = mkSender { inherit (cfg) addresses port payload; name = cfg.unitName; };
      defaultText = lib.literalExpression "<nixdeploy-nudge sender package>";
      description = "Built sender application executed by the nudge service.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.channel != "";
        message = "nixdeploy.nudge.sender.channel must be non-empty when enabled.";
      }
      {
        assertion = cfg.addresses != [ ];
        message = "nixdeploy.nudge.sender.addresses must be non-empty when enabled.";
      }
      {
        assertion = cfg.payload != "";
        message = "nixdeploy.nudge.sender.payload must be non-empty when enabled.";
      }
      {
        assertion = cfg.unitName != "";
        message = "nixdeploy.nudge.sender.unitName must be non-empty when enabled.";
      }
    ];

    systemd.paths.${cfg.unitName} = {
      description = "nixdeploy nudge: watch the local signed channel";
      wantedBy = [ "paths.target" ];
      pathConfig.PathChanged = cfg.channel;
    };

    systemd.services.${cfg.unitName} = {
      description = "nixdeploy nudge: announce a new publication to remote receivers";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${cfg.package}/bin/${cfg.unitName}";
        DynamicUser = true;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
      };
    };
  };
}
