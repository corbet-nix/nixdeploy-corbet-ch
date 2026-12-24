# checks/default.nix
#
# Four families of eval-time test, all reduced to one list of `{ name, ok, detail }` and one
# derivation, so `nix flake check` either passes or names every failure at once:
#
#   assertions.nix  what the option surface REFUSES, and what it DERIVES -- real NixOS
#                   eval-config, forcing `system.build.toplevel` so `config.assertions` is
#                   actually enforced, plus direct reads of derived options.
#   metrics.nix     what the opt-in `nixdeploy.metrics` modules (NixOS and
#                   system-manager) EMIT and REFUSE: units, tmpfile rules and
#                   the node-exporter flag, all at eval time. The one question
#                   eval cannot answer without building -- that the writer
#                   wrapper names its shell by absolute path and needs no bare
#                   `bash` on PATH -- is the separate `metrics-writer-shell`
#                   build check below, NOT a `builtins.readFile` in metrics.nix:
#                   that would be import-from-derivation and break pure
#                   evaluation (see emission.nix).
#   emission.nix    what the module PRODUCES -- a scheduled unit, a rendered config file and
#                   the Nix settings the memory ceilings land in, under each of the four
#                   backends with their real adapters composed.
#   deadman-reachability.nix
#                   the opt-in `nixdeploy.deadman` and
#                   `nixdeploy.reachabilityGate` modules: units, timer hold
#                   condition and assertion refusals at eval time; the
#                   wrappers' environment and bash-free PATH run at build
#                   time in `deadman-reachability-wrappers` below.
#   lib.nix         the two PURE library files (`lib/delta.nix`, `lib/manifest.nix`), which
#                   are public flake outputs (`lib.narinfoDelta`, `lib.manifestSchema`) and
#                   were evaluated by nothing at all before this existed.
#
# Nothing here boots or activates a generated script; the one script run at all is
# the metrics writer wrapper against its dummy stub, to prove its shell line under a
# bash-free PATH. The receiver binary's own
# behaviour is tested where it lives -- `cargo test` in the code repository corbet-forge/cidd,
# on every push there and before each release that package.nix fetches -- and
# duplicating that here would only prove Nix can start a process.
{ pkgs, lib, nixpkgs, home-manager, system, nixdeployModule, backendAdapters, metricsNixosModule, metricsSystemManagerModule, healthGate, nudgeLib, nudgeSenderModule, nudgeListenerNixosModule, nudgeListenerSystemManagerModule, pokeModule, deadmanModule, reachabilityGateModule }:

