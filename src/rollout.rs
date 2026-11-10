//! Staged rollout ("rings"): one release delivered ring by ring, each ring opened only after
//! the previous one reported healthy on the exact artifact. The design and its rejected
//! alternatives are in `docs/rings.md`; this module is the mechanism.
//!
//! # No second signing path
//!
//! A ring is not a new kind of release. Promoting ring *k* is an ordinary partial promotion
//! of that ring's host/plane leaves onto the current stable channel -- the same compare-and-
//! swap, the same composition, the same signed release, journal record and atomic channel
//! move, under the same exclusive lock, with the same key (`release.rs`,
//! [`ReleaseStore::promote_locked`]). A host in a later ring simply keeps the leaf it already
//! has, because that is what the signed channel still says for it. Rings add *when* a
//! promotion happens, never *how* anything is signed or verified.
//!
//! # State is an append-only signed log
//!
//! What a rollout has done and decided is `rollouts/<id>/<seq>.json`: write-once, contiguous,
//! each record sealed with the release key exactly like the promotion journal. The state is
//! the fold of those records ([`RolloutState`]). A rollout record feeds a later signature (its
//! candidate leaves are signed into a release when their ring opens), so it is tamper-evident
//! like everything else that feeds one; a plain mutable state file would be a back door
//! around the verification the rest of the origin enforces.
//!
//! # Steps, not a daemon
//!
//! [`advance`] performs every transition that is due *now* and returns. Waiting (soak, a host
//! that has not reported yet) is not a state the process sits in: the caller runs the same
//! command again, which is already how the queue treats `promote`. Re-running is the resume,
//! crash recovery and idempotency story in one: every step re-derives its decision from the
//! log, the signed channel and the reports, and a step interrupted between promoting a ring
//! and logging it finds the ring already promoted ([`PromotionStatus::Unchanged`]) and logs it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};

use crate::atomicfile::write_atomic;
use crate::manifest::parse_signing_key;
use crate::outcome::{HeldReason, Outcome};
use crate::promote::{iso8601_utc, value_of, PromoteError, PromotionResult};
use crate::release::{
    check_request, digest_id, read, selection_already_present, write_immutable, DeploymentSet,
    PromotionError, PromotionOutcome, PromotionRequest, PromotionStatus, ReleaseHostEntry,
    ReleasePlaneEntry, ReleaseStore, SignedEnvelope,
};
use crate::report::{self, is_path_component, stage_rejects_target, Report};
use crate::verify_release::set_targets;

pub const ROLLOUT_RECORD_VERSION: u32 = 1;

/// `promote --rings` ended with the rollout waiting (soak, hosts yet to report): `EX_TEMPFAIL`.
/// Neither a failure nor a terminal result -- the caller keeps the request and runs it again.
pub const EXIT_WAITING: u8 = 75;

/// `promote --rings` ended with the rollout halted: it needs an operator (`rollout resume` or
/// `rollout abort`). Outside the `sysexits.h` range on purpose, so a supervisor can tell
/// "waiting" from "needs a human" by the code alone.
pub const EXIT_HALTED: u8 = 79;

/// The exit status for a rollout that is not finished.
pub fn exit_code(view: &RolloutView) -> u8 {
    if view.state == "halted" {
        EXIT_HALTED
    } else {
        EXIT_WAITING
    }
}

// ---------------------------------------------------------------------------------------
// Ring membership: an input, never a constant
// ---------------------------------------------------------------------------------------

/// One ring as the inventory exports it (`nix eval --json .#lib.inventory.rings`): rings in
/// rollout order, each with its soak time and its machines. `deadline` is optional in the file
/// because the inventory does not carry it yet; `--ring-deadline` fills the gap.
///
/// Unknown fields are tolerated: the inventory may grow fields this binary has not heard of,
/// and a rollout must not become impossible because an unrelated key appeared.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RingSpec {
    pub name: String,
    /// Seconds to keep watching a healthy ring before the next one opens.
    pub soak: u64,
    /// Seconds a ring may take to become fully healthy before the rollout halts.
    #[serde(default)]
    pub deadline: Option<u64>,
    pub machines: Vec<String>,
}

/// Parses and validates the ring file. Every problem is reported at once.
pub fn parse_rings(text: &str) -> Result<Vec<RingSpec>, Vec<String>> {
    let rings: Vec<RingSpec> = serde_json::from_str(text)
        .map_err(|e| vec![format!("ring file is not a list of rings: {}", e)])?;
    let mut problems = Vec::new();
    if rings.is_empty() {
        problems.push("ring file defines no ring".to_string());
    }
    let mut names = BTreeSet::new();
    let mut machines: BTreeMap<&str, &str> = BTreeMap::new();
    for ring in &rings {
        if !is_path_component(&ring.name) {
            problems.push(format!("ring name {:?} is not a safe name", ring.name));
        }
        if !names.insert(ring.name.as_str()) {
            problems.push(format!("ring {:?} is defined twice", ring.name));
        }
        if ring.deadline == Some(0) {
            problems.push(format!(
                "ring {:?}: deadline must be at least 1 second",
                ring.name
            ));
        }
        for machine in &ring.machines {
            if machine.trim().is_empty() {
                problems.push(format!("ring {:?} names an empty machine", ring.name));
            } else if let Some(first) = machines.insert(machine, &ring.name) {
                problems.push(format!(
                    "machine {:?} is in both ring {:?} and ring {:?}",
                    machine, first, ring.name
                ));
            }
        }
    }
    if problems.is_empty() {
        Ok(rings)
    } else {
        Err(problems)
    }
}

// ---------------------------------------------------------------------------------------
// The plan and the signed log
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PlannedRing {
    pub name: String,
    pub soak_seconds: u64,
    pub deadline_seconds: u64,
    /// Hosts of this ring that have at least one leaf to change, sorted.
    pub hosts: Vec<String>,
}

/// Everything a rollout needs that was true when it started. It is the first record of the
/// log, so later steps never re-read the ring file or the candidate file: membership and
/// timing are frozen at start, which is what makes a rollout reproducible and auditable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RolloutPlan {
    pub request_id: String,
    /// Where the terminal result of the originating request is written, by whoever drives the
    /// rollout to its end.
    pub result_file: String,
    /// The stable release the builder started from. The leaf compare-and-swap of every ring
    /// is evaluated against it.
    pub base: String,
    /// Identity of the request (base plus selected candidate leaves). Re-running the same
    /// request resumes this rollout; the same ID with different content is rejected.
    pub request_digest: String,
    /// The journal generation at which `base` was last the stable release when the rollout
    /// started: how recent the state this rollout was built against is. It is recorded here
    /// because it cannot be looked up later: a revert promotes `base` AGAIN, and the base's
    /// newest generation would then date the rollout at the revert, as newer than work that was
    /// built on the reverted state (`OpenClaims`). `None` only in a log written without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_generation: Option<u64>,
    pub published_at: String,
    /// Only the leaves that differ from `base`.
    pub candidates: BTreeMap<String, ReleaseHostEntry>,
    pub rings: Vec<PlannedRing>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Event {
    Started {
        plan: RolloutPlan,
    },
    StagePromoted {
        ring: usize,
        deployment_set_id: String,
        generation: u64,
    },
    GatePassed {
        ring: usize,
    },
    Halted {
        ring: usize,
        reason: String,
    },
    Resumed {
        ring: usize,
    },
    Completed {
        deployment_set_id: String,
    },
    Superseded {
        reason: String,
    },
    Aborted {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RolloutRecord {
    version: u32,
    rollout_id: String,
    seq: u64,
    /// UNIX seconds on the release service's clock.
    at: u64,
    event: Event,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotedStage {
    pub deployment_set_id: String,
    pub generation: u64,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Terminal {
    Completed { deployment_set_id: String },
    Superseded { reason: String },
    Aborted { reason: String },
}

/// The fold of a rollout's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloutState {
    pub plan: RolloutPlan,
    pub last_seq: u64,
    pub started_at: u64,
    /// One entry per ring promoted so far; ring `i` is `stages[i]`.
    pub stages: Vec<PromotedStage>,
    /// When the current ring was first observed fully healthy.
    pub gate_passed_at: Option<u64>,
    /// The instant the current ring's deadline counts from: its promotion, or the last resume.
    pub deadline_base: u64,
    /// Reports older than this (host clock) are not evidence. Set by `resume`.
    pub ignore_reports_before: u64,
    pub halted: Option<String>,
    pub terminal: Option<Terminal>,
}

impl RolloutState {
    fn new(plan: RolloutPlan, at: u64) -> Self {
        Self {
            plan,
            last_seq: 1,
            started_at: at,
            stages: Vec::new(),
            gate_passed_at: None,
            deadline_base: at,
            ignore_reports_before: 0,
            halted: None,
            terminal: None,
        }
    }

    pub fn label(&self) -> &'static str {
        match (&self.terminal, &self.halted) {
            (Some(Terminal::Completed { .. }), _) => "completed",
            (Some(Terminal::Superseded { .. }), _) => "superseded",
            (Some(Terminal::Aborted { .. }), _) => "aborted",
            (None, Some(_)) => "halted",
            (None, None) => "rolling-out",
        }
    }
}

/// Applies one verified record. Every ordering rule of the state machine is enforced here, so
/// a log that is validly signed but impossible (a ring opened without its predecessor's gate,
/// a record after the end) is refused rather than interpreted.
fn apply(state: Option<RolloutState>, record: RolloutRecord) -> Result<RolloutState, String> {
    let RolloutRecord { seq, at, event, .. } = record;
    let Some(mut state) = state else {
        return match event {
            Event::Started { plan } if seq == 1 => {
                if plan.rings.is_empty() {
                    return Err("plan has no ring".to_string());
                }
                for ring in &plan.rings {
                    if ring.hosts.is_empty() {
                        return Err(format!("ring {:?} has no host", ring.name));
                    }
                    if let Some(host) = ring
                        .hosts
                        .iter()
                        .find(|host| !plan.candidates.contains_key(*host))
                    {
                        return Err(format!(
                            "ring {:?} names host {:?} that has no candidate",
                            ring.name, host
                        ));
                    }
                }
                Ok(RolloutState::new(plan, at))
            }
            _ => Err("the first record must be `started` with sequence 1".to_string()),
        };
    };
    if state.terminal.is_some() {
        return Err(format!("record {} follows the end of the rollout", seq));
    }
    if seq != state.last_seq + 1 {
        return Err(format!(
            "record sequence {} does not follow {}",
            seq, state.last_seq
        ));
    }
    match event {
        Event::Started { .. } => return Err("rollout started twice".to_string()),
        Event::StagePromoted {
            ring,
            deployment_set_id,
            generation,
        } => {
            if state.halted.is_some() {
                return Err("a ring was opened while the rollout is halted".to_string());
            }
            if ring != state.stages.len() || ring >= state.plan.rings.len() {
                return Err(format!("ring {} is not the next ring to open", ring));
            }
            if ring > 0 && state.gate_passed_at.is_none() {
                return Err(format!(
                    "ring {} was opened before ring {} passed its gate",
                    ring,
                    ring - 1
                ));
            }
            state.stages.push(PromotedStage {
                deployment_set_id,
                generation,
                at,
            });
            state.gate_passed_at = None;
            state.deadline_base = at;
        }
        Event::GatePassed { ring } => {
            if state.halted.is_some()
                || state.stages.is_empty()
                || ring != state.stages.len() - 1
                || state.gate_passed_at.is_some()
            {
                return Err(format!("unexpected gate pass for ring {}", ring));
            }
            state.gate_passed_at = Some(at);
        }
        Event::Halted { reason, .. } => {
            if state.halted.is_some() {
                return Err("rollout halted twice".to_string());
            }
            state.halted = Some(reason);
        }
        Event::Resumed { .. } => {
            if state.halted.is_none() {
                return Err("resumed a rollout that is not halted".to_string());
            }
            state.halted = None;
            state.gate_passed_at = None;
            state.deadline_base = at;
            state.ignore_reports_before = at;
        }
        Event::Completed { deployment_set_id } => {
            if state.halted.is_some()
                || state.stages.len() != state.plan.rings.len()
                || state.gate_passed_at.is_none()
            {
                return Err("completed before every ring passed its gate".to_string());
            }
            state.terminal = Some(Terminal::Completed { deployment_set_id });
        }
        Event::Superseded { reason } => state.terminal = Some(Terminal::Superseded { reason }),
        Event::Aborted { reason } => state.terminal = Some(Terminal::Aborted { reason }),
    }
    state.last_seq = seq;
    Ok(state)
}

/// How a log is verified: with the signing key inside the trusted boundary (every writer),
/// or with the public key for read-only inspection (`rollout status`).
pub enum Trust<'a> {
    Signing(&'a SigningKey),
    Public(&'a str),
}

impl Trust<'_> {
    fn open_record(&self, bytes: &[u8]) -> Result<RolloutRecord, String> {
        let envelope = SignedEnvelope::parse(bytes)?;
        match self {
            Trust::Signing(key) => envelope.open_with_signing_key(key),
            Trust::Public(public) => envelope.open(public),
        }
    }
}

fn rollout_dir(rollouts: &Path, id: &str) -> PathBuf {
    rollouts.join(id)
}

fn record_path(rollouts: &Path, id: &str, seq: u64) -> PathBuf {
    rollout_dir(rollouts, id).join(format!("{:020}.json", seq))
}

/// Reads and verifies the whole log of one rollout.
pub fn load_state(
    rollouts: &Path,
    id: &str,
    trust: &Trust<'_>,
) -> Result<RolloutState, PromotionError> {
    let dir = rollout_dir(rollouts, id);
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| PromotionError::Io(dir.clone(), e.to_string()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|v| v.to_str()) == Some("json"))
        .collect();
    paths.sort();
    let mut state: Option<RolloutState> = None;
    for path in paths {
        let bytes = read(&path)?;
        let record = trust
            .open_record(&bytes)
            .map_err(|e| PromotionError::Trust(path.clone(), e))?;
        if record.version != ROLLOUT_RECORD_VERSION || record.rollout_id != id {
            return Err(PromotionError::Trust(
                path,
                "record belongs to another rollout or an unsupported version".to_string(),
            ));
        }
        if path != record_path(rollouts, id, record.seq) {
            return Err(PromotionError::Trust(
                path,
                "signed record sequence does not match its file name".to_string(),
            ));
        }
        state = Some(apply(state, record).map_err(|e| PromotionError::Trust(path, e))?);
    }
    state.ok_or_else(|| PromotionError::Trust(dir, "rollout has no records".to_string()))
}

// ---------------------------------------------------------------------------------------
// The gate: what a report is worth
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Fresh evidence that the host is healthy on exactly this artifact.
    Healthy,
    /// No usable evidence yet. Waiting is the right answer, up to the deadline.
    Pending(String),
    /// The host has definitively not accepted this artifact. Waiting cannot fix it.
    Failed(String),
}

