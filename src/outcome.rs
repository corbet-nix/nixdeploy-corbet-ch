//! The one type every run of the receiver produces, exactly once (see `receive.rs`).
//!
//! This crate exists to prevent one specific failure: a run that delivers nothing and
//! reports success. That failure is not hypothetical -- it is what happens whenever "ran to
//! completion" and "the machine actually changed" get treated as the same fact, and it is
//! how a delivery mechanism ends up green in every dashboard for months while the fleet it
//! is supposed to be converging quietly drifts. Guarding against it is impossible if the
//! return type of a run even HAS a shape that can express "ran, nothing worth reporting
//! happened, treat as fine" -- because whatever code constructs that value has already made
//! the mistake, and every caller downstream inherits it without a way to notice.
//!
//! So `Outcome` has no such shape, on purpose. There is no `Ok(())`, no bare `Success`, no
//! variant with an empty payload that a lazy or half-finished code path can hand back in
//! place of actually finding out what happened. Every variant carries the evidence for its
//! own claim: `Converged` names both endpoints of the change, `AlreadyCurrent` names the
//! revision it confirmed by re-reading `currentPath` (not the revision it assumed), `Refused`
//! carries the exact byte counts that justified refusing, `Held` names the units that would
//! have been disturbed, `Reimaged` names the signed boot
//! role, artifact and provider image, and
//! `Failed` names the pipeline stage that broke. A success can only ever be constructed from
//! a positive observation -- a re-read `currentPath`, a parsed narinfo, a health check that
//! actually ran and actually passed -- never from the absence of one.
//!
//! `Refused` deserves its own callout: refusing is this receiver's CORRECT behaviour when a
//! change would not survive activation on this machine (see `modules/default.nix`'s
//! `maxInplaceDeltaBytes`), not a defect in the run that produced it. Collapsing "refused"
//! into "failed" would make the safe, deliberate choice indistinguishable from something
//! having broken, and an operator (or an alert) that cannot tell those apart will eventually
//! stop trusting either signal. `exit_code` and `is_error` both preserve this distinction;
//! see their docs below. `Held` is the same kind of answer for a different guard: the
//! activation would disturb a unit this machine protects, so the run declines to touch the
//! machine at all and says which units it saw. Neither a refusal nor a hold is pinned state;
//! a later run re-evaluates the same target.
//!
//! `Stage::HealthCheckUnavailable` vs `Stage::HealthCheckFailed` is the same principle
//! applied one level down, to a real incident this design is reacting to: a health-gate
//! command that could not even run (missing binary, bad interpreter path, no exec
//! permission) is a BROKEN PROBE, not evidence the machine is unhealthy. Folding the two
//! together turns a typo in a health-check path into an outage report, or worse, into a
//! rollback loop that reverts perfectly healthy work forever because the thing meant to
//! confirm it kept silently failing to run at all. Keeping them as distinct `Stage` values
//! (not just distinct words in a `detail` string) means nothing downstream can accidentally
//! treat them the same by pattern-matching on the wrong field.

use serde::{Deserialize, Serialize};

use crate::manifest::BootRole;

