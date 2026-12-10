# Design notes

The reasoning behind the shape described in the main [README](../README.md),
stated at the length the README deliberately does not spend. Open questions
that are reasoned rather than measured live in
[`../experiments/README.md`](../experiments/README.md); anything that closed
against a real run lives in [`../studies/`](../studies/README.md).

## Why a host contains named planes

A host is not one activation target. A foreign-distro workstation can have a
system-manager system closure and a home-manager generation, while a NixOS or
nix-darwin host has its own system plane. These targets are built, become stale, activate,
and roll back independently. Collapsing them into one host-level path either leaves user
configuration undeployed or pretends several activation mechanisms are one transaction.

The signed schema therefore maps `host -> planes -> target`. Version 3 has four canonical
plane names, each equal to its explicit backend: `nixos`, `system-manager`, `home-manager`,
and `nix-darwin`. Home-manager alone requires an `identity`; version 3 supports one such
identity per host. The receiver cross-checks the configured name, backend, and identity
against the signed leaf before it invokes any adapter.

A system leaf can also carry a separate, discriminated `boot` object (required for NixOS,
optional for host-level system-manager). `mode: "none"` states
that nixdeploy has no boot actuator, as for a container. `mode: "managed"` contains a
required `primary` artifact and may also contain a `nixrescue` artifact. Each role may carry
its own provider image reference. This structure matters: the running NixOS configuration,
primary boot artifact and recovery artifact are related but not interchangeable activation
targets. A NixOS plane may legitimately carry both roles at once, so neither role is a
plane and `none` is an authority mode rather than a third role.

Publisher selectors are two independent axes: host names and plane names. Supplying both
selects their intersection. A partial publication is always merged into a complete base
manifest, so precision affects only which immutable targets change; it never makes the
unselected targets disappear.

## Why a Home Manager receiver belongs to the user

A Home Manager generation has user authority, not host authority. Its activation package
checks the activating account's `USER`, `HOME`, and, when configured, UID before changing the
home. Running that receiver as root would not make it more reliable; it would give a signed
user-plane target the wrong authority and the wrong state directories. The Home Manager
adapter therefore binds `receiver.plane.identity` to `home.username` and schedules in that
user's systemd user manager on Linux or background user launchd domain on Darwin. Mutable
receiver state follows the user's XDG state/cache/runtime roots. It never uses a privileged
account's home.

Home Manager's current switch driver first advances its standard `home-manager` profile and
then runs the selected generation's `activate --driver-version 1`. That ordering makes the
profile unsuitable as observed current state: if activation fails after the first step, the
profile says “new” while the home is only partly or not at all applied. The activation package
updates `$XDG_STATE_HOME/home-manager/gcroots/current-home` at the end of its activation DAG,
so the adapter uses that GC root for `currentPath` and requires
`home.activationGenerateGcRoot`. A successful switch is registered in the standard per-user
profile. Rollback receives the exact path observed before activation, uses `nix-env
--rollback` when that selects the right generation (or sets the exact path as a safe
fallback), and reapplies it. This matters because a failed activation can mutate the home
without ever advancing `current-home`. nixdeploy and the normal Home Manager CLI therefore
share one generation history without treating that final marker as proof that nothing else
changed.

## Why the receiver decides, not a controller

The obvious way to build this is a controller: one component that watches
every machine's actual state, compares it to what the fleet's manifests say
it should be, and pushes the difference. That shape has an unavoidable
property — the controller must be correct, must be reachable, and must be
holding accurate state about a machine *before* that machine can converge at
all. Every one of those is a way for a fully healthy machine to sit un-converged
for a reason that has nothing to do with that machine.

The receiver is instead the only component asked to decide anything about
its own machine, because it is the only component that *can* observe that
machine — its actual store contents, its actual running closure, its actual
free memory right now. A controller answering the same question is reasoning
from a copy: a record of what a machine last reported, refreshed on
whatever cadence the controller polls at, and wrong for exactly as long as
that cadence allows. Moving the decision onto the machine being decided
about does not remove the possibility of being wrong; it removes the
possibility of being wrong *about someone else's disk*.

