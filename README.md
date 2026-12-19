# nixdeploy

`nixdeploy` delivers a **prebuilt** Nix closure to a machine that did not build
it, and records whether the delivery arrived. It is one Rust binary with two
halves:

- a **publisher** that signs a manifest naming the exact, cache-available store
  paths each host plane should run; it never evaluates, builds, uploads or
  serves anything;
- a **receiver** that runs on each managed machine, verifies the signature,
  sizes the change against that machine's own store from `.narinfo` metadata,
  and then activates, refuses, holds, rolls back or requests a reimage, printing
  one typed JSON outcome.

The repository also ships Nix modules for four activation backends (NixOS,
system-manager, Home Manager and nix-darwin) and a content-addressed release
service (`promote`, `recover`, `rollout`) for staged delivery.

## Role in the nix* family

`nixdeploy` owns the delivery and deployment path from a built artifact to an
observed deployment outcome: publication, transport, receiver convergence,
activation, rollback, health acceptance, staged rollout, and reimage requests.
It does not produce the artifact: boot artifacts and boot verification belong to
`nixboot`, and device-class facts belong to the class repositories.

Flake inputs are `nixpkgs` and `home-manager`. Home Manager is used by the
checks, not by the module surface. There are deliberately **no sibling `nix*`
flake inputs**: host facts are read by name from the operator's own namespace
(`config.nixhost.stance.class` and `config.nixhost.stance.provider`, each with
`or null`) rather than taken as a dependency. No sibling `nix*` repository lists
this repository as a flake input.

It is not a builder, a cache uploader, a cloud provisioner, a CI system, a
monitoring stack, or any operator's deployment policy. Sizes, cadences, health
gates and provider commands are inputs.

## Flake outputs

| Output | Contents |
|---|---|
| `nixosModules.nixdeploy`, `nixosModules.default` | The backend-neutral option surface (`modules/default.nix`). |
| `nixosModules.backendAdapter` | The `nixos` activation adapter. |
| `systemManagerModules.nixdeploy`, `.default`, `.backendAdapter` | The same option surface and the `system-manager` adapter. |
| `homeManagerModules.nixdeploy`, `.default`, `.backendAdapter` | The same option surface and the `home-manager` adapter. |
| `darwinModules.nixdeploy`, `.default`, `.backendAdapter` | The same option surface and the `nix-darwin` adapter. |
| `backendAdapters.<name>` | The adapter files keyed by the exact `nixdeploy.backend` string: `nixos`, `system-manager`, `home-manager`, `nix-darwin`. |
| `lib.narinfoDelta` | `lib/delta.nix`: narinfo parsing, size summation and the ceiling decision. |
| `lib.manifestSchema` | `lib/manifest.nix`: schema-v3 manifest validation and rendering. |
| `lib.provisioning` | A function of `pkgs` returning `mkAdapter`, the factory for `nixdeploy.publisher.provisioning` entries. |
| `packages.<system>.nixdeploy`, `.default` | The `nixdeploy` binary built by `package.nix`. |
| `devShells.<system>.default` | A development shell with the package's build inputs. |
| `checks.<system>.*` | The eval and runtime checks described below. |
| `formatter.<system>` | `nixpkgs-fmt`. |

`<system>` is one of `x86_64-linux`, `aarch64-linux` or `aarch64-darwin`.

## Minimal usage

