# checks/deadman-reachability.nix
#
# Eval-time and build-time checks for the opt-in `nixdeploy.deadman` and
# `nixdeploy.reachabilityGate` modules. Zero import-from-derivation: eval
# checks inspect NixOS configurations only; the wrappers are run against
# stub scripts at build time in `wrappersCheck`, under a PATH holding no
# bare `bash` (the systemd-service condition). Only RFC 5737 example
# addresses are used.
{ pkgs
, lib
, nixpkgs
, system
, deadmanModule
, reachabilityGateModule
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

  hasPackage = cfg: pkg:
    builtins.any
      (p: builtins.unsafeDiscardStringContext (toString p) == builtins.unsafeDiscardStringContext (toString pkg))
      cfg.environment.systemPackages;

  # Stub scripts: print argv and every expected environment variable, nothing else.
  stubDeadman = pkgs.writeText "stub-deadman.sh" ''
    printf 'ARGV0=%s\n' "$0"
    printf 'ARGS=%s\n' "$*"
    printf 'DEADMAN_STATE=%s\n' "''${DEADMAN_STATE:-}"
    printf 'DEADMAN_REJECTED_FILE=%s\n' "''${DEADMAN_REJECTED_FILE:-}"
    printf 'DEADMAN_PLANE=%s\n' "''${DEADMAN_PLANE:-}"
    printf 'DEADMAN_PAUSE=%s\n' "''${DEADMAN_PAUSE:-}"
  '';

  stubGate = pkgs.writeText "stub-reachability-gate.sh" ''
    printf 'ARGV0=%s\n' "$0"
    printf 'ARGS=%s\n' "$*"
    printf 'GATE_LAN_IF=%s\n' "''${GATE_LAN_IF:-}"
    printf 'GATE_LAN_ADDR=%s\n' "''${GATE_LAN_ADDR:-}"
    printf 'GATE_GATEWAY=%s\n' "''${GATE_GATEWAY:-}"
    printf 'GATE_LAN_PEERS=%s\n' "''${GATE_LAN_PEERS:-}"
    printf 'GATE_SSH_PORT=%s\n' "''${GATE_SSH_PORT:-}"
    printf 'GATE_OVERLAY_IF=%s\n' "''${GATE_OVERLAY_IF:-}"
    printf 'GATE_OVERLAY_ADDR=%s\n' "''${GATE_OVERLAY_ADDR:-}"
    printf 'GATE_OVERLAY_PEERS=%s\n' "''${GATE_OVERLAY_PEERS:-}"
    printf 'GATE_ATTEMPTS=%s\n' "''${GATE_ATTEMPTS:-}"
    printf 'GATE_INTERVAL=%s\n' "''${GATE_INTERVAL:-}"
    printf 'GATE_PROBE_TIMEOUT=%s\n' "''${GATE_PROBE_TIMEOUT:-}"
  '';

  disabledDeadmanCfg = evalNixos [ deadmanModule ] { };
  disabledGateCfg = evalNixos [ reachabilityGateModule ] { };

  enabledDeadmanCfg = evalNixos [ deadmanModule ] {
    nixdeploy.deadman = {
      enable = true;
      script = stubDeadman;
    };
  };

  gateConfig = {
    lan = {
      address = "192.0.2.10";
      gateway = "192.0.2.1";
      peers = [{ name = "peer-a"; host = "192.0.2.20"; }];
    };
    overlay = {
      interface = "mesh0";
      address = "198.51.100.10";
      peers = [{ name = "peer-b"; host = "198.51.100.20"; port = 2222; }];
    };
    attempts = 3;
    intervalSeconds = 1;
    probeTimeoutSeconds = 2;
  };

  enabledGateCfg = evalNixos [ reachabilityGateModule ] {
    nixdeploy.reachabilityGate = gateConfig // {
      enable = true;
      script = stubGate;
    };
  };

  noRecordCfg = evalNixos [ deadmanModule ] {
    nixdeploy.deadman = {
      enable = true;
      script = stubDeadman;
      recordRejected = false;
    };
  };

  # Real Nix path literals (tracked fixture files), NOT writeText derivations:
  # a path literal only lands in /nix/store if the wrapper string carries its
  # context (interpolation, not `toString`, which strips it) -- the regression
  # the writeText stubs above could not see.
  pathLiteralDeadmanCfg = evalNixos [ deadmanModule ] {
    nixdeploy.deadman = {
      enable = true;
      script = ./fixtures/deadman-stub.sh;
    };
  };

  pathLiteralGateCfg = evalNixos [ reachabilityGateModule ] {
    nixdeploy.reachabilityGate = gateConfig // {
      enable = true;
      script = ./fixtures/reachability-gate-stub.sh;
    };
  };

  # Does the wrapper carry the copied script in its string context? Reading
  # the wrapper derivation's `text` attribute (not the built file) is eval-only
  # and zero-IFD: `toString` on a path literal strips that context, so a
  # regression to it leaves the script out of the closure while the text still
  # names a host path.
  scriptInContext = pkg: name:
    builtins.any (path: lib.hasInfix name path) (builtins.attrNames (builtins.getContext pkg.text));

  deadmanWrapper = "${enabledDeadmanCfg.nixdeploy.deadman.package}/bin/deadman";
  deadmanNoRecordWrapper = "${noRecordCfg.nixdeploy.deadman.package}/bin/deadman";
  gateWrapper = "${enabledGateCfg.nixdeploy.reachabilityGate.package}/bin/nixdeploy-net-reachability-gate";
  pathLiteralDeadmanWrapper = "${pathLiteralDeadmanCfg.nixdeploy.deadman.package}/bin/deadman";
  pathLiteralGateWrapper = "${pathLiteralGateCfg.nixdeploy.reachabilityGate.package}/bin/nixdeploy-net-reachability-gate";

  execStartOf = cfg: name:
    let
      v = cfg.systemd.services.${name}.serviceConfig.ExecStart;
    in
    if builtins.isList v then builtins.head v else v;

  conditionOf = cfg: name: cfg.systemd.timers.${name}.unitConfig.ConditionPathExists;
