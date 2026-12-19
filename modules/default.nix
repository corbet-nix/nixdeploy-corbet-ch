# nixdeploy -- the option surface.
#
# Loadable under FOUR backends (NixOS, system-manager, Home Manager, nix-darwin) from one
# file. It
# therefore names no backend-specific primitive anywhere -- not in its options, not in its
# config block, not even as a string. Everything a platform needs to do differently is
# reached through an ADAPTER (see `activation` and `provisioning` below), never through a
# conditional in this file.
#
# Taken seriously, that rule has a consequence worth stating up front, because it explains why
# this file emits only assertions despite being the file that defines a receiver: a module can
# only contribute configuration under option names it can write down, and the names in
# question -- `systemd`, `launchd`, `nix` -- are exactly the ones this file may not know. So
# this file assembles everything a receiver needs (`receiver.job`, `receiver.configFile`, the
# ceilings) and the backend adapter splices it in. `modules/adapters/apply.nix` states the
# module-system property that makes any other arrangement impossible, not merely inadvisable.
#
# The split this module maintains, and the reason it exists:
#
#   * The PUBLISHER knows what every machine SHOULD run. It can evaluate and build, so it
#     is the only component allowed to.
#   * The RECEIVER knows what its own machine CAN safely become. It cannot evaluate
#     anything, and it does not need to -- it is told a store path and sizes it against
#     its own store from narinfo metadata alone.
#
# Nothing else decides anything. In particular there is no controller: a component that
# must be correct, reachable and holding accurate state before any machine can converge is
# a component whose failure means nothing converges at all.
{ config, lib, pkgs, ... }:

let
  inherit (lib) mkOption mkEnableOption types mkIf literalExpression optionalAttrs filterAttrs;
  cfg = config.nixdeploy;
  manifestSchema = import ../lib/manifest.nix { inherit lib; };

  # Host FACTS are read defensively BY NAME from whatever namespace the operator uses to
  # declare them, never taken as a flake input (see flake.nix). `or null` throughout: this
  # module must stay loadable on a host that declares no facts at all, in which case the
  # operator states the two values it actually needs directly on nixdeploy.
  factClass = config.nixhost.stance.class or null;
  factProvider = config.nixhost.stance.provider or null;

  # The one name the receiver's scheduled unit is known by, on every backend. Fixed rather
  # than an option: an operator who needs two receivers on one machine needs two manifests
  # and two ceilings as well, which is a second nixdeploy, not a second unit name -- and a
  # name that varies per machine is a name nobody can grep the fleet's journals for.
  receiverName = "nixdeploy-receiver";

  activationAdapter = types.submodule {
    options = {
      activate = mkOption {
        type = types.str;
        example = literalExpression ''"''${pkgs.myBackend}/bin/activate"'';
        description = ''
          Command that makes this machine BECOME the closure it is given. Receives the
          store path as its single argument. Must be idempotent, and must exit zero only
          after every backend activation step completed successfully. Selecting a target
          path before a unit restart fails is a partial activation and must stay non-zero.

          The receiver independently re-reads `currentPath` afterward. Convergence requires
          BOTH observations: a zero exit proves the activation work completed, while the
          exact current path proves it completed for the requested closure. Neither is a
          substitute for the other.
        '';
      };

      currentPath = mkOption {
        type = types.str;
        description = ''
          Command printing the store path this machine is running RIGHT NOW, on stdout,
          with no trailing content. This is the ground truth for every convergence
          question, and it is deliberately asked of the machine rather than remembered by
          anyone else: a record of what a machine "should" be running is wrong exactly
          when it matters most.
        '';
      };

      rollback = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Command returning this machine to the exact closure observed before activation.
          Receives that store path as its single argument. It is used whenever an actuator
          process ran but failed either activation proof, and when the post-activation
          health gate fails. It must exit zero only after its own work completed and
          `currentPath` can report that exact path. `null` means this backend cannot roll
          back, which is a legitimate answer -- the receiver then reports a failed
          activation it could not undo, rather than pretending it did.
        '';
      };

      preflight = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Command that receives the target store path as its single argument, changes
          nothing on the machine and prints what activating it would stop, restart or start
          (the dry-activate report). The receiver reads that report only when
          `nixdeploy.receiver.holdUnits` is non-empty, and holds the target instead of
          activating it when a reported unit matches one of those patterns.

          `null` means this backend cannot predict, the receiver then never holds. A backend
          that declares this verb must keep it side-effect free: a dry-activate report is
          evidence, and evidence that itself changes the machine would be a second
          activation path nobody asked for.
        '';
      };

      supervisor = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Command that runs the switch under a unit of its own and returns when it ended, for
          example `systemctl start --wait <switch unit>`. When set, the receiver records its
          intent in the transition journal, runs this command INSTEAD of spawning `activate` as
          its own child, and reads the result from the journal; the unit runs `nixdeploy switch`,
          which performs `activate` and records what happened. Stopping the receiver unit then
          stops only the waiting, never a switch that is half way: a child of the receiver would
          die with it. `null` keeps today's behaviour (the receiver runs `activate` itself).
        '';
      };

      selectedExitCodes = mkOption {
        type = types.listOf types.int;
        default = [ ];
        example = [ 4 ];
        description = ''
          Exit codes of `activate` that mean "the target is selected, some jobs failed" (on NixOS:
          4 from `switch-to-configuration`). When the target declares a contract
          (`nixdeploy.receiver.contract`), such an exit does not end the run as a failed
          activation: the machine is judged by the contract, which names what must be true,
          instead of being rolled back because of whichever unit happened to be among the failed
          jobs. A target without a contract is judged as before whatever this lists.
        '';
      };

      pending = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = ''
          Command that exits zero when an interrupted switch has left work behind (on NixOS: the
          start, restart or reload list a `switch-to-configuration` that did not finish leaves
          in `/run/nixos`, and exit 75 while a switch is running right now, which the receiver
          holds for). The receiver then completes that switch -- the active closure is
          activated again and judged by its own gate -- before it accepts any target. `null`
          means this backend cannot tell.
        '';
      };

      # ---------------------------------------------------------------------------------
      # The two verbs below are EVAL-TIME FUNCTIONS returning configuration fragments, not
      # command lines the receiver ever runs. They are deliberately never written into the
      # receiver's JSON config: `receiverConfig` further down names the four command
      # fields above one at a time rather than serializing this submodule wholesale, both
      # because `builtins.toJSON` on a function is a hard error and because a config file
      # that silently grew a fifth key would be a schema the Rust half never agreed to
      # (`src/receive.rs`'s `ReceiverConfig` is the other side of that agreement).
      #
      # They live in the SAME registry as the four above because they are keyed by the
      # same fact -- `nixdeploy.backend` -- and answered by the same file. Splitting them
      # into a second per-backend registry would mean two places to forget to update when
      # a fourth backend arrives, keyed identically, for no separation anyone benefits
      # from.
      # ---------------------------------------------------------------------------------

      schedule = mkOption {
        type = types.functionTo types.attrs;
        example = literalExpression ''
          { name, description, argv, intervalSeconds }: {
            systemd.services.''${name} = { /* ... */ };
            systemd.timers.''${name} = { /* ... */ };
          }
        '';
        description = ''
          How this machine runs a command repeatedly, on its own, forever -- the mechanism
          behind `interval`, and the reason a receiver keeps converging with no publisher
          in the loop at all.

          This is an adapter verb for the same reason `activate` is: "run this every N
          seconds" has no cross-platform spelling. NixOS and system-manager have systemd;
          nix-darwin has launchd, whose vocabulary shares not one word with systemd's. A
          conditional in this file choosing between them would put a backend-specific
          primitive in the one file that must stay loadable under all four, which is the
          exact failure the adapter registry exists to prevent.

          Called once with `receiver.job` -- `{ name, description, argv, intervalSeconds,
          notify }` -- and must return a configuration fragment, in whatever option
          vocabulary this backend's own module system speaks, that runs `argv` at least every
          `intervalSeconds`. `notify` is either null (the timer is the mechanism) or
          `{ url, argv }`: the adapter then installs a long-lived subscription instead of the
          timer and runs that second `argv`. A backend that cannot supervise a long-lived
          connection must refuse `notify` loudly rather than ignore it.

          `argv` is a LIST of already-absolute strings, not a command line, so that no
          adapter has to parse one: launchd wants a real argument vector
          (`ProgramArguments`) and systemd wants a string it re-splits with its own quoting
          rules, and a single pre-joined string would force one of the two to guess where
          the word boundaries were.

          The fragment also owns the run's privileges and environment, because those are
          per-platform too, and the adapter is the only thing that knows what its own
          backend's activation tooling needs. `modules/adapters/nixos.nix` is the reference
          implementation and states, at length, which privileges the receiver genuinely
          needs and which hardening directives would break the one thing it exists to do.

          This option is CALLED by the backend adapter, not by this file, and the reason is
          a hard property of the module system rather than a preference -- see
          `modules/adapters/apply.nix`, which is where the call happens and where the
          "infinite recursion encountered ... while evaluating the module argument `config'"
          it avoids is spelled out in full.
        '';
      };

      nixSettings = mkOption {
        type = types.functionTo types.attrs;
        example = literalExpression ''
          { httpConnections, downloadBufferSize }: {
            nix.settings = { /* ... */ };
          }
        '';
        description = ''
          How this machine's Nix substitution limits get set. Called with
          `{ httpConnections, downloadBufferSize }` -- each `null` when the operator left it
          alone -- and must return a configuration fragment that applies them.

          Per-backend because OWNERSHIP of nix.conf is per-backend, not because the setting
          names differ. On NixOS and nix-darwin a machine's Nix configuration is part of the
          very closure this module is already replacing. On system-manager it is not: that
          backend manages a slice of a foreign distro, whose Nix installation configured
          itself before nixdeploy existed and will be reconfigured by its own installer
          again later. Home Manager likewise cannot control a multi-user daemon through the
          receiving user's nix.conf, so its adapter refuses either knob and names the
          host-level place that owns it.

          Both knobs are memory ceilings on machines that have none to spare (see their own
          descriptions). An adapter with nowhere to put them must therefore FAIL rather than
          accept and drop them: a silently-ignored ceiling is worse than no ceiling at all,
          because it reads as protection to whoever set it.

          Called by the backend adapter, for the same module-system reason `schedule` is --
          see `modules/adapters/apply.nix`.
        '';
      };
    };
  };

  reimageRequest = types.submodule {
    options = {
      command = mkOption {
        type = types.str;
        description = ''
          Provider replacement command. It receives three positional arguments: the exact
          boot role (`primary` or `nixrescue`), the signed nixboot artifact store path for
          that role, and the signed provider image reference. Private Infra supplies the
          command and every provider-specific value.
        '';
      };
      role = mkOption {
        type = types.enum manifestSchema.bootRoles;
        description = ''
          Exact signed boot role this request may materialise. The current on-target,
          over-ceiling actuator implements `primary`; selecting `nixrescue` is accepted as
          typed policy but returns a typed reimage failure until its actuator is implemented.
        '';
      };
    };
  };

  bootRoleReconcileRequest = types.submodule {
    options = {
      command = mkOption {
        type = types.str;
        description = ''
          Idempotent local boot actuator. It receives one positional argument: the exact
          immutable artifact store path selected from the verified manifest. Role selection
          remains typed configuration and is cross-checked before this command runs.
        '';
      };
      role = mkOption {
        type = types.enum manifestSchema.bootRoles;
        description = "Signed boot role this machine reconciles.";
      };
    };
  };

  # The receiver's on-disk config, as an attrset, ready for `builtins.toJSON`. Every field
  # here exists on `src/receive.rs`'s `ReceiverConfig` under exactly this camelCase name; the
  # three `activation` fields are named ONE AT A TIME rather than inheriting the submodule
  # wholesale, because that submodule also carries two function-valued verbs that must never
  # reach JSON (see `activationAdapter` above).
  #
  # `reimage`, `bootRoleReconcile`, `metrics` and `report` are the optional fields `ReceiverConfig`
  # declares `#[serde(default)]`, and all are rendered here from their receiver options
  # directly, not from `publisher.provisioning` (that registry stays the PUBLISHER's, read by
  # nothing at all; see its own doc above). Both are OMITTED, not rendered as `null`, when
  # unset, and for a reason that is not merely stylistic: `metrics` on `ReceiverConfig` is a
  # bare `MetricsConfig` struct, not an `Option<MetricsConfig>`, so a literal `"metrics":null`
  # is a shape its deserializer refuses outright -- `#[serde(default)]` only ever fires on a
  # MISSING key, never on a present null one. The two Option fields tolerate either spelling
  # (`Option<ReimageConfig>` accepts both null and absence), but omitting it too keeps this module to
  # one rule instead of two. Within `metrics` itself, an unset sink is likewise omitted rather
  # than written as `null`, so a receiver with one sink configured says only that.
  # `checks/emission.nix` proves both directions: a receiver with neither configured renders
  # neither key, and one with either configured renders it verbatim.
  contract = cfg.receiver.contract;
  contractDeclared =
    contract.mounts != [ ] || contract.services != { } || contract.mustReturn != [ ]
    || contract.baseline != [ ] || contract.readiness != [ ] || contract.deferred != [ ]
    || contract.informational != [ ];
  contractConfig = {
    inherit (contract) mounts mustReturn baseline readiness deferred informational settleSeconds stableSeconds allowedRestarts noRestartUnits;
    services = lib.mapAttrsToList (unit: state: { inherit unit state; }) contract.services;
  }
  // filterAttrs (_: v: v != null) {
    inherit (contract) stateCommand startCommand failedCommand;
  };

  receiverConfig = {
    manifest = {
      inherit (cfg.receiver.manifest) publicKey;
      # The first source, so a receiver binary that knows no `sources` list still reads the
      # preferred one; the full list only when one is declared.
      url = if cfg.receiver.manifest.sources != [ ]
        then builtins.head cfg.receiver.manifest.sources
        else cfg.receiver.manifest.url;
    }
    // optionalAttrs (cfg.receiver.manifest.sources != [ ]) {
      inherit (cfg.receiver.manifest) sources;
    };
    plane = {
      inherit (cfg.receiver.plane) name;
      inherit (cfg) backend;
    }
    // optionalAttrs (cfg.receiver.plane.identity != null) {
      inherit (cfg.receiver.plane) identity;
    };
    stateDirectory = cfg.receiver.stateDirectory;
    maxInplaceDeltaBytes = cfg.receiver.maxInplaceDeltaBytes;
    activation = {
      inherit (cfg.receiver.activation) activate currentPath rollback preflight;
    }
    # Omitted when unset, like the other optional keys: a receiver that does not use them
    # renders the config it always rendered.
    // optionalAttrs (cfg.receiver.activation.supervisor != null) {
      inherit (cfg.receiver.activation) supervisor;
    }
    // optionalAttrs (cfg.receiver.activation.pending != null) {
      inherit (cfg.receiver.activation) pending;
    }
    // optionalAttrs (cfg.receiver.activation.selectedExitCodes != [ ]) {
      inherit (cfg.receiver.activation) selectedExitCodes;
    };
    holdUnits = cfg.receiver.holdUnits;
    holdOnStop = cfg.receiver.holdOnStop;
    healthGate = cfg.receiver.healthGate;
    retryFailedActivation = cfg.receiver.retryFailedActivation;
    gateDeadlineSeconds = cfg.receiver.gateDeadlineSeconds;
    nixBinary = cfg.receiver.nixBinary;
  }
  // optionalAttrs contractDeclared {
    contract = contractConfig;
  }
  // optionalAttrs (cfg.receiver.transition.noReturnFrom != null || cfg.receiver.transition.stateEpoch != null) {
    transition = filterAttrs (_: v: v != null) {
      inherit (cfg.receiver.transition) noReturnFrom needs stateEpoch migratesFrom;
    };
  }
  // optionalAttrs (cfg.receiver.holdWhile != null) {
    inherit (cfg.receiver) holdWhile;
  }
  // optionalAttrs (cfg.receiver.notify.url != null) {
    notify = {
      inherit (cfg.receiver.notify) url;
    };
  }
  // optionalAttrs (cfg.receiver.hostKey != null) {
    inherit (cfg.receiver) hostKey;
  }
  // optionalAttrs (cfg.receiver.reimage != null) {
    inherit (cfg.receiver) reimage;
  }
  // optionalAttrs (cfg.receiver.bootRoleReconcile != null) {
    inherit (cfg.receiver) bootRoleReconcile;
  }
  // optionalAttrs (cfg.receiver.metrics.textfile != null || cfg.receiver.metrics.pushUrl != null) {
    metrics = filterAttrs (_: v: v != null) {
      inherit (cfg.receiver.metrics) textfile pushUrl;
    };
  }
  # Same rule as `metrics`: `report` is a bare struct on `ReceiverConfig`, so it is omitted when
  # unset (never `null`), and an unset `tokenFile` is omitted rather than written as null.
  // optionalAttrs (cfg.receiver.report.url != null) {
    report = filterAttrs (_: v: v != null) {
      inherit (cfg.receiver.report) url tokenFile;
    };
  };