A machine composes the option surface and exactly one backend adapter. The pair
is what turns `nixdeploy.receiver.enable = true` into a scheduled receiver.

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nixdeploy.url = "github:example/nixdeploy";
  };

  outputs = { nixpkgs, nixdeploy, ... }: {
    nixosConfigurations.host-a = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        nixdeploy.nixosModules.nixdeploy        # option surface
        nixdeploy.nixosModules.backendAdapter   # nixos entry of the backend registry

        {
          nixdeploy = {
            backend = "nixos";
            provider = "example-provider";      # required when a ceiling is set

            receiver = {
              enable = true;
              manifest.url = "https://cache.example.org/manifest.json";
              manifest.publicKey = "cache.example.org-1:<base64>";
              maxInplaceDeltaBytes = 500 * 1024 * 1024;
              interval = 3600;
            };
          };
        }
      ];
    };
  };
}
```

Code building many machines can index the adapter by the same string it sets
`nixdeploy.backend` to:

```nix
modules = [
  nixdeploy.nixosModules.nixdeploy
  nixdeploy.backendAdapters.${host.backend}
];
```

A standalone Home Manager configuration composes
`nixdeploy.homeManagerModules.nixdeploy` with
`nixdeploy.homeManagerModules.backendAdapter`, sets
`nixdeploy.backend = "home-manager"`, and must set
`nixdeploy.receiver.plane.identity` to the same value as `home.username`.

## Options

### `nixdeploy`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.backend` | `enum [ "nixos" "system-manager" "home-manager" "nix-darwin" ]` | required | Which module system composed this configuration. |
| `nixdeploy.class` | `nullOr str` | `config.nixhost.stance.class or null` | Capability tier of the machine, in the operator's vocabulary. |
| `nixdeploy.localBuildClasses` | `listOf str` | `[ ]` | `class` values that mean "builds its own closure". |
| `nixdeploy.provider` | `nullOr str` | `config.nixhost.stance.provider or null` | Where the machine runs; key of the provisioning registry. |

