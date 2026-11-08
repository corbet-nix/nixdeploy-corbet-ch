# Staged rollout (rings)

A promotion used to be all-or-nothing: every host plane named by a deployment set saw the new
signed channel at once, and the only brake was each receiver's own health gate rolling itself
back. A host that rolls back is safe, but a release that breaks a service on every host breaks
it on every host at the same moment. Rings make the fleet find that out on a few machines first.

`nixdeploy promote --rings FILE` delivers one release ring by ring. A ring opens only after
every host of the previous ring has reported a healthy activation of the exact artifact, and
a release that stops never reaches the rings behind it. Without `--rings`, `promote` is exactly
what it was.

## The design in one table

| Concern | Decision |
|---|---|
| Where rings live | An extension of `promote` in this crate. The same manifest, release and signing types; no second tool, no second key. |
| Ring membership | An input: the inventory's ring export (`nix eval --json .#lib.inventory.rings`), passed as `--rings FILE`. Nothing about rings is compiled in. |
| Promoting a ring | An ordinary **partial promotion** of that ring's leaves onto the current stable channel: same compare-and-swap, same signed release and journal record, same lock. A later ring's hosts keep the leaf the signed channel already gives them. |
| Soak | Per ring, from the export. Counted from the first moment every host of the ring was seen healthy, not from the promotion. |
| The gate | Every `(host, plane)` of the ring has a report that names the **exact** artifact (store path and closure digest) and says `converged` or `alreadyCurrent`, within a deadline. |
| Failure | Any host whose receiver rejected the artifact (rolled back and pinned it, refused it, found it incompatible) halts the rollout at once, in any phase. Later rings are never promoted. |
| Missing evidence | A host that has not reported, or reports something inconclusive, delays the ring until its deadline and then halts it. Silence is never success. |
| Resume / abort | `rollout resume` restarts the halted ring's deadline and gate; `rollout abort` ends the rollout for good. Both are signed records. |
| Superseding | A rollout owns its leaves only while the signed channel still carries them. The first step after another promotion changes one, the rollout is `superseded`. Newest wins. While a rollout is open, every leaf it plans (opened ring or not) counts as taken by it: a request, with or without rings, built against its base or an older release loses those leaves. A rollout that is already overtaken (for instance reverted by an operator) takes nothing. |
| Durable state | An append-only, write-once, contiguous log per rollout, sealed with the release key like the promotion journal: `rollouts/<id>/<seq>.json` in the origin. |
| Learning the outcome | Receivers `PUT` a small report after every run; the release service reads one file per host plane. See below. |
| Signing | Unchanged. Every ring is signed by the same serialized transaction under the same lock with the same key, and verified by the same receivers. Reports are evidence for *when*, never authority for *what*. |

## What was missing: how the release service learns an outcome

Before this change it could not. A receiver's `Outcome` goes to stdout and, as five unlabelled
series, to the metrics sinks. Those series carry no host name, no deployment-set ID and no
target by design (a label that varies per run lives forever on a push gateway), so they say
that *some* machine converged, never that *this* host is healthy on *this* artifact. Nothing
else leaves the machine, and the release service never contacts one: pull is the floor
(`design.md`).

The smallest channel that closes the gap is one more output of the run the receiver already
does. After every run, whatever the outcome, the receiver `PUT`s one JSON document to
`<report.url>/<host>/<plane>.json`:

```json
{
  "version": 1,
  "host": "canary-1",
  "plane": "nixos",
  "deploymentSetId": "sha256:...",
  "target": "/nix/store/...-nixos-system",
  "closureDigest": "sha256:...",
  "outcome": { "outcome": "converged", "from": "/nix/store/...", "to": "/nix/store/..." },
  "reportedAt": 1785758400
}
```

`outcome` is the receiver's own typed `Outcome`, unchanged. `target` and `closureDigest` are
the artifact the *verified manifest* named for this host, so the gate can tell "healthy on the
release being rolled out" from "healthy on whatever it ran before". The path is the identity:
a new report for a host plane replaces the old one. It is a status, not a log.

Properties that keep this inside the existing architecture:

- **It is an output only.** The receiver still pulls everything it acts on from the signed
  channel. A report that fails to send is printed and discarded, exactly like a metrics sink,
  and never changes the run's outcome.