/// Every run of the receiver ends in exactly one of these. See the module doc for why there
/// is deliberately no sixth variant meaning "ran but did nothing."
///
/// `#[serde(tag = "outcome")]` gives an internally-tagged JSON shape
/// (`{"outcome":"converged","from":"...","to":"..."}`) so a consumer can dispatch on one
/// field without first guessing which other fields are present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub enum Outcome {
    /// Activated with a zero adapter exit, health-gated, and confirmed by re-reading
    /// `currentPath` afterward -- see `activate.rs`. `from` and `to` are both store paths
    /// this receiver directly observed, never the value it merely intended to reach.
    Converged { from: String, to: String },

    /// `currentPath` already equalled the manifest's target and its health gate passed before
    /// this run touched anything. `rev` is that observed path. Deliberately its own variant
    /// rather than a `Converged { from: rev, to: rev }` -- collapsing "nothing needed to
    /// change" into the same shape as "something changed" is exactly the ambiguity this type
    /// exists to remove (see the module doc).
    AlreadyCurrent { rev: String },

    /// The change was sized against this machine's own store (see `delta.rs`) and exceeded
    /// `nixdeploy.receiver.maxInplaceDeltaBytes`. Refusing is correct behaviour, not a
    /// failure -- see `exit_code` and `is_error`.
    Refused {
        reason: RefusedReason,
        /// Bytes of NEW store paths this machine would have had to fetch.
        bytes: u64,
        /// The ceiling that was exceeded. Always present on `Refused`: a ceiling of `null`
        /// (no limit) can never produce this variant in the first place.
        ceiling: u64,
    },

    /// Activation was deliberately not attempted because this backend's dry-activate report
    /// named units the machine protects (`nixdeploy.receiver.holdUnits`). Like `Refused`
    /// this is a correct answer, not a failure: the machine is untouched, nothing is
    /// rolled back, and the target is NOT pinned, so the next run evaluates it again and
    /// the hold clears itself once those units are no longer in transition.
    ///
    /// `units` is the classification evidence: the reported unit names that matched a hold
    /// pattern and no allow pattern. It is empty only for `PreflightUnavailable`, where
    /// there was no report to classify.
    Held {
        units: Vec<String>,
        reason: HeldReason,
    },

    /// A replacement of this machine with `image` was REQUESTED and the request was
    /// accepted -- not "this machine is now running that image", which is a claim this
    /// variant deliberately does not make and this binary could not honestly back.
    ///
    /// The reason is structural, not an implementation gap: the process that asks a
    /// provider to replace a machine is running ON the machine being replaced, so the
    /// moment the provider acts, that process stops existing. There are exactly three ways
    /// the reimage command can end for its caller -- it returns zero (the provider took the
    /// request), it returns non-zero (the provider rejected it, which is `Stage::Reimage`),
    /// or the caller is killed mid-call and returns nothing at all. Only the first two can
    /// produce any `Outcome` whatsoever, and neither of them has observed the replaced
    /// machine, because the replaced machine does not exist yet and will have no memory of
    /// the request when it does.
    ///
    /// So the confirming observation lives in a LATER run: the first `Converged` or
    /// `AlreadyCurrent` the replacement machine reports is the evidence the reimage
    /// actually landed. Until then the reimage is still owed, and `metrics.rs` keeps
    /// saying so (`nixdeploy_reimage_owed`) precisely so that "asked for a replacement and
    /// never got one" is visible instead of being read as a completed job.
    Reimaged {
        role: BootRole,
        artifact: String,
        image: String,
    },

    /// Something broke. `stage` says which pipeline step -- never left to a free-text
    /// `detail` alone, because a `detail` string is exactly the kind of field an
    /// alert-matching rule silently stops handling the day someone rewords it.
    Failed { stage: Stage, detail: String },
}

/// Why the receiver refused. Kept as an enum with one variant today, not a bare `String`,
/// so that a future second reason is an additive change to this type rather than a breaking
/// change to how every consumer parses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RefusedReason {
    /// The delta computed by `delta.rs` (bytes of new store paths this machine would have
    /// to fetch) exceeded the configured ceiling.
    DeltaExceedsCeiling,
}

/// Why the receiver held instead of activating. Two variants because "the report said this
/// would disturb a protected unit" and "we could not obtain a report at all" are different
/// operator problems: the first is the guard working, the second is a broken or
/// misconfigured preflight that must never be mistaken for "nothing would be disturbed".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HeldReason {
    /// The dry-activate report named at least one unit matching `holdUnits` and no allow
    /// pattern.
    RiskyUnits,
    /// `holdUnits` was non-empty, the backend declares a preflight command, and that command
    /// could not run or exited non-zero. Failing closed here is deliberate: an unavailable
    /// prediction is not evidence that activation is safe.
    PreflightUnavailable,
    /// The operator's `holdWhile` guard declined this activation. It is the receiver's one
    /// open-ended "is this the right moment?" verb: a cluster that is not ready, a lease
    /// another node holds, a maintenance window, a stop file. Non-zero holds, and a hold
    /// never pins the target -- the question is re-asked on the next run, because the answer
    /// is about the machine's surroundings and those change.
    Guard,
}

