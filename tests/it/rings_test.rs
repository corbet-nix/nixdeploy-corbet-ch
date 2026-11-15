//! Staged rollout, end to end: the real `promote` command, the real signed origin, real
//! receiver reports, and a clock the test moves by hand.
//!
//! The rollout engine never sleeps, so time here is just the `now` argument. Every scenario
//! the design promises is walked through the same entry points production uses: the queue
//! re-running `nixdeploy promote --rings ...`, and an operator running `nixdeploy rollout ...`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_dalek::SigningKey;

use nixdeploy::delta::{DeltaError, LocalStore, Narinfo, NarinfoSource};
use nixdeploy::manifest::{Backend, Fetcher};
use nixdeploy::outcome::{Outcome, Stage};
use nixdeploy::promote::{promote, PromoteArgs, PromoteError, PromotionResult, RingArgs};
use nixdeploy::receive::{CompatibilityFacts, DeltaSources, Env, ReceiverConfig};
use nixdeploy::release::{
    verify_release, Artifact, ArtifactProvenance, ArtifactRequirements, BuilderProvenance,
    PromotionStatus, ReleaseBootSpec, ReleaseDocument, ReleaseHostEntry, ReleasePlaneEntry,
    SourceProvenance,
};
use nixdeploy::report::{self, Report, REPORT_VERSION};
use nixdeploy::rollout::{self, Command, StepContext};

const WHEN: &str = "2026-10-01T06:00:00Z";
/// Rings in the shape `nix eval --json .#lib.inventory.rings` prints. No `deadline`: the
/// inventory does not carry one, so tests pass `--ring-deadline`.
const RINGS: &str = r#"[
  {"machines":["canary-1"],"name":"canary","soak":600},
  {"machines":["early-1"],"name":"early","soak":300},
  {"machines":["rest-1","rest-2"],"name":"rest","soak":0}
]"#;
const DEADLINE: u64 = 1800;
const HOSTS: [&str; 4] = ["canary-1", "early-1", "rest-1", "rest-2"];

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------------------

/// Nix store hashes use a 32-letter alphabet without e, o, t, u.
fn store_path(n: u8, name: &str) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let c = ALPHABET[n as usize % ALPHABET.len()] as char;
    format!("/nix/store/{}-{}", c.to_string().repeat(32), name)
}

fn artifact(n: u8) -> Artifact {
    Artifact {
        target: store_path(n, "system"),
        nar_hash: format!("sha256-{}", BASE64.encode([n; 32])),
        closure_digest: format!("sha256:{}", format!("{:02x}", n).repeat(32)),
        provenance: ArtifactProvenance {
            source: SourceProvenance {
                repository: "https://forge.example/infra".to_string(),
                revision: format!("{:02x}", n).repeat(20),
                lock_digest: format!("sha256:{}", format!("{:02x}", n).repeat(32)),
            },
            builder: BuilderProvenance {
                id: "builder/x86_64-linux".to_string(),
                nix_version: "nix (Determinate Nix 3.22.0) 2.35.1".to_string(),
                store_version: "2.35.1".to_string(),
            },
        },
        requirements: ArtifactRequirements {
            system: "x86_64-linux".to_string(),
            minimum_store_version: "2.18.0".to_string(),
        },
    }
}

fn entry(n: u8) -> ReleaseHostEntry {
    ReleaseHostEntry {
        planes: [(
            "nixos".to_string(),
            ReleasePlaneEntry {
                backend: Backend::Nixos,
                identity: None,
                artifact: artifact(n),
                boot: Some(ReleaseBootSpec::None),
                allow_units: Vec::new(),
            },
        )]
        .into_iter()
        .collect(),
    }
}

/// Every host on generation `offset + 1 ..`: host i runs artifact `offset + i + 1`.
fn fleet(offset: u8) -> BTreeMap<String, ReleaseHostEntry> {
    HOSTS
        .iter()
        .enumerate()
        .map(|(i, host)| (host.to_string(), entry(offset + i as u8 + 1)))
        .collect()
}

fn leaf_target(map: &BTreeMap<String, ReleaseHostEntry>, host: &str) -> String {
    map[host].planes["nixos"].artifact.target.clone()
}

struct Fleet {
    dir: PathBuf,
    origin: PathBuf,
    reports: PathBuf,
    rings_file: PathBuf,
    key_file: PathBuf,
    key: SigningKey,
    public: String,
}

impl Fleet {
    fn new(tag: &str) -> Fleet {
        let dir = std::env::temp_dir().join(format!(
            "nixdeploy-rings-{}-{}-{}",
            tag,
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test directory");
        let key = SigningKey::from_bytes(&[61u8; 32]);
        let mut secret = Vec::with_capacity(64);
        secret.extend_from_slice(&key.to_bytes());
        secret.extend_from_slice(&key.verifying_key().to_bytes());
        let key_file = dir.join("release.key");
        fs::write(&key_file, format!("release-1:{}", BASE64.encode(secret))).unwrap();
        fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
        let rings_file = dir.join("rings.json");
        fs::write(&rings_file, RINGS).unwrap();
        Fleet {
            origin: dir.join("origin"),
            reports: dir.join("reports"),
            public: format!(
                "release-1:{}",
                BASE64.encode(key.verifying_key().to_bytes())
            ),
            dir,
            rings_file,
            key_file,
            key,
        }
    }

    fn result_path(&self, id: &str) -> PathBuf {
        self.dir
            .join(format!("result-{}.json", id.replace('/', "_")))
    }

    fn args(
        &self,
        id: &str,
        candidates: &BTreeMap<String, ReleaseHostEntry>,
        base: Option<&str>,
        rings: Option<RingArgs>,
    ) -> PromoteArgs {
        let targets = self
            .dir
            .join(format!("targets-{}.json", id.replace('/', "_")));
        fs::write(&targets, serde_json::to_vec(candidates).unwrap()).unwrap();
        PromoteArgs {
            targets_file: targets,
            origin: self.origin.clone(),
            expected_base: base.map(str::to_string),
            hosts: BTreeSet::new(),
            planes: BTreeSet::new(),
            signing_key_file: self.key_file.clone(),
            published_at: Some(WHEN.to_string()),
            request_id: id.to_string(),
            result_file: self.result_path(id),
            allow_units: Vec::new(),
            rings,
        }
    }

    fn ring_args(&self, deadline: Option<u64>) -> Option<RingArgs> {
        Some(RingArgs {
            rings_file: self.rings_file.clone(),
            default_deadline: deadline,
            reports_dir: self.reports.clone(),
        })
    }

    /// Plain, all-or-nothing promotion: how the first release (and any non-staged one) lands.
    fn plain(
        &self,
        id: &str,
        candidates: &BTreeMap<String, ReleaseHostEntry>,
        base: Option<&str>,
    ) -> PromotionResult {
        promote(&self.args(id, candidates, base, None), 1).expect("plain promotion")
    }

    /// The queue's call: start the rollout, or present the same request again.
    fn run(
        &self,
        id: &str,
        candidates: &BTreeMap<String, ReleaseHostEntry>,
        base: &str,
        now: u64,
    ) -> Result<PromotionResult, PromoteError> {
        promote(
            &self.args(id, candidates, Some(base), self.ring_args(Some(DEADLINE))),
            now,
        )
    }

    /// Like [`Fleet::run`] for a partial build: only `hosts` are selected.
    fn run_hosts(
        &self,
        id: &str,
        candidates: &BTreeMap<String, ReleaseHostEntry>,
        base: &str,
        now: u64,
        hosts: &[&str],
    ) -> Result<PromotionResult, PromoteError> {
        let mut args = self.args(id, candidates, Some(base), self.ring_args(Some(DEADLINE)));
        args.hosts = hosts.iter().map(|host| host.to_string()).collect();
        promote(&args, now)
    }

    fn stable(&self) -> ReleaseDocument {
        verify_release(
            &fs::read(self.origin.join("channels/stable.json")).unwrap(),
            &self.public,
        )
        .expect("stable verifies")
    }

    fn stable_target(&self, host: &str) -> String {
        self.stable().deployment_set.hosts[host].planes["nixos"]
            .artifact
            .target
            .clone()
    }

    fn generations(&self) -> usize {
        fs::read_dir(self.origin.join("promotions"))
            .unwrap()
            .count()
    }

    fn rollout_records(&self, id: &str) -> usize {
        fs::read_dir(self.origin.join("rollouts").join(id))
            .map(|d| d.count())
            .unwrap_or(0)
    }

    fn ctx<'a>(&'a self, key_name: &'a str, now: u64) -> StepContext<'a> {
        StepContext {
            key_name,
            key: &self.key,
            reports_dir: &self.reports,
            now,
        }
    }

    /// A receiver's report for `host`: it ran, and `outcome` is what happened. The intake
    /// receives it the moment it is stamped.
    fn report(&self, host: &str, leaf: &ReleaseHostEntry, outcome: Outcome, at: u64) {
        self.report_at_intake(host, leaf, outcome, at, at);
    }

    /// Like [`Fleet::report`], for a host whose clock says `at` while the intake's clock says
    /// `intake_now` when the report arrives.
    fn report_at_intake(
        &self,
        host: &str,
        leaf: &ReleaseHostEntry,
        outcome: Outcome,
        at: u64,
        intake_now: u64,
    ) {
        let artifact = &leaf.planes["nixos"].artifact;
        report::store(
            &self.reports,
            &Report {
                version: REPORT_VERSION,
                host: host.to_string(),
                plane: "nixos".to_string(),
                deployment_set_id: None,
                target: Some(artifact.target.clone()),
                closure_digest: Some(artifact.closure_digest.clone()),
                outcome,
                reported_at: at,
            },
            intake_now,
        )
        .expect("store report");
    }

    fn healthy(&self, host: &str, leaf: &ReleaseHostEntry, at: u64) {
        let target = leaf.planes["nixos"].artifact.target.clone();
        self.report(
            host,
            leaf,
            Outcome::Converged {
                from: store_path(31, "previous"),
                to: target,
            },
            at,
        );
    }
}

fn open(result: Result<PromotionResult, PromoteError>) -> rollout::RolloutView {
    match result {
        Err(PromoteError::RolloutOpen(view)) => *view,
        Ok(done) => panic!(
            "expected an open rollout, got a terminal result: {:?}",
            done
        ),
        Err(other) => panic!("expected an open rollout, got error: {}", other),
    }
}

fn ring<'a>(view: &'a rollout::RolloutView, name: &str) -> &'a rollout::RingView {
    view.rings.iter().find(|r| r.name == name).expect("ring")
}