in
{
  results = [
    (check "deadman/disabled-emits-no-units"
      (!(disabledDeadmanCfg.systemd.services ? deadman-resume)
        && !(disabledDeadmanCfg.systemd.timers ? nixdeploy-receiver))
      "expected the disabled deadman module to emit no deadman-resume service and no timer override")

    (check "deadman/relative-stateDir-fails-assertion"
      (buildFails [ deadmanModule ] {
        nixdeploy.deadman = {
          enable = true;
          script = stubDeadman;
          stateDir = "relative";
        };
      })
      "expected a relative stateDir to fail its assertion")

    (check "deadman/bad-pauseTimer-fails-assertion"
      (buildFails [ deadmanModule ] {
        nixdeploy.deadman = {
          enable = true;
          script = stubDeadman;
          pauseTimers = [ "nixdeploy-receiver.service" ];
        };
      })
      "expected a pauseTimers entry not ending in .timer to fail its assertion")

    (check "deadman/enabled-emits-resume-and-timer-hold"
      ((builtins.tryEval (builtins.seq enabledDeadmanCfg.system.build.toplevel.drvPath true)).success
        && execStartOf enabledDeadmanCfg "deadman-resume" == "${enabledDeadmanCfg.nixdeploy.deadman.package}/bin/deadman resume"
        && conditionOf enabledDeadmanCfg "nixdeploy-receiver" == "!/var/lib/deadman/paused-timers"
        && hasPackage enabledDeadmanCfg enabledDeadmanCfg.nixdeploy.deadman.package)
      "expected the enabled deadman module to emit the resume service, the timer hold condition, and the package")

    (check "reachability-gate/disabled-emits-no-package"
      (
        !builtins.any
          (p: lib.hasInfix "nixdeploy-net-reachability-gate" (builtins.unsafeDiscardStringContext (toString p)))
          disabledGateCfg.environment.systemPackages
      )
      "expected the disabled reachability gate module to install no gate package")

    (check "reachability-gate/empty-lan-gateway-fails-assertion"
      (buildFails [ reachabilityGateModule ] {
        nixdeploy.reachabilityGate = {
          enable = true;
          script = stubGate;
          lan = {
            address = "192.0.2.10";
            gateway = "";
          };
        };
      })
      "expected an empty lan.gateway to fail its assertion")

    (check "reachability-gate/overlay-without-address-fails-assertion"
      (buildFails [ reachabilityGateModule ] {
        nixdeploy.reachabilityGate = {
          enable = true;
          script = stubGate;
          lan = {
            address = "192.0.2.10";
            gateway = "192.0.2.1";
          };
          overlay.interface = "mesh0";
        };
      })
      "expected an overlay interface without an overlay address to fail its assertion")

    (check "reachability-gate/enabled-emits-package"
      ((builtins.tryEval (builtins.seq enabledGateCfg.system.build.toplevel.drvPath true)).success
        && hasPackage enabledGateCfg enabledGateCfg.nixdeploy.reachabilityGate.package)
      "expected the enabled reachability gate module with a valid RFC 5737 config to evaluate cleanly and install its package")

    # A path-literal script must be copied to /nix/store and carried in the
    # wrapper's context; `toString cfg.script` would drop both, leaving a
    # builder-host path that fails ENOENT on the deployed host. The writeText
    # stubs above cannot see this (their context survives `toString`).
    (check "deadman/path-literal-script-in-wrapper-context"
      (scriptInContext pathLiteralDeadmanCfg.nixdeploy.deadman.package "deadman-stub.sh"
        && lib.hasInfix "/nix/store/" pathLiteralDeadmanCfg.nixdeploy.deadman.package.text
        && !(lib.hasInfix "checks/fixtures/deadman-stub.sh" pathLiteralDeadmanCfg.nixdeploy.deadman.package.text))
      "expected a path-literal deadman script to appear as a /nix/store path in the wrapper text and its context")

    (check "reachability-gate/path-literal-script-in-wrapper-context"
      (scriptInContext pathLiteralGateCfg.nixdeploy.reachabilityGate.package "reachability-gate-stub.sh"
        && lib.hasInfix "/nix/store/" pathLiteralGateCfg.nixdeploy.reachabilityGate.package.text
        && !(lib.hasInfix "checks/fixtures/reachability-gate-stub.sh" pathLiteralGateCfg.nixdeploy.reachabilityGate.package.text))
      "expected a path-literal reachability gate script to appear as a /nix/store path in the wrapper text and its context")
  ];

  wrappersCheck =
    if pkgs.stdenv.hostPlatform.isLinux then
      pkgs.runCommand "nixdeploy-deadman-reachability-wrappers"
        { }
        ''
          fail() { echo "deadman-reachability-wrappers FAILED: $1" >&2; exit 1; }
          need_line() { # haystack line what
            printf '%s\n' "$1" | grep -Fxq "$2" || fail "$3 (expected line '$2', got: $1)"
          }

          # deadman: sourced, so $0 stays the wrapped binary; no bare bash on PATH.
          result=$(env -i PATH=${pkgs.coreutils}/bin ${deadmanWrapper} status) \
            || fail "deadman status exited non-zero: $result"
          printf '%s\n' "$result" | grep -Eq '^ARGV0=.*/bin/deadman$' \
            || fail "deadman \$0 does not end with /bin/deadman: $result"
          need_line "$result" "ARGS=status" "deadman arguments"
          need_line "$result" "DEADMAN_STATE=/var/lib/deadman" "deadman state"
          need_line "$result" "DEADMAN_REJECTED_FILE=/var/lib/nixdeploy/rejected-target-nixos.json" "deadman rejected file"
          need_line "$result" "DEADMAN_PLANE=nixos" "deadman plane"
          need_line "$result" "DEADMAN_PAUSE=nixdeploy-receiver.timer" "deadman pause timers"

          # recordRejected = false leaves DEADMAN_REJECTED_FILE empty.
          result=$(env -i PATH=${pkgs.coreutils}/bin ${deadmanNoRecordWrapper} status) \
            || fail "deadman (recordRejected=false) exited non-zero: $result"
          need_line "$result" "DEADMAN_REJECTED_FILE=" "deadman rejected file when recordRejected is false"

          # reachability gate: absolute shell path, never bare bash; exact GATE_* exports.
          grep -Fq "exec ${pkgs.runtimeShell} " ${gateWrapper} \
            || fail "reachability gate wrapper does not exec ${pkgs.runtimeShell} by absolute path"
          ! grep -Fq "exec bash " ${gateWrapper} \
            || fail "reachability gate wrapper still execs bare bash"
          result=$(env -i PATH=${pkgs.coreutils}/bin ${gateWrapper}) \
            || fail "reachability gate exited non-zero: $result"
          need_line "$result" "GATE_LAN_IF=br0" "gate LAN interface"
          need_line "$result" "GATE_LAN_ADDR=192.0.2.10" "gate LAN address"
          need_line "$result" "GATE_GATEWAY=192.0.2.1" "gate gateway"
          need_line "$result" "GATE_LAN_PEERS=peer-a=192.0.2.20:22" "gate LAN peers"
          need_line "$result" "GATE_SSH_PORT=22" "gate SSH port"
          need_line "$result" "GATE_OVERLAY_IF=mesh0" "gate overlay interface"
          need_line "$result" "GATE_OVERLAY_ADDR=198.51.100.10" "gate overlay address"
          need_line "$result" "GATE_OVERLAY_PEERS=peer-b=198.51.100.20:2222" "gate overlay peers"
          need_line "$result" "GATE_ATTEMPTS=3" "gate attempts"
          need_line "$result" "GATE_INTERVAL=1" "gate interval"
          need_line "$result" "GATE_PROBE_TIMEOUT=2" "gate probe timeout"

          # Path-literal scripts: built from real files (not writeText), so the
          # wrapper must reference their /nix/store copies and run them from a
          # bash-free PATH. A `toString` regression bakes the builder's host
          # path here and dies ENOENT, exactly as on a deployed host.
          grep -Eq 'source /nix/store/[^ ]*-deadman-stub\.sh' ${pathLiteralDeadmanWrapper} \
            || fail "path-literal deadman wrapper does not source a /nix/store script copy"
          ! grep -Fq "checks/fixtures/deadman-stub.sh" ${pathLiteralDeadmanWrapper} \
            || fail "path-literal deadman wrapper bakes the builder host path"
          result=$(env -i PATH=${pkgs.coreutils}/bin ${pathLiteralDeadmanWrapper} status) \
            || fail "path-literal deadman status exited non-zero: $result"
          printf '%s\n' "$result" | grep -Eq '^ARGV0=.*/bin/deadman$' \
            || fail "path-literal deadman \$0 does not end with /bin/deadman: $result"
          need_line "$result" "DEADMAN_STATE=/var/lib/deadman" "path-literal deadman state"

          grep -Eq 'exec ${pkgs.runtimeShell} /nix/store/[^ ]*-reachability-gate-stub\.sh' ${pathLiteralGateWrapper} \
            || fail "path-literal gate wrapper does not exec a /nix/store script copy via the absolute shell"
          ! grep -Fq "checks/fixtures/reachability-gate-stub.sh" ${pathLiteralGateWrapper} \
            || fail "path-literal gate wrapper bakes the builder host path"
          result=$(env -i PATH=${pkgs.coreutils}/bin ${pathLiteralGateWrapper}) \
            || fail "path-literal reachability gate exited non-zero: $result"
          need_line "$result" "GATE_LAN_ADDR=192.0.2.10" "path-literal gate LAN address"
          need_line "$result" "GATE_ATTEMPTS=3" "path-literal gate attempts"

          echo "both wrappers export the expected environment and run without bash on PATH"
          touch $out
        ''
    else
      pkgs.runCommand "nixdeploy-deadman-reachability-wrappers-linux-only" { } "touch $out";
}