## Why there is no controller at all

Deciding on the receiver only answers half the question. The other half is
why nothing centralizes even the parts a controller would still be a
reasonable place to put — dispatch, scheduling, retry — and the answer is
the same property stated more sharply: a component that everything else
depends on for correctness is a component whose own failure mode is
"nothing converges," and that failure mode is worst exactly when it matters
most. A controller that is down, partitioned, or wrong about one machine's
state does not fail quietly for that one machine; it is a single point of
failure sitting in front of every machine's own path back to health,
including the controller's own infrastructure if that infrastructure is
itself managed by this repo.

Removing the controller does not remove scheduling and retry as concerns —
it distributes them. Each receiver schedules its own check (`receiver.interval`,
[modules/default.nix](../modules/default.nix)), retries on its own next tick
with no coordination required. Ordinary transient failures rerun the same convergence path;
a failure to fetch the signed closure (an unreachable cache, a truncated NAR) is the plainest
case and gets its own stage, `Realize`, before the actuator ever runs: it leaves the machine
untouched and writes no pin, so it can never turn a network error into a rejected target.
There is one deliberate exception: after a candidate actually activates, fails a health gate,
and successfully rolls back, repeating the same activation is no longer a retry — it is a
known poison loop. The receiver persists that immutable store path beneath its declared
`stateDirectory` and returns the typed `RejectedTarget` failure stage on later ticks before
delta sizing or activation. A different published store path proceeds normally and clears the
stale pin once it passes health; retrying the exact same immutable closure before then requires
an operator to remove the plane-scoped pin explicitly.

The health gate that judges a closure is the closure's own. The receiver process running a
switch was started by the previous generation's unit with that generation's config, so its
`healthGate` describes the old machine: a target that removes a gated service (and the probe
with it) would fail the old probe, roll back and stay pinned, and no such change could ever
land by publication (a small node removing one of its gated services). Every backend adapter
therefore links the rendered receiver config into the closure it builds, at one fixed place
(`nixdeploy-receiver.json` at the top, `bin/nixdeploy-receiver.json` on system-manager), and
the receiver reads the gate from there: for a new target once it is realized and before
anything changes the machine, for an already-current closure on the full-path check. A target
that carries no such config for this plane cannot be judged and is refused before activation
(`Compatibility`, not pinned); an empty list is a declared gate and passes. Rollback is
unchanged: it restores the exact previous closure and runs no gate.

Boot-role reconciliation also crosses a deliberate tick boundary. A receiver run that changes
the system target stops after activation and health verification. The next scheduled run, now
started from the active target's unit and config, sees that target already current and invokes
its boot-role actuator. This prevents a self-update from applying a newly signed rescue or
primary artifact with the command embedded in the previous closure.

A tick that finds this plane's signed entry unchanged from the one it last verified does not
repeat the work that entry settles. The record names the entry digest, the config digest, the
boot ID and whether the deferred boot actuator is done; all of those, plus the exact current
path, must still hold. Whenever they do not — a changed target or boot artifact, a reboot, a
config change, a drifted current path, a rejected pin or reimage debt — the run takes the full
path, using the target it already verified. This keeps the cost of a steady-state minute at one
signed fetch without weakening what "already current" claims, and it does not make a fleet-wide
publication re-run every host's health gate for a target that did not move.

There is still no separate controller-side reconciliation loop to keep correct alongside the
main one.

## Why pull is the floor and push would only be an accelerator

By default this repo ships no push mechanism: `receiver.interval` and the unit the
backend adapter schedules from it are the whole of delivery. The argument below
is why that is sufficient rather than a missing feature, and it is also the
argument that makes the *optional* event channel safe: the channel added later
(`notify` + `watch`, [`event-channel.md`](event-channel.md)) carries only a
request to check now, and every reconnect that cannot be held is followed by one
ordinary pull. Its bytes are untrusted; its message cannot activate anything.