fn result_json(fleet: &Fleet, id: &str) -> serde_json::Value {
    serde_json::from_slice(&fs::read(fleet.result_path(id)).expect("terminal result file"))
        .expect("terminal result parses")
}

// ---------------------------------------------------------------------------------------
// Backward compatibility
// ---------------------------------------------------------------------------------------

#[test]
fn without_ring_data_promotion_is_exactly_the_all_or_nothing_it_always_was() {
    let f = Fleet::new("compat");
    let first = f.plain("request-1", &fleet(0), None);
    assert_eq!(first.outcome.status, PromotionStatus::Promoted);
    let base = first.outcome.deployment_set_id.clone().unwrap();

    // A whole-fleet update with no --rings reaches every host in ONE promotion.
    let second = f.plain("request-2", &fleet(10), Some(&base));
    assert_eq!(second.outcome.status, PromotionStatus::Promoted);
    assert_eq!(second.outcome.generation, Some(2));
    for host in HOSTS {
        assert_eq!(f.stable_target(host), leaf_target(&fleet(10), host));
    }

    // The result file has no ring-shaped key and the origin has no ring-shaped directory.
    let json = result_json(&f, "request-2");
    assert!(json.get("rollout").is_none(), "{}", json);
    assert_eq!(
        json.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["outcome", "requestId", "version"]
    );
    assert!(!f.origin.join("rollouts").exists());
    assert!(!f.reports.exists());
}

#[test]
fn the_ring_options_mean_nothing_without_a_ring_file() {
    let args = |extra: &[&str]| -> Vec<String> {
        let mut base: Vec<String> = [
            "--targets",
            "t.json",
            "--origin",
            "/o",
            "--expected-base",
            "none",
            "--signing-key-file",
            "/k",
            "--request-id",
            "r",
            "--result",
            "/r.json",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        base.extend(extra.iter().map(|s| s.to_string()));
        base
    };
    assert!(nixdeploy::promote::parse_args(&args(&[]))
        .unwrap()
        .rings
        .is_none());
    assert!(nixdeploy::promote::parse_args(&args(&["--ring-deadline", "60"])).is_err());
    assert!(nixdeploy::promote::parse_args(&args(&["--reports", "/r"])).is_err());
    // The reports directory has no default: it is written by an intake and must live outside
    // the origin, so a rollout never guesses a place for it.
    assert!(nixdeploy::promote::parse_args(&args(&["--rings", "r.json"])).is_err());
    assert!(
        nixdeploy::promote::parse_args(&args(&["--rings", "r.json", "--ring-deadline", "60"]))
            .is_err()
    );
    assert!(
        nixdeploy::promote::parse_args(&args(&["--rings", "r.json", "--ring-deadline", "0"]))
            .is_err()
    );
    assert!(
        nixdeploy::promote::parse_args(&args(&["--rings", "r.json", "--ring-deadline", "x"]))
            .is_err()
    );
    let rings = nixdeploy::promote::parse_args(&args(&[
        "--rings",
        "r.json",
        "--ring-deadline=900",
        "--reports",
        "/reports",
    ]))
    .unwrap()
    .rings
    .expect("ring args");
    assert_eq!(rings.rings_file, PathBuf::from("r.json"));
    assert_eq!(rings.default_deadline, Some(900));
    assert_eq!(rings.reports_dir, PathBuf::from("/reports"));
}

// ---------------------------------------------------------------------------------------
// The happy path
// ---------------------------------------------------------------------------------------

#[test]
fn a_release_opens_ring_by_ring_each_after_the_previous_one_is_healthy_and_soaked() {
    let f = Fleet::new("happy");
    let old = fleet(0);
    let new = fleet(10);
    let base = f
        .plain("request-0", &old, None)
        .outcome
        .deployment_set_id
        .unwrap();

    // t=1000: only the canary gets the release. The request is NOT terminal.
    let view = open(f.run("request-1", &new, &base, 1000));
    assert_eq!(view.state, "rolling-out");
    assert_eq!(ring(&view, "canary").phase, "gating");
    assert_eq!(ring(&view, "early").phase, "pending");
    assert_eq!(f.stable_target("canary-1"), leaf_target(&new, "canary-1"));
    for host in ["early-1", "rest-1", "rest-2"] {
        assert_eq!(
            f.stable_target(host),
            leaf_target(&old, host),
            "{} must wait",
            host
        );
    }
    assert_eq!(f.generations(), 2);
    assert!(
        !f.result_path("request-1").exists(),
        "an unfinished rollout must leave no result: the queue would drop its GC roots"
    );
    // The closures of the rings that have not opened are still owed to the cache.
    assert_eq!(
        view.pending_targets,
        [
            leaf_target(&new, "early-1"),
            leaf_target(&new, "rest-1"),
            leaf_target(&new, "rest-2")
        ]
    );

    // Presenting the request again changes nothing and signs nothing.
    let again = open(f.run("request-1", &new, &base, 1100));
    assert_eq!(again.rings, view.rings);
    assert_eq!(f.generations(), 2);

    // A report about the OLD artifact is not evidence about the new one.
    f.report(
        "canary-1",
        &old["canary-1"],
        Outcome::AlreadyCurrent {
            rev: leaf_target(&old, "canary-1"),
        },
        1150,
    );
    assert_eq!(
        ring(&open(f.run("request-1", &new, &base, 1200)), "canary").phase,
        "gating"
    );

    // t=1300: the canary is healthy on the exact artifact. The soak starts NOW (not at 1000).
    f.healthy("canary-1", &new["canary-1"], 1290);
    let soaking = open(f.run("request-1", &new, &base, 1300));
    assert_eq!(ring(&soaking, "canary").phase, "soaking");
    assert_eq!(ring(&soaking, "canary").soak_until, Some(1900));
    assert_eq!(f.stable_target("early-1"), leaf_target(&old, "early-1"));

    // The soak is not over at 1899, and is at 1900.
    open(f.run("request-1", &new, &base, 1899));
    assert_eq!(f.stable_target("early-1"), leaf_target(&old, "early-1"));
    let early = open(f.run("request-1", &new, &base, 1900));
    assert_eq!(ring(&early, "canary").phase, "cleared");
    assert_eq!(ring(&early, "early").phase, "gating");
    assert_eq!(f.stable_target("early-1"), leaf_target(&new, "early-1"));
    assert_eq!(f.stable_target("rest-1"), leaf_target(&old, "rest-1"));
    assert_eq!(f.generations(), 3);

    // early: healthy at 2000, soak 300 -> opens `rest` at 2300.
    f.healthy("early-1", &new["early-1"], 1990);
    open(f.run("request-1", &new, &base, 2000));
    let rest = open(f.run("request-1", &new, &base, 2300));
    assert_eq!(ring(&rest, "rest").phase, "gating");
    assert_eq!(f.stable_target("rest-1"), leaf_target(&new, "rest-1"));
    assert_eq!(f.stable_target("rest-2"), leaf_target(&new, "rest-2"));
    assert_eq!(f.generations(), 4);

    // `rest` has two hosts and soak 0: it completes the moment BOTH are healthy.
    f.healthy("rest-1", &new["rest-1"], 2350);
    let waiting = open(f.run("request-1", &new, &base, 2400));
    let pending: Vec<_> = ring(&waiting, "rest")
        .members
        .iter()
        .filter(|m| m.verdict == "pending")
        .map(|m| m.host.as_str())
        .collect();
    assert_eq!(pending, ["rest-2"]);

    f.healthy("rest-2", &new["rest-2"], 2450);
    let done = f
        .run("request-1", &new, &base, 2500)
        .expect("the rollout is over");
    assert_eq!(done.outcome.status, PromotionStatus::Promoted);
    assert_eq!(done.outcome.generation, Some(4));
    assert_eq!(done.rollout.as_ref().unwrap().state, "completed");
    assert!(done.rollout.as_ref().unwrap().pending_targets.is_empty());
    assert_eq!(
        result_json(&f, "request-1")["outcome"]["status"],
        "promoted"
    );
    assert_eq!(
        result_json(&f, "request-1")["rollout"]["state"],
        "completed"
    );

    // The end state is exactly the whole candidate set, through four signed generations.
    for host in HOSTS {
        assert_eq!(f.stable_target(host), leaf_target(&new, host));
    }
    assert_eq!(f.generations(), 4);

    // The finished request is idempotent: presenting it again signs nothing.
    let repeat = f
        .run("request-1", &new, &base, 9999)
        .expect("still terminal");
    assert_eq!(repeat.outcome.status, PromotionStatus::Promoted);
    assert_eq!(f.generations(), 4);
}

// ---------------------------------------------------------------------------------------
// Stop on failure
// ---------------------------------------------------------------------------------------

#[test]
fn a_canary_that_rolls_itself_back_stops_the_release_before_any_other_ring_sees_it() {
    let f = Fleet::new("failure");
    let old = fleet(0);
    let new = fleet(10);
    let base = f
        .plain("request-0", &old, None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));

    f.report(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::HealthCheckFailed,
            detail: "mail gate: SMTP submission refused".to_string(),
        },
        1100,
    );
    let halted = open(f.run("request-1", &new, &base, 1200));
    assert_eq!(halted.state, "halted");
    assert_eq!(rollout::exit_code(&halted), rollout::EXIT_HALTED);
    assert!(
        halted.reason.as_deref().unwrap().contains("canary-1/nixos"),
        "{:?}",
        halted.reason
    );
    assert_eq!(ring(&halted, "canary").phase, "halted");
    assert_eq!(
        ring(&halted, "canary").members[0].verdict,
        "failed",
        "a halted rollout still says who stopped it"
    );

    // Days later, nothing has moved: later rings never receive the release.
    for now in [2000, 100_000, 10_000_000] {
        assert_eq!(open(f.run("request-1", &new, &base, now)).state, "halted");
    }
    for host in ["early-1", "rest-1", "rest-2"] {
        assert_eq!(f.stable_target(host), leaf_target(&old, host));
    }
    assert_eq!(f.generations(), 2);
    assert!(!f.result_path("request-1").exists());

    // The operator ends it. The request becomes terminal (not a builder fault, not a
    // promotion) and the opened ring keeps what it has: its host already rolled itself back.
    let ctx = f.ctx("release-1", 3000);
    let aborted = rollout::abort(
        &nixdeploy::release::ReleaseStore::new(&f.origin),
        &ctx,
        "request-1",
        "smtp regression in the new release",
    )
    .expect("abort");
    assert_eq!(aborted.state, "aborted");
    let result = result_json(&f, "request-1");
    assert_eq!(result["outcome"]["status"], "superseded");
    assert!(result["outcome"]["details"][0]
        .as_str()
        .unwrap()
        .contains("aborted"));
    assert_eq!(result["rollout"]["state"], "aborted");
    assert_eq!(f.stable_target("early-1"), leaf_target(&old, "early-1"));

    // Presenting it again returns the same end, still without signing anything.
    let repeat = f.run("request-1", &new, &base, 4000).expect("terminal");
    assert_eq!(repeat.outcome.status, PromotionStatus::Superseded);
    assert_eq!(f.generations(), 2);
}

