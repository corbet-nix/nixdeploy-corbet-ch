# checks/poke.nix
#
# Eval-time and build-time checks for the opt-in `nixdeploy.poke` module
# (`modules/poke.nix`): the local channel receiver poke and the LXC target
# pokes. Zero import-from-derivation: eval checks inspect NixOS
# configurations only; script behaviour is verified in `behaviorCheck` at
# build time against a scripted mock systemctl.
{ pkgs
, lib
, nixpkgs
, system
, pokeModule
}:

let
  check = name: ok: detail: { inherit name ok detail; };

  bareStubs = {
    boot.loader.grub.enable = false;
    fileSystems."/" = { device = "none"; fsType = "tmpfs"; };
    system.stateVersion = "25.05";
  };

  evalNixos = modules: extra:
    (import (nixpkgs + "/nixos/lib/eval-config.nix") {
      inherit system;
      modules = modules ++ [ extra bareStubs ];
    }).config;

  buildFails = modules: extra:
    let
      cfg = evalNixos modules extra;
    in
    !(builtins.tryEval (builtins.seq cfg.system.build.toplevel true)).success
    && builtins.any (a: !a.assertion) cfg.assertions;

  buildOk = modules: extra:
    (builtins.tryEval (builtins.seq (evalNixos modules extra).system.build.toplevel true)).success;

  channelPath = "/var/lib/nixdeploy-publisher/origin/channels/stable.json";

  disabledCfg = evalNixos [ pokeModule ] { };

  enabledCfg = evalNixos [ pokeModule ] {
    nixdeploy.poke = {
      enable = true;
      channel = channelPath;
      lockFile = "/var/lib/deadman/receiver.lock";
      inhibitFiles = [ "/var/lib/deadman/generation" "/var/lib/deadman/held" "/var/lib/deadman/paused-timers" ];
    };
  };

  guestTarget = {
    container = "guest-a";
    lxcPath = "/var/lib/lxc";
    channel = channelPath;
    users = [{ name = "alice"; uid = 1000; }];
  };

  standaloneGuestCfg = evalNixos [ pokeModule ] {
    nixdeploy.poke.lxcTargets.guest = guestTarget;
  };

  alongsideGuestCfg = evalNixos [ pokeModule ] (lib.recursiveUpdate
    {
      nixdeploy.poke = {
        enable = true;
        channel = channelPath;
        lxcTargets.guest = builtins.removeAttrs guestTarget [ "channel" ];
      };
    }
    { });

  conductorCfg = evalNixos [ pokeModule ] {
    nixdeploy.poke.lxcTargets.guest = {
      container = "guest-a";
      lxcPath = "/var/lib/lxc";
      channel = channelPath;
      unitName = "guest-conductor-poke";
      receiverService = "example-conductor.service";
      startSystemReceiver = false;
      users = [{ name = "alice"; uid = 1000; }];
    };
  };

  # Scripted mock systemctl for the behavioural check. Its decisions are
  # driven by files the test harness writes under $FAKE_SCTL_STATE:
  #   timer-active    present -> `is-active` succeeds
  #   active-state    contents -> printed by `show -p ActiveState --value`
  #   start-exit      contents -> exit code of `start`
  # Every invocation is appended to $FAKE_SCTL_STATE/log.
  fakeSystemctl = pkgs.writeShellScript "nixdeploy-poke-fake-systemctl" ''
    state=$FAKE_SCTL_STATE
    mkdir -p "$state"
    printf '%s\n' "$*" >> "$state/log"
    cmd=$1
    case "$cmd" in
      is-active)
        [ -e "$state/timer-active" ]
        exit $?
        ;;
      show)
        cat "$state/active-state"
        ;;
      start)
        cat "$state/start-exit" 2>/dev/null || printf '0\n'
        exit "$(cat "$state/start-exit" 2>/dev/null || printf '0\n')"
        ;;
    esac
    exit 0
  '';

  behaviorCfg = evalNixos [ pokeModule ] {
    nixdeploy.poke = {
      enable = true;
      channel = channelPath;
      systemctlPath = "${fakeSystemctl}";
      lockFile = "/tmp/nixdeploy-poke-test/lockdir/receiver.lock";
      inhibitFiles = [ "/tmp/nixdeploy-poke-test/held" ];
    };
  };

  behaviorPoke = "${behaviorCfg.nixdeploy.poke.package}/bin/nixdeploy-poke";
  guestSvc = standaloneGuestCfg.systemd.services.guest-receiver-poke.serviceConfig;
  conductorSvc = conductorCfg.systemd.services.guest-conductor-poke.serviceConfig;