### `nixdeploy.receiver`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.receiver.enable` | `bool` | `false` | Enable the receiver on this machine. |
| `nixdeploy.receiver.package` | `package` | `pkgs.callPackage ../package.nix { }` | The receiver binary placed in the scheduled unit. |
| `nixdeploy.receiver.buildLocality` | `enum [ "remote" "local" ]` | derived (see below) | Whether this machine fetches its closure or builds it. |
| `nixdeploy.receiver.maxInplaceDeltaBytes` | `nullOr ints.positive` | `null` | Largest in-place change, in bytes to fetch; above it the receiver refuses. `null` means no ceiling. |
| `nixdeploy.receiver.holdUnits` | `listOf str` | `[ ]` | Whole-unit globs (`*` only wildcard) whose start, stop, restart or reload holds the target. |
| `nixdeploy.receiver.holdOnStop` | `listOf str` | `[ ]` | Like `holdUnits`, but only a stop or restart holds. |
| `nixdeploy.receiver.holdWhile` | `nullOr str` | `null` | One command that must exit zero before activation; non-zero means `Held` and no pin. |
| `nixdeploy.receiver.httpConnections` | `nullOr ints.positive` | `null` | Substituter connection concurrency, written through the adapter's `nixSettings` verb. |
| `nixdeploy.receiver.downloadBufferSize` | `nullOr ints.positive` | `null` | Substituter download buffer size, written through the adapter's `nixSettings` verb. |
| `nixdeploy.receiver.nixBinary` | `str` | `${if (config.nix.package or null) != null then config.nix.package else pkgs.nix}/bin/nix` | Absolute `nix` the receiver uses for local queries and `nix show-config`. |
| `nixdeploy.receiver.reimage` | `nullOr submodule` | `null` | Guarded provider reimage request; only valid on the `nixos` backend. |
| `nixdeploy.receiver.bootRoleReconcile` | `nullOr submodule` | `null` | Idempotent local boot-role actuator; only valid on system planes (`nixos`, `system-manager`). |
| `nixdeploy.receiver.hostKey` | `nullOr str` | `null` | Manifest key for this machine instead of the OS hostname. |
| `nixdeploy.receiver.stateDirectory` | `str` | `"/var/lib/nixdeploy"` | Persistent, service-owned receiver state (rejected targets, reimage debt, converged record, landing file). `converged-<plane>.json` is rewritten by every run (its `recordedAt` is the liveness signal); `landed-<plane>.json` holds the plane, target and source revision and is rewritten only when they change, so a path unit on it fires once per landing. Also written there: `transition-<plane>.json` (the transition journal), `contract-<plane>.json` (the last contract verdict), `floor-<plane>.json` (the state-epoch floor: the lowest closure epoch the plane may run), `pointer-<plane>.json` (the newest accepted pointer, origin epoch and generation: replay protection) and `result-<plane>.json` (what became of each pointer generation: `applied`, `superseded`, `blocked`, `failed`, plus `appliedGeneration`; the receipt of arrival a publisher on the same machine reads). |
| `nixdeploy.receiver.configFile` | `path`, read-only | rendered JSON in the store | The receiver config transcribed from these options. |
| `nixdeploy.receiver.configPath` | `str` | `config.nixdeploy.receiver.configFile` | Path passed to `nixdeploy receive -config`. |
| `nixdeploy.receiver.job` | `attrs`, read-only | derived | The scheduled job: `name`, `description`, `argv`, `intervalSeconds`, `notify`. |
| `nixdeploy.receiver.interval` | `ints.positive` | `3600` | Seconds between checks when no event channel is configured. |
| `nixdeploy.receiver.healthGate` | `listOf str` | `[ ]` | Commands that must exit zero after activation; the list is read from the target closure's own shipped config. |
| `nixdeploy.receiver.contract.mounts` | `listOf str` | `[ ]` | Mount points that must be mounted once the activation is over. |
| `nixdeploy.receiver.contract.services` | `attrsOf (enum [ "active" "inactive" ])` | `{ }` | Services in the state the closure declares (`inactive` = deliberately stopped). |
| `nixdeploy.receiver.contract.mustReturn` | `listOf str` | `[ ]` | Services the switch stops on the way that must be running again at the end. |
| `nixdeploy.receiver.contract.baseline` | `listOf str` | `[ ]` | Indispensable units that must be active whatever the change touched. |
| `nixdeploy.receiver.contract.readiness` | `listOf str` | `[ ]` | Commands that must exit zero: readiness of what changed. |
| `nixdeploy.receiver.contract.stableSeconds` | `ints.unsigned` | `5` | After a must-run unit is active it must stay active, without restarting, this long; leaving `active` or a rising restart counter in that period fails the gate (crash loops flicker `active`). |
| `nixdeploy.receiver.contract.allowedRestarts` | `ints.unsigned` | `1` | Failed starts (each followed by a restart) a unit that must run may show before the gate fails; judged as a delta from the counter read before the switch. The unit gets the readiness window, must stay up for `stableSeconds` and pass `readiness`; the recovery is reported as a note. Fatal when `stableSeconds` or `readiness` is missing. |
| `nixdeploy.receiver.contract.noRestartUnits` | `listOf str` | `[ ]` | Critical units that allow no restart: their first failed start fails the gate. |
| `nixdeploy.receiver.contract.settleSeconds` | `ints.unsigned` | `60` | Bounded wait for units still `activating` when the switch returns, before they are judged. |
| `nixdeploy.receiver.contract.informational` | `listOf str` | `[ ]` | Units whose failure during a switch is expected and only reported. Any OTHER unit the switch itself fails (failed after, not before) fails the gate. |
| `nixdeploy.receiver.contract.deferred` | `listOf str` | `[ ]` | Units that depend on something the activation restarts: started once the rest holds, each reporting its own result, never judged. |
| `nixdeploy.receiver.contract.stateCommand` / `startCommand` / `failedCommand` | `nullOr str` | `null` (systemd on NixOS) | Print a unit's state / start a unit / list failed units. |
| `nixdeploy.receiver.transition.noReturnFrom` | `nullOr (enum [ "switch" "gate" ])` | `null` | Where THIS closure may no longer be undone. Declared in the closure (not on a promotion) so every later publication that names it carries it; past it a failure is `blocked`, never rolled back. Must be set together with `stateEpoch`; applies only to a switch that changes the epoch. |
| `nixdeploy.receiver.transition.stateEpoch` | `nullOr ints.positive` | `null` | State version this closure reads and writes. Crossing the point of no return raises the plane's floor to it; the receiver then refuses any closure with a lower epoch. Refused with systemd-boot boot counting enabled. |
| `nixdeploy.receiver.transition.migratesFrom` | `nullOr ints.positive` | `null` | The one way below the floor: this closure migrates state of that epoch back; the floor drops to its own `stateEpoch`. |
| `nixdeploy.receiver.transition.needs` | `nullOr str` | `null` | What an operator must do or wait for when it cannot complete. |
| `nixdeploy.receiver.switchUnit.enable` | `bool` | `false` | Run every state-changing switch under its own on-demand unit (`nixdeploy-receiver-switch`) instead of as a child of the receiver, journaling the transition first. Stopping the receiver then never kills a half-done switch, and an unfinished transition (or a `/run/nixos/*-list` a cut-short switch left behind) is completed by the next run before any other target. `nixos` backend only. |
| `nixdeploy.receiver.switchUnit.name` | `str`, read-only | `"nixdeploy-receiver-switch"` | Name of that unit. |
| `nixdeploy.receiver.gateDeadlineSeconds` | `ints.positive` | `600` | One deadline for the whole health gate (commands and contract). A probe still running is killed and the gate fails with "timed out" naming the step. |
| `nixdeploy.receiver.retryFailedActivation` | `bool` | `true` | Retry one failed activation before keeping the target pinned. |

