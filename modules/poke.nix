# Opt-in NixOS module: start the local nixdeploy receiver (and optionally
# receivers inside local LXC containers) as soon as the publisher atomically
# replaces the signed channel file, instead of at the receiver timer's next
# tick. Pull stays authoritative: a poke only starts the same receiver run
# the timer would, and the receivers still verify the signed envelope
# themselves, so a poke can only make them look earlier, never accept more.
#
# Zero coupling to any external guard or container manager: rollback locks
# and inhibit state files are passed explicitly as `lockFile` and
# `inhibitFiles`, and LXC container paths, service names and users are
# passed explicitly under `lxcTargets`.
{ config, lib, pkgs, ... }:
let
  cfg = config.nixdeploy.poke;

  localPoke = pkgs.writeShellApplication {
    name = "nixdeploy-poke";
    runtimeInputs = [ pkgs.coreutils pkgs.util-linux ];
    text = ''
      ${lib.optionalString (cfg.lockFile != null) ''
        lock_dir=$(dirname ${lib.escapeShellArg cfg.lockFile})
        mkdir -p "$lock_dir"
        chmod 0700 "$lock_dir"
        exec 9>${lib.escapeShellArg cfg.lockFile}
        flock 9
      ''}
      ${lib.concatMapStringsSep "" (f: ''
        if [ -e ${lib.escapeShellArg f} ]; then
          printf 'nixdeploy-poke: inhibited by %s; the publication is not applied now\n' ${lib.escapeShellArg f}
          exit 0
        fi
      '') cfg.inhibitFiles}
      ${lib.optionalString cfg.requireActiveTimer ''
        if ! ${lib.escapeShellArg cfg.systemctlPath} is-active --quiet ${lib.escapeShellArg cfg.receiverTimer}; then
          echo "nixdeploy-poke: ${cfg.receiverTimer} is not active; nothing is started"
          exit 0
        fi
      ''}
      was=$(${lib.escapeShellArg cfg.systemctlPath} show -p ActiveState --value ${lib.escapeShellArg cfg.receiverService})
      echo "nixdeploy-poke: a new publication; starting ${cfg.receiverService} (it was $was)"
      ${lib.escapeShellArg cfg.systemctlPath} start ${lib.escapeShellArg cfg.receiverService} || echo "nixdeploy-poke: the receiver run failed (see its journal)"
      case "$was" in
        activating|deactivating|reloading)
          ${lib.escapeShellArg cfg.systemctlPath} start ${lib.escapeShellArg cfg.receiverService} || echo "nixdeploy-poke: the receiver run failed (see its journal)"
          ;;
      esac
    '';
  };

  mkLxcScript = target:
    pkgs.writeShellApplication {
      name = target.unitName;
      runtimeInputs = [ target.lxcPackage ];
      text = lib.concatStringsSep "\n"
        (
          (lib.optional target.startSystemReceiver
            "lxc-attach -n ${lib.escapeShellArg target.container} -P ${lib.escapeShellArg target.lxcPath} --clear-env -- /usr/bin/systemctl start --no-block ${lib.escapeShellArg target.receiverService} || echo \"${target.unitName}: could not start ${target.receiverService} in ${target.container}\"")
          ++ map
            (user:
              "lxc-attach -n ${lib.escapeShellArg target.container} -P ${lib.escapeShellArg target.lxcPath} --clear-env -- /usr/bin/runuser -u ${lib.escapeShellArg user.name} -- /usr/bin/env XDG_RUNTIME_DIR=/run/user/${toString user.uid} DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${toString user.uid}/bus /usr/bin/systemctl --user start --no-block ${lib.escapeShellArg target.receiverService} || echo \"${target.unitName}: could not start user ${target.receiverService} for ${user.name} in ${target.container}\"")
            target.users
        ) + "\n";
    };

  allUnitNames =
    (lib.optional cfg.enable cfg.unitName)
    ++ map (target: target.unitName) (lib.attrValues cfg.lxcTargets);