in
{
  imports = [ ./publisher.nix ];

  options.nixdeploy = {
    backend = mkOption {
      type = types.enum manifestSchema.backends;
      example = "nixos";
      description = ''
        Which flake output composed this module. Required, with no default, and stated by
        the caller rather than detected: this module cannot ask which backend loaded it
        without reading a backend-specific primitive, which is precisely what would make
        it fail to load under the other three.
      '';
    };

    class = mkOption {
      type = types.nullOr types.str;
      default = factClass;
      defaultText = literalExpression "config.nixhost.stance.class or null";
      description = ''
        The capability tier of this machine, in the operator's own vocabulary. Read from
        the sibling fact namespace by default; state it here directly if facts are
        declared elsewhere or not at all.

        nixdeploy derives exactly one thing from it -- whether this machine builds its own
        closure or receives one -- and it does so through `localBuildClasses`, which is the
        operator's own list of which tier names mean "capable", not this repo's. The tier
        itself is a fact belonging to whoever declares it; deriving further policy from it
        here would make every consumer inherit this repo's opinion of what a tier means.
      '';
    };

    localBuildClasses = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "workstation" "builder" ];
      description = ''
        Which `class` values name machines that build their own closures. A machine whose
        `class` appears here defaults `receiver.buildLocality` to `"local"`; every other
        machine defaults to `"remote"`.

        Empty by default, and that emptiness is the point: `class` is "in the operator's own
        vocabulary", so this repo cannot know which of an operator's tier names means
        capable without inventing a vocabulary of its own and quietly imposing it. Naming
        the capable tiers once, fleet-wide, is the whole translation -- and it is a list
        rather than a predicate so that the derivation stays visible in
        `buildLocality`'s own default, where someone reading one machine's options can see
        why it came out the way it did.

        With this left empty, every non-darwin machine defaults to `remote`, which is the
        safe direction: a machine wrongly told to build locally is a machine asked to do the
        expensive thing this repo exists to keep off it.
      '';
    };

    provider = mkOption {
      type = types.nullOr types.str;
      default = factProvider;
      defaultText = literalExpression "config.nixhost.stance.provider or null";
      description = ''
        Where this machine runs, in the operator's own vocabulary. This is the key for the
        off-target provisioning registry; that registry currently has no caller. The live
        on-target route is wired explicitly through `receiver.reimage` instead.
      '';
    };

    receiver = {
      enable = mkEnableOption "the nixdeploy receiver on this machine";

      plane = {
        name = mkOption {
          type = types.enum manifestSchema.backends;
          readOnly = true;
          default = cfg.backend;
          defaultText = literalExpression "config.nixdeploy.backend";
          description = ''
            Canonical name of the one manifest plane this receiver instance activates.
            Schema version 3 defines the plane name to equal its backend, so this is a
            read-only derivation rather than a second spelling an operator could make
            disagree.
          '';
        };

        identity = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "alice";
          description = ''
            Identity owned by this plane. Required only for a home-manager plane and
            forbidden for system planes. It is copied into the receiver config so the
            signed target can be cross-checked before an activation command runs.
          '';
        };
      };

      package = mkOption {
        type = types.package;
        default = pkgs.callPackage ../package.nix { };
        defaultText = literalExpression "pkgs.callPackage ./package.nix { }";
        description = ''
          The receiver binary. Defaults to this repo's own `package.nix`, which is the one
          place that derivation is defined -- the flake's `packages.<system>.nixdeploy`
          output is the same expression, not a second copy of it.

          "Installed" here means reached at an absolute store path from the scheduled unit
          the adapter renders, which is what actually puts it in this machine's closure and
          under the same GC root as everything else in that closure. It is deliberately NOT
          added to any system-wide package set: whether an operator also wants this on their
          own `$PATH` is a convenience question this module has no business answering, and
          the option is exposed here precisely so they can answer it themselves.
        '';
      };

      buildLocality = mkOption {
        type = types.enum [ "remote" "local" ];
        default =
          if cfg.backend == "nix-darwin" then "local"
          else if cfg.class != null && builtins.elem cfg.class cfg.localBuildClasses then "local"
          else "remote";
        defaultText = literalExpression ''
          if backend == "nix-darwin" then "local"
          else if class != null && builtins.elem class localBuildClasses then "local"
          else "remote"
        '';
        description = ''
          Whether this machine's closure is built elsewhere and fetched (`remote`) or built
          here (`local`).

          `remote` is the fallback on purpose: a builder with a warm store and a populated
          cache exists precisely so that machines do not each repeat that work, and the
          machines least able to build are the ones most likely to be forgotten when
          choosing. `local` is correct for genuinely capable machines -- which is what
          `localBuildClasses` translates this machine's `class` into -- and unavoidable
          where a closure cannot be cross-built for this platform at all: a nix-darwin
          system cannot be produced on Linux, so a Mac always builds its own, which is why
          the darwin case is decided here rather than left to a class list an operator could
          forget to populate.

          Still settable per machine. The derivation above is a default, not a rule: a
          capable machine that must nonetheless receive (a builder being rebuilt, a machine
          temporarily unable to evaluate) states `remote` here and the class list is not
          consulted.
        '';
      };

      maxInplaceDeltaBytes = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        example = 500 * 1024 * 1024;
        description = ''
          The largest change, in bytes of NEW store paths this machine would have to fetch,
          that may be applied in place. Over this, the receiver refuses and the machine is
          reimaged instead.

          `null` means no ceiling -- correct for a machine large enough that activation
          size is not a survival question, and NOT a placeholder for "not yet tuned".

          The number is bytes-to-fetch, not closure size: an unchanged path already in the
          store costs nothing. It is measured here, against this machine's actual store,
          from narinfo metadata -- no download, no evaluation. A ceiling enforced anywhere
          else is enforced against a model of this store rather than the store.

          Choosing it: this bounds concurrent peak memory during fetch, decompression,
          store registration and the unit restarts that follow, on a machine that may have
          very little. When unsure, prefer a lower ceiling. Refusing costs a reimage;
          guessing high costs the machine.
        '';
      };

      holdUnits = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "k3s.service" "bird*.service" "*.mount" ];
        description = ''
          Globs (`*` is the only wildcard) over whole unit names that an activation must not
          touch: any restart, stop, start or reload of a matching unit holds the target.
          Before activating a new target, the receiver asks this backend's
          `activation.preflight` command what the switch would do to units. If any reported
          unit matches (and no allow pattern releases it), the run ends as `Held`: the machine
          is left untouched, and the next tick asks again because nothing about the target is
          pinned. Both this and `holdOnStop` empty means the preflight is never run.
        '';
      };

      holdOnStop = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "*.slice" "*.target" ];
        description = ''
          Like `holdUnits`, but only a STOP or RESTART of a matching unit holds; a start does
          not. For parents of protected units: stopping `system.slice` takes every unit in it
          down, starting a new slice disturbs nothing.
        '';
      };

      holdWhile = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = literalExpression ''"''${pkgs.writeShellScript "fra-guard" "exec /run/current-system/sw/bin/fra-guard"}"'';
        description = ''
          The operator's own pre-activation question, as one command line that must exit zero
          for this run to activate. Non-zero means `Held` with reason `Guard`: the machine is
          left exactly as it was, the target is NOT pinned, and the next event (or reconnect)
          asks again. A command that cannot run holds too: an unanswerable "is now the moment?"
          is not a yes.

          This is the verb the node-local gates of a pull fleet need and that `holdUnits` and a
          health gate cannot express: a cluster that is not ready, a `Lease` another node
          holds, a maintenance window, a stop file. It is asked only when the target actually
          differs from what the machine runs, so a healthy node never reports `Held` forever,
          and it is asked AFTER the cheap target-specific checks (`holdUnits` preflight,
          delta ceiling) so a definitive no from those wins.

          One string, not a list: every check an operator composes answers the same question,
          and one script keeps "in what order, and what does each answer mean" in one place.
          The command runs with the receiver's privileges (root on a system plane), is
          tokenized without a shell like every other command in this file, and sees the
          receiver's environment.
        '';
      };

      httpConnections = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        example = 4;
        description = ''
          Substituter connection concurrency while fetching. Each in-flight connection
          carries its own decompression state, so on a small machine this is a memory knob
          wearing a throughput costume. `null` leaves the system default alone.

          Applied through this backend's `activation.nixSettings` adapter verb, because it
          lands in the machine's Nix configuration -- and which file that is, and who owns
          it, is exactly what differs between the four backends. It is set on the MACHINE
          rather than passed to the receiver on a command line because the fetch is not the
          receiver's: `activate` hands a store path to the backend's own switch tool, which
          asks the Nix daemon to substitute it, and a daemon does not take substitution
          limits from whoever asked.
        '';
      };

      downloadBufferSize = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        example = 64 * 1024 * 1024;
        description = ''
          Substituter download buffer. Same reasoning as `httpConnections`: a throughput
          setting that is really a memory ceiling on machines that have none to spare, and
          applied the same way, through `activation.nixSettings`, for the same reason.
        '';
      };

      nixBinary = mkOption {
        type = types.str;
        default = "${if (config.nix.package or null) != null then config.nix.package else pkgs.nix}/bin/nix";
        defaultText = literalExpression ''"''${if (config.nix.package or null) != null then config.nix.package else pkgs.nix}/bin/nix"'';
        description = ''
          The `nix` the receiver itself runs, for local store queries and for reading this
          machine's own substituter list out of `nix show-config` (`src/receive.rs`). An
          absolute store path, so the receiver's unit needs nothing on its `PATH` to find
          it -- the binary's own built-in fallback is a bare `nix`, which is right for a
          hand-written config and wrong for a scheduled unit whose environment this module
          deliberately keeps empty.

          Read defensively from `config.nix.package` (the same by-name convention this
          module uses for host facts) so a NixOS or nix-darwin machine gets the exact `nix`
          it already runs its daemon from. It falls back to `pkgs.nix` when the option is
          absent (system-manager) or explicitly `null` (Home Manager's "do not manage a Nix
          package" value). Point this at the host installation's own `nix` if its version
          and this `pkgs`'s differ enough to matter.
        '';
      };

      reimage = mkOption {
        type = types.nullOr reimageRequest;
        default = null;
        example = literalExpression ''{
          command = "''${pkgs.myProvisioner}/bin/reimage";
          role = "primary";
        }'';
        description = ''
          Guarded request asking this machine's provider to replace it wholesale with the
          exact signed boot-role artifact and image, run by the RECEIVER itself when it
          decides it needs one -- not the
          publisher-side `publisher.provisioning.<provider>.reimage` registry above, which
          today has no caller at all. The command receives role, artifact store path and
          image reference as separate arguments, matching `src/receive.rs`'s
          `route_over_ceiling`; the configured role is cross-checked against the signed
          manifest, and its exact signed artifact and image are selected before the command
          can run.

          Called when -- and only when -- a run's delta comes back over
          `maxInplaceDeltaBytes` AND the manifest names an image for this host; with no
          image named there is nothing to replace it with, and the run fails rather than
          inventing one. `null` is a complete answer for a machine whose operator has
          decided it is never replaced automatically: the receiver then refuses and stops,
          which is `Outcome::Refused` on the record, not silence.

          On many providers this call REPLACES THE MACHINE, which means it may kill the
          very process making it before that process can observe how the call ended. So
          `Outcome::Reimaged` claims exactly one thing -- that a replacement was requested
          and the provider accepted the request -- and never that the replacement LANDED;
          that claim belongs to a later run reporting `Converged` or `AlreadyCurrent` from
          the machine that comes back. See `route_over_ceiling`'s own doc comment for the
          full accounting of what each of the three ways this call can end does and does
          not prove.
        '';
      };

      bootRoleReconcile = mkOption {
        type = types.nullOr bootRoleReconcileRequest;
        default = null;
        example = literalExpression ''{
          command = "''${pkgs.nixrescue-reconcile}/bin/nixrescue-reconcile";
          role = "nixrescue";
        }'';
        description = ''
          Reconcile one exact signed boot role on every run where the target was already
          current when the receiver started. A run which changes the system target defers
          reconciliation until the next scheduled tick, because that activation may replace
          both this request and its command; the old process must not use the previous
          closure's actuator against the new closure's signed artifact. This is the receiver's
          self-correction hook: the command must be idempotent and must verify media and
          signatures before returning success. It never grants firmware ownership or enrolls
          Secure Boot keys.

          Only system planes may own boot artifacts. Leave this null for Home Manager and
          nix-darwin user planes.
        '';
      };

      metrics = {
        textfile = mkOption {
          type = types.nullOr types.path;
          default = null;
          example = "/var/lib/node_exporter/textfile_collector/nixdeploy.prom";
          description = ''
            A Prometheus textfile-collector path this run's outcome is written to,
            atomically, after every run -- converged, refused, failed, whichever it was.

            A failing write here never changes what the run itself decided: this is a
            reporting sink, not a gate, and letting it fail a convergence would make a
            monitoring system the most fragile dependency in a system built to have no
            single point of failure. The one metric written here on EVERY outcome,
            including failures, is the run's own timestamp -- because that is what makes
            staleness alertable: a machine that has stopped reporting is otherwise
            indistinguishable from one that simply has nothing to do.
          '';
        };

        pushUrl = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "https://pushgateway.example.org/metrics/job/nixdeploy";
          description = ''
            A URL the same exposition text is POSTed to, for machines a scraper cannot
            reach -- which is most of the machines this repo exists for, since a
            receiver's whole premise is that reachability is not something it can depend
            on.

            Same guarantee as `textfile`: a failing push never changes the run's outcome,
            and the run's timestamp is still emitted here on every outcome including
            failures, so an unreachable push endpoint shows up as staleness rather than as
            silence.
          '';
        };
      };

      report = {
        url = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "https://reports.example.org/nixdeploy";
          description = ''
            Base URL this receiver reports its run to. After every run it `PUT`s one small JSON
            document, `<url>/<host>/<plane>.json`: the typed outcome plus the exact signed
            target and release it concerned. That is the only way the release service learns
            that a host is healthy on a particular artifact, which a staged rollout
            (`nixdeploy promote --rings`, `docs/rings.md`) requires before it opens the next
            ring. A ring whose hosts never report stalls at its deadline; it never blocks
            convergence, because the receiver still pulls everything from the signed channel.

            Same guarantee as the metrics sinks: a failing upload never changes the run's
            outcome. Enable it on every receiver BEFORE the first staged rollout, exactly like
            the receiver-first migration of a schema change.
          '';
        };

        tokenFile = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "/run/secrets/nixdeploy-report-token";
          description = ''
            File holding a bearer token sent as `Authorization: Bearer <token>` with every
            report. A path, not a value: the rendered receiver config is world-readable on a
            Nix host and a credential must not be. Leave null for an intake that authenticates
            some other way.
          '';
        };
      };

      notify = {
        url = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "https://rollout.example.org/nixdeploy/events";
          description = ''
            The site notifier's Server-Sent-Events endpoint (`nixdeploy notify`). When set,
            this plane's receiver is driven by a long-lived subscription instead of the timer:
            the scheduled job becomes `nixdeploy watch`, which runs the ordinary receive
            pipeline on every event, so `interval` is then unused.

            The event carries no authority. It is a doorbell: the run it triggers fetches the
            signed pointer and verifies the release signature exactly as a timer tick did, and
            a subscription that ends is followed by one such read and an exponential backoff
            (1 s .. 60 s) before reconnecting. That recovery read is the pull floor, which is
            why leaving the timer off does not make the notifier load-bearing.

            Null (the default) keeps the timer, so this option is a pure addition: a fleet
            mid-migration can have both kinds of receiver, and a machine whose notifier is
            retired falls back to `interval` by dropping this one line.
          '';
        };
      };

      hostKey = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "workstation";
        description = ''
          The key this machine looks itself up by in the signed manifest's `hosts` map.
          Null (the default) keeps the historical rule: the OS hostname from
          `gethostname(2)`. Set it to DECLARE the publication identity, so the OS hostname
          and the manifest key can differ on purpose and neither follows the other by
          accident. It is also the name the activation report is filed under. The publisher
          must publish an entry under exactly this key; a receiver whose key is missing from
          the manifest fails the run (it never falls back to the OS hostname). It is
          rendered into the JSON config only when set, so a binary that predates the field
          ignores it and keeps using the hostname.
        '';
      };

      stateDirectory = mkOption {
        type = types.str;
        default = "/var/lib/nixdeploy";
        description = ''
          Persistent, service-owned receiver state. This is rendered into the JSON config,
          unlike systemd's `STATE_DIRECTORY` environment variable, so every scheduler and
          manual invocation has the same explicit answer. System receivers default to the
          `StateDirectory=nixdeploy` path their adapters create; a user-plane adapter
          overrides it with that user's XDG state location.

          The receiver stores rejected immutable targets here, scoped by plane, so a partial
          activation or failed health gate cannot be laundered by the next timer tick. The
          directory must survive timer runs and must be writable by the scheduled
          receiver identity. It must be absolute; the Rust config validator refuses a
          relative value before touching machine state.
        '';
      };

      configFile = mkOption {
        type = types.path;
        readOnly = true;
        default = pkgs.writeText "nixdeploy-config.json" (builtins.toJSON receiverConfig);
        defaultText = literalExpression ''pkgs.writeText "nixdeploy-config.json" (builtins.toJSON <the options above>)'';
        description = ''
          The rendered receiver config, in the store. Read-only because it is a mechanical
          transcription of the options above and nothing else -- `src/receive.rs`'s own
          `ReceiverConfig` doc states that both halves are deliberately one schema, and an
          overridable rendering is how they would stop being one.

          Exposed so that an operator who sets `configPath` somewhere else can point their
          own copy mechanism at the same bytes, e.g.
          `environment.etc."nixdeploy/config.json".source = config.nixdeploy.receiver.configFile;`

          Every backend adapter also links this file into the closure it builds, at one fixed
          place per backend (`nixdeploy-receiver.json` in the closure's top directory;
          `bin/nixdeploy-receiver.json` on system-manager, whose top level only opens `bin/`;
          `src/receive.rs`'s `shipped_config_path`). That is how a receiver judges a target by
          the `healthGate` the target itself ships rather than by the one of the generation it
          is running from.
        '';
      };

      configPath = mkOption {
        type = types.str;
        default = "${cfg.receiver.configFile}";
        defaultText = literalExpression "config.nixdeploy.receiver.configFile";
        description = ''
          Where the receiver reads its config from. Defaults to the rendered file's own
          store path, so nothing has to be written outside the store to make a receiver
          work.

          That default is not a shortcut around `/etc`, it is the only location all four
          backends own identically. NixOS owns `/etc` outright; nix-darwin owns a curated
          part of a macOS install that Apple also writes to; system-manager owns whichever
          slice of a foreign distro's `/etc` it was told to manage and nothing else; Home
          Manager owns user configuration, not the host's `/etc`. Picking
          `/etc/nixdeploy/config.json` here would have been an ownership claim three of the
          four backends cannot make, and it would have added a second thing that must
          already have been placed before the unit's first tick -- a receiver whose config
          arrives one activation later than its timer is a receiver that fails its first run
          for a reason nobody will connect to this option.

          Set it to a real path (and place `configFile` there yourself) when the config must
          be editable in place -- reading it out of the store means changing it is a
          rebuild, which is correct for a managed machine and inconvenient for a machine
          being debugged by hand.
        '';
      };

      job = mkOption {
        type = types.attrs;
        readOnly = true;
        default = {
          name = receiverName;
          description = "nixdeploy receiver: converge this machine's named plane to its signed target";
          # An argument VECTOR, absolute on both elements that are paths.
          #
          # `receive` is a required subcommand, not a nicety: the same binary also carries
          # `publish`, and `src/main.rs` deliberately refuses to default to either -- a bare
          # `nixdeploy` that quietly meant `receive` would be a footgun on the publisher,
          # which is the one machine that must never activate anything.
          #
          # `-config` is spelled the way `src/receive.rs`'s own `parse_args` spells it, and
          # the path is passed explicitly rather than left to that binary's compiled-in
          # default, so `configPath` stays the single answer to "which file is this receiver
          # reading" even when it happens to hold the default.
          argv = [ "${cfg.receiver.package}/bin/nixdeploy" "receive" "-config" cfg.receiver.configPath ];
          intervalSeconds = cfg.receiver.interval;
          # The event-channel alternative to `interval`: null keeps the timer. The adapter
          # receives both the URL (for `nixdeploy.notify`) and an argument vector (for the
          # watcher unit), because a scheduling verb that had to build a command line would
          # be one that knows what the binary's subcommands are.
          notify = if cfg.receiver.notify.url == null then null else {
            inherit (cfg.receiver.notify) url;
            argv = [ "${cfg.receiver.package}/bin/nixdeploy" "watch" "-config" cfg.receiver.configPath ];
          };
        };
        defaultText = literalExpression ''
          {
            name = "nixdeploy-receiver";
            description = "nixdeploy receiver: ...";
            argv = [ "''${receiver.package}/bin/nixdeploy" "receive" "-config" receiver.configPath ];
            intervalSeconds = receiver.interval;
            notify = null;
          }
        '';
        description = ''
          The one job every backend must arrange to run, assembled once here so that all
          four arrange the SAME job: this is exactly the argument `activation.schedule` is
          called with.

          Read-only. It is a derivation from `package`, `configPath` and `interval` and
          nothing else -- an overridable version of it would be a second place a machine's
          receiver could be told to run something different from what its config file
          describes, which is the one disagreement nothing downstream could detect.

          `name` is fixed rather than an option: a machine needing two receivers needs two
          manifests and two ceilings as well, which is a second nixdeploy rather than a
          second unit name -- and a name that varied per machine is a name nobody could grep
          a fleet's journals for.
        '';
      };

      manifest = {
        url = mkOption {
          type = types.str;
          default = "";
          description = ''
            Where to fetch the manifest naming this machine's target closure. The single-source
            spelling: `sources` below is the list form and wins when it is non-empty.

            This should be reachable WITHOUT any overlay, VPN or mesh this deployment also
            deploys. Delivery that depends on the network it delivers cannot deliver the
            fix for a broken network, and a machine that has lost its overlay is exactly
            the machine that needs to converge.

            A receiver running on the manifest origin itself should use that origin's direct
            local URL and add the origin service to the receiver unit's host-specific
            ordering. Routing its first boot fetch out through a tunnel hosted by the same
            machine creates a dependency this generic adapter cannot infer or satisfy.
          '';
        };

        sources = mkOption {
          type = types.listOf types.str;
          default = [ ];
          example = [ "https://origin.example.org/stable.json" "file:///var/lib/origin/stable.json" ];
          description = ''
            Where the signed publication can be read: an http(s) URL, a `file://` URL or an
            absolute path. The receiver reads and verifies EVERY source and the newest
            verifying publication decides (highest pointer generation, then latest
            `publishedAt`); the order only breaks a tie. A source that cannot be read or does
            not verify is skipped. A stale but validly signed source (a mirror, an old copy of
            the origin directory) therefore cannot downgrade the machine or stop its
            convergence. A machine that must be able to receive its own repair lists a local
            file here beside the network source, so the repair does not depend on a service that
            the repaired change may have taken down; that file must be writable by root only
            (and read-only wherever the cluster mounts it). Every source is verified against
            `publicKey` exactly alike; a file source has no more authority than
            a URL. A schema-v3 manifest reads its detached signature from `<source>.sig`.
          '';
        };

        publicKey = mkOption {
          type = types.str;
          description = ''
            Key the manifest signature is verified against. The manifest names store paths
            this machine will then run, so an unverified manifest is arbitrary code
            execution with extra steps. Verified before any path in it is fetched.
          '';
        };
      };

      interval = mkOption {
        type = types.ints.positive;
        default = 3600;
        description = ''
          How often this machine checks the manifest on its own, in SECONDS. Without
          `receiver.notify.url` this interval is the whole delivery guarantee -- it is a floor
          that an operator's own out-of-band "check now" poke could improve on, and a poke that
          fails would cost nothing, because this interval still runs. With a notifier
          configured, the subscription is the mechanism and this value is unused: `nixdeploy
          watch` re-reads the head once after every lost subscription and backs off, so there
          is no steady-state poll to configure.

          Seconds, as a plain integer, rather than a systemd-flavoured duration string,
          because this value has to survive the trip through `activation.schedule` to a
          backend that may not have systemd at all: launchd's `StartInterval` is an integer
          number of seconds with no calendar vocabulary whatsoever. The alternative -- a
          duration parser written in Nix -- would be a second implementation of systemd's
          own grammar, and the day the two disagree about what "1h30" means, they disagree
          silently.
        '';
      };

      healthGate = mkOption {
        type = types.listOf types.str;
        default = [ ];
        description = ''
          Commands run after activation and on already-current checks. All must exit zero.
          A failure immediately after activation triggers `rollback` where the backend has
          one; a failure on an already-current check is reported without pretending that
          timer tick changed the machine.

          A closure is judged by its OWN gate: the receiver reads this list from the config
          the closure carries (see `configFile`), not from the config of the generation it is
          running from. So a configuration that removes a service removes its probe from the
          gate in the same change, and the closure that drops both is judged without the
          probe. A target that carries no such config is refused before activation (stage
          `compatibility`, not pinned); an empty list is a declared gate and passes.

          A check that cannot RUN must be distinguished from a check that FAILED. An
          unreachable interpreter, a missing binary or a command not found is a broken
          probe, not an unhealthy machine, and treating the two alike converts a typo into
          an outage -- or, worse, into a silent rollback loop that reverts healthy work
          forever. The receiver classifies these separately; adapters and gate commands
          must not swallow the distinction by exiting zero on their own errors.
        '';
      };

      transition = {
        noReturnFrom = mkOption {
          type = types.nullOr (types.enum [ "switch" "gate" ]);
          default = null;
          description = ''
            Where this closure may no longer be undone: from `switch` (the moment its switch
            starts: the new writers may run before the switch has ended, the right point for a
            change in how persistent data is read) or from `gate` (once it is active and being
            judged). Past that point a failed switch or gate does NOT activate the predecessor and
            pins nothing: the receiver reports `blocked` and every run continues forward. Requires
            `stateEpoch`, and applies only to a switch that CHANGES the epoch: this is host
            configuration, so every later closure of the host carries it, and a switch to a closure of
            the same epoch keeps the ordinary rollback.

            Declared HERE, in the closure, because the closure is what the release signs and what
            every later publication names: a flag on one promotion is gone from the next, and the
            next unrelated promotion would then roll this closure back. When a release declares
            the same, the earlier point wins. `null`: today's behaviour, a failure is rolled back.
          '';
        };

        stateEpoch = mkOption {
          type = types.nullOr types.ints.positive;
          default = null;
          example = 2;
          description = ''
            The version of the persistent state this closure reads and writes (a closure that
            declares nothing is epoch 0). When the transition crosses its point of no return the
            receiver raises a persistent FLOOR to this number, durably, before the switch can
            write anything; from then on it refuses every closure with a lower epoch (a later
            publication that names the old closure, a supersede, a completion) and does not call
            an active one current. It is what keeps the old closure from running on the new
            layout by any route the receiver controls.

            The boot menu is not under the receiver's control: `switch-to-configuration`
            installs the target's boot entry before it stops anything, so a switch that has begun
            boots the target, but a menu choice or systemd-boot boot counting can still fall back
            to an older entry. This module therefore refuses a host that declares an epoch while
            `boot.loader.systemd-boot.bootCounting` is enabled, and remove the pre-change
            generations from the boot menu once the transition has completed.
          '';
        };

        migratesFrom = mkOption {
          type = types.nullOr types.ints.positive;
          default = null;
          description = ''
            The one declared way below the floor: this closure carries the procedure that reads
            state of that epoch back (not merely the old software). The receiver admits it when
            the floor equals this number and lowers the floor to this closure's own `stateEpoch`.
          '';
        };

        needs = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = ''
            What an operator must do or wait for when the transition cannot complete, in words;
            shown in the `blocked` report.
          '';
        };
      };

      contract = {
        mounts = mkOption {
          type = types.listOf types.str;
          default = [ ];
          example = [ "/srv/pool" ];
          description = ''
            Mount points that must be mounted once an activation of this closure is over.
          '';
        };

        services = mkOption {
          type = types.attrsOf (types.enum [ "active" "inactive" ]);
          default = { };
          example = { "db.service" = "active"; "old-writer.service" = "inactive"; };
          description = ''
            Services in the state this closure declares for them: `active`, or `inactive` for one
            the closure deliberately stops.
          '';
        };

        mustReturn = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = ''
            Services the switch stops on the way (a storage writer, for one) that must be running
            again when it is over. The receiver records them in its transition journal and fails
            the gate while any is not active.
          '';
        };

        baseline = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = ''
            A small permanent baseline of indispensable units that must be active whether or not
            the change touched them.
          '';
        };

        readiness = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = ''
            Commands (an absolute path and fixed arguments, no shell) that must exit zero: the
            readiness of what the activation changed.
          '';
        };

        settleSeconds = mkOption {
          type = types.ints.unsigned;
          default = 60;
          description = ''
            How long, at most, a unit that is still `activating` when the switch returns (a slow
            start, an auto-restart waiting out its delay) is given to become active before the
            contract judges it. One bound for the whole judgement. 0 judges at once. A unit that
            does not settle in time still fails the gate.
          '';
        };

        stableSeconds = mkOption {
          type = types.ints.unsigned;
          default = 5;
          description = ''
            After a unit that must run is active, how long it must STAY active, without
            restarting, before the contract passes it. A crash-looping service is `active` for a
            moment between its restarts, so a single glance (or the first `active` of the settle
            wait) would pass it; a unit that leaves `active`, or whose restart counter rises during
            this period, fails the gate. Needs the state command to print `systemctl show` form
            (the NixOS default does). 0 judges at the first sample.
          '';
        };

        allowedRestarts = mkOption {
          type = types.ints.unsigned;
          default = 1;
          description = ''
            How many failed starts, each followed by a restart, a unit that must run may show
            after the activation before it fails the gate (counted as a delta from the counter
            read before the switch). Within it the unit gets the readiness window
            (`settleSeconds`), must then stay active for `stableSeconds` and the `readiness`
            commands must pass; the recovery is reported as a note. A recovered restart with no
            `stableSeconds` or no `readiness` command fails the gate: nothing would prove it.
          '';
        };

        noRestartUnits = mkOption {
          type = types.listOf types.str;
          default = [ ];
          example = [ "storage-writer.service" ];
          description = ''
            Critical units that allow no restart at all: their first failed start fails the
            gate, whatever `allowedRestarts` says.
          '';
        };

        informational = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = ''
            Units whose failure during a switch is expected and only reported. The receiver
            snapshots the failed units when it decides a transition; a unit that is failed
            afterwards and was not failed before is a failure of THAT switch and fails the gate,
            unless it is named in this contract (then its own state is judged), `deferred`, or
            listed here. Failures that were already there are only reported
            (`contract-<plane>.json`, the `nixdeploy_contract_notes` metric).
          '';
        };

        deferred = mkOption {
          type = types.listOf types.str;
          default = [ ];
          example = [ "delivery-time.service" ];
          description = ''
            Units that depend on something the activation restarts (a reporting or accounting
            unit that needs the cluster the switch is restarting). They are not judged: once the
            rest of the contract holds the receiver starts them with `startCommand`, and each
            reports its own result without ever failing the gate.
          '';
        };

        stateCommand = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = ''
            Prints the state of the unit given as its last argument (a bare word such as `active`, or
            `systemctl show` form `ActiveState=`, `SubState=`, `NRestarts=`, which also lets the
            receiver see crash loops); its exit status is not judged. Required with `services`, `mustReturn` or `baseline`;
            the NixOS adapter defaults it to `systemctl show --property ActiveState,SubState,NRestarts`.
          '';
        };

        startCommand = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = ''
            Starts the unit given as its last argument. Required with `deferred`; the NixOS
            adapter defaults it to `systemctl start`.
          '';
        };

        failedCommand = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = ''
            Prints the machine's failed units, one per line, unit name first. When set, the
            failed units outside the contract are reported in `contract-<plane>.json` (and
            never judged); the NixOS adapter defaults it to `systemctl list-units --state=failed,auto-restart,auto-restart-queued`
            (a service that crash-loops sits in `activating (auto-restart)` (`auto-restart-queued` since systemd 254), which `--failed` does not list).
          '';
        };
      };

      switchUnit = {
        enable = mkOption {
          type = types.bool;
          default = false;
          description = ''
            Run every state-changing switch under a unit of its own, `${receiverName}-switch`,
            instead of as a child of the receiver. The receiver journals its intent
            (`transition-<plane>.json` in `stateDirectory`), starts the unit and waits; the unit
            runs `nixdeploy switch -config <configPath>`, which performs the activation and
            records the result. Stopping the receiver unit (or the watcher) no longer kills a
            switch between stopping and starting services, and an unfinished transition (or a
            `/run/nixos/*-list` a cut-short switch left behind) is completed by the next run
            before any other target is accepted. Declared on demand: the unit is never started
            at boot, and is neither restarted nor stopped when a switch changes it. NixOS only.
          '';
        };

        name = mkOption {
          type = types.str;
          readOnly = true;
          default = "${receiverName}-switch";
          description = "Name of the switch unit (without `.service`).";
        };
      };

      gateDeadlineSeconds = mkOption {
        type = types.ints.positive;
        default = 600;
        description = ''
          One deadline, in seconds, for the whole health gate of a target: its `healthGate`
          commands and its contract (probes, settle and stable waits). A probe still running when
          it passes is killed and the gate FAILS with "timed out ... while <step>"; the transition
          journal keeps the same words. Without a bound a hung probe holds the receiver run, and
          its lock, forever (the receiver unit has no start timeout on purpose: a timeout that
          kills a switch half way is worse than a slow one).
        '';
      };

      retryFailedActivation = mkOption {
        type = types.bool;
        default = true;
        description = ''
          Whether a failed activation is retried once before its target is pinned. After a
          failed activation the receiver pins the target and rolls back exactly, as without the
          retry; only then it waits 30 s and activates the SAME target once more. The pin stays
          through the retry and is lifted only when the retry activates the target, so a crash in
          between leaves it pinned. A transient failure (a user manager that stopped during the
          switch, a lost connection) thus no longer condemns a good target for good; a target
          that fails twice is pinned as before. `false` keeps the single attempt.
        '';
      };

      activation = mkOption {
        type = activationAdapter;
        description = ''
          Everything about this machine that depends on which Nix module system built it:
          the four command verbs the receiver runs (`activate`, `currentPath`, `rollback`,
          `preflight`) and the two configuration verbs this module calls at eval time
          (`schedule`, `nixSettings`). Contributed by whichever adapter implements this
          machine's backend, not hand-written per host: the point of an adapter registry is
          that the same verbs are implemented once per platform rather than once per machine.
        '';
      };
    };

  };

  # Assertions, and deliberately nothing else. Everything this module PRODUCES -- the
  # scheduled unit and the machine's Nix settings -- is spliced in by the backend adapter,
  # which calls `activation.schedule` and `activation.nixSettings` with the values assembled
  # above (`receiver.job`, `receiver.httpConnections`, `receiver.downloadBufferSize`). That is
  # not this file declining to do its job: a fragment whose OPTION NAMES come from reading
  # `config` cannot be spliced in by any module, and only a backend adapter can name those
  # trees statically. `modules/adapters/apply.nix` carries the full statement of that
  # constraint; a host therefore composes this file AND its backend's adapter, and that pair
  # is what `nixdeploy.receiver.enable = true` turns into a running receiver.
  config = mkIf cfg.receiver.enable {
    assertions = [
      {
        assertion = cfg.receiver.enable -> (if cfg.backend == "home-manager" then
            cfg.receiver.plane.identity != null && cfg.receiver.plane.identity != ""
          else
            cfg.receiver.plane.identity == null);
        message = ''
          nixdeploy: receiver.plane.identity is required only for home-manager and forbidden
          for every system plane.
        '';
      }
      {
        assertion = cfg.receiver.enable -> cfg.receiver.buildLocality == "local"
          || cfg.receiver.manifest.url != "" || cfg.receiver.manifest.sources != [ ];
        message = "nixdeploy: a receiver that does not build locally must be told where its manifest is (manifest.url or manifest.sources).";
      }
      {
        assertion = !cfg.receiver.enable
          || (contract.services == { } && contract.mustReturn == [ ] && contract.baseline == [ ])
          || contract.stateCommand != null;
        message = "nixdeploy: receiver.contract names units but declares no stateCommand to ask their state.";
      }
      {
        assertion = !cfg.receiver.enable || contract.deferred == [ ] || contract.startCommand != null;
        message = "nixdeploy: receiver.contract.deferred names units but declares no startCommand to start them.";
      }
      {
        assertion = !cfg.receiver.enable
          || (cfg.receiver.transition.noReturnFrom == null) == (cfg.receiver.transition.stateEpoch == null);
        message = ''
          nixdeploy: receiver.transition.noReturnFrom and receiver.transition.stateEpoch go together.
          The epoch is what the receiver's floor is raised to when the point of no return is crossed
          (an epoch without a point protects nothing), and the point only applies to a switch that
          changes the epoch (a point without an epoch cannot tell which switch crosses it).
        '';
      }
      {
        assertion = !cfg.receiver.enable
          || cfg.receiver.transition.migratesFrom == null
          || cfg.receiver.transition.stateEpoch != null;
        message = "nixdeploy: receiver.transition.migratesFrom needs receiver.transition.stateEpoch (the epoch it lowers the floor to).";
      }
      {
        assertion = !cfg.receiver.enable || cfg.receiver.transition.stateEpoch == null
          || !(lib.attrByPath [ "boot" "loader" "systemd-boot" "bootCounting" "enable" ] false config);
        message = ''
          nixdeploy: receiver.transition.stateEpoch is declared while systemd-boot boot counting is
          enabled: after a few failed boots the boot loader falls back to an OLDER generation, which
          would run against state it cannot read. Turn boot.loader.systemd-boot.bootCounting off on
          this host (or do not declare an epoch).
        '';
      }
      {
        assertion = cfg.receiver.switchUnit.enable -> cfg.backend == "nixos";
        message = "nixdeploy: receiver.switchUnit.enable is available on the nixos backend only.";
      }
      {
        assertion = cfg.backend == "nix-darwin" -> cfg.receiver.buildLocality == "local";
        message = ''
          nixdeploy: backend "nix-darwin" requires buildLocality = "local" -- a darwin
          system closure cannot be produced on a Linux builder, so a Mac cannot receive one.
        '';
      }
      {
        assertion = (cfg.receiver.enable && cfg.receiver.maxInplaceDeltaBytes != null)
          -> cfg.provider != null;
        message = ''
          nixdeploy: a ceiling is set but this machine declares no provider, so a refusal
          has no declared off-target recovery domain. Either declare the provider fact or
          drop the ceiling deliberately; `receiver.reimage` remains the separate live
          on-target route.
        '';
      }
      {
        assertion = cfg.receiver.reimage == null || cfg.backend == "nixos";
        message = "nixdeploy: receiver.reimage is valid only for the nixos plane.";
      }
      {
        assertion = cfg.receiver.bootRoleReconcile == null
          || builtins.elem cfg.backend [ "nixos" "system-manager" ];
        message = "nixdeploy: receiver.bootRoleReconcile is valid only for system planes.";
      }
    ];
  };
}