let
  metrics = import ./metrics.nix {
    inherit pkgs lib nixpkgs system nixdeployModule metricsNixosModule metricsSystemManagerModule;
  };

  nudge = import ./nudge.nix {
    inherit pkgs lib nixpkgs system nudgeLib nudgeSenderModule nudgeListenerNixosModule nudgeListenerSystemManagerModule;
  };

  poke = import ./poke.nix {
    inherit pkgs lib nixpkgs system pokeModule;
  };

  deadmanReachability = import ./deadman-reachability.nix {
    inherit pkgs lib nixpkgs system deadmanModule reachabilityGateModule;
  };

  # Pure eval validation of the health-gate libraries (flake output lib.healthGate):
  # every refused input is paired with a neighbouring accepted one, so a library that
  # threw unconditionally could not pass. The behavioural half is the build-time
  # `health-gate` check below -- reading a built gate here would be import-from-derivation.
  healthGateCheck = name: ok: detail: { inherit name ok detail; };
  healthGateThrows = expr: !(builtins.tryEval (builtins.deepSeq expr true)).success;
  healthGateResults = [
    (healthGateCheck "health-gate/plane-refuses-a-backend-without-systemd"
      (healthGateThrows (healthGate.plane { inherit pkgs; backend = "nix-darwin"; }))
      "expected healthGate.plane to throw on backend = \"nix-darwin\"")
    (healthGateCheck "health-gate/plane-accepts-supported-backends"
      (!(healthGateThrows (healthGate.plane { inherit pkgs; backend = "nixos"; }).name)
        && !(healthGateThrows (healthGate.plane { inherit pkgs; backend = "system-manager"; }).name)
        && !(healthGateThrows (healthGate.plane { inherit pkgs; backend = "home-manager"; }).name))
      "expected healthGate.plane to accept nixos, system-manager and home-manager")
    (healthGateCheck "health-gate/plane-refuses-nonpositive-pollSeconds"
      (healthGateThrows (healthGate.plane { inherit pkgs; backend = "nixos"; pollSeconds = 0; }))
      "expected healthGate.plane to throw on pollSeconds = 0")
    (healthGateCheck "health-gate/plane-refuses-negative-bootWaitSeconds"
      (healthGateThrows (healthGate.plane { inherit pkgs; backend = "nixos"; bootWaitSeconds = -1; }))
      "expected healthGate.plane to throw on bootWaitSeconds = -1")
    (healthGateCheck "health-gate/plane-accepts-zero-bootWaitSeconds"
      (!(healthGateThrows (healthGate.plane { inherit pkgs; backend = "nixos"; bootWaitSeconds = 0; }).name))
      "expected healthGate.plane to accept bootWaitSeconds = 0 (the immediate answer)")
    (healthGateCheck "health-gate/dispatch-refuses-empty-gateCommand"
      (healthGateThrows (healthGate.currentSystemDispatch { inherit pkgs; gateCommand = ""; }))
      "expected healthGate.currentSystemDispatch to throw on gateCommand = \"\"")
    (healthGateCheck "health-gate/dispatch-refuses-a-gateCommand-with-a-path"
      (healthGateThrows (healthGate.currentSystemDispatch { inherit pkgs; gateCommand = "../evil"; }))
      "expected healthGate.currentSystemDispatch to throw on gateCommand = \"../evil\"")
    (healthGateCheck "health-gate/dispatch-refuses-dot-gateCommands"
      (healthGateThrows (healthGate.currentSystemDispatch { inherit pkgs; gateCommand = "."; })
        && healthGateThrows (healthGate.currentSystemDispatch { inherit pkgs; gateCommand = ".."; }))
      "expected healthGate.currentSystemDispatch to throw on gateCommand = \".\" and \"..\"")
    (healthGateCheck "health-gate/dispatch-refuses-empty-name-and-currentSystem"
      (healthGateThrows (healthGate.currentSystemDispatch { inherit pkgs; gateCommand = "example-gate"; name = ""; })
        && healthGateThrows (healthGate.currentSystemDispatch { inherit pkgs; gateCommand = "example-gate"; currentSystem = ""; }))
      "expected healthGate.currentSystemDispatch to throw on an empty name or currentSystem")
    (healthGateCheck "health-gate/dispatch-accepts-a-bare-gateCommand"
      (!(healthGateThrows (healthGate.currentSystemDispatch { inherit pkgs; gateCommand = "example-gate"; }).name))
      "expected healthGate.currentSystemDispatch to accept a bare gateCommand")
  ];

  results =
    import ./assertions.nix { inherit pkgs lib nixpkgs system nixdeployModule; }
    ++ metrics.results
    ++ nudge.results
    ++ poke.results
    ++ deadmanReachability.results
    ++ import ./emission.nix {
      inherit pkgs lib nixpkgs home-manager system nixdeployModule backendAdapters;
    }
    ++ import ./lib.nix {
      inherit lib;
      narinfoDelta = import ../lib/delta.nix { inherit lib; };
      manifestSchema = import ../lib/manifest.nix { inherit lib; };
    }
    ++ healthGateResults;

  failed = builtins.filter (r: !r.ok) results;
  report = lib.concatMapStringsSep "\n" (r: "  - ${r.name}: ${r.detail}") failed;

  # Every check's `name` must be unique: two checks sharing one is how a rename that was
  # meant to add coverage quietly becomes a duplicate of something already tested, which is
  # exactly what this file's own history contained -- four of twelve checks were the same
  # expression under four names. A count comparison catches it for free.
  names = map (r: r.name) results;
  duplicated = lib.subtractLists (lib.unique names) names;

  # Build-time half of the metrics checks: the built writer wrappers must
  # name the shell by absolute path (`pkgs.runtimeShell`) and must run under
  # a PATH holding no bare `bash` -- the systemd-service condition the
  # REVIEW-1 fix exists for. This runs at BUILD time, never eval time:
  # reading the built wrapper during evaluation would be
  # import-from-derivation, breaking `nix flake show`, IFD-disabled callers
  # and `--all-systems` evaluation. On non-Linux this is an empty touch: the
  # eval family above is already Linux-only there, and the wrapper text is
  # platform-independent shell either way.
  metricsWriterShell =
    if pkgs.stdenv.hostPlatform.isLinux then
      pkgs.runCommand "nixdeploy-metrics-writer-shell"
        { }
        ''
          fail() { echo "metrics-writer-shell FAILED: $1" >&2; exit 1; }

          # The eval-time check this replaces asserted the wrapper text
          # contained `exec ${pkgs.runtimeShell} ` and never `exec bash `;
          # that exact assertion is kept, over the built files. Each wrapper
          # is named literally in the build command so its derivation is a
          # build input (a path reached only through an environment variable
          # is not realised as a dependency).
          for wrapper in ${metrics.writerPaths.nixos} ${metrics.writerPaths.system-manager}; do
            grep -Fq "exec ${pkgs.runtimeShell} " "$wrapper" \
              || fail "$wrapper does not exec ${pkgs.runtimeShell} by absolute path"
            ! grep -Fq "exec bash " "$wrapper" \
              || fail "$wrapper still execs bare bash"
            # The runtime condition, not just the text: with no bash anywhere
            # on PATH the wrapper must still reach the stub writer (exit 0,
            # its arguments forwarded). A regression to bare `exec bash`
            # dies 127 here.
            env -i PATH=${pkgs.coreutils}/bin "$wrapper" host-a / nixos /tmp/state.json /tmp/out.prom \
              || fail "$wrapper failed under a bash-free PATH"
          done
          echo "both metrics writer wrappers exec an absolute shell and run without bash on PATH"
          touch $out
        ''
    else
      pkgs.runCommand "nixdeploy-metrics-writer-shell-linux-only" { } "touch $out";