`buildLocality` defaults to `"local"` when `backend = "nix-darwin"`, otherwise to
`"local"` when `class` is non-null and appears in `localBuildClasses`, and to
`"remote"` in every other case.

`nixdeploy.receiver.reimage` is a submodule:

| Option | Type | Default | Purpose |
|---|---|---|---|
| `...reimage.command` | `str` | required | Command receiving role, artifact store path and image reference as three arguments. |
| `...reimage.role` | `enum [ "primary" "nixrescue" ]` | required | Exact signed boot role to materialise. |

`nixdeploy.receiver.bootRoleReconcile` is a submodule:

| Option | Type | Default | Purpose |
|---|---|---|---|
| `...bootRoleReconcile.command` | `str` | required | Idempotent command receiving the exact signed artifact store path. |
| `...bootRoleReconcile.role` | `enum [ "primary" "nixrescue" ]` | required | Exact signed boot role this machine reconciles. |

### `nixdeploy.receiver.plane`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.receiver.plane.name` | `enum` of the four backends, read-only | `config.nixdeploy.backend` | Canonical plane name; schema v3 requires it to equal the backend. |
| `nixdeploy.receiver.plane.identity` | `nullOr str` | `null` | Plane identity; required for `home-manager` and forbidden for system planes. |

### `nixdeploy.receiver.manifest`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.receiver.manifest.url` | `str` | `""` | Where the receiver fetches the signed manifest or release envelope (the single-source spelling; `sources` wins when set). |
| `nixdeploy.receiver.manifest.sources` | `listOf str` | `[ ]` | Manifest sources: http(s) URL, `file://` URL or absolute path. Every source is read and verified and the newest verifying publication decides (pointer generation, then `publishedAt`); the order only breaks a tie. List a local file beside the network source so a repair does not depend on a service the repaired change may have taken down. |
| `nixdeploy.receiver.manifest.publicKey` | `str` | required | Key used to verify the signature before any named path is fetched. |

### `nixdeploy.receiver.activation`

