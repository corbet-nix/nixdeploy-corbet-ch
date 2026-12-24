# checks/nudge.nix
#
# Eval-time and build-time checks for the opt-in UDP publication nudge modules
# (`modules/nudge-sender.nix`, `modules/nudge-listener-nixos.nix`,
# `modules/nudge-listener-system-manager.nix`) and `lib/nudge-send.nix`.
#
# Zero import-from-derivation: eval checks inspect NixOS and minimal
# system-manager configurations only; script contents and loopback UDP
# behaviour are verified in `senderCheck` at build time.
{ pkgs
, lib
, nixpkgs
, system
, nudgeLib
, nudgeSenderModule
, nudgeListenerNixosModule
, nudgeListenerSystemManagerModule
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
    !(builtins.tryEval (builtins.seq cfg.system.build.toplevel.drvPath true)).success
    && builtins.any (a: !a.assertion) cfg.assertions;

  channelPath = "/var/lib/nixdeploy-publisher/origin/channels/stable.json";
  testPort = 47314;

  senderDisabledCfg = evalNixos [ nudgeSenderModule ] { };
  senderEnabledCfg = evalNixos [ nudgeSenderModule ] {
    nixdeploy.nudge.sender = {
      enable = true;
      channel = channelPath;
      port = testPort;
      addresses = [ "192.0.2.10" "198.51.100.10" ];
    };
  };

  listenerDisabledCfg = evalNixos [ nudgeListenerNixosModule ] { };
  listenerEnabledCfg = evalNixos [ nudgeListenerNixosModule ] {
    nixdeploy.nudge.listener = {
      enable = true;
      port = testPort;
      users = [ "alice" ];
    };
  };

  bothSameUnitCfg = evalNixos [ nudgeSenderModule nudgeListenerNixosModule ] {
    nixdeploy.nudge.sender = {
      enable = true;
      channel = channelPath;
      port = testPort;
      addresses = [ "192.0.2.10" ];
    };
    nixdeploy.nudge.listener = {
      enable = true;
      port = testPort;
      users = [ "alice" ];
    };
  };

  bothDistinctUnitsCfg = evalNixos [ nudgeSenderModule nudgeListenerNixosModule ] {
    nixdeploy.nudge.sender = {
      enable = true;
      unitName = "nixdeploy-nudge-send";
      channel = channelPath;
      port = testPort;
      addresses = [ "192.0.2.10" ];
    };
    nixdeploy.nudge.listener = {
      enable = true;
      unitName = "nixdeploy-nudge-listen";
      port = testPort;
      users = [ "alice" ];
    };
  };

  # Minimal systemd shim with no NixOS options: proves the system-manager
  # listener module references none.
  smShim = { ... }: {
    options = {
      systemd = lib.mkOption { type = lib.types.attrs; default = { }; };
      assertions = lib.mkOption { type = lib.types.listOf lib.types.unspecified; default = [ ]; };
    };
  };

  smEval = extra:
    (lib.evalModules {
      specialArgs = { inherit pkgs; };
      modules = [ nudgeListenerSystemManagerModule smShim extra ];
    }).config;

  smDisabledCfg = smEval { };
  smEnabledCfg = smEval {
    nixdeploy.nudge.listener = {
      enable = true;
      port = testPort;
      users = [ "alice" ];
    };
  };

  senderSvc = senderEnabledCfg.systemd.services.nixdeploy-nudge.serviceConfig;
  listenerSock = listenerEnabledCfg.systemd.sockets.nixdeploy-nudge.socketConfig;
  listenerSvc = listenerEnabledCfg.systemd.services.nixdeploy-nudge.serviceConfig;
  smSock = smEnabledCfg.systemd.sockets.nixdeploy-nudge.socketConfig;
  smSvc = smEnabledCfg.systemd.services.nixdeploy-nudge.serviceConfig;

  mkSender = nudgeLib.mkSender { inherit lib pkgs; };
  loopback = "${mkSender { addresses = [ "127.0.0.1" ]; port = testPort; }}/bin/nixdeploy-nudge";
  unrouted = "${mkSender { addresses = [ "203.0.113.1" ]; port = testPort; }}/bin/nixdeploy-nudge";

  senderTestPy = pkgs.writeText "nixdeploy-nudge-sender-test.py" ''
    import socket, subprocess, sys

    port = ${toString testPort}
    bad = ("No such file or directory", "command not found", "failed to run command")

    def run(script):
        return subprocess.run(
            ["${pkgs.coreutils}/bin/env", "-i", script],
            capture_output=True,
            text=True,
            timeout=30,
        )

    def fail(msg, r):
        print("FAIL: " + msg, file=sys.stderr)
        print("exit %d\nstdout: %r\nstderr: %r" % (r.returncode, r.stdout, r.stderr), file=sys.stderr)
        sys.exit(1)

    rx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        rx.bind(("127.0.0.1", port))
        rx.settimeout(10)

        r = run("${loopback}")
        if r.returncode != 0:
            fail("the nudge script exited non-zero", r)
        if "announced the publication to 127.0.0.1" not in r.stdout or r.stderr != "":
            fail("the nudge script did not announce cleanly", r)
        data, _ = rx.recvfrom(64)
        if data != b"published":
            fail("the receiver got %r instead of b'published'" % (data,), r)
    finally:
        rx.close()

    r = run("${unrouted}")
    if r.returncode != 0 or "could not send to 203.0.113.1" not in r.stderr:
        fail("an unreachable address must stay advisory (exit 0, 'could not send')", r)
    if any(b in r.stdout + r.stderr for b in bad):
        fail("the script reports a missing command", r)
    print("nixdeploy-nudge: loopback datagram arrived from an empty environment; unreachable address stayed advisory")
  '';
in
{
  results = [
    (check "nudge/nixos-sender-disabled-emits-no-unit"
      (!(senderDisabledCfg.systemd.paths ? nixdeploy-nudge)
        && !(senderDisabledCfg.systemd.services ? nixdeploy-nudge))
      "expected the disabled NixOS sender module to emit no path or service unit")

    (check "nudge/nixos-sender-empty-channel-fails-assertion"
      (buildFails [ nudgeSenderModule ] {
        nixdeploy.nudge.sender = {
          enable = true;
          channel = "";
          port = testPort;
          addresses = [ "192.0.2.10" ];
        };
      })
      "expected enabling the NixOS sender with an empty channel to fail its assertion")

    (check "nudge/nixos-sender-empty-addresses-fails-assertion"
      (buildFails [ nudgeSenderModule ] {
        nixdeploy.nudge.sender = {
          enable = true;
          channel = channelPath;
          port = testPort;
          addresses = [ ];
        };
      })
      "expected enabling the NixOS sender with empty addresses to fail its assertion")

    (check "nudge/nixos-sender-enabled-emits-hardened-path-and-service"
      ((builtins.tryEval (builtins.seq senderEnabledCfg.system.build.toplevel.drvPath true)).success
        && senderEnabledCfg.systemd.paths.nixdeploy-nudge.pathConfig.PathChanged == channelPath
        && senderSvc.Type == "oneshot"
        && senderSvc.DynamicUser == true
        && senderSvc.NoNewPrivileges == true
        && senderSvc.ProtectSystem == "strict"
        && senderSvc.ProtectHome == true
        && senderSvc.PrivateTmp == true
        && senderSvc.ExecStart == "${senderEnabledCfg.nixdeploy.nudge.sender.package}/bin/nixdeploy-nudge")
      "expected the enabled NixOS sender to emit the channel watcher path and hardened oneshot service")

    (check "nudge/nixos-listener-disabled-emits-no-unit"
      (!(listenerDisabledCfg.systemd.sockets ? nixdeploy-nudge)
        && !(listenerDisabledCfg.systemd.services ? nixdeploy-nudge))
      "expected the disabled NixOS listener module to emit no socket or service unit")

    (check "nudge/nixos-listener-enabled-emits-socket-and-journal-service"
      ((builtins.tryEval (builtins.seq listenerEnabledCfg.system.build.toplevel.drvPath true)).success
        && listenerSock.ListenDatagram == "0.0.0.0:${toString testPort}"
        && listenerSock.TriggerLimitIntervalSec == "10s"
        && listenerSock.TriggerLimitBurst == 5
        && listenerSvc.Type == "oneshot"
        && listenerSvc.StandardInput == "socket"
        && listenerSvc.StandardOutput == "journal"
        && listenerSvc.StandardError == "journal")
      "expected the enabled NixOS listener to emit the UDP socket and oneshot service outputting to journal")

    (check "nudge/nixos-listener-no-planes-fails-assertion"
      (buildFails [ nudgeListenerNixosModule ] {
        nixdeploy.nudge.listener = {
          enable = true;
          port = testPort;
          startSystemReceiver = false;
          users = [ ];
        };
      })
      "expected enabling the NixOS listener with no system receiver and no users to fail its assertion")

    (check "nudge/nixos-sender-and-listener-same-unit-fails-assertion"
      (!(builtins.tryEval (builtins.seq bothSameUnitCfg.system.build.toplevel.drvPath true)).success
        && builtins.any (a: !a.assertion) bothSameUnitCfg.assertions
        && (builtins.tryEval (builtins.seq bothDistinctUnitsCfg.system.build.toplevel.drvPath true)).success)
      "expected enabling sender and listener with the same unitName to fail assertion, and distinct unitNames to succeed")

    (check "nudge/system-manager-listener-shim-disabled-and-enabled"
      (smDisabledCfg.systemd == { }
        && !(builtins.any (a: !a.assertion) smEnabledCfg.assertions)
        && smSock.ListenDatagram == "0.0.0.0:${toString testPort}"
        && smSock.TriggerLimitIntervalSec == "10s"
        && smSock.TriggerLimitBurst == 5
        && smSvc.Type == "oneshot"
        && smSvc.StandardInput == "socket"
        && smSvc.StandardOutput == "journal"
        && smSvc.StandardError == "journal")
      "expected the system-manager listener to emit nothing when disabled and valid socket/journal service units when enabled")
  ];

  listenerScripts = {
    nixos = listenerSvc.ExecStart;
    system-manager = smSvc.ExecStart;
  };

  senderCheck =
    pkgs.runCommand "nixdeploy-nudge-sender"
      { nativeBuildInputs = [ pkgs.python3 ]; }
      ''
        python3 -I ${senderTestPy}

        for script in ${listenerSvc.ExecStart} ${smSvc.ExecStart}; do
          grep -Fq "dd bs=512 count=1 iflag=nonblock" "$script" \
            || { echo "FAIL: $script does not drain queued datagrams" >&2; exit 1; }
          grep -Fq "runuser" "$script" \
            || { echo "FAIL: $script does not invoke runuser for user planes" >&2; exit 1; }
          grep -Fq "alice" "$script" \
            || { echo "FAIL: $script does not reference configured user alice" >&2; exit 1; }
          ${pkgs.bash}/bin/bash -n "$script"
        done

        echo "nixdeploy-nudge: listener ExecStart scripts passed syntax and content checks"
        touch $out
      '';
}