#[test]
fn a_host_failing_during_the_soak_stops_the_rollout_too() {
    let f = Fleet::new("soak-failure");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    f.healthy("canary-1", &new["canary-1"], 1050);
    assert_eq!(
        ring(&open(f.run("request-1", &new, &base, 1100)), "canary").phase,
        "soaking"
    );

    // 200s into the soak the canary's services start failing and its receiver rolls back.
    f.report(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::RejectedTarget,
            detail: "pinned".to_string(),
        },
        1300,
    );
    assert_eq!(open(f.run("request-1", &new, &base, 1400)).state, "halted");
    assert_eq!(
        f.stable_target("early-1"),
        leaf_target(&fleet(0), "early-1")
    );
}

#[test]
fn a_transient_receiver_error_delays_the_ring_but_does_not_condemn_the_release() {
    let f = Fleet::new("transient");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    f.report(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::Manifest,
            detail: "fetching: timed out".to_string(),
        },
        1100,
    );
    assert_eq!(
        open(f.run("request-1", &new, &base, 1200)).state,
        "rolling-out"
    );
    f.healthy("canary-1", &new["canary-1"], 1300);
    assert_eq!(
        ring(&open(f.run("request-1", &new, &base, 1400)), "canary").phase,
        "soaking"
    );
}

// ---------------------------------------------------------------------------------------
// Deadline, resume, abort
// ---------------------------------------------------------------------------------------

#[test]
fn a_ring_that_never_reports_halts_at_the_deadline_and_resume_gives_it_a_fresh_window() {
    let f = Fleet::new("deadline");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));

    assert_eq!(
        open(f.run("request-1", &new, &base, 1000 + DEADLINE)).state,
        "rolling-out"
    );
    let late = open(f.run("request-1", &new, &base, 1001 + DEADLINE));
    assert_eq!(late.state, "halted");
    assert!(late.reason.unwrap().contains("canary-1/nixos"));

    // Resume: recorded as the operator's decision; the next step acts on it.
    let store = nixdeploy::release::ReleaseStore::new(&f.origin);
    let resumed = rollout::resume(&store, &f.ctx("release-1", 5000), "request-1").expect("resume");
    assert_eq!(resumed.state, "rolling-out");

    // A report from before the resume is the evidence that already failed; it does not count.
    f.healthy("canary-1", &new["canary-1"], 4999);
    assert_eq!(
        ring(&open(f.run("request-1", &new, &base, 5100)), "canary").phase,
        "gating"
    );
    // A fresh one does.
    f.healthy("canary-1", &new["canary-1"], 5200);
    assert_eq!(
        ring(&open(f.run("request-1", &new, &base, 5300)), "canary").phase,
        "soaking"
    );
}

#[test]
fn resume_of_a_rollout_that_is_not_halted_is_a_no_op_and_abort_is_idempotent() {
    let f = Fleet::new("noop");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    let store = nixdeploy::release::ReleaseStore::new(&f.origin);
    let before = f.rollout_records("request-1");
    rollout::resume(&store, &f.ctx("release-1", 1100), "request-1").unwrap();
    assert_eq!(
        f.rollout_records("request-1"),
        before,
        "nothing to resume, nothing written"
    );

    rollout::abort(&store, &f.ctx("release-1", 1200), "request-1", "first").unwrap();
    let after = f.rollout_records("request-1");
    rollout::abort(&store, &f.ctx("release-1", 1300), "request-1", "second").unwrap();
    assert_eq!(f.rollout_records("request-1"), after);
    assert!(rollout::resume(&store, &f.ctx("release-1", 1400), "no-such-rollout").is_err());
}

// ---------------------------------------------------------------------------------------
// Superseding releases
// ---------------------------------------------------------------------------------------

#[test]
fn another_promotion_that_takes_a_leaf_an_unopened_ring_was_waiting_for_supersedes_the_rollout() {
    let f = Fleet::new("overtaken-unopened");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    let canary_only = open(f.run("request-1", &new, &base, 1000));
    assert_eq!(canary_only.state, "rolling-out");
    let current = f.stable().deployment_set_id;

    // An unrelated plain promotion moves early-1 to something else entirely.
    let mut other = BTreeMap::new();
    other.insert("early-1".to_string(), entry(40));
    let mut args = f.args("request-2", &other, Some(&current), None);
    args.hosts.insert("early-1".to_string());
    let overtaking = promote(&args, 1100).expect("disjoint promotion");
    assert_eq!(overtaking.outcome.status, PromotionStatus::Promoted);

    f.healthy("canary-1", &new["canary-1"], 1150);
    let result = f.run("request-1", &new, &base, 1200).expect("terminal");
    assert_eq!(result.outcome.status, PromotionStatus::Superseded);
    assert!(
        result.outcome.details[0].contains("early-1"),
        "{:?}",
        result.outcome.details
    );
    assert_eq!(result.rollout.unwrap().state, "superseded");
    // The rollout stopped: early-1 holds the OTHER promotion's leaf, not the rollout's.
    assert_eq!(f.stable_target("early-1"), store_path(40, "system"));
    assert_eq!(f.stable_target("rest-1"), leaf_target(&fleet(0), "rest-1"));
    assert!(f.result_path("request-1").exists());
}

#[test]
fn a_newer_rollout_supersedes_an_older_one_the_first_time_the_older_is_stepped() {
    let f = Fleet::new("newer-rollout");
    let first = fleet(10);
    let second = fleet(20);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &first, &base, 1000));
    let mid = f.stable().deployment_set_id;

    // The builder saw the canary on release 1 and built release 2 on top of it.
    let view = open(f.run("request-2", &second, &mid, 1100));
    assert_eq!(view.state, "rolling-out");
    assert_eq!(
        f.stable_target("canary-1"),
        leaf_target(&second, "canary-1")
    );

    let older = f
        .run("request-1", &first, &base, 1200)
        .expect("the older rollout ends");
    assert_eq!(older.outcome.status, PromotionStatus::Superseded);
    assert_eq!(older.rollout.unwrap().state, "superseded");
    // ...and it did not undo or advance anything: the newer rollout's leaf stands.
    assert_eq!(
        f.stable_target("canary-1"),
        leaf_target(&second, "canary-1")
    );
    assert_eq!(
        f.stable_target("early-1"),
        leaf_target(&fleet(0), "early-1")
    );
    assert_eq!(f.generations(), 3);
}

#[test]
fn a_stale_request_whose_leaf_already_changed_is_superseded_without_any_rollout() {
    let f = Fleet::new("stale");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    // Somebody promotes canary-1 after the builder captured `base`.
    let mut other = BTreeMap::new();
    other.insert("canary-1".to_string(), entry(40));
    let mut args = f.args("request-2", &other, Some(&base), None);
    args.hosts.insert("canary-1".to_string());
    promote(&args, 10).expect("intervening promotion");

    let result = f
        .run("request-1", &fleet(10), &base, 1000)
        .expect("terminal");
    assert_eq!(result.outcome.status, PromotionStatus::Superseded);
    assert!(result.rollout.is_none());
    assert!(
        !f.origin.join("rollouts").exists(),
        "a request that never started leaves no log"
    );
}

#[test]
fn a_candidate_that_is_already_stable_is_unchanged_not_a_rollout() {
    let f = Fleet::new("unchanged");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    let result = f
        .run("request-1", &fleet(0), &base, 1000)
        .expect("terminal");
    assert_eq!(result.outcome.status, PromotionStatus::Unchanged);
    assert!(!f.origin.join("rollouts").exists());
}

// ---------------------------------------------------------------------------------------
// Crash safety and idempotency
// ---------------------------------------------------------------------------------------

#[test]
fn a_crash_between_promoting_a_ring_and_logging_it_is_repaired_without_promoting_twice() {
    let f = Fleet::new("crash");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    assert_eq!(f.generations(), 2);
    let log = f.origin.join("rollouts/request-1");
    let ring_zero_record = log.join(format!("{:020}.json", 2));
    assert!(
        ring_zero_record.exists(),
        "record 2 logs the canary promotion"
    );

    // The process died after the signed promotion landed but before it was logged.
    fs::remove_file(&ring_zero_record).unwrap();

    let view = open(f.run("request-1", &new, &base, 1100));
    assert_eq!(ring(&view, "canary").phase, "gating");
    assert!(ring_zero_record.exists(), "the promotion was logged again");
    assert_eq!(f.generations(), 2, "and nothing was signed a second time");
    assert_eq!(ring(&view, "canary").generation, Some(2));
}

