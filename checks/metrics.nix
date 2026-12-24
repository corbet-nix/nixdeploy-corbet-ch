# checks/metrics.nix
#
# Eval-time checks for the opt-in `nixdeploy.metrics` modules
# (`modules/metrics-nixos.nix`, `modules/metrics-system-manager.nix`). The
# question here is emission and refusal of THIS module: which units it writes,
# what their ExecStart/PathChanged say, and that it refuses to run without a
# manifest URL. The writer script is a dummy: this file proves the module
# wraps it correctly, not that the writer computes anything (that is tested
# where the writer lives).
#
# The wrapper's shell line is deliberately NOT read here: reading the built
# wrapper with `builtins.readFile` at eval time is import-from-derivation,
# which breaks `nix flake show` and any caller evaluating with IFD disabled
# (see checks/emission.nix on the same refusal). checks/default.nix instead
# exports `writerPaths` below into a build-time check that inspects the
# built wrapper and runs it under a PATH with no bare `bash`.
#
# No real system-manager evaluator exists in this flake (see flake.nix), so
# the system-manager half is evaluated through a minimal systemd shim that
# declares exactly the option trees the module writes into. That is the
# emission.nix convention, and it has a second benefit here: a shim with no
# `networking.hostName` and no prometheus exporter tree is itself the proof
# that the system-manager module reaches for neither.
{ pkgs, lib, nixpkgs, system, nixdeployModule, metricsNixosModule, metricsSystemManagerModule }:

let
  check = name: ok: detail: { inherit name ok detail; };

  contains = needle: haystack:
    lib.hasInfix
      (builtins.unsafeDiscardStringContext needle)
      (builtins.unsafeDiscardStringContext haystack);

  bareStubs = {
    boot.loader.grub.enable = false;
    fileSystems."/" = { device = "none"; fsType = "tmpfs"; };
    system.stateVersion = "25.05";
  };

  stubWriter = pkgs.writeScript "stub-metrics.sh" "#!/bin/sh\nexit 0\n";

  manifestUrl = "https://rollout.example.test/stable.json";

  evalNixos = extra:
    (import (nixpkgs + "/nixos/lib/eval-config.nix") {
      inherit system;
      modules = [ metricsNixosModule extra bareStubs ];
    }).config;

  nixosEnabled = {
    networking.hostName = "host-a";
    nixdeploy.metrics = {
      enable = true;
      inherit manifestUrl;
      writerScript = stubWriter;
    };
  };

  nixosWithExtra = lib.recursiveUpdate nixosEnabled {
    nixdeploy.metrics.extraHosts = [
      { host = "host-b"; root = "/mnt/host-b-root"; plane = "system-manager"; }
    ];
  };

  nixosExporter = lib.recursiveUpdate nixosWithExtra {
    services.prometheus.exporters.node = {
      enable = true;
      port = 9100;
    };
  };

  # Forcing `system.build.toplevel` is what enforces `config.assertions`
  # (see checks/assertions.nix); a bare read of the option does not.
  buildFails = extra:
    let
      cfg = evalNixos extra;
    in
      !(builtins.tryEval (builtins.seq cfg.system.build.toplevel.drvPath true)).success;

  disabledCfg = evalNixos { networking.hostName = "host-a"; };
  enabledCfg = evalNixos nixosEnabled;
  extraCfg = evalNixos nixosWithExtra;
  exporterCfg = evalNixos nixosExporter;

  extraExec = extraCfg.systemd.services.nixdeploy-metrics.serviceConfig.ExecStart;

  # The automatic manifestUrl: metrics composed with the receiver module,
  # whose manifest URL the option defaults from. The receiver itself stays
  # disabled, so no backend adapter is needed to ask the question.
  receiverDerivedCfg = (import (nixpkgs + "/nixos/lib/eval-config.nix") {
    inherit system;
    modules = [
      nixdeployModule
      metricsNixosModule
      {
        networking.hostName = "host-a";
        nixdeploy.receiver.manifest.url = manifestUrl;
        nixdeploy.metrics = {
          enable = true;
          writerScript = stubWriter;
        };
      }
      bareStubs
    ];
  }).config;

  explicitCfg = evalNixos (nixosEnabled // {
    nixdeploy.metrics = nixosEnabled.nixdeploy.metrics // { manifestUrl = "https://other.example.test/stable.json"; };
  });

  # Metrics composed with the receiver module but with NO manifest URL set
  # anywhere: the receiver option is declared yet unset, so a naive
  # `config.nixdeploy.receiver.manifest.url or ""` default throws
  # "accessed but has no value defined" instead of yielding "".
  composedNoUrlCfg = (import (nixpkgs + "/nixos/lib/eval-config.nix") {
    inherit system;
    modules = [
      nixdeployModule
      metricsNixosModule
      {
        networking.hostName = "host-a";
        nixdeploy.metrics = {
          enable = true;
          writerScript = stubWriter;
        };
      }
      bareStubs
    ];
  }).config;

  # Metrics alone (no receiver module composed) and enabled with no URL:
  # the option is not declared at all, so the same naive default would throw
  # an undefined-option error. Both shapes must read back as "" and then fail
  # via the module's own assertion message, not via an eval error.
  aloneNoUrlCfg = evalNixos {
    networking.hostName = "host-a";
    nixdeploy.metrics = {
      enable = true;
      writerScript = stubWriter;
    };
  };

  # The wrapper executable each module's ExecStart names, as a path string
  # KEEPING its derivation context: checks/default.nix passes these into a
  # build-time derivation that inspects and runs the built wrapper. Eval
  # itself never reads the built file (that would be IFD -- see the header).
  writerExeOf = exec: lib.head (lib.splitString " " (lib.removePrefix "-" exec));
  nixosWriterExe = writerExeOf (builtins.head enabledCfg.systemd.services.nixdeploy-metrics.serviceConfig.ExecStart);

  # --- system-manager half: a minimal systemd shim, no NixOS options. ------
  smShim = { ... }: {
    options = {
      systemd = lib.mkOption { type = lib.types.attrs; default = { }; };
      assertions = lib.mkOption { type = lib.types.listOf lib.types.unspecified; default = [ ]; };
    };
  };

  smEval = extra:
    (lib.evalModules {
      specialArgs = { inherit pkgs; };
      modules = [ metricsSystemManagerModule smShim extra ];
    }).config;

  smEnabled = {
    nixdeploy.metrics = {
      enable = true;
      inherit manifestUrl;
      writerScript = stubWriter;
      host = "host-a";
    };
  };

  smCfg = smEval smEnabled;
  smDisabledCfg = smEval { };

  smExec = smCfg.systemd.services.nixdeploy-metrics.serviceConfig.ExecStart;
  smWriterExe = writerExeOf smExec;