A push-only design ties delivery to reachability: the publisher must be able
to reach the machine right now, over whatever network exists right now, for
anything to happen. That is precisely backwards for a delivery system, because
network configuration is itself something this system might need to deliver —
a firewall rule, an overlay client, a routing table. A delivery mechanism
that depends on the network it is sometimes asked to fix cannot fix the
thing that made it unreachable, by construction, no matter how carefully it
is implemented.

Pull inverts the dependency. Every managed machine already knows how to get
from "whatever it is running now" to "whatever the manifest says," on its
own schedule, with no publisher involved in the loop at all. A push is
demoted to what it actually is: a request to check *sooner* than the next
scheduled tick, delivered on a best-effort basis over whatever channel
happens to be reachable at that moment. If the push never arrives, or
arrives at a machine that has lost every route to everywhere, nothing is
lost — the interval was always going to fire, and it still will. The push
exists purely to trade latency for convenience on the common case where
reachability isn't the problem; it is never load-bearing for the case where
it is.

This also means machine count costs the publisher nothing beyond the cache
storage and manifest size — no persistent connection, no fleet of
outstanding pushes to track the delivery state of, no accounting for which
machines have and have not yet received something the publisher is
responsible for confirming. The event channel keeps that property: the
notifier is stateless and read-only, it tracks no delivery, and a fan-out
event is one write per connection rather than a per-machine record.

## Why a guard is separate from a hold on a unit

`holdUnits` answers a question about the *artifact*: "would activating this
disturb a unit I protect?" Its answer is a property of the target and the current system.
`holdWhile` answers a question about the *moment*: is my cluster ready, does another node
hold the switch lease, is there a maintenance window? That answer changes with nothing about
the target, so a receiver must be able to be held without pinning the target — and it must
re-ask on every event or reconnect. Keeping the two verbs separate is what stops a transient
cluster condition from being recorded as a poisoned artifact.

## Why the ceiling is enforced receiver-side

A size ceiling exists because a small machine can be destroyed by activating
a large change in place — parallel NAR decompression, download buffers,
store registration, and the mass unit restart that follows activation all
peak in memory at roughly the same moment, and a machine with little to
spare does not survive that peak just because the change was "supposed" to
be small.

Enforcing that ceiling anywhere other than the receiver means enforcing it
against a *model* of the receiver's store rather than the store itself — a
record kept by the publisher, or a controller, of what this machine last
reported having. That model is wrong in exactly the situations where the
ceiling matters most: after an unclean run left the store in an unknown
state, after a garbage collection reclaimed paths the model still believes
are present, or after a restore from backup put the machine somewhere the
model never saw. A sender using that model to decide "this change is small
enough" is answering a question about a machine that may no longer exist in
the form the model describes.

The receiver instead sizes the change against its own store directly, from
`.narinfo` metadata for the paths it is missing — no download, no
evaluation, just the sizes the cache already publishes for each path. This
is cheap enough to run on every check, and it is the one measurement that
cannot be stale, because it is taken against the store it will actually be
applied to, at the moment it is about to be applied. When the sum is over
`receiver.maxInplaceDeltaBytes`, the receiver refuses — loudly, with the
numbers that produced the refusal — rather than guessing that it will
probably be fine.

## Why outcomes are typed

A run that changes nothing and a run that fails have to be distinguishable
from a run that succeeds, and from each other, in the return value itself —
not recoverable later from a log line, an exit code overloaded to mean two
things, or the absence of an error. `AlreadyCurrent` and `Converged` are
both healthy, wanted outcomes and neither one is "nothing happened, which is
fine" collapsed into the other; a fleet where every machine reports
`AlreadyCurrent` forever, because a manifest URL typo means nothing has ever
actually been fetched, must be visibly different from a fleet that
genuinely has nothing new to converge to. A system that only has "success"
and "not success" cannot report that difference, because there is no value
in its vocabulary that means it.