#[test]
fn the_same_request_id_with_different_candidates_is_an_error_that_leaves_the_rollout_alone() {
    let f = Fleet::new("id-reuse");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    let records = f.rollout_records("request-1");
    let generations = f.generations();

    // A different candidate set under the same ID is NOT a terminal result: a result file is
    // what tells the queue the request is finished, and the rollout is still open.
    let other = fleet(20);
    let error = f
        .run("request-1", &other, &base, 1100)
        .expect_err("an infrastructure error, not a terminal rejection");
    assert!(matches!(error, PromoteError::Promote(_)), "{}", error);
    assert!(error.to_string().contains("different candidate set"));
    assert!(
        !f.result_path("request-1").exists(),
        "no result may be written"
    );
    assert_eq!(f.rollout_records("request-1"), records);
    assert_eq!(f.generations(), generations);

    // An invalid re-presented request is the same: it does not match the rollout either.
    let mut invalid = new.clone();
    invalid
        .get_mut("canary-1")
        .unwrap()
        .planes
        .get_mut("nixos")
        .unwrap()
        .artifact
        .provenance
        .source
        .revision = "moving-main".to_string();
    assert!(f.run("request-1", &invalid, &base, 1100).is_err());
    assert!(!f.result_path("request-1").exists());

    // The real request still finds its rollout and the rollout still finishes normally.
    f.healthy("canary-1", &new["canary-1"], 1150);
    let view = open(f.run("request-1", &new, &base, 1200));
    assert_eq!(ring(&view, "canary").phase, "soaking");
    assert!(!f.result_path("request-1").exists());
}

#[test]
fn once_started_a_rollout_never_consults_the_ring_file_again() {
    let f = Fleet::new("ring-file-frozen");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    f.healthy("canary-1", &new["canary-1"], 1050);

    // The inventory export is regenerated and is now invalid (a host listed twice, or not a
    // list of rings at all) or absent altogether. None of these writes a terminal result into
    // the open rollout's slot or stops it: the plan was frozen into the log at start.
    let duplicated = r#"[{"name":"canary","soak":0,"machines":["canary-1"]},{"name":"rest","soak":0,"machines":["canary-1"]}]"#;
    for rings_file in [Some(duplicated), Some(r#"{"not":"rings"}"#), None] {
        match rings_file {
            Some(text) => fs::write(&f.rings_file, text).unwrap(),
            None => fs::remove_file(&f.rings_file).unwrap(),
        }
        let view = open(f.run("request-1", &new, &base, 1100));
        assert_eq!(view.state, "rolling-out");
        assert_eq!(ring(&view, "canary").phase, "soaking");
        assert!(!f.result_path("request-1").exists());
    }
    let st = rollout::status(&f.origin, &f.public, &f.reports, Some("request-1")).unwrap();
    assert_eq!(st.rollouts[0].state, "rolling-out");

    // The rollout then carries on to its own terminal result, which is not shadowed.
    let store = nixdeploy::release::ReleaseStore::new(&f.origin);
    rollout::advance(&store, &f.ctx("release-1", 1700), None).unwrap();
    f.healthy("early-1", &new["early-1"], 1710);
    rollout::advance(&store, &f.ctx("release-1", 1750), None).unwrap();
    rollout::advance(&store, &f.ctx("release-1", 2050), None).unwrap();
    f.healthy("rest-1", &new["rest-1"], 2060);
    f.healthy("rest-2", &new["rest-2"], 2060);
    let report = rollout::advance(&store, &f.ctx("release-1", 2100), None).unwrap();
    assert_eq!(report.rollouts[0].state, "completed");
    assert_eq!(
        result_json(&f, "request-1")["outcome"]["status"],
        "promoted"
    );
}

// ---------------------------------------------------------------------------------------
// Rejections: fail closed, with a terminal result
// ---------------------------------------------------------------------------------------

#[test]
fn malformed_or_incomplete_ring_input_is_a_terminal_rejection_that_names_the_problem() {
    let f = Fleet::new("rejections");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();

    // A host the ring file does not place is never guessed into a ring.
    fs::write(
        &f.rings_file,
        r#"[{"name":"canary","soak":0,"machines":["canary-1"]}]"#,
    )
    .unwrap();
    let unplaced = f.run("request-1", &new, &base, 1000).expect("terminal");
    assert_eq!(unplaced.outcome.status, PromotionStatus::Rejected);
    let details = unplaced.outcome.details.join("\n");
    assert!(
        details.contains("early-1") && details.contains("in no ring"),
        "{}",
        details
    );

    // No gate deadline anywhere is a policy gap, not a default to invent.
    fs::write(&f.rings_file, RINGS).unwrap();
    let no_deadline = promote(
        &f.args("request-2", &new, Some(&base), f.ring_args(None)),
        1000,
    )
    .expect("terminal");
    assert_eq!(no_deadline.outcome.status, PromotionStatus::Rejected);
    assert!(no_deadline
        .outcome
        .details
        .join("\n")
        .contains("--ring-deadline"));

    // A per-ring deadline in the file satisfies it.
    fs::write(
        &f.rings_file,
        r#"[{"name":"canary","soak":0,"deadline":60,"machines":["canary-1"]},
            {"name":"all","soak":0,"deadline":60,"machines":["early-1","rest-1","rest-2"]}]"#,
    )
    .unwrap();
    let with_file_deadlines = promote(
        &f.args("request-3", &new, Some(&base), f.ring_args(None)),
        1000,
    );
    assert!(matches!(
        with_file_deadlines,
        Err(PromoteError::RolloutOpen(_))
    ));

    // A ring file that is not valid is rejected, every problem at once.
    fs::write(
        &f.rings_file,
        r#"[{"name":"a","soak":1,"machines":["x"]},{"name":"a","soak":1,"machines":["x"]}]"#,
    )
    .unwrap();
    let broken = f.run("request-4", &new, &base, 1000).expect("terminal");
    assert_eq!(broken.outcome.status, PromotionStatus::Rejected);
    assert!(broken.outcome.details.join("\n").contains("defined twice"));

    // A rollout composes onto an existing release: there is nothing to stage the first one onto.
    fs::write(&f.rings_file, RINGS).unwrap();
    let no_base = promote(
        &f.args("request-5", &new, None, f.ring_args(Some(60))),
        1000,
    )
    .expect("terminal");
    assert_eq!(no_base.outcome.status, PromotionStatus::Rejected);
    assert!(no_base.outcome.details.join("\n").contains("expected base"));

    // The request ID names a directory, so it must be a safe name.
    let bad_id = f.run("../escape", &new, &base, 1000).expect("terminal");
    assert_eq!(bad_id.outcome.status, PromotionStatus::Rejected);

    // None of those created any ring state.
    let rollouts = fs::read_dir(f.origin.join("rollouts"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(rollouts, 1, "only request-3 (accepted) has a rollout");
}

#[test]
fn a_missing_ring_file_is_an_infrastructure_error_with_no_result() {
    let f = Fleet::new("missing-ring-file");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    fs::remove_file(&f.rings_file).unwrap();
    let error = f
        .run("request-1", &fleet(10), &base, 1000)
        .expect_err("retryable");
    assert!(matches!(error, PromoteError::Read(..)), "{}", error);
    assert!(!f.result_path("request-1").exists());
}

// ---------------------------------------------------------------------------------------
// Trust: the log feeds a signature, so it is signed
// ---------------------------------------------------------------------------------------

#[test]
fn a_tampered_rollout_record_is_refused_and_isolated_from_other_rollouts() {
    let f = Fleet::new("tamper");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    // request-a stages the canary and early rings only...
    let mut args_a = f.args(
        "request-a",
        &fleet(10),
        Some(&base),
        f.ring_args(Some(DEADLINE)),
    );
    args_a.hosts.insert("canary-1".to_string());
    args_a.hosts.insert("early-1".to_string());
    assert!(matches!(
        promote(&args_a, 1000),
        Err(PromoteError::RolloutOpen(_))
    ));
    // ...so a second, independent rollout on a disjoint host is not the older work.
    let mut only_rest = BTreeMap::new();
    only_rest.insert("rest-1".to_string(), entry(40));
    let mut args = f.args(
        "request-b",
        &only_rest,
        Some(&base),
        f.ring_args(Some(DEADLINE)),
    );
    args.hosts.insert("rest-1".to_string());
    // (request-a already moved canary-1; rest-1 is not planned by it, so b rebases.)
    assert!(matches!(
        promote(&args, 1000),
        Err(PromoteError::RolloutOpen(_))
    ));

    // Tamper with request-a's first record: change a candidate artifact in its plan.
    let first = f
        .origin
        .join("rollouts/request-a")
        .join(format!("{:020}.json", 1));
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&first).unwrap()).unwrap();
    let payload = value["payload"].as_str().unwrap().to_string();
    let swapped = if payload.starts_with('e') { 'f' } else { 'e' };
    value["payload"] = format!("{}{}", swapped, &payload[1..]).into();
    fs::write(&first, serde_json::to_vec(&value).unwrap()).unwrap();

    let report = rollout::advance(
        &nixdeploy::release::ReleaseStore::new(&f.origin),
        &f.ctx("release-1", 1100),
        None,
    )
    .expect("advance isolates a bad rollout");
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].rollout_id, "request-a");
    assert!(
        report.errors[0].error.contains("untrusted"),
        "{}",
        report.errors[0].error
    );
    assert_eq!(report.rollouts.len(), 1);
    assert_eq!(report.rollouts[0].rollout_id, "request-b");

    // Read-only inspection verifies with the public key and also refuses it.
    let status = rollout::status(&f.origin, &f.public, &f.reports, None).expect("status");
    assert_eq!(status.errors.len(), 1);
    assert!(rollout::status(&f.origin, &f.public, &f.reports, Some("request-a")).is_err());
}