in
{
  results = [
    (check "poke/disabled-with-empty-lxcTargets-emits-no-unit"
      (!(disabledCfg.systemd.paths ? nixdeploy-poke)
        && !(disabledCfg.systemd.services ? nixdeploy-poke))
      "expected the disabled poke module with empty lxcTargets to emit no path or service unit")

    (check "poke/enabled-with-empty-channel-fails-assertion"
      (buildFails [ pokeModule ] {
        nixdeploy.poke = {
          enable = true;
          channel = "";
        };
      })
      "expected enabling poke with an empty channel to fail its assertion")

    (check "poke/enabled-with-relative-lockFile-fails-assertion"
      (buildFails [ pokeModule ] {
        nixdeploy.poke = {
          enable = true;
          channel = channelPath;
          lockFile = "relative.lock";
        };
      })
      "expected a relative lockFile to fail its assertion")

    (check "poke/enabled-emits-channel-path-and-oneshot-service"
      ((builtins.tryEval (builtins.seq enabledCfg.system.build.toplevel true)).success
        && enabledCfg.systemd.paths.nixdeploy-poke.pathConfig.PathChanged == channelPath
        && enabledCfg.systemd.services.nixdeploy-poke.serviceConfig.Type == "oneshot"
        && enabledCfg.systemd.services.nixdeploy-poke.serviceConfig.ExecStart == "${enabledCfg.nixdeploy.poke.package}/bin/nixdeploy-poke")
      "expected the enabled poke to emit the channel watcher path and oneshot service")

    (check "poke/lxc-target-standalone-and-alongside-enable"
      ((builtins.tryEval (builtins.seq standaloneGuestCfg.system.build.toplevel true)).success
        && (standaloneGuestCfg.systemd.paths ? guest-receiver-poke)
        && (standaloneGuestCfg.systemd.services ? guest-receiver-poke)
        && (builtins.tryEval (builtins.seq alongsideGuestCfg.system.build.toplevel true)).success
        && (alongsideGuestCfg.systemd.paths ? guest-receiver-poke)
        && (alongsideGuestCfg.systemd.services ? guest-receiver-poke)
        && alongsideGuestCfg.systemd.paths.guest-receiver-poke.pathConfig.PathChanged == channelPath)
      "expected the guest LXC target to emit its units both standalone and alongside the local poke")

    (check "poke/lxc-user-only-target-emits-custom-unit"
      ((builtins.tryEval (builtins.seq conductorCfg.system.build.toplevel true)).success
        && (conductorCfg.systemd.paths ? guest-conductor-poke)
        && (conductorCfg.systemd.services ? guest-conductor-poke))
      "expected the user-only LXC target to emit the guest-conductor-poke units")

    (check "poke/lxc-empty-channel-fails-assertion"
      (buildFails [ pokeModule ] {
        nixdeploy.poke.lxcTargets.bad = {
          container = "guest-a";
          lxcPath = "/var/lib/lxc";
          channel = "";
        };
      })
      "expected an LXC target with an empty channel to fail its assertion")

    (check "poke/lxc-user-only-without-users-fails-assertion"
      (buildFails [ pokeModule ] {
        nixdeploy.poke.lxcTargets.bad = {
          container = "guest-a";
          lxcPath = "/var/lib/lxc";
          channel = channelPath;
          startSystemReceiver = false;
          users = [ ];
        };
      })
      "expected an LXC target with no system receiver and no users to fail its assertion")

    (check "poke/lxc-duplicate-unitName-fails-assertion"
      (buildFails [ pokeModule ] {
        nixdeploy.poke = {
          enable = true;
          channel = channelPath;
          lxcTargets.bad = {
            container = "guest-a";
            lxcPath = "/var/lib/lxc";
            channel = channelPath;
            unitName = "nixdeploy-poke";
          };
        };
      })
      "expected an LXC unitName colliding with the local unitName to fail its assertion")
  ];

  inherit guestSvc conductorSvc;

  behaviorCheck =
    if pkgs.stdenv.hostPlatform.isLinux then
      pkgs.runCommand "nixdeploy-poke-behavior"
        {
          nativeBuildInputs = [ pkgs.coreutils pkgs.util-linux ];
        }
        ''
          fail() { echo "poke-behavior FAILED: $1" >&2; exit 1; }

          # Scenario 1: inhibit file exists -> exit 0, mentions inhibited,
          # mock log empty, lock directory mode 700.
          mkdir -p /tmp/nixdeploy-poke-test
          : > /tmp/nixdeploy-poke-test/held
          export FAKE_SCTL_STATE=/tmp/nixdeploy-poke-test/state
          result=$(${behaviorPoke} 2>&1) || fail "scenario 1 exited non-zero: $result"
          case "$result" in *inhibited*) ;; *) fail "scenario 1 did not mention inhibited: $result" ;; esac
          [ ! -s "$FAKE_SCTL_STATE/log" ] || fail "scenario 1 invoked systemctl: $(cat "$FAKE_SCTL_STATE/log")"
          mode=$(stat -c %a /tmp/nixdeploy-poke-test/lockdir)
          [ "$mode" = "700" ] || fail "scenario 1 lock directory mode is $mode, expected 700"

          # Scenario 2: inhibit removed, timer inactive -> exit 0, mentions
          # "is not active", start NOT called.
          rm -f /tmp/nixdeploy-poke-test/held "$FAKE_SCTL_STATE/log"
          result=$(${behaviorPoke} 2>&1) || fail "scenario 2 exited non-zero: $result"
          case "$result" in *"is not active"*) ;; *) fail "scenario 2 did not mention 'is not active': $result" ;; esac
          ! grep -q "^start" "$FAKE_SCTL_STATE/log" || fail "scenario 2 called start"

          # Scenario 3: timer active, ActiveState=inactive -> start ONCE.
          : > "$FAKE_SCTL_STATE/timer-active"
          printf 'inactive\n' > "$FAKE_SCTL_STATE/active-state"
          printf '0\n' > "$FAKE_SCTL_STATE/start-exit"
          : > "$FAKE_SCTL_STATE/log"
          result=$(${behaviorPoke} 2>&1) || fail "scenario 3 exited non-zero: $result"
          _starts=$(grep -c "^start " "$FAKE_SCTL_STATE/log" || true)
          [ "$_starts" = "1" ] || fail "scenario 3 called start $_starts times, expected 1: $(cat "$FAKE_SCTL_STATE/log")"

          # Scenario 4: ActiveState=activating -> start TWICE.
          printf 'activating\n' > "$FAKE_SCTL_STATE/active-state"
          : > "$FAKE_SCTL_STATE/log"
          result=$(${behaviorPoke} 2>&1) || fail "scenario 4 exited non-zero: $result"
           _starts=$(grep -c "^start " "$FAKE_SCTL_STATE/log" || true)
          [ "$_starts" = "2" ] || fail "scenario 4 called start $_starts times, expected 2: $(cat "$FAKE_SCTL_STATE/log")"

          # Scenario 5: start exits 1 -> poke still exits 0, mentions failed.
          printf 'inactive\n' > "$FAKE_SCTL_STATE/active-state"
          printf '1\n' > "$FAKE_SCTL_STATE/start-exit"
          : > "$FAKE_SCTL_STATE/log"
          result=$(${behaviorPoke} 2>&1) || fail "scenario 5 exited non-zero: $result"
          case "$result" in *"receiver run failed"*) ;; *) fail "scenario 5 did not mention the receiver run failed: $result" ;; esac

          # LXC wrappers: syntax, system and user attach lines, and the
          # user-only target must not start the system receiver.
          ${pkgs.bash}/bin/bash -n ${guestSvc.ExecStart}
          grep -Fq "lxc-attach -n guest-a -P /var/lib/lxc" ${guestSvc.ExecStart} \
            || fail "guest-receiver-poke lacks the expected lxc-attach line"
          grep -Fq "runuser -u alice" ${guestSvc.ExecStart} \
            || fail "guest-receiver-poke lacks runuser for alice"
          grep -Fq "XDG_RUNTIME_DIR=/run/user/1000" ${guestSvc.ExecStart} \
            || fail "guest-receiver-poke lacks XDG_RUNTIME_DIR for uid 1000"
          ${pkgs.bash}/bin/bash -n ${conductorSvc.ExecStart}
          grep -Fq "example-conductor.service" ${conductorSvc.ExecStart} \
            || fail "guest-conductor-poke lacks example-conductor.service"
          ! grep -Fq "/usr/bin/systemctl start --no-block" ${conductorSvc.ExecStart} \
            || fail "guest-conductor-poke must not start the system receiver"

          echo "nixdeploy-poke: all five behavioural scenarios and LXC wrapper checks passed"
          touch $out
        ''
    else
      pkgs.runCommand "nixdeploy-poke-behavior-linux-only" { } "touch $out";
}
