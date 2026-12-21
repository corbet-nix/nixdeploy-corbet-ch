# nixdeploy.metrics -- system-manager module: publication and convergence
# readings as node_exporter textfile series.
#
# The same writer contract as the NixOS module
# (`MANIFEST_URL=<url> nixdeploy-metrics.sh HOST ROOT PLANE STATEFILE OUTPUT`,
# required tools coreutils, curl, jq), run for this host only: after every
# receiver run and every five minutes, into the textfile collector's
# directory. This module names no NixOS-only option -- there is no
# networking.hostName here (host is required, stated by the caller) and no
# node_exporter option tree (the host's own collector reads the directory).
#
# Opt-in only: exported as `systemManagerModules.metrics`, not imported by
# `systemManagerModules.default`.
{ config, lib, pkgs, ... }:

let
  cfg = config.nixdeploy.metrics;

  # The shell is named by its absolute store path (`pkgs.runtimeShell`),
  # never by the bare name `bash`: a systemd service's PATH carries no bash,
  # and `pkgs.writeShellApplication` does not put bash on PATH either, so a
  # bare `exec bash` would die with "exec: bash: not found" (127) on every
  # run. Same reasoning as the NixOS module.
  writer = pkgs.writeShellApplication {
    name = "nixdeploy-metrics";
    runtimeInputs = [ pkgs.coreutils pkgs.curl pkgs.jq ];
    text = ''
      export MANIFEST_URL=${lib.escapeShellArg cfg.manifestUrl}
      exec ${pkgs.runtimeShell} ${cfg.writerScript} "$@"
    '';
  };

  run = t: "${lib.getExe writer} ${lib.escapeShellArgs [ t.host t.root t.plane t.statefile t.out ]}";

  self = {
    host = cfg.host;
    root = "/";
    plane = cfg.plane;
    statefile = "${cfg.stateDir}/state.json";
    out = "${cfg.textfileDir}/nixdeploy.prom";
  };
in
{
  options.nixdeploy.metrics = {
    enable = lib.mkEnableOption "nixdeploy publication and convergence textfile metrics";

    manifestUrl = lib.mkOption {
      type = lib.types.str;
      example = "https://rollout.example.test/stable.json";
      description = ''
        URL of the signed manifest the writer fetches (exported to it as
        MANIFEST_URL). Required when metrics are enabled; there is no
        default operator URL to fall back to, on purpose.
      '';
    };

    writerScript = lib.mkOption {
      type = lib.types.path;
      example = lib.literalExpression ''./path/to/nixdeploy-metrics.sh'';
      description = ''
        Path to the writer script implementing
        `nixdeploy-metrics.sh HOST ROOT PLANE STATEFILE OUTPUT` under
        MANIFEST_URL. Required when metrics are enabled; wrapped with
        coreutils, curl and jq on PATH, an absolute shell path, and
        MANIFEST_URL exported.
      '';
    };

    textfileDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/node-exporter-textfile";
      description = "Directory the host's textfile collector reads the series from.";
    };

    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/nixdeploy-metrics";
      description = "Directory holding the writer's state file.";
    };

    host = lib.mkOption {
      type = lib.types.str;
      description = "The name the publication knows this host by (label host).";
    };

    plane = lib.mkOption {
      type = lib.types.str;
      default = "system-manager";
      description = "The receiver's plane (converged-<plane>.json).";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.manifestUrl != "";
        message = "nixdeploy.metrics: manifestUrl must be non-empty when metrics are enabled (set nixdeploy.metrics.manifestUrl).";
      }
    ];

    systemd.tmpfiles.rules = [
      "d ${cfg.textfileDir} 0755 root root - -"
      "d ${cfg.stateDir} 0700 root root - -"
    ];

    systemd.services.nixdeploy-metrics = {
      description = "Publication and convergence readings of this host as textfile metrics";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = run self;
      };
    };

    # After every receiver run (it rewrites converged-<plane>.json) and
    # every five minutes (the timer below, for the publication age).
    systemd.paths.nixdeploy-metrics = {
      wantedBy = [ "paths.target" ];
      pathConfig.PathChanged = "/var/lib/nixdeploy/converged-${cfg.plane}.json";
    };

    systemd.timers.nixdeploy-metrics = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "2min";
        OnUnitActiveSec = "5min";
      };
    };
  };
}
