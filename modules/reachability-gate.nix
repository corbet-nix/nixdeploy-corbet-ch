# Opt-in NixOS module: the post-activation network reachability health gate.
#
# This is NOT a second rollback system: it is a command the nixdeploy
# receiver already runs after an activation (nixdeploy.receiver.healthGate);
# a non-zero exit makes the receiver roll back and pin the rejected target.
# The script itself is NOT this repo's code: it reads the GATE_*
# environment variables set by the wrapper below and is supplied by the
# operator through `script`. Host addresses are passed in by the host's
# own configuration, never written here.
{ config, lib, pkgs, ... }:
let
  cfg = config.nixdeploy.reachabilityGate;

  peerType = lib.types.submodule {
    options = {
      name = lib.mkOption {
        type = lib.types.str;
        description = "Peer name carried into the GATE_* peer spec.";
      };
      host = lib.mkOption {
        type = lib.types.str;
        description = "Peer address that must accept a TCP connection.";
      };
      port = lib.mkOption {
        type = lib.types.port;
        default = 22;
        description = "Peer port that must accept a TCP connection.";
      };
    };
  };

  spec = p: "${p.name}=${p.host}:${toString p.port}";
  specs = ps: lib.concatStringsSep " " (map spec ps);

  wrapper = pkgs.writeShellApplication {
    name = "nixdeploy-net-reachability-gate";
    runtimeInputs = [ pkgs.iproute2 pkgs.iputils pkgs.coreutils pkgs.gnugrep pkgs.bash pkgs.jq ];
    text = ''
      export GATE_LAN_IF=${lib.escapeShellArg cfg.lan.interface}
      export GATE_LAN_ADDR=${lib.escapeShellArg cfg.lan.address}
      export GATE_GATEWAY=${lib.escapeShellArg cfg.lan.gateway}
      export GATE_LAN_PEERS=${lib.escapeShellArg (specs cfg.lan.peers)}
      export GATE_SSH_PORT=${toString cfg.lan.sshPort}
      export GATE_OVERLAY_IF=${lib.escapeShellArg (if cfg.overlay.interface == null then "" else cfg.overlay.interface)}
      export GATE_OVERLAY_ADDR=${lib.escapeShellArg cfg.overlay.address}
      export GATE_OVERLAY_PEERS=${lib.escapeShellArg (specs cfg.overlay.peers)}
      export GATE_ATTEMPTS=${toString cfg.attempts}
      export GATE_INTERVAL=${toString cfg.intervalSeconds}
      export GATE_PROBE_TIMEOUT=${toString cfg.probeTimeoutSeconds}
      exec ${pkgs.runtimeShell} ${lib.escapeShellArg (toString cfg.script)} "$@"
    '';
  };
in
{
  options.nixdeploy.reachabilityGate = {
    enable = lib.mkEnableOption "the post-activation network reachability health gate";

    script = lib.mkOption {
      type = lib.types.path;
      example = lib.literalExpression "./path/to/reachability-gate.sh";
      description = "Path to the reachability gate script reading GATE_* environment variables. Wrapped with iproute2, iputils, coreutils, gnugrep, bash and jq on PATH and executed via an absolute shell path.";
    };

    lan = {
      interface = lib.mkOption {
        type = lib.types.str;
        default = "br0";
        description = "LAN interface that must carry the LAN address.";
      };

      address = lib.mkOption {
        type = lib.types.str;
        example = "192.0.2.10";
        description = "LAN address the interface must carry; sshd must answer here.";
      };

      gateway = lib.mkOption {
        type = lib.types.str;
        example = "192.0.2.1";
        description = "Router that must answer ICMP via the LAN interface.";
      };

      peers = lib.mkOption {
        type = lib.types.listOf peerType;
        default = [ ];
        description = "LAN peers that must ALL accept a TCP connection.";
      };

      sshPort = lib.mkOption {
        type = lib.types.port;
        default = 22;
        description = "Port sshd must answer on the LAN address.";
      };
    };

    overlay = {
      interface = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Overlay interface, when the host has one.";
      };

      address = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "Overlay address the interface must carry.";
      };

      peers = lib.mkOption {
        type = lib.types.listOf peerType;
        default = [ ];
        description = "Overlay peers; ANY one answering is enough, so one peer being down never fails the gate.";
      };
    };

    attempts = lib.mkOption {
      type = lib.types.ints.positive;
      default = 12;
      description = "Rounds before failing. Total bound is roughly attempts x (intervalSeconds + probe time).";
    };

    intervalSeconds = lib.mkOption {
      type = lib.types.ints.positive;
      default = 5;
      description = "Seconds between gate rounds.";
    };

    probeTimeoutSeconds = lib.mkOption {
      type = lib.types.ints.positive;
      default = 3;
      description = "Timeout of a single probe.";
    };

    package = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      description = "Built reachability gate wrapper application.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.lan.interface != "";
        message = "nixdeploy.reachabilityGate.lan.interface must be non-empty when enabled.";
      }
      {
        assertion = cfg.lan.address != "";
        message = "nixdeploy.reachabilityGate.lan.address must be non-empty when enabled.";
      }
      {
        assertion = cfg.lan.gateway != "";
        message = "nixdeploy.reachabilityGate.lan.gateway must be non-empty when enabled.";
      }
      {
        assertion = cfg.overlay.interface == null || (cfg.overlay.interface != "" && cfg.overlay.address != "");
        message = "nixdeploy.reachabilityGate.overlay.address must be non-empty when an overlay interface is set.";
      }
    ];

    nixdeploy.reachabilityGate.package = wrapper;

    # Independently runnable by hand, like the metrics writer.
    environment.systemPackages = [ cfg.package ];
  };
}