/// Judges one leaf from the host's latest report. Pure.
///
/// A report only counts when it names the exact artifact (store path and closure digest) of
/// the leaf: that is what separates "healthy on this release" from "healthy on whatever it ran
/// before", and it makes ordering against the service clock unnecessary.
pub fn verdict(
    leaf: &ReleasePlaneEntry,
    loaded: Result<Option<Report>, String>,
    ignore_before: u64,
) -> Verdict {
    let report = match loaded {
        Err(error) => return Verdict::Pending(format!("unusable report: {}", error)),
        Ok(None) => return Verdict::Pending("has not reported".to_string()),
        Ok(Some(report)) => report,
    };
    if report.reported_at < ignore_before {
        return Verdict::Pending("last report predates the most recent resume".to_string());
    }
    let wanted = &leaf.artifact;
    if report.target.as_deref() != Some(wanted.target.as_str())
        || report.closure_digest.as_deref() != Some(wanted.closure_digest.as_str())
    {
        return Verdict::Pending(format!(
            "last report is about {}, not this artifact",
            report.target.as_deref().unwrap_or("no verified target")
        ));
    }
    match &report.outcome {
        Outcome::Converged { to, .. } if *to == wanted.target => Verdict::Healthy,
        Outcome::AlreadyCurrent { rev } if *rev == wanted.target => Verdict::Healthy,
        Outcome::Converged { .. } | Outcome::AlreadyCurrent { .. } => {
            Verdict::Pending("report names this artifact but a different current path".to_string())
        }
        Outcome::Refused { bytes, ceiling, .. } => Verdict::Failed(format!(
            "refused: delta of {} bytes exceeds its ceiling of {}",
            bytes, ceiling
        )),
        // A hold is neither healthy nor a failed artifact. It stays pending so the ring
        // cannot open on an unactivated host, while the next receiver tick gets another
        // chance to clear it.
        Outcome::Held { units, reason } => Verdict::Pending(match reason {
            HeldReason::RiskyUnits => format!("held: would disturb {}", units.join(", ")),
            HeldReason::PreflightUnavailable => "held: preflight unavailable".to_string(),
            HeldReason::Guard => "held: the node's own guard declined".to_string(),
        }),
        Outcome::Reimaged { .. } => Verdict::Pending("replacement requested".to_string()),
        Outcome::Failed { stage, detail } if stage_rejects_target(*stage) => {
            Verdict::Failed(format!("{:?}: {}", stage, detail))
        }
        Outcome::Failed { stage, detail } => Verdict::Pending(format!("{:?}: {}", stage, detail)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub host: String,
    pub plane: String,
    pub verdict: Verdict,
}

fn ring_leaves(plan: &RolloutPlan, ring: usize) -> Vec<(&str, &str, &ReleasePlaneEntry)> {
    let mut leaves = Vec::new();
    for host in &plan.rings[ring].hosts {
        for (plane, leaf) in &plan.candidates[host].planes {
            leaves.push((host.as_str(), plane.as_str(), leaf));
        }
    }
    leaves
}

/// The verdict on every leaf of ring `ring`, from the reports as they are NOW.
///
/// This reads the reports directory, which an intake writes and the release service does not
/// control. It is called under the promotion lock, once per decision, and that is the point:
/// the lock can be waited for a long time, and a report filed meanwhile (a rollback) must
/// count. The read cannot stall the lock: [`report::load`] never follows a symbolic link, never
/// blocks on a FIFO or device, and reads at most a bounded number of bytes.
fn gather(state: &RolloutState, ring: usize, reports_dir: &Path) -> Vec<Member> {
    ring_leaves(&state.plan, ring)
        .into_iter()
        .map(|(host, plane, leaf)| Member {
            host: host.to_string(),
            plane: plane.to_string(),
            verdict: verdict(
                leaf,
                report::load(reports_dir, host, plane),
                state.ignore_reports_before,
            ),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// Open the next ring (the first one, or the one after a cleared gate).
    PromoteNext,
    /// Every member is healthy for the first time: start the soak.
    RecordGatePassed,
    Wait,
    Halt(String),
    Complete,
}

fn describe(members: &[Member], pick: impl Fn(&Verdict) -> Option<&String>) -> String {
    members
        .iter()
        .filter_map(|m| pick(&m.verdict).map(|why| format!("{}/{} ({})", m.host, m.plane, why)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The whole gate/soak/deadline policy, as one pure function of the log, the evidence and the
/// clock.
///
/// ```text
/// any member Failed ............................ halt, immediately, at any time
/// not yet gated:  all Healthy .................. record the gate pass (soak starts now)
///                 deadline passed .............. halt
/// gated:          soak not over ................ wait (a Failed member still halts above)
///                 soak over, all Healthy ....... open the next ring / complete
///                 soak over, not all Healthy ... wait, until deadline after the soak, then halt
/// ```
///
/// Soak runs from the first moment every member was seen healthy, not from the promotion:
/// receivers poll every few minutes, so a soak counted from promotion would be spent waiting
/// for hosts to even start and would watch nothing.
fn decide(state: &RolloutState, members: &[Member], now: u64) -> Decision {
    if state.stages.is_empty() {
        return Decision::PromoteNext;
    }
    let ring = &state.plan.rings[state.stages.len() - 1];
    let failed = describe(members, |v| match v {
        Verdict::Failed(why) => Some(why),
        _ => None,
    });
    if !failed.is_empty() {
        return Decision::Halt(format!("ring {}: rejected by {}", ring.name, failed));
    }
    let all_healthy = members.iter().all(|m| m.verdict == Verdict::Healthy);
    let overdue = |since: u64| now > since.saturating_add(ring.deadline_seconds);
    let pending = || {
        describe(members, |v| match v {
            Verdict::Pending(why) => Some(why),
            _ => None,
        })
    };
    let Some(gated_at) = state.gate_passed_at else {
        return if all_healthy {
            Decision::RecordGatePassed
        } else if overdue(state.deadline_base) {
            Decision::Halt(format!(
                "ring {}: not healthy within {}s: {}",
                ring.name,
                ring.deadline_seconds,
                pending()
            ))
        } else {
            Decision::Wait
        };
    };
    let soak_over = gated_at.saturating_add(ring.soak_seconds);
    if now < soak_over {
        Decision::Wait
    } else if all_healthy {
        if state.stages.len() < state.plan.rings.len() {
            Decision::PromoteNext
        } else {
            Decision::Complete
        }
    } else if overdue(soak_over) {
        Decision::Halt(format!(
            "ring {}: no longer healthy {}s after its soak: {}",
            ring.name,
            ring.deadline_seconds,
            pending()
        ))
    } else {
        Decision::Wait
    }
}

// ---------------------------------------------------------------------------------------
// Views: what the operator and the queue see
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberView {
    pub host: String,
    pub plane: String,
    pub verdict: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RingView {
    pub name: String,
    /// `pending` (not opened), `gating` (opened, waiting for health), `soaking` (healthy,
    /// watching), `cleared` (done), or `halted`.
    pub phase: &'static str,
    pub hosts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_set_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// UNIX seconds: when the soak ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub soak_until: Option<u64>,
    /// UNIX seconds: when the ring is declared late.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RolloutView {
    pub rollout_id: String,
    /// `rolling-out`, `halted`, `completed`, `superseded` or `aborted`.
    pub state: &'static str,
    pub base: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub rings: Vec<RingView>,
    /// Store roots of candidates that are in no signed release yet. A queue must keep its GC
    /// roots for these until the rollout ends: cache retention that follows only signed
    /// releases would otherwise collect the later rings' closures.
    pub pending_targets: Vec<String>,
}

impl RolloutView {
    pub fn serialize(&self) -> String {
        serde_json::to_string(self).expect("RolloutView always serializes")
    }
}

fn view(state: &RolloutState, members: &[Member], id: &str) -> RolloutView {
    let plan = &state.plan;
    let opened = state.stages.len();
    let current = opened.checked_sub(1);
    let mut rings = Vec::new();
    for (index, ring) in plan.rings.iter().enumerate() {
        let is_current = Some(index) == current;
        let phase = if index >= opened {
            "pending"
        } else if matches!(state.terminal, Some(Terminal::Completed { .. })) || !is_current {
            "cleared"
        } else if state.halted.is_some() {
            "halted"
        } else if state.gate_passed_at.is_some() {
            "soaking"
        } else {
            "gating"
        };
        let mut view = RingView {
            name: ring.name.clone(),
            phase,
            hosts: ring.hosts.clone(),
            deployment_set_id: state.stages.get(index).map(|s| s.deployment_set_id.clone()),
            generation: state.stages.get(index).map(|s| s.generation),
            soak_until: None,
            deadline_at: None,
            members: Vec::new(),
        };
        if is_current && state.terminal.is_none() {
            view.soak_until = state
                .gate_passed_at
                .map(|gated| gated.saturating_add(ring.soak_seconds));
            view.deadline_at = Some(state.deadline_base.saturating_add(ring.deadline_seconds));
            view.members = members
                .iter()
                .map(|m| MemberView {
                    host: m.host.clone(),
                    plane: m.plane.clone(),
                    verdict: match m.verdict {
                        Verdict::Healthy => "healthy",
                        Verdict::Pending(_) => "pending",
                        Verdict::Failed(_) => "failed",
                    },
                    detail: match &m.verdict {
                        Verdict::Healthy => None,
                        Verdict::Pending(why) | Verdict::Failed(why) => Some(why.clone()),
                    },
                })
                .collect();
        }
        rings.push(view);
    }
    let reason = match (&state.terminal, &state.halted) {
        (Some(Terminal::Superseded { reason }), _) | (Some(Terminal::Aborted { reason }), _) => {
            Some(reason.clone())
        }
        (None, Some(reason)) => Some(reason.clone()),
        _ => None,
    };
    let pending_hosts: Vec<&ReleaseHostEntry> = if state.terminal.is_some() {
        Vec::new()
    } else {
        plan.rings[opened.min(plan.rings.len())..]
            .iter()
            .flat_map(|ring| ring.hosts.iter().map(|host| &plan.candidates[host]))
            .collect()
    };
    RolloutView {
        rollout_id: id.to_string(),
        state: state.label(),
        base: plan.base.clone(),
        reason,
        rings,
        pending_targets: set_targets(pending_hosts).into_iter().collect(),
    }
}

/// The request's terminal outcome once the rollout is over. The four existing statuses are
/// kept as they are -- a queue that matches them exhaustively must not meet a fifth -- and the
/// ring-specific facts travel in [`RolloutView`] next to it.
fn terminal_outcome(state: &RolloutState) -> Option<PromotionOutcome> {
    let rings = state
        .plan
        .rings
        .iter()
        .map(|r| r.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    match state.terminal.as_ref()? {
        Terminal::Completed { deployment_set_id } => Some(PromotionOutcome {
            status: PromotionStatus::Promoted,
            deployment_set_id: Some(deployment_set_id.clone()),
            previous_deployment_set_id: Some(state.plan.base.clone()),
            generation: state.stages.last().map(|s| s.generation),
            details: vec![format!("staged rollout completed through rings: {}", rings)],
        }),
        Terminal::Superseded { reason } => Some(PromotionOutcome {
            status: PromotionStatus::Superseded,
            deployment_set_id: None,
            previous_deployment_set_id: None,
            generation: None,
            details: vec![format!("staged rollout superseded: {}", reason)],
        }),
        // An operator abort is not a builder fault (`rejected`) and not a promotion; to a queue
        // it is work that will not happen, which is what `superseded` already means.
        Terminal::Aborted { reason } => Some(PromotionOutcome {
            status: PromotionStatus::Superseded,
            deployment_set_id: None,
            previous_deployment_set_id: None,
            generation: None,
            details: vec![format!("staged rollout aborted: {}", reason)],
        }),
    }
}

// ---------------------------------------------------------------------------------------
// The engine
// ---------------------------------------------------------------------------------------

pub struct StepContext<'a> {
    pub key_name: &'a str,
    pub key: &'a SigningKey,
    pub reports_dir: &'a Path,
    pub now: u64,
}

/// Where a request ends up after a step.
pub enum RolloutOutcome {
    /// The request is terminal: write its result file. `rollout` is present when a rollout
    /// existed (it carries which rings were opened).
    Done {
        outcome: PromotionOutcome,
        rollout: Option<RolloutView>,
    },
    /// The rollout is waiting or halted. No result file: the request is not finished, and the
    /// queue must keep its descriptor and GC roots.
    Open(RolloutView),
}

/// A parsed ring file, or every problem found in it. A ring file that failed to validate
/// becomes a rejected request, not an infrastructure error: it is a well-formed request with a
/// bad input.
pub type RingInput = Result<Vec<RingSpec>, Vec<String>>;

pub struct StartInput<'a> {
    pub request: &'a PromotionRequest,
    pub request_id: &'a str,
    pub result_file: &'a Path,
    /// Reads and parses the ring file. Called only when a NEW rollout is planned: the plan is
    /// frozen into the first record of the log, so a request that already started a rollout
    /// never consults the ring file again (it may have been regenerated, or be gone).
    pub rings: &'a dyn Fn() -> Result<RingInput, PromoteError>,
    pub default_deadline: Option<u64>,
}

fn rejected(previous: Option<String>, details: Vec<String>) -> RolloutOutcome {
    RolloutOutcome::Done {
        outcome: PromotionOutcome {
            status: PromotionStatus::Rejected,
            deployment_set_id: None,
            previous_deployment_set_id: previous,
            generation: None,
            details,
        },
        rollout: None,
    }
}

fn leaf<'a>(set: &'a DeploymentSet, host: &str, plane: &str) -> Option<&'a ReleasePlaneEntry> {
    set.hosts.get(host).and_then(|h| h.planes.get(plane))
}

fn request_digest(
    expected_base: &str,
    candidates: &DeploymentSet,
    selected: &BTreeSet<(String, String)>,
) -> String {
    let mut leaves: BTreeMap<&str, BTreeMap<&str, &ReleasePlaneEntry>> = BTreeMap::new();
    for (host, plane) in selected {
        leaves
            .entry(host)
            .or_default()
            .insert(plane, &candidates.hosts[host].planes[plane]);
    }
    digest_id(&serde_json::to_vec(&(expected_base, leaves)).expect("request digest serializes"))
}

/// Starts a rollout, or resumes it when the same request is presented again. This is what
/// `nixdeploy promote --rings` runs.
///
/// The request ID names the rollout, so the ID is looked up before anything else: a request
/// that already started one IS that rollout and only steps it. Nothing the caller presents
/// afterwards (a regenerated ring file, an invalid or different candidate set) can change the
/// plan, and nothing can end it by writing a result for it. A re-presented request whose
/// candidates do not match is an infrastructure error with no result, never a terminal
/// `rejected`: a result file is what tells the queue the request is finished, and a rejection
/// written into an open rollout's slot would release its descriptor and GC roots while the
/// rollout carries on.
pub fn start(
    store: &ReleaseStore,
    input: &StartInput<'_>,
    ctx: &StepContext<'_>,
) -> Result<RolloutOutcome, PromoteError> {
    let locked = store.lock_and_recover(ctx.key)?;
    let store = locked.store;
    let request = input.request;
    let rollouts = store.rollouts_dir();
    let trust = Trust::Signing(ctx.key);

    if is_path_component(input.request_id) && has_records(&rollout_dir(&rollouts, input.request_id))
    {
        let state = load_state(&rollouts, input.request_id, &trust)?;
        let (candidate_set, problems, selected) = check_request(request);
        let presented = match (problems.is_empty(), request.expected_base.as_deref()) {
            (true, Some(base)) => Some(request_digest(base, &candidate_set, &selected)),
            _ => None,
        };
        if presented.as_deref() != Some(state.plan.request_digest.as_str()) {
            return Err(PromoteError::Promote(format!(
                "request ID {:?} already names a rollout of a different candidate set; the \
                 rollout was left alone and no result was written",
                input.request_id
            )));
        }
        return Ok(step(store, ctx, input.request_id, state)?);
    }

    let current = store.read_current_with_key(ctx.key)?;
    let current_id = current
        .as_ref()
        .map(|(_, doc)| doc.deployment_set_id.clone());

    let (candidate_set, mut problems, selected) = check_request(request);
    if request.expected_base.is_none() {
        problems.push(
            "a staged rollout composes onto an existing stable release: pass its ID as the \
             expected base (bootstrap the first release with a plain promote)"
                .to_string(),
        );
    }
    if !is_path_component(input.request_id) {
        problems.push(format!(
            "request ID {:?} cannot name a rollout (letters, digits, '.', '_' and '-' only)",
            input.request_id
        ));
    }
    let rings = match (input.rings)()? {
        Ok(rings) => rings,
        Err(ring_problems) => {
            problems.extend(ring_problems);
            Vec::new()
        }
    };
    if !problems.is_empty() {
        return Ok(rejected(current_id, problems));
    }
    let expected_base = request.expected_base.as_deref().expect("checked above");
    let digest = request_digest(expected_base, &candidate_set, &selected);

    let Some((_, current_doc)) = current else {
        return Ok(rejected(
            None,
            vec!["a staged rollout needs an existing stable release".to_string()],
        ));
    };
    // The base is what every ring's leaf compare-and-swap is evaluated against. It must be
    // present and trusted; its absence is an infrastructure error (retryable), exactly like
    // the missing expected release of a stale partial promotion.
    let base = store.read_release_with_key(expected_base, ctx.key)?;

    if selection_already_present(
        Some(&current_doc.deployment_set),
        &candidate_set,
        &selected,
        false,
    ) {
        return Ok(RolloutOutcome::Done {
            outcome: PromotionOutcome {
                status: PromotionStatus::Unchanged,
                deployment_set_id: current_id.clone(),
                previous_deployment_set_id: current_id,
                generation: store.latest_generation(ctx.key)?,
                details: vec!["candidate is already the stable deployment set".to_string()],
            },
            rollout: None,
        });
    }
    // A rollout that is still open has its planned leaves reserved, including the rings it has
    // not opened yet (which the compare-and-swap below cannot see, because stable still
    // carries the base's value there). A request built against that rollout's base or an older
    // one is the older work, and the newest wins, exactly as it does when the same two
    // requests are promoted all at once.
    if let Some(detail) = claimed_by_open_rollout(store, ctx.key, Some(expected_base), &selected)? {
        return Ok(RolloutOutcome::Done {
            outcome: PromotionOutcome {
                status: PromotionStatus::Superseded,
                deployment_set_id: None,
                previous_deployment_set_id: current_id,
                generation: None,
                details: vec![detail],
            },
            rollout: None,
        });
    }
    // Same rule as a stale partial promotion: the request may proceed from a newer stable only
    // while every leaf it selected is exactly as it was in the base it was built against.
    if let Some((host, plane)) = selected.iter().find(|(host, plane)| {
        leaf(&current_doc.deployment_set, host, plane) != leaf(&base.deployment_set, host, plane)
    }) {
        return Ok(RolloutOutcome::Done {
            outcome: PromotionOutcome {
                status: PromotionStatus::Superseded,
                deployment_set_id: None,
                previous_deployment_set_id: current_id,
                generation: None,
                details: vec![format!(
                    "host {:?} plane {:?} changed since base {}",
                    host, plane, expected_base
                )],
            },
            rollout: None,
        });
    }

    // Only leaves that differ from the base are rolled out; the rest are already what they
    // should be and have nothing to prove.
    let mut changed: BTreeMap<String, ReleaseHostEntry> = BTreeMap::new();
    for (host, plane) in &selected {
        let candidate = &candidate_set.hosts[host].planes[plane];
        if leaf(&base.deployment_set, host, plane) != Some(candidate) {
            changed
                .entry(host.clone())
                .or_insert_with(|| ReleaseHostEntry {
                    planes: BTreeMap::new(),
                })
                .planes
                .insert(plane.clone(), candidate.clone());
        }
    }

    let mut planned = Vec::new();
    let mut plan_problems = Vec::new();
    for ring in &rings {
        let mut hosts: Vec<String> = ring
            .machines
            .iter()
            .filter(|machine| changed.contains_key(*machine))
            .cloned()
            .collect();
        if hosts.is_empty() {
            continue;
        }
        hosts.sort();
        let Some(deadline) = ring.deadline.or(input.default_deadline) else {
            plan_problems.push(format!(
                "ring {:?} has no gate deadline: set `deadline` in the ring file or pass \
                 --ring-deadline",
                ring.name
            ));
            continue;
        };
        if deadline == 0 {
            plan_problems.push(format!(
                "ring {:?}: deadline must be at least 1 second",
                ring.name
            ));
            continue;
        }
        planned.push(PlannedRing {
            name: ring.name.clone(),
            soak_seconds: ring.soak,
            deadline_seconds: deadline,
            hosts,
        });
    }
    let placed: BTreeSet<&str> = rings
        .iter()
        .flat_map(|ring| ring.machines.iter().map(String::as_str))
        .collect();
    for host in changed.keys() {
        if !placed.contains(host.as_str()) {
            plan_problems.push(format!(
                "host {:?} is in no ring; a staged rollout will not guess where it belongs",
                host
            ));
        }
    }
    if !plan_problems.is_empty() {
        return Ok(rejected(current_id, plan_problems));
    }

    let base_generation = store
        .newest_generations(ctx.key)?
        .get(expected_base)
        .copied()
        .unwrap_or(0);
    let plan = RolloutPlan {
        request_id: input.request_id.to_string(),
        result_file: input.result_file.display().to_string(),
        base: expected_base.to_string(),
        request_digest: digest,
        base_generation: Some(base_generation),
        published_at: request.published_at.clone(),
        candidates: changed,
        rings: planned,
    };
    append(
        &rollouts,
        input.request_id,
        1,
        ctx,
        Event::Started { plan: plan.clone() },
    )?;
    Ok(step(
        store,
        ctx,
        input.request_id,
        RolloutState::new(plan, ctx.now),
    )?)
}

/// Writes record `seq` of rollout `id`. The record file is the only thing that makes a
/// rollout exist (see [`has_records`]): the directory is created first, and a process that dies
/// between the two leaves an empty directory, which is not a rollout and never wedges the ID.
fn append(
    rollouts: &Path,
    id: &str,
    seq: u64,
    ctx: &StepContext<'_>,
    event: Event,
) -> Result<(), PromotionError> {
    let dir = rollout_dir(rollouts, id);
    fs::create_dir_all(&dir).map_err(|e| PromotionError::Io(dir.clone(), e.to_string()))?;
    let record = RolloutRecord {
        version: ROLLOUT_RECORD_VERSION,
        rollout_id: id.to_string(),
        seq,
        at: ctx.now,
        event,
    };
    let bytes = SignedEnvelope::seal(&record, ctx.key_name, ctx.key).canonical_bytes();
    write_immutable(&record_path(rollouts, id, seq), &bytes, 0o644)
}

/// Appends `event` and returns the new state. The state is folded through the same [`apply`]
/// that verification uses, so a transition the log would refuse is never written.
fn record(
    store: &ReleaseStore,
    ctx: &StepContext<'_>,
    state: RolloutState,
    event: Event,
) -> Result<RolloutState, PromotionError> {
    let rollouts = store.rollouts_dir();
    let id = state.plan.request_id.clone();
    let seq = state.last_seq + 1;
    let folded = apply(
        Some(state),
        RolloutRecord {
            version: ROLLOUT_RECORD_VERSION,
            rollout_id: id.clone(),
            seq,
            at: ctx.now,
            event: event.clone(),
        },
    )
    .map_err(|e| PromotionError::Trust(rollout_dir(&rollouts, &id), e))?;
    append(&rollouts, &id, seq, ctx, event)?;
    Ok(folded)
}

// ---------------------------------------------------------------------------------------
// Open rollouts reserve their leaves
// ---------------------------------------------------------------------------------------

/// Whether `dir` holds at least one rollout record. A directory without one is not a rollout:
/// it is what a crash between creating the directory and writing the first record leaves.
fn has_records(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                entry.path().extension().and_then(|v| v.to_str()) == Some("json")
                    && entry.path().is_file()
            })
        })
        .unwrap_or(false)
}

/// One rollout that has not ended, and the leaves it plans to change.
struct Claim {
    id: String,
    /// How recent the state it was built against is: the generation recorded in its own plan
    /// when it started (see [`RolloutPlan::base_generation`]).
    base_generation: u64,
    leaves: BTreeSet<(String, String)>,
}

/// Every rollout that still owns its leaves (rolling out or halted) except `except`, with the
/// journal generations needed to order them.
///
/// A rollout that the next step would end as overtaken ([`lost_leaves`]) owns nothing: it is
/// already dead, and a reservation held for it would only cost the live work its leaves. The
/// request would end `superseded`, which is final -- the queue drops it -- for the sake of a
/// rollout that is about to end anyway. This is what happens after an operator reverts the
/// fleet to a rollout's base without aborting the rollout.
struct OpenClaims {
    generations: BTreeMap<String, u64>,
    claims: Vec<Claim>,
}

impl OpenClaims {
    fn read(
        store: &ReleaseStore,
        key: &SigningKey,
        except: Option<&str>,
    ) -> Result<Self, PromotionError> {
        let rollouts = store.rollouts_dir();
        let mut states = Vec::new();
        let current = store.read_current_with_key(key)?;
        for id in open_rollouts(store)? {
            if Some(id.as_str()) == except {
                continue;
            }
            // A log that cannot be verified claims nothing: `advance` and `status` report it,
            // and it must not freeze every other promotion. (Removing or truncating a log is
            // the residual risk documented in `docs/rings.md`.) The same goes for a base
            // release that cannot be read.
            let Ok(state) = load_state(&rollouts, &id, &Trust::Signing(key)) else {
                continue;
            };
            if state.terminal.is_some() {
                continue;
            }
            let Some((_, current)) = &current else {
                continue;
            };
            let Ok(base) = store.read_release_with_key(&state.plan.base, key) else {
                continue;
            };
            if lost_leaves(&state, &current.deployment_set, &base.deployment_set).is_some() {
                continue;
            }
            states.push((id, state));
        }
        let generations = if states.is_empty() {
            BTreeMap::new()
        } else {
            store.newest_generations(key)?
        };
        let claims = states
            .into_iter()
            .map(|(id, state)| Claim {
                base_generation: state_date(&state.plan, &generations),
                leaves: state
                    .plan
                    .candidates
                    .iter()
                    .flat_map(|(host, entry)| {
                        entry
                            .planes
                            .keys()
                            .map(move |plane| (host.clone(), plane.clone()))
                    })
                    .collect(),
                id,
            })
            .collect();
        Ok(Self {
            generations,
            claims,
        })
    }

    /// Position of a release in the journal; unknown or absent counts as the oldest.
    fn generation_of(&self, id: Option<&str>) -> u64 {
        id.and_then(|id| self.generations.get(id))
            .copied()
            .unwrap_or(0)
    }
}

/// How recent the state a rollout was built against is. Taken from the rollout's own signed
/// plan, never from where its base sits in the journal today: promoting the base again (a
/// revert) moves the base's newest generation, and a rollout must not look newer than the
/// work that was built after the revert. A plan without the number (a log written before it
/// existed) falls back to the journal.
fn state_date(plan: &RolloutPlan, generations: &BTreeMap<String, u64>) -> u64 {
    plan.base_generation
        .unwrap_or_else(|| generations.get(&plan.base).copied().unwrap_or(0))
}

/// Why a request that selects `selected`, built against `expected_base`, must not proceed while
/// a rollout is open, if that is the case.
///
/// While a rollout is open, every leaf it plans counts as taken, including those of rings it
/// has not opened yet, which still carry the base's value in stable and so look free to the
/// leaf compare-and-swap. A request built against that rollout's base or an older release is
/// the older work and loses the contested leaves: the newest wins, as it does when the same two
/// requests are promoted all at once. A request built against a newer release (it saw the
/// rollout's opened rings) is the newer work and proceeds; the rollout then ends at its next
/// step. "Newer" is measured against the age recorded in the rollout's own plan, and a rollout
/// that its next step would end anyway reserves nothing (see [`OpenClaims`]).
fn claimed_by_open_rollout(
    store: &ReleaseStore,
    key: &SigningKey,
    expected_base: Option<&str>,
    selected: &BTreeSet<(String, String)>,
) -> Result<Option<String>, PromotionError> {
    if selected.is_empty() {
        return Ok(None);
    }
    let open = OpenClaims::read(store, key, None)?;
    let mine = open.generation_of(expected_base);
    for claim in &open.claims {
        if mine > claim.base_generation {
            continue;
        }
        if let Some((host, plane)) = claim.leaves.intersection(selected).next() {
            return Ok(Some(format!(
                "host {:?} plane {:?} is planned by the open rollout {:?}, which was started \
                 from the same or a newer release: the newest work wins",
                host, plane, claim.id
            )));
        }
    }
    Ok(None)
}

/// The all-at-once promotion (no `--rings`) that respects open rollouts: the same transaction
/// as [`ReleaseStore::promote`], plus the reservation described at [`claimed_by_open_rollout`].
/// An origin that never ran a staged rollout has no rollout directory and takes exactly the
/// path it always took.
pub fn promote_unstaged(
    store: &ReleaseStore,
    request: &PromotionRequest,
    key_name: &str,
    key: &SigningKey,
) -> Result<PromotionOutcome, PromotionError> {
    let locked = store.lock_and_recover(key)?;
    let store = locked.store;
    let (candidate_set, problems, selected) = check_request(request);
    if problems.is_empty() && store.rollouts_dir().exists() {
        let current = store.read_current_with_key(key)?;
        let full = request.hosts.is_empty() && request.planes.is_empty();
        // A retry of work that already landed stays `unchanged`, whatever is open now.
        let landed = selection_already_present(
            current.as_ref().map(|(_, doc)| &doc.deployment_set),
            &candidate_set,
            &selected,
            full,
        );
        if !landed {
            if let Some(detail) =
                claimed_by_open_rollout(store, key, request.expected_base.as_deref(), &selected)?
            {
                return Ok(PromotionOutcome {
                    status: PromotionStatus::Superseded,
                    deployment_set_id: None,
                    previous_deployment_set_id: current.map(|(_, doc)| doc.deployment_set_id),
                    generation: None,
                    details: vec![detail],
                });
            }
        }
    }
    store.promote_locked(request, key_name, key)
}

/// Why this rollout no longer owns its leaves, if it does not.
///
///   * rings already opened must still carry the rollout's candidate leaves;
///   * rings further ahead must still carry the base's leaves;
///   * the next ring to open may carry either, but not a mixture: all base is the normal
///     case, all candidate means a promotion landed that a crash kept out of the log (the
///     step logs it, see [`promote_ring`]). Anything else was done by someone else.
///
/// Checking the next ring here, rather than leaving it to its own promotion's compare-and-
/// swap, ends a doomed rollout now instead of after a soak that no longer protects anything.
/// Pure: `current` and `base` are the stable channel and the rollout's base release.
fn lost_leaves(
    state: &RolloutState,
    current: &DeploymentSet,
    base: &DeploymentSet,
) -> Option<String> {
    let opened = state.stages.len();
    for (index, ring) in state.plan.rings.iter().enumerate() {
        let mut all_candidate = true;
        let mut all_base = true;
        let mut first_foreign = None;
        for host in &ring.hosts {
            for (plane, candidate) in &state.plan.candidates[host].planes {
                let found = leaf(current, host, plane);
                let is_candidate = found == Some(candidate);
                let is_base = found == leaf(base, host, plane);
                all_candidate &= is_candidate;
                all_base &= is_base;
                if !is_candidate && !is_base && first_foreign.is_none() {
                    first_foreign = Some((host.as_str(), plane.as_str()));
                }
            }
        }
        let ours = match index.cmp(&opened) {
            std::cmp::Ordering::Less => all_candidate,
            std::cmp::Ordering::Equal => all_base || all_candidate,
            std::cmp::Ordering::Greater => all_base,
        };
        if !ours {
            let detail = match first_foreign {
                Some((host, plane)) => format!("host {:?} plane {:?}", host, plane),
                None => format!("ring {}", ring.name),
            };
            return Some(format!(
                "{} was changed by another promotion ({} ring {})",
                detail,
                if index < opened { "opened" } else { "unopened" },
                ring.name
            ));
        }
    }
    None
}

/// Why this rollout no longer owns its leaves, if it does not: [`lost_leaves`], and a newer
/// rollout that plans a leaf this one has not opened yet.
fn overtaken(
    store: &ReleaseStore,
    state: &RolloutState,
    key: &SigningKey,
) -> Result<Option<String>, PromotionError> {
    let Some((_, current)) = store.read_current_with_key(key)? else {
        return Ok(Some("the stable channel has no release".to_string()));
    };
    let base = store.read_release_with_key(&state.plan.base, key)?;
    if let Some(why) = lost_leaves(state, &current.deployment_set, &base.deployment_set) {
        return Ok(Some(why));
    }
    // A newer rollout that plans a leaf this one has not opened yet wins it: this rollout is
    // the older work. (Leaves this rollout already opened are covered above: a newer rollout
    // that took one of them changed it in stable.)
    let opened = state.stages.len();
    let others = OpenClaims::read(store, key, Some(&state.plan.request_id))?;
    let mine = state_date(&state.plan, &others.generations);
    for claim in others.claims.iter().filter(|c| c.base_generation > mine) {
        for ring in &state.plan.rings[opened.min(state.plan.rings.len())..] {
            for host in &ring.hosts {
                for plane in state.plan.candidates[host].planes.keys() {
                    if claim.leaves.contains(&(host.clone(), plane.clone())) {
                        return Ok(Some(format!(
                            "host {:?} plane {:?} is planned by the newer rollout {:?}",
                            host, plane, claim.id
                        )));
                    }
                }
            }
        }
    }
    Ok(None)
}

fn promote_ring(
    store: &ReleaseStore,
    ctx: &StepContext<'_>,
    state: RolloutState,
) -> Result<RolloutState, PromotionError> {
    let index = state.stages.len();
    let ring = &state.plan.rings[index];
    let request = PromotionRequest {
        candidates: state.plan.candidates.clone(),
        hosts: ring.hosts.iter().cloned().collect(),
        planes: BTreeSet::new(),
        expected_base: Some(state.plan.base.clone()),
        published_at: if index == 0 {
            state.plan.published_at.clone()
        } else {
            iso8601_utc(ctx.now)
        },
    };
    let outcome = store.promote_locked(&request, ctx.key_name, ctx.key)?;
    let event = match outcome.status {
        // `Unchanged` is the crash-recovery path: the ring was promoted by an earlier step
        // that died before logging it. Logging it now is the whole recovery.
        PromotionStatus::Promoted | PromotionStatus::Unchanged => Event::StagePromoted {
            ring: index,
            deployment_set_id: outcome
                .deployment_set_id
                .expect("a promoted or unchanged outcome names the stable release"),
            generation: outcome.generation.unwrap_or(0),
        },
        PromotionStatus::Superseded => Event::Superseded {
            reason: outcome.details.join("; "),
        },
        PromotionStatus::Rejected => Event::Halted {
            ring: index,
            reason: format!(
                "ring {} was rejected: {}",
                ring.name,
                outcome.details.join("; ")
            ),
        },
    };
    record(store, ctx, state, event)
}

/// Runs every transition that is due now, then returns. Never sleeps. The caller holds the
/// promotion lock; the reports of the ring being gated are read here, under it, at each
/// decision (see [`gather`]).
fn step(
    store: &ReleaseStore,
    ctx: &StepContext<'_>,
    id: &str,
    mut state: RolloutState,
) -> Result<RolloutOutcome, PromotionError> {
    // Each pass appends a record or leaves the loop, and a rollout has a bounded number of
    // transitions; the cap only guards against a logic error becoming an endless signing loop.
    let mut budget = 3 * state.plan.rings.len() + 4;
    let mut members = Vec::new();
    while state.terminal.is_none() && budget > 0 {
        budget -= 1;
        if let Some(reason) = overtaken(store, &state, ctx.key)? {
            state = record(store, ctx, state, Event::Superseded { reason })?;
            break;
        }
        // Gathered even for a halted rollout: whoever reads the view wants to see who is late.
        members = match state.stages.len() {
            0 => Vec::new(),
            opened => gather(&state, opened - 1, ctx.reports_dir),
        };
        if state.halted.is_some() {
            break;
        }
        match decide(&state, &members, ctx.now) {
            Decision::PromoteNext => {
                state = promote_ring(store, ctx, state)?;
                members = Vec::new();
            }
            Decision::RecordGatePassed => {
                let ring = state.stages.len() - 1;
                state = record(store, ctx, state, Event::GatePassed { ring })?;
            }
            Decision::Wait => break,
            Decision::Halt(reason) => {
                let ring = state.stages.len().saturating_sub(1);
                state = record(store, ctx, state, Event::Halted { ring, reason })?;
                break;
            }
            Decision::Complete => {
                let (_, current) = store
                    .read_current_with_key(ctx.key)?
                    .expect("overtaken() found a stable release a moment ago");
                state = record(
                    store,
                    ctx,
                    state,
                    Event::Completed {
                        deployment_set_id: current.deployment_set_id,
                    },
                )?;
                break;
            }
        }
    }
    finish(&state, id, members)
}

fn finish(
    state: &RolloutState,
    id: &str,
    members: Vec<Member>,
) -> Result<RolloutOutcome, PromotionError> {
    let rollout = view(state, &members, id);
    Ok(match terminal_outcome(state) {
        Some(outcome) => RolloutOutcome::Done {
            outcome,
            rollout: Some(rollout),
        },
        None => RolloutOutcome::Open(rollout),
    })
}

// ---------------------------------------------------------------------------------------
// Operator surface: `nixdeploy rollout ...`
// ---------------------------------------------------------------------------------------

/// Writes the terminal result of the originating request, once. A rollout can be driven to
/// its end by `promote` (the queue re-running the request) or by `rollout advance`; whichever
/// gets there first leaves the file the queue is waiting for.
pub fn write_result_if_missing(
    state: &RolloutState,
    rollout: Option<RolloutView>,
    path: &Path,
) -> Result<(), PromoteError> {
    let Some(outcome) = terminal_outcome(state) else {
        return Ok(());
    };
    if path.exists() {
        return Ok(());
    }
    let result = PromotionResult {
        version: 1,
        request_id: state.plan.request_id.clone(),
        outcome,
        rollout,
    };
    let mut bytes = serde_json::to_vec_pretty(&result).expect("PromotionResult serializes");
    bytes.push(b'\n');
    write_atomic(path, &bytes, 0o644).map_err(|e| PromoteError::Write(path.to_path_buf(), e))
}

/// Every rollout directory that holds records, ended or not.
fn open_rollouts(store: &ReleaseStore) -> Result<Vec<String>, PromotionError> {
    let dir = store.rollouts_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(PromotionError::Io(dir, e.to_string())),
    };
    let mut ids: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        // Only directories that can be a rollout, and only once they hold a record.
        .filter(|name| is_path_component(name) && has_records(&dir.join(name)))
        .collect();
    ids.sort();
    Ok(ids)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RolloutFailure {
    pub rollout_id: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RolloutReport {
    pub rollouts: Vec<RolloutView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<RolloutFailure>,
}

impl RolloutReport {
    pub fn serialize(&self) -> String {
        serde_json::to_string(self).expect("RolloutReport always serializes")
    }
}

/// Advances one rollout, or every rollout that has not ended. Drives them under the one
/// promotion lock, one at a time. A rollout whose log cannot be trusted is reported and
/// skipped; it must not freeze the others.
pub fn advance(
    store: &ReleaseStore,
    ctx: &StepContext<'_>,
    only: Option<&str>,
) -> Result<RolloutReport, PromotionError> {
    let locked = store.lock_and_recover(ctx.key)?;
    let store = locked.store;
    let rollouts = store.rollouts_dir();
    let ids = match only {
        Some(id) => vec![id.to_string()],
        None => open_rollouts(store)?,
    };
    let mut report = RolloutReport {
        rollouts: Vec::new(),
        errors: Vec::new(),
    };
    for id in ids {
        let result = (|| -> Result<Option<RolloutView>, PromotionError> {
            let state = load_state(&rollouts, &id, &Trust::Signing(ctx.key))?;
            let result_file = PathBuf::from(&state.plan.result_file);
            if state.terminal.is_some() {
                // Already over: make sure the request has its result, but do not report an
                // old rollout again on every pass.
                let missing = !result_file.exists();
                if missing {
                    write_result_if_missing(&state, Some(view(&state, &[], &id)), &result_file)
                        .map_err(|e| PromotionError::Io(result_file.clone(), e.to_string()))?;
                }
                return Ok(missing.then(|| view(&state, &[], &id)));
            }
            let outcome = step(store, ctx, &id, state)?;
            Ok(Some(match outcome {
                RolloutOutcome::Open(view) => view,
                RolloutOutcome::Done { rollout, .. } => {
                    let view = rollout.expect("a finished rollout has a view");
                    let state = load_state(&rollouts, &id, &Trust::Signing(ctx.key))?;
                    write_result_if_missing(&state, Some(view.clone()), &result_file)
                        .map_err(|e| PromotionError::Io(result_file.clone(), e.to_string()))?;
                    view
                }
            }))
        })();
        match result {
            Ok(Some(view)) => report.rollouts.push(view),
            Ok(None) => {}
            Err(e) if only.is_some() => return Err(e),
            Err(e) => report.errors.push(RolloutFailure {
                rollout_id: id,
                error: e.to_string(),
            }),
        }
    }
    Ok(report)
}

/// Re-opens a halted rollout: its deadline restarts now, its gate must be passed again, and
/// reports older than this moment no longer count. It records the operator's decision; the
/// next `advance` acts on it.
pub fn resume(
    store: &ReleaseStore,
    ctx: &StepContext<'_>,
    id: &str,
) -> Result<RolloutView, PromotionError> {
    let locked = store.lock_and_recover(ctx.key)?;
    let store = locked.store;
    let state = load_state(&store.rollouts_dir(), id, &Trust::Signing(ctx.key))?;
    if state.terminal.is_some() || state.halted.is_none() {
        return Ok(view(&state, &[], id));
    }
    let ring = state.stages.len().saturating_sub(1);
    let state = record(store, ctx, state, Event::Resumed { ring })?;
    Ok(view(&state, &[], id))
}

/// Ends a rollout for good. Rings already opened keep their leaves (their hosts converged or
/// rolled themselves back); rings not yet opened never receive the release.
pub fn abort(
    store: &ReleaseStore,
    ctx: &StepContext<'_>,
    id: &str,
    reason: &str,
) -> Result<RolloutView, PromotionError> {
    let locked = store.lock_and_recover(ctx.key)?;
    let store = locked.store;
    let state = load_state(&store.rollouts_dir(), id, &Trust::Signing(ctx.key))?;
    if state.terminal.is_some() {
        return Ok(view(&state, &[], id));
    }
    let state = record(
        store,
        ctx,
        state,
        Event::Aborted {
            reason: reason.to_string(),
        },
    )?;
    let rollout = view(&state, &[], id);
    write_result_if_missing(
        &state,
        Some(rollout.clone()),
        &PathBuf::from(&state.plan.result_file),
    )
    .map_err(|e| PromotionError::Io(PathBuf::from(&state.plan.result_file), e.to_string()))?;
    Ok(rollout)
}

/// Read-only: the state of one or every rollout, with the verdict on each member of the ring
/// being gated. Takes no lock and no signing key.
pub fn status(
    origin: &Path,
    public_key: &str,
    reports: &Path,
    only: Option<&str>,
) -> Result<RolloutReport, PromotionError> {
    let store = ReleaseStore::new(origin);
    let rollouts = store.rollouts_dir();
    let ids = match only {
        Some(id) => vec![id.to_string()],
        None => open_rollouts(&store)?,
    };
    let trust = Trust::Public(public_key);
    let mut report = RolloutReport {
        rollouts: Vec::new(),
        errors: Vec::new(),
    };
    for id in ids {
        match load_state(&rollouts, &id, &trust) {
            Ok(state) => {
                let members = match state.stages.len() {
                    0 => Vec::new(),
                    opened => gather(&state, opened - 1, reports),
                };
                report.rollouts.push(view(&state, &members, &id));
            }
            Err(e) if only.is_some() => return Err(e),
            Err(e) => report.errors.push(RolloutFailure {
                rollout_id: id,
                error: e.to_string(),
            }),
        }
    }
    Ok(report)
}

#[derive(Debug, Clone)]
pub enum Command {
    Advance {
        origin: PathBuf,
        signing_key_file: PathBuf,
        reports: PathBuf,
        id: Option<String>,
    },
    Resume {
        origin: PathBuf,
        signing_key_file: PathBuf,
        id: String,
    },
    Abort {
        origin: PathBuf,
        signing_key_file: PathBuf,
        id: String,
        reason: String,
    },
    Status {
        origin: PathBuf,
        public_key: String,
        reports: PathBuf,
        id: Option<String>,
    },
    Ingest {
        reports: PathBuf,
    },
}

pub fn parse_command(args: &[String]) -> Result<Command, PromoteError> {
    let Some((verb, rest)) = args.split_first() else {
        return Err(PromoteError::Usage(
            "rollout needs a verb: advance, resume, abort, status or ingest".to_string(),
        ));
    };
    let allowed: &[&str] = match verb.as_str() {
        "advance" => &["--origin", "--signing-key-file", "--reports", "--id"],
        "resume" => &["--origin", "--signing-key-file", "--id"],
        "abort" => &["--origin", "--signing-key-file", "--id", "--reason"],
        "status" => &["--origin", "--public-key", "--reports", "--id"],
        "ingest" => &["--reports"],
        other => {
            return Err(PromoteError::Usage(format!(
                "unknown rollout verb {:?} -- see `nixdeploy rollout` usage",
                other
            )))
        }
    };
    let mut flags: BTreeMap<String, String> = BTreeMap::new();
    let mut i = 0;
    while i < rest.len() {
        let (flag, inline) = match rest[i].split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (rest[i].as_str(), None),
        };
        if matches!(flag, "--signing-key" | "--key") {
            return Err(PromoteError::Usage(
                "the signing key is accepted only through --signing-key-file".to_string(),
            ));
        }
        if !allowed.contains(&flag) {
            return Err(PromoteError::Usage(format!(
                "unknown flag {:?} for `rollout {}`",
                flag, verb
            )));
        }
        let value = value_of(rest, &mut i, flag, inline)?;
        if flags.insert(flag.to_string(), value).is_some() {
            return Err(PromoteError::Usage(format!("{} given twice", flag)));
        }
        i += 1;
    }
    let need = |flag: &str| -> Result<String, PromoteError> {
        flags
            .get(flag)
            .cloned()
            .ok_or_else(|| PromoteError::Usage(format!("{} is required", flag)))
    };
    let path = |flag: &str| need(flag).map(PathBuf::from);
    let id = flags.get("--id").cloned();
    Ok(match verb.as_str() {
        "advance" => Command::Advance {
            origin: path("--origin")?,
            signing_key_file: path("--signing-key-file")?,
            reports: path("--reports")?,
            id,
        },
        "resume" => Command::Resume {
            origin: path("--origin")?,
            signing_key_file: path("--signing-key-file")?,
            id: need("--id")?,
        },
        "abort" => Command::Abort {
            origin: path("--origin")?,
            signing_key_file: path("--signing-key-file")?,
            id: need("--id")?,
            reason: need("--reason")?,
        },
        "status" => Command::Status {
            origin: path("--origin")?,
            public_key: need("--public-key")?,
            reports: path("--reports")?,
            id,
        },
        "ingest" => Command::Ingest {
            reports: path("--reports")?,
        },
        _ => unreachable!("verb checked above"),
    })
}

fn load_key(path: &Path) -> Result<(String, SigningKey), PromoteError> {
    let text = fs::read_to_string(path)
        .map_err(|e| PromoteError::Read(path.to_path_buf(), e.to_string()))?;
    parse_signing_key(&text).map_err(|e| PromoteError::Key(path.to_path_buf(), e))
}

/// What an operator command printed and how the process should exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// The JSON line for stdout.
    pub json: String,
    /// `0` unless `advance` found something an operator must look at: [`EXIT_FAILED`] when any
    /// rollout log could not be verified or stepped, otherwise [`EXIT_HALTED`] when any
    /// rollout is halted.
    pub exit: u8,
}