#[test]
fn a_record_signed_by_any_other_key_is_not_accepted() {
    let f = Fleet::new("wrong-key");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &fleet(10), &base, 1000));
    let other = SigningKey::from_bytes(&[99u8; 32]);
    let other_public = format!(
        "other-1:{}",
        BASE64.encode(other.verifying_key().to_bytes())
    );
    assert!(rollout::status(&f.origin, &other_public, &f.reports, Some("request-1")).is_err());
}

// ---------------------------------------------------------------------------------------
// The operator surface
// ---------------------------------------------------------------------------------------

#[test]
fn status_is_read_only_and_advance_drives_every_open_rollout_to_the_same_result() {
    let f = Fleet::new("operator");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    f.healthy("canary-1", &new["canary-1"], 1050);

    let listing = |dir: &Path| -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        fn walk(dir: &Path, out: &mut BTreeSet<String>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                out.insert(entry.path().display().to_string());
                if entry.path().is_dir() {
                    walk(&entry.path(), out);
                }
            }
        }
        walk(dir, &mut out);
        out
    };
    let before = listing(&f.dir);
    let command = Command::Status {
        origin: f.origin.clone(),
        public_key: f.public.clone(),
        reports: f.reports.clone(),
        id: None,
    };
    let json = rollout::run_command(&command, &mut Cursor::new(Vec::new()), 1100)
        .expect("status")
        .json;
    assert_eq!(listing(&f.dir), before, "status must not write anything");
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["rollouts"][0]["rolloutId"], "request-1");
    assert_eq!(
        parsed["rollouts"][0]["rings"][0]["members"][0]["verdict"],
        "healthy"
    );

    // A timer-driven `rollout advance` (no request in hand) carries the rollout all the way
    // and leaves the result file the queue is waiting for.
    let advance = |now: u64| {
        let command = Command::Advance {
            origin: f.origin.clone(),
            signing_key_file: f.key_file.clone(),
            reports: f.reports.clone(),
            id: None,
        };
        let json = rollout::run_command(&command, &mut Cursor::new(Vec::new()), now)
            .unwrap()
            .json;
        serde_json::from_str::<serde_json::Value>(&json).unwrap()
    };
    advance(1100); // gate passed
    advance(1700); // soak over -> early opens
    f.healthy("early-1", &new["early-1"], 1710);
    advance(1800);
    advance(2100); // early soak over -> rest opens
    f.healthy("rest-1", &new["rest-1"], 2110);
    f.healthy("rest-2", &new["rest-2"], 2110);
    let last = advance(2200);
    assert_eq!(last["rollouts"][0]["state"], "completed");
    assert_eq!(
        result_json(&f, "request-1")["outcome"]["status"],
        "promoted"
    );
    for host in HOSTS {
        assert_eq!(f.stable_target(host), leaf_target(&new, host));
    }
    // A finished rollout is not reported again on later passes.
    assert_eq!(advance(9000)["rollouts"].as_array().unwrap().len(), 0);
}

#[test]
fn ingest_installs_a_valid_report_and_refuses_anything_else() {
    let f = Fleet::new("ingest");
    let good = Report {
        version: REPORT_VERSION,
        host: "canary-1".to_string(),
        plane: "nixos".to_string(),
        deployment_set_id: None,
        target: Some(store_path(11, "system")),
        closure_digest: None,
        outcome: Outcome::AlreadyCurrent {
            rev: store_path(11, "system"),
        },
        reported_at: 5,
    };
    let command = Command::Ingest {
        reports: f.reports.clone(),
    };
    let stored = rollout::run_command(&command, &mut Cursor::new(good.to_bytes()), 10)
        .expect("ingest")
        .json;
    assert!(stored.contains("canary-1/nixos.json"), "{}", stored);
    assert_eq!(
        report::load(&f.reports, "canary-1", "nixos").unwrap(),
        Some(good)
    );

    for body in [
        b"not json".to_vec(),
        br#"{"version":1,"host":"../x","plane":"nixos","outcome":{"outcome":"alreadyCurrent","rev":"r"},"reportedAt":1}"#
            .to_vec(),
        vec![b' '; report::MAX_REPORT_BYTES + 1],
    ] {
        assert!(rollout::run_command(&command, &mut Cursor::new(body), 0).is_err());
    }
    assert_eq!(fs::read_dir(&f.reports).unwrap().count(), 1);
}

// ---------------------------------------------------------------------------------------
// The loop closes: a real receiver run produces the report the gate consumes
// ---------------------------------------------------------------------------------------

struct StableFetcher {
    body: String,
}

impl Fetcher for StableFetcher {
    fn get(&self, url: &str) -> Result<String, String> {
        assert!(url.ends_with("/channels/stable.json"), "{}", url);
        Ok(self.body.clone())
    }
}

struct EverythingPresent;

impl LocalStore for EverythingPresent {
    fn is_present(&self, _store_path: &str) -> Result<bool, DeltaError> {
        Ok(true)
    }
}

struct NoNarinfo;

impl NarinfoSource for NoNarinfo {
    fn fetch(&self, store_path: &str) -> Result<Narinfo, DeltaError> {
        Err(DeltaError::NarinfoFetch(
            store_path.to_string(),
            "unused".to_string(),
        ))
    }
}

struct ReceiverEnv {
    host: String,
    fetcher: StableFetcher,
}

impl Env for ReceiverEnv {
    fn hostname(&self) -> Result<String, String> {
        Ok(self.host.clone())
    }
    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetcher
    }
    fn delta_sources(&self, _cfg: &ReceiverConfig) -> Result<DeltaSources, String> {
        Ok(DeltaSources {
            store: Box::new(EverythingPresent),
            narinfo: Box::new(NoNarinfo),
        })
    }
    fn compatibility_facts(&self, _cfg: &ReceiverConfig) -> Result<CompatibilityFacts, String> {
        Ok(CompatibilityFacts {
            system: "x86_64-linux".to_string(),
            store_version: "2.35.1".to_string(),
        })
    }
    fn realize(&self, _cfg: &ReceiverConfig, _target: &str) -> Result<(), String> {
        // The store of this world already holds every path (`EverythingPresent`).
        Ok(())
    }
    fn shipped_config(
        &self,
        cfg: &ReceiverConfig,
        _target: &str,
    ) -> Result<Option<String>, String> {
        // Every closure of this world ships the receiving config's own plane and gate.
        Ok(Some(
            serde_json::json!({
                "plane": { "name": cfg.plane.name, "backend": cfg.plane.backend.as_str() },
                "healthGate": cfg.health_gate,
            })
            .to_string(),
        ))
    }
    fn now_unix(&self) -> u64 {
        1_700_000_000
    }
    fn pause(&self, _duration: std::time::Duration) {}
    fn boot_id(&self) -> Result<String, String> {
        Ok("test-boot".to_string())
    }
}

/// One-shot HTTP server standing in for the intake: answers the first request and returns its
/// request line, headers and body.
fn intake(status: u16) -> (String, mpsc::Receiver<(String, Vec<u8>)>) {
    intake_requests(status, 1)
}

/// [`intake`] for a run that uploads more than once (a full check followed by unchanged ticks).
fn intake_requests(status: u16, requests: usize) -> (String, mpsc::Receiver<(String, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end().to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            write!(
                stream,
                "HTTP/1.1 {} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                status
            )
            .unwrap();
            tx.send((request_line.trim_end().to_string(), body))
                .unwrap();
        }
    });
    (format!("http://{}/nixdeploy", address), rx)
}

fn receiver_config(f: &Fleet, report_url: &str) -> PathBuf {
    let state = f.dir.join("receiver-state");
    let current = f.dir.join("current-path");
    fs::write(&current, store_path(1, "system")).unwrap();
    let activate = format!("/bin/sh -c 'printf %s $0 > {}'", current.display());
    let current_cmd = format!("/bin/sh -c 'cat {}'", current.display());
    let config = serde_json::json!({
        "manifest": { "url": "https://releases.example/channels/stable.json", "publicKey": f.public },
        "plane": { "name": "nixos", "backend": "nixos" },
        "stateDirectory": state,
        "activation": { "activate": activate, "currentPath": current_cmd },
        "healthGate": [],
        "metrics": {},
        "report": { "url": report_url }
    });
    let path = f.dir.join("receiver.json");
    fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    path
}

#[test]
fn a_real_receiver_run_reports_what_the_gate_needs_and_the_gate_opens_on_it() {
    let f = Fleet::new("loop");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    let stable = f.stable();

    // The canary host runs its real receiver against the real signed channel.
    let (url, uploaded) = intake(201);
    let config = receiver_config(&f, &url);
    let env = ReceiverEnv {
        host: "canary-1".to_string(),
        fetcher: StableFetcher {
            body: fs::read_to_string(f.origin.join("channels/stable.json")).unwrap(),
        },
    };
    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert_eq!(
        outcome,
        Outcome::Converged {
            from: store_path(1, "system"),
            to: leaf_target(&new, "canary-1"),
        }
    );

    // The upload names the host, the exact signed artifact and the release it read.
    let (request_line, body) = uploaded.recv().unwrap();
    assert_eq!(request_line, "PUT /nixdeploy/canary-1/nixos.json HTTP/1.1");
    let sent = report::parse(&body).expect("the receiver's upload parses");
    assert_eq!(sent.host, "canary-1");
    assert_eq!(sent.outcome, outcome);
    assert_eq!(
        sent.deployment_set_id.as_deref(),
        Some(stable.deployment_set_id.as_str())
    );
    assert_eq!(
        sent.target.as_deref(),
        Some(leaf_target(&new, "canary-1").as_str())
    );
    assert_eq!(
        sent.closure_digest.as_deref(),
        Some(
            new["canary-1"].planes["nixos"]
                .artifact
                .closure_digest
                .as_str()
        )
    );
    assert_eq!(sent.reported_at, 1_700_000_000);

    // The intake installs it; the very next step sees the ring healthy.
    report::store(&f.reports, &sent, sent.reported_at).expect("intake");
    let view = open(f.run("request-1", &new, &base, 1100));
    assert_eq!(ring(&view, "canary").phase, "soaking");
}