/// Which stage of a run broke, for `Outcome::Failed`. Ordered roughly as a run proceeds
/// through it: config, manifest, persistent rejection state, delta sizing, realization of the
/// target's closure (a fetch failure, never a pin), activation, the
/// health gate (split into the two cases described in the module doc), boot reconciliation,
/// then rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Stage {
    /// The receiver's own on-disk config (manifest URL, public key, adapter commands,
    /// ceiling, health gate) could not be read or did not parse.
    Config,
    /// This machine's target could not be resolved: its own hostname could not be
    /// determined, the manifest could not be fetched, its signature did not verify, its
    /// schema version is not one this receiver understands, its body did not parse, or this
    /// hostname has no entry in it. See `manifest.rs`.
    Manifest,
    /// A verified schema-v4 artifact is for another system or requires a newer Nix store
    /// daemon. Distribution branding is deliberately irrelevant: compatibility compares
    /// the signed requirement with the daemon's own version, so upstream and Determinate
    /// clients can coexist without pretending all revisions are interchangeable.
    ///
    /// Also: the realized target cannot be judged, because its closure carries no receiver
    /// config for this plane with a `healthGate` at its backend's fixed place
    /// (`receive::shipped_config_path`). A target is only ever judged by its own gate, so one
    /// without a readable gate is refused before activation, unpinned, like any other
    /// incompatibility.
    Compatibility,
    /// Persistent receiver state could not be prepared, read, parsed, or updated. This is
    /// checked before delta sizing or activation so a receiver never repeatedly applies a
    /// rejected target or invokes a destructive provider command without being able to
    /// remember the resulting debt.
    State,
    /// The signed target is the same immutable store path that a prior run partially
    /// activated or observed failing its health gate, then recorded in receiver state. The
    /// receiver deliberately stops before delta sizing or activation even if rollback did
    /// not complete. Publishing a different store path (or an operator deliberately removing
    /// the pin) is required to retry.
    RejectedTarget,
    /// The size of the change could not be computed: the local store could not be queried,
    /// a `.narinfo` could not be fetched, or one failed to parse. See `delta.rs` -- a
    /// narinfo that fails to parse is always this, never treated as a zero-byte path.
    Delta,
    /// The signed target's closure could not be made present in the local store: the
    /// substituter was unreachable, a NAR transfer broke off or was truncated, or no
    /// configured substituter has a path of it. The receiver realizes the exact target
    /// BEFORE any hold check or actuator runs, so nothing was activated, nothing is
    /// rolled back and the target is NOT pinned: a fetch failure says something about
    /// the network or the cache, not about the closure, and it can be gone on the next
    /// tick. Only a failed activation or a failed health gate pins a target
    /// (`RejectedTarget`); a pin written for a transient fetch error would stop the
    /// machine from ever receiving the target it could not download once (the Elitebook
    /// on 2026-11-10: five truncated downloads of one NAR pinned a Home Manager target
    /// for hours).
    Realize,
    /// A refusal was routed to a reimage and the reimage could not be asked for: the
    /// configured command could not be spawned, it exited non-zero, the selected signed role
    /// has no artifact or image, or that role's actuator is not implemented.
    ///
    /// This is a `Failed` stage and not a second flavour of `Refused` on purpose. A plain
    /// refusal leaves the machine where it was with a route still open; this leaves it
    /// over its own ceiling with the ONLY remaining route broken -- the ratchet
    /// `docs/design.md` names, arrived at. The machine cannot activate in place (that is
    /// what produced the refusal) and cannot be replaced either, so nothing it does on its
    /// own schedule will change the answer. That deserves to be loud.
    Reimage,
    /// The `activate` adapter command did not exit zero, `currentPath` re-read afterward did
    /// not equal the target, or that observation failed after the actuator ran. Every ran
    /// but unaccepted actuator is rolled back even if `currentPath` looks unchanged, because
    /// profile and filesystem side effects can precede that marker. See `activate.rs`.
    Activate,
    /// A health-gate command could not be run at all (missing binary, bad path, no exec
    /// permission). Distinct from `HealthCheckFailed` on purpose -- see the module doc. The
    /// receiver does NOT roll back on this: a probe that never ran says nothing about
    /// whether the new closure is healthy, and rolling back healthy work because a
    /// health-check script had a typo is the incident this variant exists to stop. An active
    /// target is checked again on later ticks, so this failure cannot become
    /// `AlreadyCurrent` merely because the path stayed selected.
    HealthCheckUnavailable,
    /// A health-gate command ran and exited non-zero: the new closure is genuinely
    /// considered unhealthy. Rollback is attempted when this run activated the target. An
    /// already-current target is reported unhealthy without claiming this run changed it.
    HealthCheckFailed,
    /// The system target is healthy (or was already current), but the configured local
    /// actuator could not reconcile the exact boot-role artifact named by the signed
    /// manifest. The system activation is deliberately left in place: this failure says
    /// that boot durability is not yet converged, not that the running system is unhealthy.
    BootReconcile,
    /// A partial activation or health failure was followed by a rollback command that did
    /// not both exit zero and restore the exact pre-activation closure (or no rollback is
    /// configured). The most urgent `Failed` stage: the target is pinned, but the machine's
    /// userspace may still be only partly restored.
    Rollback,
}

