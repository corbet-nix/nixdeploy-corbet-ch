# Opt-in NixOS module: the dead-man rollback tool and its boot-resume unit.
#
# Arming the tool starts a countdown; on expiry it switches back to the
# generation current at arm time, records the rejected system as the
# receiver's rejected-target pin, and keeps the paused timers held until
# the operator releases them. The script itself is NOT this repo's code:
# it implements the arm/disarm/release/status/fire/resume contract under
# the DEADMAN_* environment variables and is supplied by the operator
# through `script`, wrapped here with its tools on PATH.
#
# The wrapper SOURCES the script instead of exec-ing it: the script sets
# its own binary path from $0 and re-invokes itself (`deadman fire`)
# through systemd-run, and sourcing keeps $0 pointing at the wrapped
# binary -- with the DEADMAN_* exports and runtime inputs in effect --
# without reading the script at evaluation time (no import-from-derivation).
{ config, lib, pkgs, ... }:
let
  cfg = config.nixdeploy.deadman;

  wrapper = pkgs.writeShellApplication {
    name = "deadman";
    runtimeInputs = [ pkgs.coreutils pkgs.systemd pkgs.util-linux pkgs.gnused pkgs.nix pkgs.bash pkgs.jq ];
    text = ''
      export DEADMAN_STATE=${lib.escapeShellArg cfg.stateDir}
      export DEADMAN_REJECTED_FILE=${lib.escapeShellArg (lib.optionalString cfg.recordRejected "${cfg.receiverStateDir}/rejected-target-${cfg.receiverPlane}.json")}
      export DEADMAN_PLANE=${lib.escapeShellArg cfg.receiverPlane}
      export DEADMAN_PAUSE=${lib.escapeShellArg (lib.concatStringsSep " " cfg.pauseTimers)}
      # shellcheck source=/dev/null
      source ${lib.escapeShellArg (toString cfg.script)} "$@"
    '';
  };
in
{
  options.nixdeploy.deadman = {
    enable = lib.mkEnableOption "the nixdeploy dead-man rollback tool and boot-resume unit";

    script = lib.mkOption {
      type = lib.types.path;
      example = lib.literalExpression "./path/to/deadman.sh";
      description = "Path to the deadman script implementing arm/disarm/release/status/fire/resume under DEADMAN_* environment variables. Wrapped with coreutils, systemd, util-linux, gnused, nix, bash and jq on PATH; sourced so $0 resolves to the wrapped deadman binary (preserving systemd-run re-invocation).";
    };

    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/deadman";
      description = "Persistent root-only state directory for countdown, hold, and lock files.";
    };

    recordRejected = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether a fire records the rejected system as the nixdeploy receiver's rejected-target pin.";
    };

    receiverStateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/nixdeploy";
      description = "The receiver's state directory holding rejected-target-<plane>.json.";
    };

    receiverPlane = lib.mkOption {
      type = lib.types.str;
      default = "nixos";
      description = "The receiver plane name the rejected-target pin belongs to.";
    };

    pauseTimers = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "nixdeploy-receiver.timer" ];
      description = "Systemd timer unit names paused while armed and held after a fire until operator release.";
    };

    package = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      description = "Built deadman wrapper application.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.hasPrefix "/" cfg.stateDir;
        message = "nixdeploy.deadman.stateDir must be an absolute path.";
      }
      {
        assertion = !cfg.recordRejected || (lib.hasPrefix "/" cfg.receiverStateDir && cfg.receiverPlane != "");
        message = "nixdeploy.deadman.receiverStateDir must be an absolute path and receiverPlane non-empty when recordRejected is enabled.";
      }
      {
        assertion = lib.all (t: lib.hasSuffix ".timer" t && t != ".timer") cfg.pauseTimers;
        message = "nixdeploy.deadman.pauseTimers entries must be timer unit names ending in .timer.";
      }
    ];

    nixdeploy.deadman.package = wrapper;

    environment.systemPackages = [ cfg.package ];

    # Static hold: while the pause file exists, no boot, activation or
    # operator start brings a paused timer back. The script also writes
    # the same condition as a runtime drop-in; this copy survives a reboot.
    systemd.timers = lib.genAttrs (map (lib.removeSuffix ".timer") cfg.pauseTimers) (_: {
      unitConfig.ConditionPathExists = "!${cfg.stateDir}/paused-timers";
    });

    systemd.services.deadman-resume = {
      description = "deadman: re-arm a pending countdown after boot";
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${cfg.package}/bin/deadman resume";
      };
    };
  };
}