in
{
  options.nixdeploy.poke = {
    enable = lib.mkEnableOption "starting the local nixdeploy receiver when the signed channel file changes";

    channel = lib.mkOption {
      type = lib.types.str;
      default = "";
      example = "/var/lib/nixdeploy-publisher/origin/channels/stable.json";
      description = "Local signed channel file atomically replaced by the publisher on each publication.";
    };

    unitName = lib.mkOption {
      type = lib.types.str;
      default = "nixdeploy-poke";
      description = "Base name of the local systemd path and oneshot service units.";
    };

    receiverService = lib.mkOption {
      type = lib.types.str;
      default = "nixdeploy-receiver.service";
      description = "Receiver service unit started when the channel changes.";
    };

    receiverTimer = lib.mkOption {
      type = lib.types.str;
      default = "nixdeploy-receiver.timer";
      description = "Receiver timer unit checked when requireActiveTimer is enabled.";
    };

    requireActiveTimer = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Exit 0 without starting the receiver when receiverTimer is not active (paused, held, or stopped by hand).";
    };

    lockFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/var/lib/deadman/receiver.lock";
      description = "Optional lock file held via flock across the inhibit check and receiver run (coordinates with an external rollback guard).";
    };

    inhibitFiles = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "/var/lib/deadman/generation" "/var/lib/deadman/held" "/var/lib/deadman/paused-timers" ];
      description = "If any listed path exists (checked under lockFile when set), exit 0 without starting the receiver.";
    };

    systemctlPath = lib.mkOption {
      type = lib.types.str;
      default = "${pkgs.systemd}/bin/systemctl";
      description = "Absolute path to systemctl (overridable for offline behavioural tests).";
    };

    package = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = localPoke;
      defaultText = lib.literalExpression "<nixdeploy-poke local application>";
      description = "Built local poke shell application.";
    };

    lxcTargets = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule ({ name, ... }: {
        options = {
          container = lib.mkOption {
            type = lib.types.str;
            default = name;
            description = "Container name passed to lxc-attach -n.";
          };

          unitName = lib.mkOption {
            type = lib.types.str;
            default = "${name}-receiver-poke";
            description = "Base name of this target's systemd path and oneshot service units.";
          };

          channel = lib.mkOption {
            type = lib.types.str;
            default = cfg.channel;
            description = "Channel file watched for this target (defaults to nixdeploy.poke.channel).";
          };

          lxcPath = lib.mkOption {
            type = lib.types.str;
            description = "Container root path passed to lxc-attach -P.";
          };

          lxcPackage = lib.mkOption {
            type = lib.types.package;
            default = config.virtualisation.lxc.package or pkgs.lxc;
            description = "Package providing lxc-attach for this target.";
          };

          receiverService = lib.mkOption {
            type = lib.types.str;
            default = "nixdeploy-receiver.service";
            description = "Service unit started inside the container when the channel changes.";
          };

          startSystemReceiver = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = "Start receiverService in the container's system manager via lxc-attach.";
          };

          users = lib.mkOption {
            type = lib.types.listOf (lib.types.submodule {
              options = {
                name = lib.mkOption { type = lib.types.str; };
                uid = lib.mkOption { type = lib.types.ints.unsigned; };
              };
            });
            default = [ ];
            description = "User planes whose user-manager receiverService is started inside the container.";
          };
        };
      }));
      default = { };
      description = "Local LXC containers whose in-container systemd units are started via lxc-attach when the channel changes.";
    };
  };

  config = lib.mkMerge [
    (lib.mkIf cfg.enable {
      assertions = [
        {
          assertion = cfg.channel != "";
          message = "nixdeploy.poke.channel must be non-empty when enabled.";
        }
        {
          assertion = cfg.unitName != "";
          message = "nixdeploy.poke.unitName must be non-empty when enabled.";
        }
        {
          assertion = cfg.receiverService != "";
          message = "nixdeploy.poke.receiverService must be non-empty when enabled.";
        }
        {
          assertion = cfg.lockFile == null || lib.hasPrefix "/" cfg.lockFile;
          message = "nixdeploy.poke.lockFile must be an absolute path when set.";
        }
      ];

      systemd.paths.${cfg.unitName} = {
        description = "nixdeploy poke: watch the local signed channel";
        wantedBy = [ "paths.target" ];
        pathConfig.PathChanged = cfg.channel;
      };

      systemd.services.${cfg.unitName} = {
        description = "nixdeploy poke: start the receiver for a new publication";
        serviceConfig = {
          Type = "oneshot";
          ExecStart = "${cfg.package}/bin/nixdeploy-poke";
        };
      };
    })
    (lib.mkIf (cfg.lxcTargets != { }) {
      assertions =
        lib.concatMap
          (target: [
            {
              assertion = target.channel != "";
              message = "nixdeploy.poke.lxcTargets.<name>.channel must be non-empty.";
            }
            {
              assertion = target.lxcPath != "";
              message = "nixdeploy.poke.lxcTargets.<name>.lxcPath must be non-empty.";
            }
            {
              assertion = target.unitName != "";
              message = "nixdeploy.poke.lxcTargets.<name>.unitName must be non-empty.";
            }
            {
              assertion = target.receiverService != "";
              message = "nixdeploy.poke.lxcTargets.<name>.receiverService must be non-empty.";
            }
            {
              assertion = target.startSystemReceiver || target.users != [ ];
              message = "nixdeploy.poke.lxcTargets.<name> needs startSystemReceiver or at least one user.";
            }
          ])
          (lib.attrValues cfg.lxcTargets)
        ++ [
          {
            assertion = lib.length allUnitNames == lib.length (lib.unique allUnitNames);
            message = "nixdeploy.poke unitName values (local and LXC targets) must be distinct.";
          }
        ];

      systemd.paths = lib.mapAttrs'
        (name: target:
          lib.nameValuePair target.unitName {
            description = "nixdeploy poke: watch the local signed channel for container ${target.container}";
            wantedBy = [ "paths.target" ];
            pathConfig.PathChanged = target.channel;
          })
        cfg.lxcTargets;

      systemd.services = lib.mapAttrs'
        (name: target:
          lib.nameValuePair target.unitName {
            description = "nixdeploy poke: start receivers in container ${target.container} for a new publication";
            serviceConfig = {
              Type = "oneshot";
              ExecStart = "${mkLxcScript target}/bin/${target.unitName}";
            };
          })
        cfg.lxcTargets;
    })
  ];
}