These options are contributed by the backend adapter. An operator may override
the defaults; the adapter applies the effective values.

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.receiver.activation` | `submodule` | contributed by the adapter | The complete set of backend-dependent activation verbs. |
| `...activation.activate` | `str` | required | Command that makes the machine become the given closure. |
| `...activation.currentPath` | `str` | required | Command printing the store path the machine is running now. |
| `...activation.rollback` | `nullOr str` | `null` | Command returning the machine to the exact previous closure; `null` means rollback is unavailable. |
| `...activation.selectedExitCodes` | `listOf int` | `[ ]` | Exit codes of `activate` that mean "target selected, some jobs failed"; with a contract the machine is then judged by it instead of rolled back. The `nixos` adapter sets `[ 4 ]` when a contract is declared. |
| `...activation.supervisor` | `nullOr str` | `null` | Command that runs the switch under a unit of its own and returns when it ended; set by the `nixos` adapter when `switchUnit.enable`. |
| `...activation.pending` | `nullOr str` | `null` | Probe: exit 0 = an interrupted switch left work behind, 75 = a switch is running right now (the receiver holds), anything else = nothing pending. The `nixos` adapter sets it when `switchUnit.enable`: non-empty `/run/nixos/*-list` and ng's own lock (`modules/adapters/pending-switch.nix`). |
| `...activation.preflight` | `nullOr str` | `null` | Side-effect-free dry-activation command; `null` means the backend cannot predict unit changes. |
| `...activation.schedule` | `function → attrs` | supplied by adapter | Turns the receiver job into the backend's periodic unit. |
| `...activation.nixSettings` | `function → attrs` | supplied by adapter | Applies the two memory knobs to the machine's Nix configuration. |

### `nixdeploy.receiver.metrics`, `report`, `notify`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.receiver.metrics.textfile` | `nullOr path` | `null` | Prometheus textfile-collector path written after every run. |
| `nixdeploy.receiver.metrics.pushUrl` | `nullOr str` | `null` | URL the same exposition text is POSTed to. |
| `nixdeploy.receiver.report.url` | `nullOr str` | `null` | Base URL for one JSON run report at `<url>/<host>/<plane>.json`. |
| `nixdeploy.receiver.report.tokenFile` | `nullOr str` | `null` | File holding the bearer token for reports. |
| `nixdeploy.receiver.notify.url` | `nullOr str` | `null` | SSE endpoint; when set, `nixdeploy watch` replaces the timer. |

### `nixdeploy.publisher`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.publisher.enable` | `bool` | `false` | Enable the scheduled manifest publisher on this machine. |
| `nixdeploy.publisher.package` | `package` | `pkgs.callPackage ../package.nix { }` | Package providing `nixdeploy publish`. |
| `nixdeploy.publisher.targetsFile` | `str` | required | Immutable store file holding the candidate host/plane target tree. |
| `nixdeploy.publisher.revision` | `str` | required | Non-empty source/build revision recorded in the manifest. |
| `nixdeploy.publisher.signingKeyFile` | `str` | required | Runtime path below `/run` to the ed25519 signing key. |
| `nixdeploy.publisher.manifestOutput` | `str` | `"/var/lib/nixdeploy-publisher/manifest.json"` | Manifest output path; its detached signature is written beside it as `<path>.sig`. |
| `nixdeploy.publisher.baseManifest` | `nullOr str` | `null` | Complete existing manifest to merge a partial publication into. |
| `nixdeploy.publisher.interval` | `ints.positive` | `3600` | Publication cadence in seconds. |
| `nixdeploy.publisher.job` | `attrs`, read-only | derived | Structured publisher job passed to the adapter's scheduling verb. |
| `nixdeploy.publisher.schedule` | `function → attrs`, internal | supplied by adapter | Turns `publisher.job` into a scheduled platform unit. |
| `nixdeploy.publisher.provisioning` | `attrsOf submodule` | `{ }` | Named provider adapters; no component calls this registry yet. |

### `nixdeploy.publisher.select`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.publisher.select.hosts` | `listOf str` | `[ ]` | Host filter, passed as repeatable `--host`. |
| `nixdeploy.publisher.select.planes` | `listOf (enum [ "nixos" "system-manager" "home-manager" "nix-darwin" ])` | `[ ]` | Plane filter, passed as repeatable `--plane`; intersects with the host filter. |

### `nixdeploy.publisher.provisioning.<name>`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `...provisioning.<name>.reimage` | `str` | required | Command receiving role, artifact store path and image reference. |
| `...provisioning.<name>.imageRef` | `nullOr str` | `null` | Command printing the provider's current image reference; reserved and currently uncalled. |

### `nixdeploy.nixos`

| Option | Type | Default | Purpose |
|---|---|---|---|
| `nixdeploy.nixos.tolerateFailedUnits` | `listOf str` | `[ ]` | Extended regexes for unit names whose failure must not fail a status-4 NixOS switch. |

### Validation

The modules refuse, at evaluation time, among others: an enabled receiver with
no manifest URL when `buildLocality = "remote"`; a `home-manager` receiver
without a plane identity, or a system plane with one; a `nix-darwin` receiver
that is not `buildLocality = "local"`; a ceiling without a declared provider;
`receiver.reimage` outside the `nixos` backend; `bootRoleReconcile` on a user
plane; a publisher with an empty revision, a mutable `targetsFile`, a signing key
outside `/run`, or output outside `/var/lib/nixdeploy-publisher`; and a partial
publisher selection without `baseManifest` (or a full replacement with one).

## Commands

| Command | Purpose |
|---|---|
| `nixdeploy receive [-config PATH]` | Run the receiver pipeline once and print one JSON outcome. |
| `nixdeploy publish --targets FILE --revision REV --signing-key-file FILE --out FILE` | Render, sign and atomically write a schema-v3 manifest and its detached `.sig`. |
| `nixdeploy promote --targets FILE --origin DIR --expected-base ID\|none --signing-key-file FILE --request-id ID --result FILE` | Compose and promote a signed schema-v4 deployment set; `--rings FILE --reports DIR` selects staged delivery. |
| `nixdeploy rollout advance\|resume\|abort\|status\|ingest ...` | Drive, resume, end, inspect or feed a staged rollout. |
| `nixdeploy recover --origin DIR --signing-key-file FILE` | Restore stable-channel bytes from the signed immutable journal. |
| `nixdeploy notify --dir DIR [--file stable.json] [--listen ADDR] ...` | Serve the signed channel as Server-Sent Events; read-only and holds no key. |
| `nixdeploy watch -config PATH` | Hold an event subscription and run the receive pipeline on each event. |
| `nixdeploy verify-release --release FILE --public-key KEY` | Verify a signed schema-v4 release and print the store roots it names. |

The receiver accepts both the schema-v3 manifest (JSON body plus detached
signature) and the schema-v4 signed envelope. `receive` exit codes are
`0` converged, `1` already current, `2` reimaged, `3` refused, `4` failed and
`5` held; only `4` is a failure. `64` is `EX_USAGE`.

## Behaviour notes

- **Pull is the floor.** Each machine converges from the signed pointer on its
  own timer, or from the optional event channel, which only tells it *when* to
  check. A lost subscription is followed by one read and an exponential backoff
  (1 s to 60 s).
- **The receiver sizes the change.** It queries `.narinfo` metadata for missing
  paths against the machine's own configured substituters and sums `NarSize`.
  A size at or below the ceiling is in place; above it the receiver refuses,
  records reimage debt (`reimage-owed-<plane>.json`, mode `0600`) and may call
  the configured `receiver.reimage` command.
- **Fetch failures do not pin.** The receiver realises the exact signed target
  before any hold check or actuator; a failed realisation ends at stage
  `realize` with nothing activated and nothing pinned.
- **Health is judged by the target's own gate.** Each adapter links the rendered
  receiver config into the closure (`nixdeploy-receiver.json`;
  `bin/nixdeploy-receiver.json` on system-manager), and the receiver reads
  `healthGate` from there.
- **Transitions are journaled.** Before it changes anything the receiver records the target, predecessor and phase in `transition-<plane>.json` in `stateDirectory`; an unfinished journal is finished forward at the start of the next run, before any publication is read. With `switchUnit.enable` the switch itself runs under its own unit.
- **A pointer has a generation.** `nixdeploy promote --pointer` (the queue worker's `NIXDEPLOY_PUBLISH_POINTER=1`) adds a second channel, `stable.pointer.json`, carrying an origin epoch and a rising generation; `stable.json` stays the bare release so receivers that predate pointers are not locked out. The receiver refuses an older pointer and reports what became of each in `result-<plane>.json`. Migration order and the declared recovery of a restored origin (`--origin-epoch`) are in the cdpl README. List the pointer source in `receiver.manifest.sources` only on hosts that already run a binary that reads pointers.
- **Rejected targets are pinned.** A target that partially activated or failed
  its health gate is recorded as `rejected-target-<plane>.json` (mode `0600`)
  before rollback and is not re-activated on later ticks.
- **Publication shapes.** `publish` writes schema-v3 manifests; `promote` writes
  schema-v4 deployment sets whose ID is a digest over the exact composition and
  provenance. `recover` restores the stable channel from the signed journal.
- **Privileges.** The system receiver runs as UID 0 with
  `StateDirectory=nixdeploy`, `CacheDirectory=nixdeploy` and
  `RuntimeDirectory=nixdeploy` (`HOME=/var/lib/nixdeploy`,
  `XDG_CACHE_HOME=/var/cache/nixdeploy`). The publisher runs unprivileged:
  `nixdeploy-publisher` on NixOS, `DynamicUser` on system-manager, with the
  signing key supplied as a systemd credential. The Home Manager receiver runs
  in the declared user's service manager and keeps state under that user's XDG
  roots.

## Checks and tests

`nix flake check` builds `checks.<system>`:

| Check | Verifies |
|---|---|
| `eval-tests` | The option surface's assertions and derived values, module emission under all four backends, and the two pure libraries. It is a no-op placeholder on non-Linux systems. |
| `tolerate-failed-units` | The status-4 switch judgement against a fake `systemctl`, a snapshot of user managers, and real `switch-to-configuration-ng` user-activation output. Linux only; a no-op elsewhere. |
| `user-managers` | The user-manager switch/snapshot wrapper: exit status, live stderr, snapshot contents, and behaviour without a writable log. Linux only; a no-op elsewhere. |
| `home-manager-foreign-nix-path` | A Home Manager activation succeeds in finding the configured `nixBinary`'s tools when the user manager's `PATH` contains no Nix. |
| `system-manager-remote-realization` | The system-manager adapter substitutes an absent signed target with builders disabled and then registers and activates it inside a synthetic root. Linux only; a no-op elsewhere. |

`eval-tests` is assembled from `checks/assertions.nix`, `checks/emission.nix`
and `checks/lib.nix`. The first evaluates a real NixOS configuration to enforce
assertions and to read derived options. The second composes the real adapters
and asserts the produced units, rendered config, Nix settings and closure links
under all four backends (the NixOS and Home Manager cases also use their real
evaluators). The third exercises `lib/delta.nix` and `lib/manifest.nix` as pure
values.

The receiver and publisher binary is code of its own repository,
[corbet-infra/cdpl](https://git.corbet.ch/corbet-infra/cdpl): its `cargo test`
(the unit tests and the integration tests `outcome_test`, `pipeline_test`,
`release_system_test`, `rings_test`) runs there, and `package.nix` here fetches
its released static binary by version and checksum, compiling nothing. Comments
in this repository that name `src/<file>.rs` point into that repository. This
repository's CI selects Nix checks through `.ci/ccid.toml`.

## Documentation

- [`docs/design.md`](docs/design.md) — design constraints and the pull model.
- [`docs/release-system.md`](docs/release-system.md) — the schema-v4 deployment
  set, signing envelope, promotion transaction and recovery.
- [`docs/publisher.md`](docs/publisher.md) — the scheduled schema-v3 publisher.
- [`docs/reimage.md`](docs/reimage.md) — signed boot roles and the reimage
  boundary.
- [`docs/rings.md`](docs/rings.md) — staged rollout.
- [`docs/event-channel.md`](docs/event-channel.md) — `notify` and `watch`.
- [`modules/adapters/README.md`](modules/adapters/README.md) — the activation
  and provisioning registries.
