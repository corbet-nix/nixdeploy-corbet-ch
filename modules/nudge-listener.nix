# Shared socket-activated UDP publication nudge listener module builder.
#
# Instantiated by modules/nudge-listener-nixos.nix and
# modules/nudge-listener-system-manager.nix with each backend's default tool
# paths. References no NixOS-only options so it stays loadable under
# system-manager.
{ defaultSystemctl, defaultRunuser, defaultEnv }:
{ config, lib, pkgs, ... }:
let
  cfg = config.nixdeploy.nudge.listener;

  senderEnabled =
    if lib.hasAttrByPath [ "nixdeploy" "nudge" "sender" "enable" ] config then
      let t = builtins.tryEval config.nixdeploy.nudge.sender.enable;
      in t.success && t.value
    else
      false;

  senderUnitName =
    if senderEnabled && lib.hasAttrByPath [ "nixdeploy" "nudge" "sender" "unitName" ] config then
      let t = builtins.tryEval config.nixdeploy.nudge.sender.unitName;
      in if t.success then t.value else null
    else
      null;

  userTriggers = lib.concatMapStringsSep "\n"
    (u: ''
      if uid=$(id -u ${lib.escapeShellArg u}); then
        ${lib.escapeShellArg cfg.runuserPath} -u ${lib.escapeShellArg u} -- ${lib.escapeShellArg cfg.envPath} "XDG_RUNTIME_DIR=/run/user/$uid" \
          ${lib.escapeShellArg cfg.systemctlPath} --user start --no-block ${lib.escapeShellArg cfg.receiverService} || true
      fi
    '')
    cfg.users;

  start = pkgs.writeShellApplication {
    name = "nixdeploy-nudge-start";
    runtimeInputs = [ pkgs.coreutils ];
    text = ''
      # Consume queued datagrams so the socket unit does not immediately retrigger.
      while dd bs=512 count=1 iflag=nonblock of=/dev/null status=none 2>/dev/null; do :; done
      echo "nixdeploy-nudge: publication announced; starting the receivers"
      ${lib.optionalString cfg.startSystemReceiver ''
        ${lib.escapeShellArg cfg.systemctlPath} start --no-block ${lib.escapeShellArg cfg.receiverService} || true
      ''}
      ${userTriggers}
    '';
  };
in
{
  options.nixdeploy.nudge.listener = {
    enable = lib.mkEnableOption "starting nixdeploy receivers on a UDP publication nudge (socket-activated)";

    port = lib.mkOption {
      type = lib.types.port;
      example = 47314;
      description = "UDP port the datagram socket listens on.";
    };

    listenAddress = lib.mkOption {
      type = lib.types.str;
      default = "0.0.0.0";
      description = "Bind address for ListenDatagram.";
    };

    unitName = lib.mkOption {
      type = lib.types.str;
      default = "nixdeploy-nudge";
      description = "Base name of the systemd socket and oneshot service units.";
    };

    startSystemReceiver = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether a datagram triggers the system-level receiver service.";
    };

    receiverService = lib.mkOption {
      type = lib.types.str;
      default = "nixdeploy-receiver.service";
      description = "Systemd service unit started for each triggered plane.";
    };

    users = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "alice" ];
      description = "Users whose --user home-plane receiver is started on a nudge.";
    };

    triggerLimitIntervalSec = lib.mkOption {
      type = lib.types.str;
      default = "10s";
      description = "Time window for systemd socket TriggerLimitIntervalSec.";
    };

    triggerLimitBurst = lib.mkOption {
      type = lib.types.ints.positive;
      default = 5;
      description = "Maximum activations within TriggerLimitIntervalSec.";
    };

    systemctlPath = lib.mkOption {
      type = lib.types.str;
      default = defaultSystemctl pkgs;
      defaultText = lib.literalExpression "<backend default systemctl path>";
      description = "Path to the systemctl binary invoked by the listener.";
    };

    runuserPath = lib.mkOption {
      type = lib.types.str;
      default = defaultRunuser pkgs;
      defaultText = lib.literalExpression "<backend default runuser path>";
      description = "Path to the runuser binary invoked for user-plane receivers.";
    };

    envPath = lib.mkOption {
      type = lib.types.str;
      default = defaultEnv pkgs;
      defaultText = lib.literalExpression "<backend default env path>";
      description = "Path to the env binary invoked for user-plane receivers.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.startSystemReceiver || cfg.users != [ ];
        message = "nixdeploy.nudge.listener must trigger at least one plane (startSystemReceiver = true or non-empty users).";
      }
      {
        assertion = cfg.unitName != "";
        message = "nixdeploy.nudge.listener.unitName must be non-empty when enabled.";
      }
      {
        assertion = cfg.receiverService != "";
        message = "nixdeploy.nudge.listener.receiverService must be non-empty when enabled.";
      }
      {
        assertion = !(senderEnabled && senderUnitName != null && cfg.unitName == senderUnitName);
        message = "nixdeploy.nudge.listener.unitName must differ from nixdeploy.nudge.sender.unitName when both are enabled on the same host.";
      }
    ];

    systemd.sockets.${cfg.unitName} = {
      description = "Publication nudge listener (one data-free UDP datagram)";
      wantedBy = [ "sockets.target" ];
      socketConfig = {
        ListenDatagram = "${cfg.listenAddress}:${toString cfg.port}";
        TriggerLimitIntervalSec = cfg.triggerLimitIntervalSec;
        TriggerLimitBurst = cfg.triggerLimitBurst;
      };
    };

    systemd.services.${cfg.unitName} = {
      description = "Start the nixdeploy receivers for a published target";
      serviceConfig = {
        Type = "oneshot";
        StandardInput = "socket";
        # Inheriting a connectionless datagram socket fails every write with
        # "Destination address required", so both output streams must go to journal.
        StandardOutput = "journal";
        StandardError = "journal";
        ExecStart = "${start}/bin/nixdeploy-nudge-start";
      };
    };
  };
}
