{
  description = "The mechanism for getting a PREBUILT Nix closure onto a machine that did not build it, and knowing afterwards whether it arrived: a publisher that signs a manifest naming cache-available closures, a receiver that sizes that change against its OWN store from narinfo metadata and refuses what would not survive activation, per-backend activation adapters and per-provider reimage adapters, and typed outcomes in which 'did nothing' and 'succeeded' are different values. Not a builder (it never evaluates Nix), not a cache uploader, not a cloud provisioner, not a CI system, not a monitoring stack, not any one operator's deployment policy -- see README.md.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # Test framework only: the public adapter must load through Home Manager's real constructor,
    # whose pkgs argument lifecycle a bare lib.evalModules stub cannot reproduce.
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Deliberately NO sibling inputs. nixdeploy reads host FACTS (backend, provider,
    # capability class) defensively by NAME from whatever namespace an operator uses to
    # declare them -- the "read a sibling by name, never as a flake input" convention this
    # family uses between PEER repos. Taking the fact-provider as an input would make this
    # module unloadable for anyone who spells their facts differently, and would invert the
    # dependency: facts are lower than delivery, not beside it.
  };

  outputs = { self, nixpkgs, home-manager }:
    let
      lib = nixpkgs.lib;
      # aarch64-linux left with the in-repo build: the receiver is a released binary of corbet-infra/cdpl
      # (package.nix), which ships x86_64 Linux only, and no aarch64 Linux machine runs a receiver. It
      # returns here when that release carries an aarch64-linux binary. On aarch64-darwin the checks
      # evaluate without the binary.
      supportedSystems = [ "x86_64-linux" "aarch64-darwin" ];
      forAllSystems = lib.genAttrs supportedSystems;
      pkgsFor = system: import nixpkgs { inherit system; };
    in
    {
      # FOUR backends, one module. Which one composed it is stated by the caller (see the
      # module's own `backend` option) rather than detected -- a module cannot probe for a
      # backend-specific primitive without becoming unloadable under the other three.
      #
      # Every namespace below exports TWO things, and the naming says which registry each
      # one belongs to: `nixdeploy` is the option surface (the same file in all four), and
      # `backendAdapter` is that namespace's entry in the BACKEND ADAPTER registry -- the
      # registry keyed by `nixdeploy.backend`, answering `activate`, `currentPath`,
      # `rollback`, `schedule` and `nixSettings`. A machine composes exactly one of each.
      # (The second registry, PROVISIONING, is keyed by `nixdeploy.provider` and is not a
      # module at all: it is an operator-populated attrset, so it is exported below as
      # `lib.provisioning`, a factory, rather than as a fixed set of adapters this repo
      # could not know the names of.)
      nixosModules = {
        nixdeploy = ./modules/default.nix;
        default = ./modules/default.nix;
        backendAdapter = ./modules/adapters/nixos.nix;
        # Opt-in, not folded into `default`: a metrics module is a monitoring
        # choice, and importing it suite-wide would make every receiver host
        # also choose a textfile collector layout it never asked for.
        metrics = ./modules/metrics-nixos.nix;
        # Opt-in UDP publication nudge modules (not folded into `default`).
        nudgeSender = ./modules/nudge-sender.nix;
        nudgeListener = ./modules/nudge-listener-nixos.nix;
        # Opt-in, not folded into `default`: pokes the local receiver and
        # optional LXC-container receivers when the signed channel changes.
        poke = ./modules/poke.nix;
        # Opt-in, not folded into `default`: the dead-man rollback tool
        # and the post-activation reachability gate wrap operator-supplied
        # scripts; importing them suite-wide would impose both on hosts
        # that never asked for them.
        deadman = ./modules/deadman.nix;
        reachabilityGate = ./modules/reachability-gate.nix;
      };
      systemManagerModules = {
        nixdeploy = ./modules/default.nix;
        default = ./modules/default.nix;
        backendAdapter = ./modules/adapters/system-manager.nix;
        metrics = ./modules/metrics-system-manager.nix;
        nudgeListener = ./modules/nudge-listener-system-manager.nix;
      };
      homeManagerModules = {
        nixdeploy = ./modules/default.nix;
        default = ./modules/default.nix;
        backendAdapter = ./modules/adapters/home-manager.nix;
      };
      darwinModules = {
        nixdeploy = ./modules/default.nix;
        default = ./modules/default.nix;
        backendAdapter = ./modules/adapters/nix-darwin.nix;
      };

      # The same four adapter files again, keyed by the exact string a machine sets
      # `nixdeploy.backend` to. Not a duplicate export for its own sake: a publisher (or
      # anything else) building configurations for a MIXED fleet has that string in hand as
      # data, and indexing an attrset by it is the difference between `backendAdapters.
      # ${host.backend}` and a four-way conditional written once per consumer. The
      # per-namespace exports above are for a human writing one machine's flake; this one is
      # for code writing many.
      backendAdapters = {
        nixos = ./modules/adapters/nixos.nix;
        system-manager = ./modules/adapters/system-manager.nix;
        home-manager = ./modules/adapters/home-manager.nix;
        nix-darwin = ./modules/adapters/nix-darwin.nix;
      };

      # The delta arithmetic, exposed standalone for anyone who wants to size a closure
      # change without adopting the module system.
      lib.narinfoDelta = import ./lib/delta.nix { inherit lib; };

      # The manifest schema is the ONE contract between publisher and receiver. Exposed so a
      # third party can produce a manifest without using this repo's publisher at all.
      lib.manifestSchema = import ./lib/manifest.nix { inherit lib; };

      # The PROVISIONING registry's factory: `mkAdapter` turns one shell command into a value
      # shaped like `provisioningAdapter`, ready to assign into
      # `nixdeploy.publisher.provisioning.<providerName>` -- an attrset nothing in this repo
      # reads yet (see docs/reimage.md's "Off-target recovery is still absent"). A function of `pkgs` rather
      # than a `forAllSystems` package set, because it builds scripts and therefore needs the
      # pkgs of whichever machine will actually run `reimage`, which this repo has no way to
      # guess.
      lib.provisioning = pkgs: import ./modules/adapters/provisioning-generic.nix {
        inherit pkgs;
        inherit (pkgs) lib;
      };

      # The plane health gate ("the service manager's healthy target is active", waiting out
      # the boot window while the manager is still starting) and the current-system dispatch
      # that resolves a plane's gate from the now-current generation. Both are factories of
      # pkgs, like lib.provisioning, because they build scripts for whichever machine runs them.
      lib.healthGate = {
        plane = import ./lib/plane-health-gate.nix;
        currentSystemDispatch = import ./lib/health-dispatch.nix;
      };

      # Advisory UDP publication nudge sender builder (bash /dev/udp builtins only).
      lib.nudge = {
        mkSender = import ./lib/nudge-send.nix;
      };

      # Only the systems the cdpl release ships a binary for (package.nix fetches it; nothing is compiled here).
      packages = lib.genAttrs [ "x86_64-linux" ] (system:
        let pkgs = pkgsFor system; in
        rec {
          nixdeploy = pkgs.callPackage ./package.nix { };
          default = nixdeploy;
        });

      checks = forAllSystems (system:
        import ./checks {
          pkgs = pkgsFor system;
          inherit lib nixpkgs home-manager system;
          nixdeployModule = self.nixosModules.nixdeploy;
          metricsNixosModule = self.nixosModules.metrics;
          metricsSystemManagerModule = self.systemManagerModules.metrics;
          healthGate = self.lib.healthGate;
          nudgeLib = self.lib.nudge;
          nudgeSenderModule = self.nixosModules.nudgeSender;
          nudgeListenerNixosModule = self.nixosModules.nudgeListener;
          nudgeListenerSystemManagerModule = self.systemManagerModules.nudgeListener;
          pokeModule = self.nixosModules.poke;
          deadmanModule = self.nixosModules.deadman;
          reachabilityGateModule = self.nixosModules.reachabilityGate;
          inherit (self) backendAdapters;
        });

      formatter = forAllSystems (system: (pkgsFor system).nixpkgs-fmt);
    };
}