/// Every value `Outcome::label` can return, in one place a caller can iterate.
///
/// `metrics.rs` needs this to emit a series for EVERY outcome on every run, not just the
/// one that happened -- see its module doc for the push-sink failure that requires it. A
/// missing entry here would silently mean an outcome no alert rule can ever match, so
/// `all_labels_are_the_wire_tags` below pins this list to the serialized form rather than
/// leaving the two to drift.
pub const OUTCOME_LABELS: [&str; 6] = [
    "converged",
    "alreadyCurrent",
    "refused",
    "held",
    "reimaged",
    "failed",
];

impl Outcome {
    /// This outcome's name, identical to the `outcome` tag `serialize` puts on the wire.
    /// Exposed so a monitoring exposition does not have to serialize an `Outcome` to JSON
    /// and dig the tag back out of it -- and so both spellings of the same fact come from
    /// one `match`, which is what stops a renamed variant from meaning two different things
    /// to two consumers.
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Converged { .. } => "converged",
            Outcome::AlreadyCurrent { .. } => "alreadyCurrent",
            Outcome::Refused { .. } => "refused",
            Outcome::Held { .. } => "held",
            Outcome::Reimaged { .. } => "reimaged",
            Outcome::Failed { .. } => "failed",
        }
    }

    /// A distinct exit code per top-level variant -- deliberately NOT the usual POSIX
    /// "0 means success, anything else means failure" scheme collapsed down to two buckets.
    /// The whole point of this type is that "did nothing," "succeeded," "correctly
    /// declined," and "was replaced" are different facts; collapsing them back together at
    /// the one place a shell script actually looks (the exit code) would silently undo
    /// everything the rest of this module does. Read the JSON on stdout (`serialize`) for
    /// the authoritative machine-readable answer; use `is_error` if you only want the
    /// coarse POSIX-style question answered honestly.
    ///
    /// A supervisor (e.g. a systemd unit) that wants "0 or nothing to alert on" behaviour
    /// for the non-`Failed` outcomes needs to list their codes in its own
    /// `SuccessExitStatus=` -- that configuration belongs to whoever wires this binary up,
    /// not to this library, which is exactly the "ceilings and policy are inputs, not
    /// opinions" rule the rest of this project follows. This repo's own systemd adapter
    /// (`modules/adapters/systemd-scheduling.nix`) is one such caller and lists `1 2 3 5`;
    /// without that, `AlreadyCurrent` -- the steady state of a converged fleet -- would put
    /// every receiver unit into `failed` on every tick, and a `Held` tick would look like a
    /// broken receiver instead of a guard that declined.
    pub fn exit_code(&self) -> u8 {
        match self {
            Outcome::Converged { .. } => 0,
            Outcome::AlreadyCurrent { .. } => 1,
            Outcome::Reimaged { .. } => 2,
            Outcome::Refused { .. } => 3,
            Outcome::Failed { .. } => 4,
            Outcome::Held { .. } => 5,
        }
    }

    /// The one question a caller that only wants POSIX-style success/failure should ask,
    /// instead of comparing `exit_code()` to zero -- because zero is not reserved for
    /// "nothing went wrong" here (see `exit_code`'s doc). Only `Failed` is ever an error:
    /// not `AlreadyCurrent` (there was nothing to do), not `Refused` (refusing was correct),
    /// not `Held` (holding was the guard working), not `Reimaged` (the machine was
    /// deliberately replaced).
    pub fn is_error(&self) -> bool {
        matches!(self, Outcome::Failed { .. })
    }

    /// The machine-readable form every run prints on stdout (see `main.rs`). Serialization
    /// of this type cannot fail -- every field is already an owned `String`, number, or one
    /// of this module's own enums -- so this returns a bare `String` rather than pushing a
    /// `Result` serde can never actually return an `Err` for onto every caller.
    pub fn serialize(&self) -> String {
        serde_json::to_string(self).expect("Outcome always serializes to JSON")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_is_not_an_error_exit() {
        let refused = Outcome::Refused {
            reason: RefusedReason::DeltaExceedsCeiling,
            bytes: 10,
            ceiling: 5,
        };
        assert!(
            !refused.is_error(),
            "refusing is correct behaviour, not a failure"
        );
        let failed = Outcome::Failed {
            stage: Stage::Delta,
            detail: "unrelated".to_string(),
        };
        assert!(failed.is_error());
        assert_ne!(
            refused.exit_code(),
            failed.exit_code(),
            "a refusal and a failure must not share an exit code"
        );
    }

    #[test]
    fn held_is_a_decline_not_an_error_and_names_its_reason() {
        let risky = Outcome::Held {
            units: vec!["k3s.service".to_string()],
            reason: HeldReason::RiskyUnits,
        };
        assert!(
            !risky.is_error(),
            "holding a risky activation is the guard working, not a failure"
        );
        assert_eq!(risky.exit_code(), 5);
        assert_ne!(
            risky.exit_code(),
            Outcome::Failed {
                stage: Stage::Activate,
                detail: "x".to_string(),
            }
            .exit_code(),
            "a hold and a failure must not share an exit code"
        );
        let json = risky.serialize();
        assert!(json.contains("\"outcome\":\"held\""));
        assert!(json.contains("\"units\":[\"k3s.service\"]"));
        assert!(json.contains("\"reason\":\"riskyUnits\""));

        let unavailable = Outcome::Held {
            units: Vec::new(),
            reason: HeldReason::PreflightUnavailable,
        };
        assert!(!unavailable.is_error());
        assert_ne!(
            risky, unavailable,
            "an unavailable preflight is not the same finding as a risky unit"
        );
        assert!(unavailable
            .serialize()
            .contains("\"reason\":\"preflightUnavailable\""));
    }

    #[test]
    fn probe_could_not_run_is_distinguishable_from_probe_failed() {
        let unavailable = Outcome::Failed {
            stage: Stage::HealthCheckUnavailable,
            detail: "exec: no such file or directory".to_string(),
        };
        let failed = Outcome::Failed {
            stage: Stage::HealthCheckFailed,
            detail: "exited 1".to_string(),
        };
        assert_ne!(
            unavailable, failed,
            "a broken probe and a genuinely unhealthy machine must not compare equal"
        );
        // The distinction must survive round-tripping through the wire format too --
        // encoded in the type, not just in an in-memory comparison a caller could bypass by
        // reading `detail` instead of `stage`.
        assert_ne!(unavailable.serialize(), failed.serialize());
        assert!(unavailable.serialize().contains("healthCheckUnavailable"));
        assert!(failed.serialize().contains("healthCheckFailed"));
    }

    #[test]
    fn exit_codes_are_distinct_per_variant() {
        let instances = [
            Outcome::Converged {
                from: "a".to_string(),
                to: "b".to_string(),
            },
            Outcome::AlreadyCurrent {
                rev: "a".to_string(),
            },
            Outcome::Reimaged {
                role: BootRole::Primary,
                artifact: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-primary".to_string(),
                image: "img".to_string(),
            },
            Outcome::Refused {
                reason: RefusedReason::DeltaExceedsCeiling,
                bytes: 1,
                ceiling: 0,
            },
            Outcome::Held {
                units: vec!["k3s.service".to_string()],
                reason: HeldReason::RiskyUnits,
            },
            Outcome::Failed {
                stage: Stage::Manifest,
                detail: "x".to_string(),
            },
        ];

        let mut codes: Vec<u8> = instances.iter().map(Outcome::exit_code).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(
            codes.len(),
            instances.len(),
            "expected {} distinct exit codes, one per variant, got {:?}",
            instances.len(),
            instances.iter().map(Outcome::exit_code).collect::<Vec<_>>()
        );
    }

    #[test]
    fn all_labels_are_the_wire_tags() {
        let one_of_each = [
            Outcome::Converged {
                from: "a".to_string(),
                to: "b".to_string(),
            },
            Outcome::AlreadyCurrent {
                rev: "a".to_string(),
            },
            Outcome::Refused {
                reason: RefusedReason::DeltaExceedsCeiling,
                bytes: 1,
                ceiling: 0,
            },
            Outcome::Held {
                units: vec!["k3s.service".to_string()],
                reason: HeldReason::PreflightUnavailable,
            },
            Outcome::Reimaged {
                role: BootRole::Primary,
                artifact: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-primary".to_string(),
                image: "img".to_string(),
            },
            Outcome::Failed {
                stage: Stage::Reimage,
                detail: "x".to_string(),
            },
        ];

        for outcome in &one_of_each {
            // The label must BE the serde tag, not merely resemble it: a metric labelled
            // `outcome="reimaged"` and a JSON line saying `"outcome":"replaced"` would send
            // an alert rule and a log grep looking for two different things.
            assert!(
                outcome
                    .serialize()
                    .contains(&format!("\"outcome\":\"{}\"", outcome.label())),
                "label {:?} is not the wire tag in {}",
                outcome.label(),
                outcome.serialize()
            );
            assert!(
                OUTCOME_LABELS.contains(&outcome.label()),
                "label {:?} is missing from OUTCOME_LABELS, so no metric series would ever \
                 exist for it",
                outcome.label()
            );
        }
        assert_eq!(
            OUTCOME_LABELS.len(),
            one_of_each.len(),
            "OUTCOME_LABELS must list every variant and nothing else"
        );
    }

    #[test]
    fn serialized_shape_is_internally_tagged_and_camel_case() {
        let converged = Outcome::Converged {
            from: "/nix/store/aaa-old".to_string(),
            to: "/nix/store/bbb-new".to_string(),
        };
        let json = converged.serialize();
        assert!(json.contains("\"outcome\":\"converged\""));
        assert!(json.contains("\"from\":\"/nix/store/aaa-old\""));
        assert!(json.contains("\"to\":\"/nix/store/bbb-new\""));
    }
}