`Refused` is the sharpest case of this. A refusal is the receiver's size
guard doing exactly its job — the *correct* response to a change that would
not survive activation — and reporting it as a failure would train whoever
reads these outcomes to treat a working safety mechanism as an incident,
which is how that mechanism gets disabled the first time it becomes
inconvenient. `Refused` carries the bytes and the ceiling that produced the
decision, so the report is actionable (raise the ceiling deliberately, or
accept that this machine reimages) rather than merely reassuring.

`Failed` is the one outcome that names *where* things went wrong
(`{ stage, detail }`) rather than just that they did, because the module
surface this repo defines is itself built around a distinction that erases
easily if outcomes don't carry it: a backend whose `activate` command exits
non-zero after selecting the new profile performed a partial activation, while
an `activate` that exited zero but left the old path selected applied nothing.
Both must be distinguishable from the two positive observations required for
convergence: zero exit and the requested current path
(see `receiver.activation.activate`'s own description in
[modules/default.nix](../modules/default.nix) for the full statement of that
contract). A typed `Failed{ stage }` is what lets that disambiguation be
visible in the outcome, instead of being a fact only the adapter author knew
while writing it.

## The ratchet hazard

Every one of the properties above rests on one path staying open: the
in-place activation path is only reachable while a machine's own delta
against the manifest is under its ceiling. A machine that drifts past that
ceiling — an unclean run, a long stretch offline, a ceiling lowered after
the fact — stops being eligible for the path this repo spends most of its
design on, and becomes eligible for exactly one other path: reimage.

That makes the reimage path a ratchet, not a fallback. A machine can cross
from "in-place works" to "in-place refuses" in one direction only, because
crossing back requires either the machine shrinking its own delta on its
own (which a machine too far behind to activate in place generally cannot
do, for the same memory reasons the ceiling exists) or the reimage path
actually working. If that path is broken, untested, or simply
absent — no provisioning adapter registered for this machine's provider,
a `reimage` command that has silently stopped working, a provider that was
declared and never actually wired up — the machine does not get a second
chance at the in-place path. It sits refused, forever, because the *only*
other route was the one nobody exercised.

The on-target reimage path exists in the receiver binary (`src/receive.rs`'s
`route_over_ceiling`) and `nixdeploy.receiver.reimage` reaches its rendered config. The
configured request names one exact signed boot role. The receiver currently invokes the
provider only for `primary`, after it has durably recorded the role, configuration target,
boot artifact and image as owed. A `nixrescue` request returns an explicit typed reimage
failure and does not call the provider; representing the role in schema is not a false claim
that its actuator exists. The owed marker remains live across later failed checks and is
cleared only after a replacement reports observed convergence.

The separate off-target recovery path still has no caller: nothing reads
`nixdeploy.publisher.provisioning`, so a machine too broken to run its receiver has nowhere
automatic to route the refusal. See
[`reimage.md`](reimage.md)'s "Current receiver path" for the exact split.

The module surface enforces the narrowest version of this it can check for
free: `receiver.enable && maxInplaceDeltaBytes != null` asserts
`provider != null`, because a ceiling with no declared provider means a
possible reimage obligation with no declared recovery domain
(see the assertions in [modules/default.nix](../modules/default.nix), and
the tests that prove both the refusal and its absence in
[`../checks/assertions.nix`](../checks/assertions.nix)). That assertion is
necessary and it is not sufficient. It proves a provider name exists; it
proves nothing about whether `publisher.provisioning.<that provider>.reimage`
is actually implemented, or whether the separate live `receiver.reimage`
request is reachable and exercised before
the day a real drifted machine needs it. A reimage path first exercised
under pressure, on the one machine that has already proven it cannot take
the easier path, is the worst possible time to discover it does not work.
The conclusion this repo draws from that is not a feature this module
surface can enforce by itself: reimage has to be treated as a first-class,
regularly-exercised operation for any provider it is registered against —
not the thing that only ever runs once, unattended, against whichever
machine happened to drift the furthest.