- **No new daemon.** The transport is not this crate's business. Anything that accepts an
  authenticated `PUT` and hands the body to `nixdeploy rollout ingest --reports DIR` (which
  validates it and installs it atomically) is an intake. The release service reads
  `DIR/<host>/<plane>.json`. `DIR` has no default and must be outside the origin: the intake
  needs write access to it, and the origin is the release service's alone.
- **A newer status is never replaced by an older one, and the host's clock is held to the
  intake's.** Uploads are delayed, retried and replayed, so arrival order is not the order the
  host spoke in. `ingest` refuses a report whose `reportedAt` (the host's clock) is older than
  the stored one for the same host and plane; an equal timestamp replaces. Without this a late
  "converged" from before a rollback would hide the rollback and open a ring. Two rules keep
  that ordering from being turned against the gate:
  - `ingest` refuses a `reportedAt` more than 300 seconds ahead of its own clock (the time
    `nixdeploy rollout ingest` runs). One report stamped in the far future would otherwise make
    every later, honest report of that host and plane look older, and all of them would be
    refused. (A slot already holding such a stamp keeps refusing until its file is removed.)
  - A rejection of the stored report's own artifact (a rollback, a refusal, an
    incompatibility) is **never** refused for being older than a status that is not itself a
    rejection. A host whose clock stepped backwards between its "converged" and its rollback
    would otherwise leave the "converged" standing as the gate's evidence and let the next ring
    open on top of a rollback. Doubt about the order can only make the slot keep a failure,
    which halts the rollout until an operator resumes it; it can never hide one. Any other
    older report is still refused, and a host whose clock jumps backwards is refused until it
    catches up: it looks silent, and silence stalls.
- **The directory is not trusted.** A report is opened without following a symbolic link and
  without blocking, must be a regular file, and is read through a hard size cap, so a FIFO,
  a device or a huge file in the directory yields "no evidence" instead of a stalled reader.
  A step reads the reports of the ring it is gating under the promotion lock, at each
  decision, so a report filed while the step waited for the lock (a rollback, say) is seen
  instead of a snapshot taken before the wait. The read cannot stall the lock for the reasons
  above.
- **Hosts need no key.** The report is unsigned, so it is evidence rather than authority. The
  worst a forged report can do is let a ring open early; it cannot make any machine run a
  closure the release key did not sign. A bearer token (`report.tokenFile`, a path, because the
  rendered config is world-readable) is the intake's access control, not a trust root.
- **Silence stalls, it does not break.** A host that cannot report delays the rollout. It still
  converges on whatever the signed channel says.

Receivers must report **before** the first staged rollout: enable `report.url` everywhere first,
the same receiver-first order as a schema change. A host that never reports looks, correctly,
like a host that has not proven itself.

## Ring membership

`--rings FILE` is the inventory export verbatim, rings in rollout order:

```json
[
  { "name": "canary", "soak": 600, "machines": ["host-a"] },
  { "name": "early",  "soak": 300, "machines": ["host-b"] },
  { "name": "rest",   "soak": 0,   "machines": ["host-c", "host-d"] }
]
```