#[test]
fn an_unchanged_tick_still_reports_the_exact_artifact_the_gate_needs() {
    let f = Fleet::new("loop-unchanged");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    let stable = f.stable();

    // Two runs against ONE unchanged channel, both reporting to the same intake: the first
    // converges, the second is the unchanged-publication tick.
    let (url, uploaded) = intake_requests(201, 2);
    let config = receiver_config(&f, &url);
    let env = ReceiverEnv {
        host: "canary-1".to_string(),
        fetcher: StableFetcher {
            body: fs::read_to_string(f.origin.join("channels/stable.json")).unwrap(),
        },
    };
    let target = leaf_target(&new, "canary-1");

    assert_eq!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged {
            from: store_path(1, "system"),
            to: target.clone(),
        }
    );
    let (_, first_body) = uploaded.recv().unwrap();
    report::parse(&first_body).expect("the converging run's report parses");

    // The unchanged tick must still say which exact artifact this host is healthy on: a
    // staged rollout's gate reads reports, not the receiver's exit code.
    let unchanged = nixdeploy::receive::run_with(&config, &env);
    assert_eq!(
        unchanged,
        Outcome::AlreadyCurrent {
            rev: target.clone()
        }
    );
    let (_, second_body) = uploaded.recv().unwrap();
    let sent = report::parse(&second_body).expect("the unchanged run's report parses");
    assert_eq!(sent.outcome, unchanged);
    assert_eq!(
        sent.deployment_set_id.as_deref(),
        Some(stable.deployment_set_id.as_str())
    );
    assert_eq!(sent.target.as_deref(), Some(target.as_str()));
    assert_eq!(
        sent.closure_digest.as_deref(),
        Some(
            new["canary-1"].planes["nixos"]
                .artifact
                .closure_digest
                .as_str()
        )
    );

    // That report alone takes the canary ring past its deadline check.
    report::store(&f.reports, &sent, sent.reported_at).expect("intake");
    let view = open(f.run("request-1", &new, &base, 1100));
    assert_eq!(ring(&view, "canary").phase, "soaking");
}

#[test]
fn a_failing_report_upload_never_changes_what_the_receiver_decided() {
    let f = Fleet::new("report-failure");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));

    for url in ["http://127.0.0.1:1/nowhere".to_string(), intake(500).0] {
        let config = receiver_config(&f, &url);
        let env = ReceiverEnv {
            host: "canary-1".to_string(),
            fetcher: StableFetcher {
                body: fs::read_to_string(f.origin.join("channels/stable.json")).unwrap(),
            },
        };
        assert!(
            matches!(
                nixdeploy::receive::run_with(&config, &env),
                Outcome::Converged { .. }
            ),
            "the activation happened; an unreachable intake does not undo or fail it"
        );
    }
}

#[test]
fn a_receiver_without_report_config_sends_nothing_and_old_config_files_still_parse() {
    let f = Fleet::new("no-report");
    let config = serde_json::json!({
        "manifest": { "url": "https://releases.example/channels/stable.json", "publicKey": f.public },
        "plane": { "name": "nixos", "backend": "nixos" },
        "activation": { "activate": "/bin/true", "currentPath": "/bin/true" }
    });
    let path = f.dir.join("old-config.json");
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let parsed = nixdeploy::receive::load_config(&path).expect("a config without `report` parses");
    assert!(!parsed.report.is_enabled());
}

// ---------------------------------------------------------------------------------------
// The binary: what a supervisor sees
// ---------------------------------------------------------------------------------------

#[test]
fn the_binary_keeps_waiting_halted_and_finished_apart_by_exit_code() {
    use std::process::Command as Process;

    let f = Fleet::new("binary");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    let targets = f.dir.join("targets-binary.json");
    fs::write(&targets, serde_json::to_vec(&new).unwrap()).unwrap();
    let promote_cmd = || {
        let mut cmd = Process::new(env!("CARGO_BIN_EXE_nixdeploy"));
        cmd.args(["promote", "--targets"])
            .arg(&targets)
            .arg("--origin")
            .arg(&f.origin)
            .args(["--expected-base", &base, "--signing-key-file"])
            .arg(&f.key_file)
            .args([
                "--request-id",
                "request-1",
                "--published-at",
                WHEN,
                "--result",
            ])
            .arg(f.result_path("request-1"))
            .arg("--rings")
            .arg(&f.rings_file)
            .args(["--ring-deadline", "1800", "--reports"])
            .arg(&f.reports);
        cmd
    };
    let json = |out: &std::process::Output| -> serde_json::Value {
        serde_json::from_slice(&out.stdout).expect("one JSON document on stdout")
    };

    // Waiting: exit 75, a status on stdout, and no result for the queue to mistake for an end.
    let waiting = promote_cmd().output().unwrap();
    assert_eq!(
        waiting.status.code(),
        Some(75),
        "{}",
        String::from_utf8_lossy(&waiting.stderr)
    );
    assert_eq!(json(&waiting)["state"], "rolling-out");
    assert!(!f.result_path("request-1").exists());

    // Halted: a different code, so "needs a human" is not confused with "wait".
    f.report(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::HealthCheckFailed,
            detail: "x".to_string(),
        },
        1,
    );
    let halted = promote_cmd().output().unwrap();
    assert_eq!(halted.status.code(), Some(79));
    assert_eq!(json(&halted)["state"], "halted");

    // An operator command works through the same binary, read-only with only the public key.
    let status = Process::new(env!("CARGO_BIN_EXE_nixdeploy"))
        .args(["rollout", "status", "--origin"])
        .arg(&f.origin)
        .args(["--public-key", &f.public, "--reports"])
        .arg(&f.reports)
        .output()
        .unwrap();
    assert_eq!(status.status.code(), Some(0));
    assert_eq!(json(&status)["rollouts"][0]["state"], "halted");

    let abort = Process::new(env!("CARGO_BIN_EXE_nixdeploy"))
        .args(["rollout", "abort", "--origin"])
        .arg(&f.origin)
        .arg("--signing-key-file")
        .arg(&f.key_file)
        .args(["--id", "request-1", "--reason", "test"])
        .output()
        .unwrap();
    assert_eq!(abort.status.code(), Some(0));

    // Finished: exit 0 and the result file exists.
    let finished = promote_cmd().output().unwrap();
    assert_eq!(finished.status.code(), Some(0));
    assert_eq!(
        result_json(&f, "request-1")["outcome"]["status"],
        "superseded"
    );

    // Usage errors keep their own code.
    let bare = Process::new(env!("CARGO_BIN_EXE_nixdeploy"))
        .arg("rollout")
        .output()
        .unwrap();
    assert_eq!(bare.status.code(), Some(64));
    let orphan_option = Process::new(env!("CARGO_BIN_EXE_nixdeploy"))
        .args(["promote", "--ring-deadline", "5"])
        .output()
        .unwrap();
    assert_eq!(orphan_option.status.code(), Some(64));
}

// ---------------------------------------------------------------------------------------
// An open rollout reserves the leaves it plans: the newest work wins
// ---------------------------------------------------------------------------------------

/// A partial build of `early-1` only, made against `base`, whose request is older than any
/// rollout that was started from the same base.
fn older_early_only(f: &Fleet, id: &str, base: &str, rings: bool) -> PromoteArgs {
    let mut older = fleet(0);
    older.insert("early-1".to_string(), entry(40));
    let mut args = f.args(
        id,
        &older,
        Some(base),
        if rings {
            f.ring_args(Some(DEADLINE))
        } else {
            None
        },
    );
    args.hosts = ["early-1".to_string()].into_iter().collect();
    args
}

#[test]
fn an_older_request_with_rings_cannot_take_a_leaf_an_open_rollout_has_planned() {
    let f = Fleet::new("reserve-rings");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    // N, the newer work (the queue processes newest first), opens its canary ring.
    let newer = fleet(10);
    open(f.run("request-N", &newer, &base, 1000));

    // O was built against the same base, for early-1 only. early-1 is in N's unopened `early`
    // ring, where stable still carries the base's value, so the leaf compare-and-swap alone
    // would let O through; the reservation does not.
    let older = promote(&older_early_only(&f, "request-O", &base, true), 1001)
        .expect("a terminal result, not an open rollout");
    assert_eq!(older.outcome.status, PromotionStatus::Superseded);
    assert!(older.rollout.is_none());
    let details = older.outcome.details.join("\n");
    assert!(
        details.contains("early-1") && details.contains("request-N"),
        "{}",
        details
    );
    assert_eq!(
        f.stable_target("early-1"),
        leaf_target(&fleet(0), "early-1"),
        "O must not have moved the leaf"
    );
    assert!(!f.origin.join("rollouts/request-O").exists());
    assert!(f.result_path("request-O").exists());

    // N is untouched and carries on.
    f.healthy("canary-1", &newer["canary-1"], 1050);
    let view = open(f.run("request-N", &newer, &base, 1100));
    assert_eq!(ring(&view, "canary").phase, "soaking");
}

#[test]
fn an_older_plain_request_cannot_take_a_leaf_an_open_rollout_has_planned() {
    let f = Fleet::new("reserve-plain");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    let newer = fleet(10);
    open(f.run("request-N", &newer, &base, 1000));
    let generations = f.generations();

    // The same request without --rings, exactly as plain mode would treat it: newest wins.
    let older = promote(&older_early_only(&f, "request-O", &base, false), 1001).expect("terminal");
    assert_eq!(older.outcome.status, PromotionStatus::Superseded);
    assert_eq!(f.generations(), generations);
    assert_eq!(
        f.stable_target("early-1"),
        leaf_target(&fleet(0), "early-1")
    );
    // A request for nothing the rollout plans is still an ordinary rebased promotion, and a
    // retry of work that already landed is still `unchanged`.
    let mut elsewhere = BTreeMap::new();
    elsewhere.insert("new-host".to_string(), entry(50));
    let mut args = f.args("request-P", &elsewhere, Some(&base), None);
    args.hosts.insert("new-host".to_string());
    assert_eq!(
        promote(&args, 1002).unwrap().outcome.status,
        PromotionStatus::Promoted
    );
    assert_eq!(
        promote(&args, 1003).unwrap().outcome.status,
        PromotionStatus::Unchanged
    );

    // The rollout ends only by its own rules; after it ends its leaves are free again.
    let store = nixdeploy::release::ReleaseStore::new(&f.origin);
    rollout::abort(&store, &f.ctx("release-1", 1100), "request-N", "test").unwrap();
    let after_abort = f.stable().deployment_set_id;
    let retry = promote(
        &older_early_only(&f, "request-Q", &after_abort, false),
        1200,
    )
    .unwrap();
    assert_eq!(retry.outcome.status, PromotionStatus::Promoted);
    assert_eq!(f.stable_target("early-1"), store_path(40, "system"));
}

