# nixdeploy.metrics -- NixOS module: publication and convergence timings as
# node_exporter textfile series.
#
# After every receiver run (it rewrites
# /var/lib/nixdeploy/converged-<plane>.json) a oneshot unit runs the writer
# script once per target and writes /var/lib/node-exporter-textfile/nixdeploy.prom.
# The writer itself is NOT this repo's code: it implements the CLI/env contract
# `MANIFEST_URL=<url> nixdeploy-metrics.sh HOST ROOT PLANE STATEFILE OUTPUT`
# (required tools on PATH: coreutils, curl, jq) and is supplied by the operator
# through `writerScript`. This module wraps it in a shell application that
# exports MANIFEST_URL and puts those tools on PATH, so the systemd unit needs
# nothing of its own.
#
# Opt-in only: this module is exported as `nixosModules.metrics` and is not
# imported by `nixosModules.default`. A machine that reads another machine's
# root filesystem declares that receiver in `extraHosts` and gets its series
# under that machine's own name; an extra host's failure never hides this
# host's own series (its ExecStart is prefixed `-`, systemd's ignore-failure
# marker).
{ config, lib, pkgs, ... }:

let
  cfg = config.nixdeploy.metrics;

  # The writer shell application: the operator's script with MANIFEST_URL
  # exported and the three tools its contract requires on PATH.
  writer = pkgs.writeShellApplication {
    name = "nixdeploy-metrics";
    runtimeInputs = [ pkgs.coreutils pkgs.curl pkgs.jq ];
    text = ''
      export MANIFEST_URL=${lib.escapeShellArg cfg.manifestUrl}
      exec bash ${cfg.writerScript} "$@"
    '';
  };

  self = {
    host = cfg.host;
    root = "/";
    plane = cfg.plane;
    statefile = "${cfg.stateDir}/state.json";
    out = "${cfg.textfileDir}/nixdeploy.prom";
  };

  extras = map
    (h: h // {
      statefile = "${cfg.stateDir}/state-${h.host}.json";
      out = "${cfg.textfileDir}/nixdeploy-${h.host}.prom";
    })
    cfg.extraHosts;

  targets = [ self ] ++ extras;

  converged = t: "${lib.removeSuffix "/" t.root}/var/lib/nixdeploy/converged-${t.plane}.json";

  run = t: "${lib.getExe writer} ${lib.escapeShellArgs [ t.host t.root t.plane t.statefile t.out ]}";
in
{
  options.nixdeploy.metrics = {
    enable = lib.mkEnableOption "nixdeploy publication and convergence textfile metrics";

    manifestUrl = lib.mkOption {
      type = lib.types.str;
      default = config.nixdeploy.receiver.manifest.url or "";
      defaultText = lib.literalExpression "config.nixdeploy.receiver.manifest.url or \"\"";
      example = "https://rollout.example.test/stable.json";
      description = ''
        URL of the signed manifest the writer fetches (exported to it as
        MANIFEST_URL). Defaults to this machine's receiver manifest URL when
        the receiver module is composed; state it directly when it is not.
        Must be non-empty when metrics are enabled -- there is no default
        operator URL to fall back to, on purpose: a metrics module must not
        silently talk to somebody else's rollout.
      '';
    };

    writerScript = lib.mkOption {
      type = lib.types.path;
      example = lib.literalExpression ''./path/to/nixdeploy-metrics.sh'';
      description = ''
        Path to the writer script implementing
        `nixdeploy-metrics.sh HOST ROOT PLANE STATEFILE OUTPUT` under
        MANIFEST_URL. Required when metrics are enabled; wrapped with
        coreutils, curl and jq on PATH and MANIFEST_URL exported.
      '';
    };

    textfileDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/node-exporter-textfile";
      description = "Directory the node_exporter textfile collector reads the series from.";
    };

    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/nixdeploy-metrics";
      description = "Directory holding the writer's per-target state files.";
    };

    host = lib.mkOption {
      type = lib.types.str;
      default = config.networking.hostName;
      defaultText = lib.literalExpression "config.networking.hostName";
      description = "The name this host's series carry (label host).";
    };

    plane = lib.mkOption {
      type = lib.types.str;
      default = "nixos";
      description = "The receiver plane this host reports (converged-<plane>.json).";
    };

    extraHosts = lib.mkOption {
      type = lib.types.listOf (lib.types.submodule {
        options = {
          host = lib.mkOption {
            type = lib.types.str;
            description = "The name the series carry (label host).";
          };
          root = lib.mkOption {
            type = lib.types.str;
            description = "Where this host sees that receiver's root file system (read only).";
          };
          plane = lib.mkOption {
            type = lib.types.str;
            default = "nixos";
            description = "The receiver's plane (converged-<plane>.json).";
          };
        };
      });
      default = [ ];
      description = "Receivers whose converged record this host reads from their root file system and writes under their own name.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.manifestUrl != "";
        message = "nixdeploy.metrics: manifestUrl must be non-empty when metrics are enabled (set nixdeploy.metrics.manifestUrl, or compose the receiver module whose manifest URL it defaults from).";
      }
    ];

    systemd.tmpfiles.rules = [
      "d ${cfg.textfileDir} 0755 root root - -"
      "d ${cfg.stateDir} 0700 root root - -"
    ];

    systemd.services.nixdeploy-metrics = {
      description = "Publication and convergence timings of this host (and its extraHosts) as textfile metrics";
      serviceConfig = {
        Type = "oneshot";
        # One run per target, the extra hosts first (a failure of theirs is
        # ignored: it never hides this host's own series), this host last.
        ExecStart = map (t: "-${run t}") extras ++ [ (run self) ];
      };
    };

    # After every receiver run (it rewrites converged-<plane>.json,
    # recordedAt included, also when nothing was activated); the publication
    # age is computed at query time, so no clock rewrite is needed.
    systemd.paths.nixdeploy-metrics = {
      wantedBy = [ "paths.target" ];
      pathConfig.PathChanged = map converged targets;
    };

    # This host's own node_exporter, where it runs one, reads the directory.
    services.prometheus.exporters.node.extraFlags =
      lib.mkIf config.services.prometheus.exporters.node.enable
        [ "--collector.textfile.directory=${cfg.textfileDir}" ];
  };
}