in
{
  eval-tests =
    if !pkgs.stdenv.hostPlatform.isLinux then
    # The module tests evaluate NixOS (systemd) configurations: Linux only.
      pkgs.runCommand "nixdeploy-eval-tests-linux-only" { } "touch $out"
    else if duplicated != [ ]
    then
      throw ''
        nixdeploy eval-tests: duplicate check names, which means two checks are asserting
        under one identity and one of them is invisible in this report:
        ${lib.concatMapStringsSep "\n" (n: "  - ${n}") (lib.unique duplicated)}
      ''
    else if failed != [ ]
    then
      throw ''
        nixdeploy eval-tests FAILED (${toString (builtins.length failed)}/${toString (builtins.length results)}):
        ${report}
      ''
    else
    # Depending on `passedCount` forces `results`, so the checks genuinely run under
    # `nix flake check` rather than merely being defined.
      pkgs.runCommand "nixdeploy-eval-tests"
        { passedCount = toString (builtins.length results); }
        ''
          echo "all $passedCount nixdeploy eval tests passed"
          touch $out
        '';

  released-pins = import ./pins.nix { inherit pkgs; };

  metrics-writer-shell = metricsWriterShell;

  tolerate-failed-units =
    if pkgs.stdenv.hostPlatform.isLinux then
      import ./tolerate-failed-units.nix { inherit pkgs; }
    else
      pkgs.runCommand "nixdeploy-tolerate-failed-units-linux-only" { } "touch $out";

  user-managers =
    if pkgs.stdenv.hostPlatform.isLinux then
      import ./user-managers.nix { inherit pkgs; }
    else
      pkgs.runCommand "nixdeploy-user-managers-linux-only" { } "touch $out";

  switch-inhibited =
    if pkgs.stdenv.hostPlatform.isLinux then
      import ./switch-inhibited.nix { inherit pkgs lib nixdeployModule backendAdapters; }
    else
      pkgs.runCommand "nixdeploy-switch-inhibited-linux-only" { } "touch $out";

  home-manager-foreign-nix-path = import ./home-manager-foreign-nix-path.nix {
    inherit pkgs lib nixdeployModule backendAdapters;
  };

  system-manager-remote-realization =
    if pkgs.stdenv.hostPlatform.isLinux then
      import ./system-manager-remote-realization.nix
        {
          inherit pkgs lib nixdeployModule backendAdapters;
        }
    else
      pkgs.runCommand "nixdeploy-system-manager-remote-realization-linux-only" { } "touch $out";

  health-gate =
    if pkgs.stdenv.hostPlatform.isLinux then
      import ./health-gate.nix { inherit pkgs healthGate; }
    else
      pkgs.runCommand "nixdeploy-health-gate-linux-only" { } "touch $out";

  nudge-sender =
    if pkgs.stdenv.hostPlatform.isLinux then
      nudge.senderCheck
    else
      pkgs.runCommand "nixdeploy-nudge-sender-linux-only" { } "touch $out";

  poke-behavior =
    if pkgs.stdenv.hostPlatform.isLinux then
      poke.behaviorCheck
    else
      pkgs.runCommand "nixdeploy-poke-behavior-linux-only" { } "touch $out";

  deadman-reachability-wrappers = deadmanReachability.wrappersCheck;
}