#[test]
fn a_request_built_on_the_rollouts_opened_rings_is_newer_work_and_wins() {
    let f = Fleet::new("reserve-newer");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    let first = fleet(10);
    open(f.run("request-N", &first, &base, 1000));
    // The builder saw N's canary (stable moved on) and built on top of it: newer than N.
    let mid = f.stable().deployment_set_id;
    let newer = promote(&older_early_only(&f, "request-M", &mid, false), 1001).unwrap();
    assert_eq!(newer.outcome.status, PromotionStatus::Promoted);
    assert_eq!(f.stable_target("early-1"), store_path(40, "system"));

    // N loses the contested leaf the first time it is stepped, as before.
    let ended = f.run("request-N", &first, &base, 1100).expect("terminal");
    assert_eq!(ended.outcome.status, PromotionStatus::Superseded);
}

#[test]
fn a_newer_rollout_wins_a_leaf_the_older_one_has_not_opened_yet() {
    let f = Fleet::new("reserve-rollouts");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    // R stages canary-1 and rest-1.
    let r = fleet(10);
    open(f.run_hosts("request-R", &r, &base, 1000, &["canary-1", "rest-1"]));
    // S was built on top of R's canary (a newer base) for early-1 and rest-1, so its first
    // ring is `early` and its `rest` ring is not open yet: rest-1 is contested by two
    // rollouts that have both not opened it.
    let mid = f.stable().deployment_set_id;
    let s = fleet(20);
    open(f.run_hosts("request-S", &s, &mid, 1010, &["early-1", "rest-1"]));

    // R is the older work: it ends at its next step instead of taking rest-1 from S later.
    let ended = f
        .run_hosts("request-R", &r, &base, 1100, &["canary-1", "rest-1"])
        .expect("terminal");
    assert_eq!(ended.outcome.status, PromotionStatus::Superseded);
    assert!(
        ended.outcome.details.join("\n").contains("request-S"),
        "{:?}",
        ended.outcome.details
    );
    assert_eq!(f.stable_target("rest-1"), leaf_target(&fleet(0), "rest-1"));
    // S is still open and still owns its leaves.
    let status = rollout::status(&f.origin, &f.public, &f.reports, Some("request-S")).unwrap();
    assert_eq!(status.rollouts[0].state, "rolling-out");
}

// ---------------------------------------------------------------------------------------
// A revert does not make an open rollout the newer work
// ---------------------------------------------------------------------------------------

#[test]
fn work_built_after_a_revert_to_an_open_rollouts_base_is_not_dropped_for_that_rollout() {
    for rings in [true, false] {
        let f = Fleet::new(if rings {
            "revert-rings"
        } else {
            "revert-plain"
        });
        let base = f
            .plain("request-0", &fleet(0), None)
            .outcome
            .deployment_set_id
            .unwrap();
        // N opens its canary (generation 2) ...
        let newer = fleet(10);
        open(f.run("request-N", &newer, &base, 1000));
        let canary_released = f.stable().deployment_set_id;
        // ... and the operator reverts the fleet to the base (generation 3) without aborting N.
        // Promoting the base again moves the base to generation 3 in the journal.
        let revert = f.plain("request-revert", &fleet(0), Some(&canary_released));
        assert_eq!(revert.outcome.status, PromotionStatus::Promoted);
        assert_eq!(revert.outcome.generation, Some(3));
        assert_eq!(f.stable().deployment_set_id, base);

        // A hotfix for early-1 is built on the current stable, i.e. on the base again. It is
        // newer than N, which the revert has already undone; N's unopened `early` ring must
        // not make the queue drop it as `superseded` (final).
        let hotfix = promote(&older_early_only(&f, "request-H", &base, rings), 1100);
        if rings {
            let view = open(hotfix);
            assert_eq!(ring(&view, "early").phase, "gating");
        } else {
            assert_eq!(
                hotfix.expect("terminal").outcome.status,
                PromotionStatus::Promoted
            );
        }
        assert_eq!(f.stable_target("early-1"), store_path(40, "system"));

        // N is the work that ends, at its next step.
        let ended = f.run("request-N", &newer, &base, 1200).expect("terminal");
        assert_eq!(ended.outcome.status, PromotionStatus::Superseded);
        assert_eq!(f.stable_target("early-1"), store_path(40, "system"));
    }
}

#[test]
fn a_rollout_is_dated_from_its_own_log_not_from_where_its_base_sits_in_the_journal_today() {
    let f = Fleet::new("dated-by-log");
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    let newer = fleet(10);
    open(f.run("request-N", &newer, &base, 1000));
    // Fleet: base (1) -> N's canary (2) -> base (3) -> N's canary set again (4). N is alive
    // again (its opened ring carries its candidate), and the base's newest generation is 3.
    let with_canary = f.stable().deployment_set.hosts.clone();
    let canary_released = f.stable().deployment_set_id;
    f.plain("request-revert", &fleet(0), Some(&canary_released));
    let again = f.plain("request-again", &with_canary, Some(&base));
    assert_eq!(again.outcome.generation, Some(4));
    assert_eq!(again.outcome.deployment_set_id.unwrap(), canary_released);

    // A hotfix built on the base while it was stable (generation 3) is newer than N, which
    // started from the base at generation 1.
    let hotfix = promote(&older_early_only(&f, "request-H", &base, false), 1100).expect("terminal");
    assert_eq!(hotfix.outcome.status, PromotionStatus::Promoted);
    assert_eq!(f.stable_target("early-1"), store_path(40, "system"));
}

#[test]
fn a_rollout_that_the_next_step_would_end_reserves_nothing() {
    let f = Fleet::new("dead-reservation");
    let z = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    // A is Z with one unrelated host changed; N starts from A.
    let mut a_hosts = fleet(0);
    a_hosts.insert("rest-2".to_string(), entry(60));
    let a = f
        .plain("request-a", &a_hosts, Some(&z))
        .outcome
        .deployment_set_id
        .unwrap();
    let mut newer = a_hosts.clone();
    for host in ["canary-1", "early-1"] {
        newer.insert(host.to_string(), entry(70));
    }
    open(f.run_hosts("request-N", &newer, &a, 1000, &["canary-1", "early-1"]));
    let canary_released = f.stable().deployment_set_id;
    f.plain("request-revert", &a_hosts, Some(&canary_released));

    // N's opened ring was reverted: it is dead, but nobody has stepped it yet. A request built
    // on the older Z whose early-1 is unchanged since is still a valid rebase, and N's
    // reservation of early-1 must not take it away.
    let rebase = promote(&older_early_only(&f, "request-Z", &z, false), 1100).expect("terminal");
    assert_eq!(rebase.outcome.status, PromotionStatus::Promoted);
    assert_eq!(f.stable_target("early-1"), store_path(40, "system"));
}

// ---------------------------------------------------------------------------------------
// Crash safety of the first record
// ---------------------------------------------------------------------------------------

#[test]
fn a_rollout_directory_without_a_record_is_not_a_rollout_and_never_wedges_the_request() {
    let f = Fleet::new("empty-dir");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    // A process died between creating the directory and writing record 1 (a stray temp file
    // from an interrupted write is no record either).
    let dir = f.origin.join("rollouts/request-1");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(".00000000000000000001.json.1.immutable.tmp"),
        b"half",
    )
    .unwrap();

    // Neither the operator surface nor other promotions see an error or a rollout ...
    let store = nixdeploy::release::ReleaseStore::new(&f.origin);
    let report = rollout::advance(&store, &f.ctx("release-1", 900), None).unwrap();
    assert!(report.rollouts.is_empty() && report.errors.is_empty());
    let listing = rollout::status(&f.origin, &f.public, &f.reports, None).unwrap();
    assert!(listing.rollouts.is_empty() && listing.errors.is_empty());

    // ... and the request simply starts, at any later time.
    let view = open(f.run("request-1", &new, &base, 1000));
    assert_eq!(view.state, "rolling-out");
    assert_eq!(ring(&view, "canary").phase, "gating");
    assert_eq!(
        f.rollout_records("request-1"),
        3,
        "records 1 and 2 plus the leftover"
    );
}

// ---------------------------------------------------------------------------------------
// The reports directory is not trusted
// ---------------------------------------------------------------------------------------

fn finishes_within<T: Send + 'static>(
    seconds: u64,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(std::time::Duration::from_secs(seconds))
        .ok()
}

fn mkfifo(path: &Path) {
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
}