`machines` are the hostnames the signed deployment set is keyed by. A ring may also carry
`deadline` (seconds); `--ring-deadline` supplies it for rings without one. There is no built-in
default, because how long a ring may take is policy (the README's non-goal): a request with no
deadline for a ring that has work is rejected, naming the ring. Unknown keys are ignored so the
inventory can grow. The file is read once, when the rollout starts, and frozen into the first
record of its log. After that a request that names the same rollout never reads the file again:
a regenerated, invalid or missing inventory export neither alters a rollout in flight nor ends
it.

A host the request changes but no ring contains is a rejection, never a guess. Rings that
contain no changed host are skipped. Only leaves that differ from the base release are rolled
out; the rest have nothing to prove. A rollout composes onto an existing stable release, so
`--expected-base none` is rejected (bootstrap with a plain `promote`), and ring mode has
partial-promotion semantics even for a whole-fleet candidate map: it can change and add
leaves, never remove them.

## Promotion, gate, soak

Ring *k* is promoted by `ReleaseStore::promote_locked` with `hosts` = the ring's changed hosts
and the rollout's base as the expected base. That is the existing partial promotion, so every
guarantee of `release-system.md` holds per ring: the leaf compare-and-swap, composition without
touching unselected leaves, the immutable release, the contiguous signed journal record and the
atomic channel move. A rollout of three rings is three generations of the journal.

What a report is worth, per `(host, plane)` of the ring being gated:

| Latest report | Verdict |
|---|---|
| none, unparseable, or naming another path or closure digest | pending |
| `converged` / `alreadyCurrent` on exactly this artifact | healthy |
| `failed` at `activate`, `healthCheckFailed`, `rollback`, `rejectedTarget`, `compatibility`, `reimage`; or `refused` | failed |
| `failed` at `config`, `manifest`, `state`, `delta`, `healthCheckUnavailable`, `bootReconcile`; `reimaged` | pending |

Failed means the receiver itself has rejected this target; waiting cannot fix it. Pending means
the run said nothing about the target yet, or its probe never ran. The mapping from `Stage` is
written without a wildcard arm so a new stage forces a decision.

```text
any member failed ............................ halt, at once, in any phase
not yet gated:  all healthy .................. record the gate pass; the soak starts now
                deadline passed (from promotion) halt, naming who is late
gated:          soak not over ................ wait (a failed member still halts)
                soak over, all healthy ....... open the next ring, or complete
                soak over, not all healthy ... wait, until the deadline after the soak, then halt
```

The soak runs from the gate pass because receivers poll on their own interval: a soak counted
from the promotion would be spent waiting for hosts to start and would watch nothing.

**Only the ring that was opened last is gated.** Once ring *k+1* opens, the rollout looks at the
reports of ring *k+1* alone. A host of an earlier ring that fails on the release after its
gate passed and its ring was cleared (a late rollback, a rejection reported later) is not
observed by the rollout: it does not halt it, and nothing in the rollout's log changes. What
the receiver does about its own host does not depend on the rollout (its health gate rolls back
and pins the target by itself); the rollout only ceases to learn about it.

## Steps, not a daemon

`promote --rings` and `rollout advance` each perform every transition that is due *now* and
return. Nothing sleeps. A rollout that is waiting is not a process; it is a log and a clock.
Re-running the same request is the resume, the crash recovery and the idempotency story at once:

- the request ID names the rollout and is looked up first; the same request resumes it. The
  same ID with different candidates (or an invalid candidate map) is an infrastructure error
  (exit 1, no result, the rollout untouched), never a terminal `rejected`: a result file is what
  tells the queue the request is finished, and the rollout is not;
- a step interrupted after a ring's signed promotion but before it was logged finds the ring
  already promoted (`unchanged`) and logs it, without signing anything twice.

A request is finished only when its result file exists. While a rollout is open, `promote`
writes **no** result, prints a status on stdout and exits:

| Exit | Meaning |
|---|---|
| 0 | terminal; the result file is written (`promoted`, `unchanged`, `superseded`, `rejected`) |
| 75 | rolling out: waiting for a soak or for reports. Keep the descriptor and GC roots; run it again |
| 79 | halted: needs `rollout resume` or `rollout abort` |
| 1 | infrastructure failure; no result; safe to retry (unchanged) |
| 64 | usage (unchanged) |

The existing four statuses are kept: a queue that matches them exhaustively never meets a
fifth. A completed rollout is `promoted`; one overtaken by another promotion is `superseded`;
one ended by an operator is also `superseded` (work that will not happen, not a builder
fault); ring-specific facts travel in a `rollout` object beside `outcome`, absent for a plain
promotion so its result file is byte-for-byte what it was. Whoever drives a rollout to its end
(`promote` or `rollout advance`) writes the result file the queue waits for.

While a rollout is open its status lists `pendingTargets`: the store roots of rings that are in
no signed release yet. A queue must keep its GC roots, and cache retention that follows only
signed releases must also follow these, or the later rings' closures could be collected before
they are ever promoted.

## Stop, resume, abort

States: `rolling-out`, `halted`, and the terminal `completed`, `superseded`, `aborted`.

- **Halt** happens automatically: a rejecting member, a missed deadline, or a ring whose own
  promotion was rejected. Everything already promoted stays; nothing further is promoted. The
  rejecting hosts have rolled themselves back by their own gate, which is why a halt needs no
  rollback action from the release service.
- **Resume** restarts the halted ring's deadline and gate and ignores reports older than the
  resume, so the old failure cannot instantly re-halt a rollout the operator has just fixed. It
  records a decision; the next step acts on it. (The comparison uses the host's clock against
  the service's: a skewed host simply looks pending until its next report. Together with the
  ceiling `ingest` puts on a report's stamp, it is where the two clocks meet.)
- **Abort** ends the rollout. Opened rings keep their leaves; unopened rings never receive the
  release. It does **not** revert. Reverting means promoting an earlier deployment set again
  (an ordinary promotion, or a rollout of its own). That is safe: a release file is addressed
  by its content alone, so re-promoting a set equal to an earlier release serves the old file
  with the parent it was first signed with, and the promotion journal, not that parent, is the
  history (`release-system.md`).

## Superseding releases

A rollout owns its leaves only while the signed channel still carries them. At the start of every
step it checks, against the verified base and current release:

- rings already opened still carry the rollout's candidate leaves;
- rings further ahead still carry the base's leaves;
- the next ring carries either, but not a mixture (all-candidate is a promotion a crash kept out
  of the log).

If not, the rollout is `superseded` and terminal, even while halted, even mid-soak. Composing
the rest of a rollout onto a channel somebody else changed would deliver a half-new set. The
rule is the leaf compare-and-swap of a partial promotion applied to the whole life of the
rollout, so the queue's newest-first ordering keeps working: the newest candidate wins the
contested leaves and the older rollout ends at its next step.

The compare-and-swap cannot see a ring that is not open yet, because stable still carries the
base's value there. So an open rollout (rolling out or halted) also **reserves** every leaf it
plans, in every ring. Which request is older is read from the journal: a request's base is a
release, and the generation at which that release was last promoted says how recent the state
it was built against is. A rollout's own age is **not** looked up again later: the generation
at which its base was last promoted is recorded in its plan (`baseGeneration`) when it starts.
Promoting the base again (a revert to it) would otherwise date the rollout at the revert, as
newer than the hotfix built on the reverted state, and the hotfix would end `superseded`
(final, the queue drops it) for the sake of a rollout the revert has already undone.

| Contender | Built against | Contested leaf | Result |
|---|---|---|---|
| any request, with or without `--rings` | the open rollout's base, or an older release | one the rollout plans | `superseded`, terminal, nothing written to the origin |
| any request | a release promoted after the rollout's base (it saw an opened ring) | one the rollout plans | proceeds; the rollout is `superseded` at its next step |
| a newer open rollout | a release promoted after this rollout's base | one this rollout has not opened | this rollout is `superseded` at its next step |
| a retry of work that already landed | - | - | `unchanged`, as always |

A rollout reserves its leaves only while it owns them. One that its next step would end as
`superseded` (an opened ring no longer carries its candidates, for instance after a revert to
its base that nobody aborted it for) is already dead and reserves nothing; the same holds for the
newer rollout of the table's third row when it is itself dead. A rollout whose log cannot be
verified reserves nothing either (it must not freeze every other promotion); `rollout advance`
and `rollout status` report it, and `advance` exits 1.

## What is durable, and where

| What | Where | Written by | Trust |
|---|---|---|---|
| Stable channel, releases, promotion journal | `channels/`, `releases/`, `promotions/` | `promote` (unchanged) | signed |
| Rollout log | `rollouts/<id>/<seq>.json` | `promote --rings`, `rollout advance/resume/abort` | signed with the release key, write-once, contiguous, `seq` must match the file name |
| Receiver reports | `<reports>/<host>/<plane>.json` (`--reports`, outside the origin) | the intake / `rollout ingest` | unsigned evidence; regular file only; bounded size; content must match its path; never replaced by an older one (a rejection of the same artifact excepted); stamp at most 300 s ahead of the intake clock |
| Terminal result | the request's `--result` file | whoever ends the rollout | as today |
| Queue descriptor, GC roots | the queue's | the queue | kept until the result exists |

The log is the only new mutable-looking state, and it is not mutable: a transition the state
machine would refuse is never written, and a log that is validly signed but impossible (a ring
opened before its predecessor passed its gate, a record after the end) is refused on read. It
is signed because its candidate leaves are later signed into a release; an unsigned state file
would be a path around the verification the rest of the origin enforces. `rollout status` reads
it with the public key alone and takes no lock.

Records: `started` (the frozen plan), `stagePromoted`, `gatePassed`, `halted`, `resumed`,
`completed`, `superseded`, `aborted`.

The first record is what makes a rollout exist. A directory without a record (a process died
between creating it and writing the record) is not a rollout: the request simply starts, and
`advance`/`status` do not list it.

## Operating

```console
# the queue, per request (re-run while it exits 75)
nixdeploy promote ... --rings rings.json --ring-deadline 1800
# a timer, for rollouts nobody is re-running
nixdeploy rollout advance --origin DIR --signing-key-file KEY --reports DIR
# the operator
nixdeploy rollout status  --origin DIR --public-key KEY --reports DIR
nixdeploy rollout resume  --origin DIR --signing-key-file KEY --id request-...
nixdeploy rollout abort   --origin DIR --signing-key-file KEY --id request-... --reason "..."
# the intake
nixdeploy rollout ingest  --reports DIR < report.json
```

A queue consumer that fails on any non-zero exit must treat 75 and 79 as "not finished": keep
the descriptor and roots, continue with the other requests, and alert on 79.

`rollout advance` (the timer) steps what it can and exits 0 when everything it saw is merely
waiting. It exits 79 when any rollout is halted, and 1 when any rollout log is untrusted or
failed to step (the JSON on stdout names them). Both are alerts; 1 wins when both apply.

## Rejected alternatives

- **Separate rollout tool or controller** - a second crate with its own copy of the manifest,
  signing and CAS rules; and a controller is the single point of failure `design.md` argues against.
- **One long-running `promote` that sleeps through the soaks** - holds a queue worker for the
  length of the rollout and needs resume anyway after any crash.
- **Rings in CI, calling `promote` once per ring** - moves the gate, the soak and the stop rule
  out of the signed, tested path into every caller.
- **Rollout state in a plain JSON file** - tamper-evidence matters because the file feeds a signature.
- **Hosts poll the release service instead of reporting** - makes every receiver depend on a
  second endpoint to converge; the release service would still need an answer to "healthy".
- **Gate on the metrics pipeline** - the labels deliberately cannot identify a host or a
  release, and it would make monitoring a dependency of delivery.
- **Receiver-signed reports** - a per-host key and a registry of public keys to protect a signal
  that cannot cause a wrong signature anyway.
- **A report-intake HTTP server in this crate** - a public network daemon to maintain for what
  any existing authenticated `PUT` endpoint plus `rollout ingest` already does.
- **A built-in default deadline or soak** - policy, which this repo ships none of.
- **A fifth `aborted`/`halted` result status** - breaks consumers that match the four exhaustively.

## Limits

- A ring waits for *every* host of it. An offline host stalls the rollout until `abort`; there is
  no per-host skip. Leave a host out of its ring in the inventory before the request is built.
  A host held by its own `holdWhile` guard is **pending**, not failed: the artifact has not been
  judged, and the next event or reconnect asks the guard again.
- Ring membership is per host. All planes of a host open together.
- The gate trusts receivers' reports; a forged one can open a ring early (see above).
- Freshness rests on exact-artifact matching, not timestamps. A report that is stale but names
  the exact artifact is, by construction, still the last thing that host said. The host's
  timestamp is used only to keep an older upload from replacing a newer one (a rejection of the
  same artifact excepted), to refuse a stamp more than 300 seconds ahead of the intake's
  clock, and to discard evidence older than a `resume`.
- Only the ring opened last is gated. A failure in an earlier ring after its gate passed is not
  observed by the rollout (see "Promotion, gate, soak"); the receivers still roll back by
  themselves.
- **A rollout log can be truncated or removed by anyone who can write the origin.** Records are
  signed and contiguous, so a forged or altered record is refused, but absence is not evidence:
  deleting the newest records rolls the state back to an earlier valid prefix (a `halted` or
  `aborted` record can be undone, a promoted ring is simply logged again), and deleting a whole
  rollout directory drops its reservation of the leaves it plans. The signed channel and the
  promotion journal are not affected, and a receiver never runs anything the release key did
  not sign. The mitigation is the same boundary as for the journal: the origin is writable by
  the release service only, which is also why the reports directory, whose writer is the
  intake, is required to live outside it. Anchoring the head of each log in the signed journal
  would close the gap and is not done.
- A halted rollout stays open, so it keeps reserving its leaves until `resume` finishes it or
  `abort` ends it. A newer request built against the rollout's opened rings still wins them.