/// `rollout advance` stepped what it could, but at least one rollout log is untrusted or its
/// step failed. The report on stdout names them. Takes precedence over [`EXIT_HALTED`]: a log
/// that cannot be read cannot even be known to be healthy.
pub const EXIT_FAILED: u8 = 1;

fn advance_exit(report: &RolloutReport) -> u8 {
    if !report.errors.is_empty() {
        EXIT_FAILED
    } else if report.rollouts.iter().any(|view| view.state == "halted") {
        EXIT_HALTED
    } else {
        0
    }
}

/// Executes one operator command.
pub fn run_command(
    command: &Command,
    input: &mut dyn std::io::Read,
    now: u64,
) -> Result<CommandOutput, PromoteError> {
    let done = |json: String| CommandOutput { json, exit: 0 };
    let promote_error = |e: PromotionError| PromoteError::Promote(e.to_string());
    match command {
        Command::Advance {
            origin,
            signing_key_file,
            reports,
            id,
        } => {
            let (key_name, key) = load_key(signing_key_file)?;
            let ctx = StepContext {
                key_name: &key_name,
                key: &key,
                reports_dir: reports,
                now,
            };
            let report =
                advance(&ReleaseStore::new(origin), &ctx, id.as_deref()).map_err(promote_error)?;
            Ok(CommandOutput {
                json: report.serialize(),
                exit: advance_exit(&report),
            })
        }
        Command::Resume {
            origin,
            signing_key_file,
            id,
        } => {
            let (key_name, key) = load_key(signing_key_file)?;
            let ctx = StepContext {
                key_name: &key_name,
                key: &key,
                reports_dir: Path::new(""),
                now,
            };
            let view = resume(&ReleaseStore::new(origin), &ctx, id).map_err(promote_error)?;
            Ok(done(view.serialize()))
        }
        Command::Abort {
            origin,
            signing_key_file,
            id,
            reason,
        } => {
            let (key_name, key) = load_key(signing_key_file)?;
            let ctx = StepContext {
                key_name: &key_name,
                key: &key,
                reports_dir: Path::new(""),
                now,
            };
            let view =
                abort(&ReleaseStore::new(origin), &ctx, id, reason).map_err(promote_error)?;
            Ok(done(view.serialize()))
        }
        Command::Status {
            origin,
            public_key,
            reports,
            id,
        } => {
            let report =
                status(origin, public_key, reports, id.as_deref()).map_err(promote_error)?;
            Ok(done(report.serialize()))
        }
        Command::Ingest { reports } => {
            let bytes = report::read_bounded(input).map_err(PromoteError::Usage)?;
            let parsed = report::parse(&bytes).map_err(PromoteError::Usage)?;
            let path = report::store(reports, &parsed, now).map_err(PromoteError::Usage)?;
            Ok(done(
                serde_json::json!({ "stored": path.display().to_string() }).to_string(),
            ))
        }
    }
}