#[test]
fn a_fifo_symlink_or_huge_file_in_the_reports_dir_cannot_stall_the_promotion_lock() {
    let f = Fleet::new("hostile-reports");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));

    // canary-1's slot is a FIFO nobody ever writes to: opening or reading it would block.
    fs::create_dir_all(f.reports.join("canary-1")).unwrap();
    mkfifo(&f.reports.join("canary-1/nixos.json"));

    let origin = f.origin.clone();
    let key = f.key_file.clone();
    let reports = f.reports.clone();
    let advanced = finishes_within(10, move || {
        rollout::run_command(
            &Command::Advance {
                origin,
                signing_key_file: key,
                reports,
                id: None,
            },
            &mut Cursor::new(Vec::new()),
            1100,
        )
    })
    .expect("advance must not block on a FIFO")
    .expect("advance");
    let parsed: serde_json::Value = serde_json::from_str(&advanced.json).unwrap();
    let member = &parsed["rollouts"][0]["rings"][0]["members"][0];
    assert_eq!(member["verdict"], "pending");
    assert!(
        member["detail"]
            .as_str()
            .unwrap()
            .contains("not a regular file"),
        "{}",
        member
    );

    // The queue's promotions and recovery are not held up either.
    let origin = f.origin.clone();
    let key = f.key.clone();
    assert!(
        finishes_within(10, move || nixdeploy::release::ReleaseStore::new(&origin)
            .recover(&key))
        .is_some(),
        "recover must not wait on the reports directory"
    );
    let args = f.args("request-1", &new, Some(&base), f.ring_args(Some(DEADLINE)));
    assert!(
        finishes_within(10, move || promote(&args, 1200)).is_some(),
        "the queue's promote must not block on a FIFO"
    );

    // A symlink is refused without being followed, whatever it points at ...
    let slot = f.reports.join("canary-1/nixos.json");
    fs::remove_file(&slot).unwrap();
    std::os::unix::fs::symlink("/dev/zero", &slot).unwrap();
    let error = report::load(&f.reports, "canary-1", "nixos").expect_err("symlink");
    assert!(error.contains("symbolic link"), "{}", error);
    // ... and so is a file over the size cap, however it got there.
    fs::remove_file(&slot).unwrap();
    fs::write(&slot, vec![b' '; report::MAX_REPORT_BYTES + 1]).unwrap();
    assert!(report::load(&f.reports, "canary-1", "nixos").is_err());
    let view = open(f.run("request-1", &new, &base, 1300));
    assert_eq!(ring(&view, "canary").members[0].verdict, "pending");
}

// ---------------------------------------------------------------------------------------
// Ingest order and exit codes
// ---------------------------------------------------------------------------------------

#[test]
fn a_replayed_older_healthy_report_cannot_hide_a_newer_rollback() {
    let f = Fleet::new("ingest-order");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    // The canary rolled back at 1600 ...
    f.report(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::Rollback,
            detail: "health check failed, rolled back".into(),
        },
        1600,
    );
    // ... and a delayed upload of its earlier "converged" arrives afterwards. It is refused.
    let target = new["canary-1"].planes["nixos"].artifact.target.clone();
    let stale = Report {
        version: REPORT_VERSION,
        host: "canary-1".to_string(),
        plane: "nixos".to_string(),
        deployment_set_id: None,
        target: Some(target.clone()),
        closure_digest: Some(
            new["canary-1"].planes["nixos"]
                .artifact
                .closure_digest
                .clone(),
        ),
        outcome: Outcome::Converged {
            from: store_path(31, "previous"),
            to: target,
        },
        reported_at: 1500,
    };
    let error = report::store(&f.reports, &stale, 1700).expect_err("older than the stored report");
    assert!(error.contains("older"), "{}", error);
    // Through the intake command too, with the stored rollback still standing.
    assert!(rollout::run_command(
        &Command::Ingest {
            reports: f.reports.clone()
        },
        &mut Cursor::new(stale.to_bytes()),
        1700
    )
    .is_err());

    // The gate sees the rollback, not the stale success: the rollout halts.
    let view = open(f.run("request-1", &new, &base, 1700));
    assert_eq!(view.state, "halted");
    assert_eq!(ring(&view, "canary").phase, "halted");
}

#[test]
fn a_rollback_stamped_before_the_converged_it_follows_still_stops_the_rollout() {
    let f = Fleet::new("clock-stepped-back");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    // The canary converges at host time 1400 and the gate passes (soak 600, until 2010).
    f.healthy("canary-1", &new["canary-1"], 1400);
    let view = open(f.run("request-1", &new, &base, 1410));
    assert_eq!(ring(&view, "canary").phase, "soaking");

    // Then the host's clock steps back and its health check fails: the rollback is stamped
    // 1200, EARLIER than the "converged" it follows. It must replace it all the same.
    f.report_at_intake(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::Rollback,
            detail: "health check failed, rolled back".into(),
        },
        1200,
        1450,
    );
    let stored = report::load(&f.reports, "canary-1", "nixos")
        .unwrap()
        .unwrap();
    assert!(
        matches!(stored.outcome, Outcome::Failed { .. }),
        "{:?}",
        stored
    );

    // The gate halts on it, during the soak and at the moment the next ring would open.
    let view = open(f.run("request-1", &new, &base, 1500));
    assert_eq!(view.state, "halted");
    let view = open(f.run("request-1", &new, &base, 2100));
    assert_eq!(view.state, "halted");
    assert_eq!(
        f.stable_target("early-1"),
        leaf_target(&fleet(0), "early-1"),
        "the next ring must not open on top of a rollback"
    );
}

#[test]
fn a_report_from_the_future_is_refused_at_ingest_and_cannot_silence_the_host() {
    let f = Fleet::new("clock-future");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    let artifact = &new["canary-1"].planes["nixos"].artifact;
    let ingest = |report: &Report, now: u64| {
        rollout::run_command(
            &Command::Ingest {
                reports: f.reports.clone(),
            },
            &mut Cursor::new(report.to_bytes()),
            now,
        )
    };
    let report_at = |outcome: Outcome, at: u64| Report {
        version: REPORT_VERSION,
        host: "canary-1".to_string(),
        plane: "nixos".to_string(),
        deployment_set_id: None,
        target: Some(artifact.target.clone()),
        closure_digest: Some(artifact.closure_digest.clone()),
        outcome,
        reported_at: at,
    };
    let converged = |at: u64| {
        report_at(
            Outcome::Converged {
                from: store_path(31, "previous"),
                to: artifact.target.clone(),
            },
            at,
        )
    };

    // A "converged" stamped decades ahead is refused, not stored ...
    let error = ingest(&converged(4_000_000_000), 1100).expect_err("from the future");
    assert!(error.to_string().contains("ahead"), "{}", error);
    assert_eq!(report::load(&f.reports, "canary-1", "nixos").unwrap(), None);
    let view = open(f.run("request-1", &new, &base, 1110));
    assert_eq!(ring(&view, "canary").phase, "gating");

    // ... so the host's real rollback, stamped now, still counts and halts the rollout.
    ingest(
        &report_at(
            Outcome::Failed {
                stage: Stage::Rollback,
                detail: "rolled back".into(),
            },
            1150,
        ),
        1160,
    )
    .expect("an honest report");
    let view = open(f.run("request-1", &new, &base, 1200));
    assert_eq!(view.state, "halted");
}

#[test]
fn a_rollback_filed_while_a_step_waits_for_the_promotion_lock_is_seen() {
    let f = Fleet::new("lock-race");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    f.healthy("canary-1", &new["canary-1"], 1050);
    let view = open(f.run("request-1", &new, &base, 1100));
    assert_eq!(ring(&view, "canary").phase, "soaking");

    // Somebody else holds the promotion lock; the queue's step for request-1 (the soak is
    // over, the canary reported healthy: it would open `early`) waits for it.
    let lock = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(f.origin.join(".promotion.lock"))
        .unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let args = f.args("request-1", &new, Some(&base), f.ring_args(Some(DEADLINE)));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(promote(&args, 1800));
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(500))
            .is_err(),
        "the step must be waiting for the lock"
    );

    // While it waits, the canary rolls back and its report is filed.
    f.report(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::Rollback,
            detail: "rolled back".into(),
        },
        1750,
    );
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);

    // The step takes the lock and reads the reports as they are now: it halts instead of
    // opening `early` on evidence that is no longer true.
    let result = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the step finishes once the lock is free");
    assert_eq!(open(result).state, "halted");
    assert_eq!(
        f.stable_target("early-1"),
        leaf_target(&fleet(0), "early-1")
    );
}

#[test]
fn rollout_advance_exits_79_for_a_halted_rollout_and_1_for_an_untrusted_log() {
    use std::process::Command as Process;

    let f = Fleet::new("advance-exit");
    let new = fleet(10);
    let base = f
        .plain("request-0", &fleet(0), None)
        .outcome
        .deployment_set_id
        .unwrap();
    open(f.run("request-1", &new, &base, 1000));
    let advance = |now: u64| {
        rollout::run_command(
            &Command::Advance {
                origin: f.origin.clone(),
                signing_key_file: f.key_file.clone(),
                reports: f.reports.clone(),
                id: None,
            },
            &mut Cursor::new(Vec::new()),
            now,
        )
        .expect("advance")
    };
    let binary = || {
        Process::new(env!("CARGO_BIN_EXE_nixdeploy"))
            .args(["rollout", "advance", "--origin"])
            .arg(&f.origin)
            .arg("--signing-key-file")
            .arg(&f.key_file)
            .arg("--reports")
            .arg(&f.reports)
            .output()
            .unwrap()
    };

    // Waiting is the normal state of a timer-driven advance: exit 0.
    assert_eq!(advance(1100).exit, 0);

    // A halted rollout needs a human: 79, with the report still on stdout.
    f.report(
        "canary-1",
        &new["canary-1"],
        Outcome::Failed {
            stage: Stage::HealthCheckFailed,
            detail: "x".to_string(),
        },
        1200,
    );
    let halted = advance(1300);
    assert_eq!(halted.exit, rollout::EXIT_HALTED);
    assert!(halted.json.contains("\"halted\""), "{}", halted.json);
    // The binary reads the real clock, under which the fake-clock rollout is long past its
    // deadline: it halts, which is what the supervisor sees.
    let out = binary();
    assert_eq!(out.status.code(), Some(79));
    assert!(String::from_utf8_lossy(&out.stdout).contains("halted"));

    // An untrusted log is an error, and wins over "halted": exit 1.
    let record = f
        .origin
        .join("rollouts/request-bad")
        .join(format!("{:020}.json", 1));
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::copy(
        f.origin
            .join("rollouts/request-1")
            .join(format!("{:020}.json", 1)),
        &record,
    )
    .unwrap();
    let bad = advance(1400);
    assert_eq!(bad.exit, 1, "{}", bad.json);
    assert!(bad.json.contains("request-bad"), "{}", bad.json);
    let out = binary();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("request-bad"));
}