in
{
  # Eval-time results, as before -- but NOT the wrapper-shell question: that
  # one needs the built wrapper, so it is answered at build time from
  # `writerPaths` (see checks/default.nix, `metrics-writer-shell`).
  results = [
    # NixOS itself populates tmpfiles.rules with its own defaults, so the
    # disabled question is whether OUR two rules appear, not whether the list
    # is empty.
    (check "metrics/nixos-disabled-emits-no-unit"
      (!(disabledCfg.systemd.services ? nixdeploy-metrics)
        && !(disabledCfg.systemd.paths ? nixdeploy-metrics)
        && !(builtins.elem "d /var/lib/node-exporter-textfile 0755 root root - -" disabledCfg.systemd.tmpfiles.rules)
        && !(builtins.elem "d /var/lib/nixdeploy-metrics 0700 root root - -" disabledCfg.systemd.tmpfiles.rules))
      "expected the disabled NixOS metrics module to emit no service, path or tmpfile rule")

    (check "metrics/nixos-enabled-with-empty-manifestUrl-fails-the-build"
      (buildFails {
        networking.hostName = "host-a";
        nixdeploy.metrics = {
          enable = true;
          manifestUrl = "";
          writerScript = stubWriter;
        };
      })
      "expected enabling NixOS metrics with an empty manifestUrl and no receiver to fail the build")

    # The enabled shape must evaluate cleanly end to end -- forcing
    # `system.build.toplevel` enforces the module's assertions, so a default
    # that throws on an unset receiver URL, or any other eval error, fails here
    # rather than passing on a bare option read.
    (check "metrics/nixos-enabled-evaluates-cleanly"
      ((builtins.tryEval (builtins.seq enabledCfg.system.build.toplevel.drvPath true)).success
        && (builtins.tryEval (builtins.seq receiverDerivedCfg.system.build.toplevel.drvPath true)).success)
      "expected the enabled NixOS metrics configurations (explicit and receiver-derived URL) to force system.build.toplevel cleanly")

    # Composed with the receiver module but no URL set anywhere: the receiver
    # option is declared-but-unset. The default must yield "" (readable without
    # throwing) and the build must then fail via the metrics assertion, not via
    # "accessed but has no value defined".
    (check "metrics/nixos-composed-receiver-without-url-defaults-empty-and-fails-assertion"
      (composedNoUrlCfg.nixdeploy.metrics.manifestUrl == ""
        && !(builtins.tryEval (builtins.seq composedNoUrlCfg.system.build.toplevel.drvPath true)).success
        && builtins.any (a: !a.assertion) composedNoUrlCfg.assertions)
      "expected manifestUrl to default to \"\" when composed with the receiver but no URL is set, failing via the metrics assertion")

    # Metrics alone (no receiver module at all) and enabled with no URL: the
    # receiver option is undeclared. Same expectation: "" by default, refusal by
    # assertion.
    (check "metrics/nixos-alone-without-url-defaults-empty-and-fails-assertion"
      (aloneNoUrlCfg.nixdeploy.metrics.manifestUrl == ""
        && !(builtins.tryEval (builtins.seq aloneNoUrlCfg.system.build.toplevel.drvPath true)).success
        && builtins.any (a: !a.assertion) aloneNoUrlCfg.assertions)
      "expected manifestUrl to default to \"\" when metrics stands alone with no URL, failing via the metrics assertion")

    (check "metrics/nixos-enabled-emits-service-path-and-tmpfiles"
      (enabledCfg.systemd.services.nixdeploy-metrics.serviceConfig.Type == "oneshot"
        && builtins.length enabledCfg.systemd.services.nixdeploy-metrics.serviceConfig.ExecStart == 1
        && !(lib.hasPrefix "-" (builtins.head enabledCfg.systemd.services.nixdeploy-metrics.serviceConfig.ExecStart))
        && enabledCfg.systemd.paths.nixdeploy-metrics.pathConfig.PathChanged
        == [ "/var/lib/nixdeploy/converged-nixos.json" ]
        # Our rules lead NixOS's own defaults, in declaration order.
        && lib.take 2 enabledCfg.systemd.tmpfiles.rules == [
        "d /var/lib/node-exporter-textfile 0755 root root - -"
        "d /var/lib/nixdeploy-metrics 0700 root root - -"
      ])
      "expected one plain ExecStart for self, the converged-nixos path, and both default tmpfile rules")

    # Extra hosts come first with systemd's `-` (ignore-failure) prefix, self
    # last and plain: an extra host's failure must never hide this host's own
    # series. Both converged files are watched.
    (check "metrics/nixos-extraHosts-prefixed-before-self-and-both-paths-watched"
      (builtins.length extraExec == 2
        && lib.hasPrefix "-" (builtins.head extraExec)
        && !(lib.hasPrefix "-" (builtins.elemAt extraExec 1))
        && contains "host-b" (builtins.head extraExec)
        && contains "/mnt/host-b-root" (builtins.head extraExec)
        && contains "system-manager" (builtins.head extraExec)
        && contains "host-a" (builtins.elemAt extraExec 1)
        && contains "nixos" (builtins.elemAt extraExec 1)
        && extraCfg.systemd.paths.nixdeploy-metrics.pathConfig.PathChanged == [
        "/var/lib/nixdeploy/converged-nixos.json"
        "/mnt/host-b-root/var/lib/nixdeploy/converged-system-manager.json"
      ])
      "expected the extra host's ExecStart first with a `-` prefix and self plain last, and PathChanged covering both converged files")

    (check "metrics/nixos-wires-node-exporter-textfile-flag-when-enabled"
      (builtins.elem "--collector.textfile.directory=/var/lib/node-exporter-textfile"
        exporterCfg.services.prometheus.exporters.node.extraFlags
      && !(builtins.elem "--collector.textfile.directory=/var/lib/node-exporter-textfile"
        enabledCfg.services.prometheus.exporters.node.extraFlags))
      "expected the textfile collector flag only when the node exporter is enabled")

    (check "metrics/nixos-manifestUrl-defaults-from-the-receiver-and-stays-overridable"
      (receiverDerivedCfg.nixdeploy.metrics.manifestUrl == manifestUrl
        && explicitCfg.nixdeploy.metrics.manifestUrl == "https://other.example.test/stable.json")
      "expected manifestUrl to default from nixdeploy.receiver.manifest.url when composed with the receiver module, and an explicit value to win")

    (check "metrics/system-manager-emits-service-path-and-timer"
      (smCfg.systemd.services.nixdeploy-metrics.serviceConfig.Type == "oneshot"
        && builtins.isString smExec
        && !lib.hasPrefix "-" smExec
        && contains "host-a" smExec
        && contains "system-manager" smExec
        && smCfg.systemd.paths.nixdeploy-metrics.pathConfig.PathChanged
        == "/var/lib/nixdeploy/converged-system-manager.json"
        && smCfg.systemd.timers.nixdeploy-metrics.timerConfig.OnBootSec == "2min"
        && smCfg.systemd.timers.nixdeploy-metrics.timerConfig.OnUnitActiveSec == "5min"
        && smCfg.systemd.timers.nixdeploy-metrics.wantedBy == [ "timers.target" ]
        && smCfg.systemd.tmpfiles.rules == [
        "d /var/lib/node-exporter-textfile 0755 root root - -"
        "d /var/lib/nixdeploy-metrics 0700 root root - -"
      ])
      "expected the system-manager module to emit a plain oneshot service for this host, its converged path, and the 2min/5min timer, with both tmpfile rules")

    (check "metrics/system-manager-disabled-emits-no-unit"
      (smDisabledCfg.systemd == { }
        && !(smDisabledCfg.systemd.services or { } ? nixdeploy-metrics))
      "expected the disabled system-manager metrics module to emit no systemd units")

    (check "metrics/system-manager-empty-manifestUrl-fails-its-assertion"
      (
        let
          bad = smEval {
            nixdeploy.metrics = {
              enable = true;
              manifestUrl = "";
              writerScript = stubWriter;
              host = "host-a";
            };
          };
        in
        builtins.any (a: !a.assertion) bad.assertions
      )
      "expected enabling system-manager metrics with an empty manifestUrl to fail its assertion")
  ];

  # The built wrapper executables the two modules emit, for the build-time
  # shell check in checks/default.nix. Kept WITH their context on purpose:
  # only a build can use them, and dropping it would hide that from eval.
  writerPaths = {
    nixos = nixosWriterExe;
    system-manager = smWriterExe;
  };
}