pub const USAGE: &str = "\
nixdeploy rollout advance --origin DIR --signing-key-file FILE --reports DIR [--id ID]
nixdeploy rollout resume  --origin DIR --signing-key-file FILE --id ID
nixdeploy rollout abort   --origin DIR --signing-key-file FILE --id ID --reason TEXT
nixdeploy rollout status  --origin DIR --public-key KEY --reports DIR [--id ID]
nixdeploy rollout ingest  --reports DIR            (one report JSON on stdin)

Manage staged rollouts started by `nixdeploy promote --rings`. `advance` performs every
transition that is due now and returns; run it again later (a timer, or the queue re-running
`promote`). `resume` re-opens a halted rollout, `abort` ends one for good, `status` is
read-only. `ingest` validates one receiver report and installs it as its host's current
status. `advance` exits 1 when any rollout log is untrusted or failed to step and 79 when any
rollout is halted. The reports directory has no default: it is written by an intake and must
not live inside the origin.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Backend;
    use crate::outcome::Stage;
    use crate::release::{
        Artifact, ArtifactProvenance, ArtifactRequirements, BuilderProvenance, ReleaseBootSpec,
        SourceProvenance,
    };
    use crate::report::REPORT_VERSION;

    fn artifact(byte: u8) -> Artifact {
        Artifact {
            target: format!(
                "/nix/store/{}-system",
                ((b'a' + byte) as char).to_string().repeat(32)
            ),
            nar_hash: format!(
                "sha256-{}",
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [byte; 32])
            ),
            closure_digest: format!("sha256:{}", format!("{:02x}", byte).repeat(32)),
            provenance: ArtifactProvenance {
                source: SourceProvenance {
                    repository: "https://example.org/infra".to_string(),
                    revision: "a".repeat(40),
                    lock_digest: format!("sha256:{}", "0".repeat(64)),
                },
                builder: BuilderProvenance {
                    id: "builder".to_string(),
                    nix_version: "nix 2.35.1".to_string(),
                    store_version: "2.35.1".to_string(),
                },
            },
            requirements: ArtifactRequirements {
                system: "x86_64-linux".to_string(),
                minimum_store_version: "2.18.0".to_string(),
            },
        }
    }

    fn leaf_entry(byte: u8) -> ReleasePlaneEntry {
        ReleasePlaneEntry {
            backend: Backend::Nixos,
            identity: None,
            artifact: artifact(byte),
            boot: Some(ReleaseBootSpec::None),
            allow_units: Vec::new(),
        }
    }

    fn report_for(leaf: &ReleasePlaneEntry, outcome: Outcome, at: u64) -> Report {
        Report {
            version: REPORT_VERSION,
            host: "h".to_string(),
            plane: "nixos".to_string(),
            deployment_set_id: None,
            target: Some(leaf.artifact.target.clone()),
            closure_digest: Some(leaf.artifact.closure_digest.clone()),
            outcome,
            reported_at: at,
        }
    }

    fn converged(leaf: &ReleasePlaneEntry) -> Outcome {
        Outcome::Converged {
            from: "/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-old".to_string(),
            to: leaf.artifact.target.clone(),
        }
    }

    // --- ring file ---------------------------------------------------------------------

    #[test]
    fn the_inventory_export_is_accepted_verbatim() {
        // Byte for byte what `nix eval --json .#lib.inventory.rings` printed for the inventory
        // (keys sorted by Nix, not in the order rings.toml spells them).
        let export = r#"[{"machines":["kvm17763"],"name":"canary","soak":600},{"machines":["kvm17762"],"name":"early","soak":300},{"machines":["kvm17761"],"name":"rest","soak":0}]"#;
        let rings = parse_rings(export).expect("export parses");
        assert_eq!(
            rings.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["canary", "early", "rest"],
            "file order is rollout order"
        );
        assert_eq!(rings[0].soak, 600);
        assert_eq!(rings[0].deadline, None);
    }

    #[test]
    fn a_bad_ring_file_names_every_problem() {
        let problems = parse_rings(
            r#"[{"name":"a","soak":1,"machines":["m1"]},
                {"name":"a","soak":1,"machines":["m1","m2"]},
                {"name":"../b","soak":1,"deadline":0,"machines":[""]}]"#,
        )
        .expect_err("bad file");
        let text = problems.join("\n");
        assert!(text.contains("defined twice"), "{}", text);
        assert!(text.contains("in both ring"), "{}", text);
        assert!(text.contains("not a safe name"), "{}", text);
        assert!(text.contains("deadline must be at least 1"), "{}", text);
        assert!(text.contains("empty machine"), "{}", text);
        assert!(parse_rings("[]").is_err());
        assert!(parse_rings("{}").is_err());
        assert!(
            parse_rings(r#"[{"name":"a","machines":[]}]"#).is_err(),
            "soak is required"
        );
    }

    #[test]
    fn unknown_inventory_fields_do_not_break_a_rollout() {
        parse_rings(r#"[{"name":"a","soak":0,"machines":[],"owner":"someone"}]"#)
            .expect("an extra key from a newer inventory is ignored");
    }

    // --- verdicts ----------------------------------------------------------------------

    #[test]
    fn only_a_report_about_the_exact_artifact_can_be_healthy() {
        let leaf = leaf_entry(1);
        let healthy = report_for(&leaf, converged(&leaf), 100);
        assert_eq!(
            verdict(&leaf, Ok(Some(healthy.clone())), 0),
            Verdict::Healthy
        );

        let already = report_for(
            &leaf,
            Outcome::AlreadyCurrent {
                rev: leaf.artifact.target.clone(),
            },
            100,
        );
        assert_eq!(verdict(&leaf, Ok(Some(already)), 0), Verdict::Healthy);

        // Healthy on the OLD artifact is not evidence about the new one.
        let old = leaf_entry(2);
        let about_old = report_for(&old, converged(&old), 100);
        assert!(matches!(
            verdict(&leaf, Ok(Some(about_old)), 0),
            Verdict::Pending(_)
        ));

        // Same store path, different closure digest: a different artifact.
        let mut other_closure = healthy.clone();
        other_closure.closure_digest = Some(format!("sha256:{}", "9".repeat(64)));
        assert!(matches!(
            verdict(&leaf, Ok(Some(other_closure)), 0),
            Verdict::Pending(_)
        ));

        // A v3-era report with no verified closure digest cannot vouch for a v4 artifact.
        let mut no_digest = healthy.clone();
        no_digest.closure_digest = None;
        assert!(matches!(
            verdict(&leaf, Ok(Some(no_digest)), 0),
            Verdict::Pending(_)
        ));

        // Converged to a path that is not the target contradicts its own report.
        let contradictory = report_for(&leaf, converged(&old), 100);
        assert!(matches!(
            verdict(&leaf, Ok(Some(contradictory)), 0),
            Verdict::Pending(_)
        ));
    }

    #[test]
    fn missing_or_untrustworthy_reports_are_pending_never_healthy_or_failed() {
        let leaf = leaf_entry(1);
        assert!(matches!(verdict(&leaf, Ok(None), 0), Verdict::Pending(_)));
        assert!(matches!(
            verdict(&leaf, Err("not json".to_string()), 0),
            Verdict::Pending(_)
        ));
    }

    #[test]
    fn a_resume_discards_the_evidence_that_predates_it() {
        let leaf = leaf_entry(1);
        let report = report_for(&leaf, converged(&leaf), 100);
        assert_eq!(
            verdict(&leaf, Ok(Some(report.clone())), 100),
            Verdict::Healthy
        );
        assert!(matches!(
            verdict(&leaf, Ok(Some(report)), 101),
            Verdict::Pending(_)
        ));
    }

    #[test]
    fn the_receivers_own_rejection_of_the_target_is_a_failure_and_a_transient_error_is_not() {
        let leaf = leaf_entry(1);
        for stage in [
            Stage::Activate,
            Stage::HealthCheckFailed,
            Stage::Rollback,
            Stage::RejectedTarget,
            Stage::Compatibility,
            Stage::Reimage,
        ] {
            let report = report_for(
                &leaf,
                Outcome::Failed {
                    stage,
                    detail: "x".to_string(),
                },
                1,
            );
            assert!(
                matches!(verdict(&leaf, Ok(Some(report)), 0), Verdict::Failed(_)),
                "{:?} must stop the rollout",
                stage
            );
        }
        for stage in [
            Stage::Config,
            Stage::Manifest,
            Stage::State,
            Stage::Delta,
            Stage::Realize,
            Stage::HealthCheckUnavailable,
            Stage::BootReconcile,
        ] {
            let report = report_for(
                &leaf,
                Outcome::Failed {
                    stage,
                    detail: "x".to_string(),
                },
                1,
            );
            assert!(
                matches!(verdict(&leaf, Ok(Some(report)), 0), Verdict::Pending(_)),
                "{:?} must only delay the rollout",
                stage
            );
        }
        let refused = report_for(
            &leaf,
            Outcome::Refused {
                reason: crate::outcome::RefusedReason::DeltaExceedsCeiling,
                bytes: 10,
                ceiling: 5,
            },
            1,
        );
        assert!(matches!(
            verdict(&leaf, Ok(Some(refused)), 0),
            Verdict::Failed(_)
        ));

        // A failure with no verified target says nothing about THIS artifact.
        let mut early = report_for(
            &leaf,
            Outcome::Failed {
                stage: Stage::Activate,
                detail: "x".to_string(),
            },
            1,
        );
        early.target = None;
        early.closure_digest = None;
        assert!(matches!(
            verdict(&leaf, Ok(Some(early)), 0),
            Verdict::Pending(_)
        ));
    }

    // --- the decision ------------------------------------------------------------------

    fn state(soak: u64, deadline: u64, promoted_at: u64, rings: usize) -> RolloutState {
        let mut candidates = BTreeMap::new();
        let mut planned = Vec::new();
        for index in 0..rings {
            let host = format!("host-{}", index);
            candidates.insert(
                host.clone(),
                ReleaseHostEntry {
                    planes: [("nixos".to_string(), leaf_entry(index as u8 + 1))]
                        .into_iter()
                        .collect(),
                },
            );
            planned.push(PlannedRing {
                name: format!("ring-{}", index),
                soak_seconds: soak,
                deadline_seconds: deadline,
                hosts: vec![host],
            });
        }
        let mut state = RolloutState::new(
            RolloutPlan {
                request_id: "r".to_string(),
                result_file: "/dev/null".to_string(),
                base: format!("sha256:{}", "b".repeat(64)),
                request_digest: format!("sha256:{}", "d".repeat(64)),
                base_generation: Some(1),
                published_at: "2026-10-01T00:00:00Z".to_string(),
                candidates,
                rings: planned,
            },
            promoted_at,
        );
        state.stages.push(PromotedStage {
            deployment_set_id: format!("sha256:{}", "1".repeat(64)),
            generation: 2,
            at: promoted_at,
        });
        state.deadline_base = promoted_at;
        state
    }

    fn members(verdicts: &[Verdict]) -> Vec<Member> {
        verdicts
            .iter()
            .enumerate()
            .map(|(i, v)| Member {
                host: format!("host-{}", i),
                plane: "nixos".to_string(),
                verdict: v.clone(),
            })
            .collect()
    }

    #[test]
    fn nothing_is_open_until_the_first_ring_is_promoted() {
        let mut s = state(10, 100, 0, 2);
        s.stages.clear();
        assert_eq!(decide(&s, &[], 5), Decision::PromoteNext);
    }

    #[test]
    fn a_ring_waits_for_health_then_soaks_then_opens_the_next() {
        let s = state(600, 1800, 1000, 2);
        let pending = members(&[Verdict::Pending("has not reported".into())]);
        let healthy = members(&[Verdict::Healthy]);

        assert_eq!(decide(&s, &pending, 1100), Decision::Wait);
        // Healthy for the first time at 1300: the soak starts now, not at promotion.
        assert_eq!(decide(&s, &healthy, 1300), Decision::RecordGatePassed);

        let mut gated = s.clone();
        gated.gate_passed_at = Some(1300);
        assert_eq!(
            decide(&gated, &healthy, 1899),
            Decision::Wait,
            "soak runs to 1900"
        );
        assert_eq!(decide(&gated, &healthy, 1900), Decision::PromoteNext);
    }

    #[test]
    fn the_last_ring_completes_instead_of_opening_another() {
        let mut s = state(0, 100, 0, 1);
        s.gate_passed_at = Some(10);
        assert_eq!(
            decide(&s, &members(&[Verdict::Healthy]), 10),
            Decision::Complete
        );
    }

    #[test]
    fn one_failed_member_halts_immediately_even_during_the_soak() {
        let mut s = state(600, 1800, 0, 2);
        let bad = members(&[Verdict::Healthy, Verdict::Failed("rolled back".into())]);
        // (Two members for one ring is fine for the pure decision.)
        assert!(matches!(decide(&s, &bad, 5), Decision::Halt(_)));
        s.gate_passed_at = Some(1);
        assert!(
            matches!(decide(&s, &bad, 5), Decision::Halt(_)),
            "a host that fails while the ring soaks stops the rollout"
        );
    }

    #[test]
    fn missing_the_deadline_halts_and_names_who_is_late() {
        let s = state(0, 100, 1000, 2);
        let late = members(&[Verdict::Pending("has not reported".into())]);
        assert_eq!(
            decide(&s, &late, 1100),
            Decision::Wait,
            "the deadline is inclusive"
        );
        match decide(&s, &late, 1101) {
            Decision::Halt(reason) => {
                assert!(reason.contains("host-0/nixos"), "{}", reason);
                assert!(reason.contains("100s"), "{}", reason);
            }
            other => panic!("expected a halt, got {:?}", other),
        }
    }

    #[test]
    fn a_member_that_goes_quiet_after_the_gate_delays_the_next_ring_but_is_not_a_failure() {
        let mut s = state(100, 50, 0, 2);
        s.gate_passed_at = Some(10);
        let quiet = members(&[Verdict::Pending("unusable report".into())]);
        assert_eq!(decide(&s, &quiet, 109), Decision::Wait, "still soaking");
        assert_eq!(
            decide(&s, &quiet, 150),
            Decision::Wait,
            "soak over, within the deadline"
        );
        assert!(matches!(decide(&s, &quiet, 161), Decision::Halt(_)));
    }

    // --- the log -----------------------------------------------------------------------

    fn rec(seq: u64, at: u64, event: Event) -> RolloutRecord {
        RolloutRecord {
            version: ROLLOUT_RECORD_VERSION,
            rollout_id: "r".to_string(),
            seq,
            at,
            event,
        }
    }

    fn fresh(rings: usize) -> RolloutState {
        let mut s = state(5, 50, 100, rings);
        s.stages.clear();
        s.last_seq = 1;
        s
    }

    fn promoted(ring: usize) -> Event {
        Event::StagePromoted {
            ring,
            deployment_set_id: format!("sha256:{}", "1".repeat(64)),
            generation: ring as u64 + 1,
        }
    }

    #[test]
    fn the_log_enforces_the_order_of_a_rollout() {
        let s = fresh(2);
        // A ring cannot open before the previous ring's gate.
        let s1 = apply(Some(s.clone()), rec(2, 101, promoted(0))).expect("ring 0");
        assert!(apply(Some(s1.clone()), rec(3, 102, promoted(1))).is_err());
        // Rings open in order only.
        assert!(apply(Some(s.clone()), rec(2, 101, promoted(1))).is_err());
        // The gate belongs to the open ring.
        let s2 = apply(Some(s1.clone()), rec(3, 110, Event::GatePassed { ring: 0 })).expect("gate");
        assert!(apply(Some(s2.clone()), rec(4, 111, Event::GatePassed { ring: 0 })).is_err());
        let s3 = apply(Some(s2), rec(4, 120, promoted(1))).expect("ring 1 after the gate");
        assert_eq!(s3.stages.len(), 2);
        assert_eq!(s3.gate_passed_at, None, "each ring gates afresh");
        assert_eq!(s3.deadline_base, 120);
        // No completion before every ring gated.
        assert!(apply(
            Some(s3),
            rec(
                5,
                121,
                Event::Completed {
                    deployment_set_id: "x".into()
                }
            )
        )
        .is_err());
    }

    #[test]
    fn the_log_refuses_gaps_repeats_and_records_after_the_end() {
        let s = fresh(1);
        assert!(
            apply(Some(s.clone()), rec(3, 1, promoted(0))).is_err(),
            "gap"
        );
        assert!(
            apply(Some(s.clone()), rec(1, 1, promoted(0))).is_err(),
            "repeat"
        );
        assert!(
            apply(None, rec(1, 1, promoted(0))).is_err(),
            "must start with `started`"
        );
        assert!(apply(
            Some(s.clone()),
            rec(
                2,
                1,
                Event::Started {
                    plan: s.plan.clone()
                }
            )
        )
        .is_err());
        let ended = apply(Some(s), rec(2, 1, Event::Aborted { reason: "x".into() })).unwrap();
        assert!(ended.terminal.is_some());
        assert!(apply(Some(ended), rec(3, 2, promoted(0))).is_err());
    }

    #[test]
    fn halt_blocks_everything_until_resume_and_resume_restarts_the_gate() {
        let s = fresh(2);
        let s = apply(Some(s), rec(2, 101, promoted(0))).unwrap();
        let s = apply(Some(s), rec(3, 110, Event::GatePassed { ring: 0 })).unwrap();
        let halted = apply(
            Some(s),
            rec(
                4,
                120,
                Event::Halted {
                    ring: 0,
                    reason: "late".into(),
                },
            ),
        )
        .unwrap();
        assert_eq!(halted.label(), "halted");
        assert!(apply(Some(halted.clone()), rec(5, 121, promoted(1))).is_err());
        assert!(apply(
            Some(halted.clone()),
            rec(
                5,
                121,
                Event::Halted {
                    ring: 0,
                    reason: "again".into()
                }
            )
        )
        .is_err());

        let resumed = apply(Some(halted), rec(5, 130, Event::Resumed { ring: 0 })).unwrap();
        assert_eq!(resumed.label(), "rolling-out");
        assert_eq!(resumed.gate_passed_at, None);
        assert_eq!(resumed.deadline_base, 130);
        assert_eq!(resumed.ignore_reports_before, 130);
        assert!(apply(Some(resumed), rec(6, 131, Event::Resumed { ring: 0 })).is_err());
    }

    #[test]
    fn the_wire_form_of_a_record_is_stable_camel_case() {
        let record = rec(2, 7, promoted(0));
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("\"kind\":\"stagePromoted\""), "{}", json);
        assert!(json.contains("\"deploymentSetId\""), "{}", json);
        assert!(json.contains("\"rolloutId\":\"r\""), "{}", json);
        let back: RolloutRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, record);
    }

    #[test]
    fn pending_targets_are_the_roots_of_rings_not_yet_opened() {
        let s = state(0, 10, 0, 3);
        let v = view(&s, &[], "r");
        assert_eq!(v.state, "rolling-out");
        assert_eq!(v.rings[0].phase, "gating");
        assert_eq!(v.rings[1].phase, "pending");
        let expected: Vec<String> = [2u8, 3]
            .iter()
            .map(|b| leaf_entry(*b).artifact.target)
            .collect();
        assert_eq!(v.pending_targets, expected);
    }

    #[test]
    fn command_parsing_rejects_unknown_flags_duplicates_and_inline_keys() {
        let args = |s: &[&str]| s.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert!(parse_command(&args(&[])).is_err());
        assert!(parse_command(&args(&["nope"])).is_err());
        assert!(parse_command(&args(&["advance", "--origin", "/o"])).is_err());
        assert!(
            parse_command(&args(&["advance", "--origin=/o", "--signing-key-file=/k"])).is_err(),
            "the reports directory has no default"
        );
        assert!(
            parse_command(&args(&["status", "--origin=/o", "--public-key=k"])).is_err(),
            "the reports directory has no default"
        );
        assert!(
            parse_command(&args(&[
                "abort",
                "--origin",
                "/o",
                "--signing-key-file",
                "/k",
                "--id",
                "r"
            ]))
            .is_err(),
            "abort needs a reason"
        );
        assert!(parse_command(&args(&[
            "advance",
            "--origin",
            "/o",
            "--origin",
            "/p",
            "--signing-key-file",
            "/k"
        ]))
        .is_err());
        assert!(
            parse_command(&args(&["advance", "--origin", "/o", "--signing-key", "x"])).is_err()
        );
        assert!(parse_command(&args(&[
            "advance",
            "--origin",
            "/o",
            "--signing-key-file",
            "/k",
            "--bogus",
            "1"
        ]))
        .is_err());
        match parse_command(&args(&[
            "advance",
            "--origin=/o",
            "--signing-key-file=/k",
            "--reports=/r",
        ]))
        .unwrap()
        {
            Command::Advance {
                origin,
                id,
                reports,
                ..
            } => {
                assert_eq!(origin, PathBuf::from("/o"));
                assert_eq!((id, reports), (None, PathBuf::from("/r")));
            }
            other => panic!("{:?}", other),
        }
    }
}
