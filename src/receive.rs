//! `nixdeploy receive`: one run reads the manifest naming this receiver's selected plane,
//! decides whether it can become that closure safely, and, if so, becomes it -- producing
//! exactly one `outcome::Outcome` every time (see `outcome.rs` for why that "exactly one" is
//! the whole reason this crate is written the way it is).
//!
//! This half of the binary is entirely Nix-unaware in the same sense nixnet's daemon is: it
//! reads one JSON config file and shells out to whatever commands that config names. It never
//! evaluates a Nix expression, never builds a derivation, and never links against Nix as a
//! library -- see `README.md`'s "Not a builder."
//!
//! # Everything the outside world does is behind `Env`
//!
//! The pipeline this module implements -- manifest, delta, activation -- used to construct its
//! own HTTP client and its own `nix`-backed store query inline, which meant the pipeline
//! AS A WHOLE could not be exercised at all: each stage had unit tests against its own fakes,
//! and the wiring between them had none. That is the shape of bug that survives a green test
//! suite, because every part works and the assembly is what is wrong. `Env` exists so the
//! whole run -- signature verification through delta sizing through activation and the health
//! gate -- can be driven end to end over bytes a test produced, with no socket and no store.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::activate;
use crate::atomicfile;
use crate::delta::{self, LocalStore, NarinfoSource};
use crate::hold;
use crate::manifest::{self, Backend, BootRole, Fetcher, HttpFetcher};
use crate::metrics::{self, MetricsConfig, RunReport};
use crate::outcome::{HeldReason, Outcome, RefusedReason, Stage};
use crate::report::{self, Report, ReportConfig, REPORT_VERSION};

/// The receiver's on-disk config. Policy field names and nesting deliberately mirror
/// `nixdeploy.receiver`'s own option paths in `modules/default.nix` (`manifest.url`,
/// `manifest.publicKey`, `maxInplaceDeltaBytes`, `holdUnits`, `activation.*`, `healthGate`,
/// `metrics.*`)
/// so whatever Nix code renders this file is a direct, mechanical transcription rather than
/// a second policy schema. `stateDirectory` is the scheduler-owned exception: its default
/// mirrors the systemd adapter's `StateDirectory=nixdeploy`, while another scheduler can
/// render the service-owned location it declares.
///
/// Unknown fields are tolerated rather than rejected. This file is rendered by a module that
/// may legitimately be newer than the binary reading it (a mixed fleet mid-rollout), and the
/// cost of the two failure modes is not symmetric: ignoring a field this binary does not
/// understand loses one feature on one machine, while refusing the config outright loses the
/// machine's entire path back to convergence -- including its ability to receive the fix.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverConfig {
    pub manifest: ManifestConfig,
    /// The one named plane this receiver instance owns. The activation adapter below is
    /// configured for exactly this backend and identity; both are cross-checked against the
    /// signed target before any current-path or activation command is run.
    pub plane: ReceiverPlane,
    /// Service-owned persistent state. The systemd adapter declares this as
    /// `/var/lib/nixdeploy`; spelling it out in the JSON contract lets other schedulers and
    /// unprivileged receiver instances provide their own conventional location without
    /// borrowing a login account's home.
    #[serde(default = "default_state_directory")]
    pub state_directory: PathBuf,
    /// The key this receiver looks itself up by in the manifest's `hosts` map, when the
    /// operator DECLARES it instead of letting it follow `gethostname(2)`. Absent (the
    /// default) keeps the historical behaviour: the OS hostname is the key. A declared key
    /// lets a machine keep one OS hostname and a different, deliberately chosen publication
    /// identity (a rename of either never silently changes the other), and it is also the
    /// name the machine's report is filed under.
    #[serde(default)]
    pub host_key: Option<String>,
    #[serde(default)]
    pub max_inplace_delta_bytes: Option<u64>,
    /// Globs (`*` only) over whole unit names: any change to a matching unit holds the target.
    /// Both lists empty means the receiver never runs `activation.preflight` and activation
    /// behaves exactly as it did before these options existed. See `hold.rs`.
    #[serde(default)]
    pub hold_units: Vec<String>,
    /// Globs over whole unit names, for parents such as `*.slice` and `*.target`: only a stop
    /// or restart holds, a start does not.
    #[serde(default)]
    pub hold_on_stop: Vec<String>,
    /// The operator's one open-ended pre-activation question, as a command line that must
    /// exit zero for this run to activate. Non-zero means `Held` with reason `Guard`: the
    /// machine is left exactly as it was and the target is NOT pinned, because the answer is
    /// about the machine's surroundings (a cluster that is not ready, a lease another node
    /// holds, a maintenance window) and those change without the target changing. A command
    /// that cannot run holds too: an unanswerable "is now the moment?" is not a yes.
    ///
    /// Deliberately not a list. Every check an operator wants is geography -- the cluster,
    /// the lease, the stop file, the DRBD roles -- and they all answer the same question;
    /// composing them in one script keeps one place where "in what order, and what does each
    /// one mean" is written down.
    #[serde(default)]
    pub hold_while: Option<String>,
    pub activation: activate::ActivationAdapter,
    /// This generation's own health gate. A run never judges a closure by it: every closure is
    /// judged by the gate it ships (`resolve_shipped_gate`), which for the generation that
    /// rendered this file is this same list.
    #[serde(default)]
    pub health_gate: Vec<String>,
    /// Whether a failed activation is retried once (`activate_with_retry`) before its target is
    /// pinned. Absent means yes; `false` keeps the single attempt.
    #[serde(default = "default_true")]
    pub retry_failed_activation: bool,
    /// The `nix` binary used for local store queries (`delta::NixStore`) and for
    /// discovering this machine's own substituters (see `substituters_from_nix_config`
    /// below). Defaults to a bare `"nix"` PATH lookup so a hand-written config does not need
    /// to know where Nix happens to be installed; a Nix-rendered config can pin it to a
    /// store path like every other command in this file.
    #[serde(default = "default_nix_binary")]
    pub nix_binary: String,
    /// Guarded request asking this machine's provider to replace it with one exact signed
    /// boot role. The command receives three arguments: role, nixboot artifact store path,
    /// and provider image reference.
    ///
    /// `null` is a legitimate and complete answer: the receiver then refuses and stops,
    /// which is the correct behaviour for a machine whose operator has decided it is never
    /// replaced automatically. See `route_over_ceiling` for what the configured case can and
    /// cannot honestly claim.
    #[serde(default)]
    pub reimage: Option<ReimageConfig>,
    /// Local actuator for one exact signed boot role, run only when the system target was
    /// already current at the start of this receiver run. A target-changing run deliberately
    /// defers this actuator to the next tick: the newly activated closure may replace both
    /// this config and the command, so the old process must never reconcile new signed media
    /// with an actuator declared by the previous closure.
    #[serde(default)]
    pub boot_role_reconcile: Option<BootRoleReconcileConfig>,
    /// Where this run's outcome is reported, if anywhere. Off unless configured.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// Where this run's activation report is uploaded, if anywhere. Off unless configured.
    /// This is how the release service learns that a host is healthy on an exact artifact
    /// (`report.rs`); a staged rollout (`rollout.rs`) will not open its next ring without it.
    #[serde(default)]
    pub report: ReportConfig,
    /// The event channel this machine subscribes to instead of a timer (`nixdeploy watch`).
    /// Read only by the watcher; a `receive` run ignores it, which is what lets one rendered
    /// config drive both and lets an operator fall back to the timer by starting the other
    /// unit, with no second config to drift.
    #[serde(default)]
    pub notify: Option<NotifyConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NotifyConfig {
    /// The SSE endpoint of the site's notifier (`https://…/nixdeploy/events`).
    pub url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestConfig {
    pub url: String,
    pub public_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReceiverPlane {
    pub name: String,
    pub backend: Backend,
    #[serde(default)]
    pub identity: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReimageConfig {
    pub command: String,
    pub role: BootRole,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootRoleReconcileConfig {
    pub command: String,
    pub role: BootRole,
}

fn default_true() -> bool {
    true
}

fn default_nix_binary() -> String {
    "nix".to_string()
}

fn default_state_directory() -> PathBuf {
    PathBuf::from("/var/lib/nixdeploy")
}

const REJECTED_TARGET_STATE_VERSION: u32 = 1;
const REIMAGE_OWED_STATE_VERSION: u32 = 1;
const CONVERGED_STATE_VERSION: u32 = 1;

/// What this plane last converged to, written on every run that ends `Converged` or
/// `AlreadyCurrent`: the machine's own answer to "which source commit am I running?".
///
/// The closure cannot carry that answer without changing on every commit (a revision label
/// inside the system makes every host's closure differ for every commit, so every host
/// re-activates for a change that concerns one of them). The signed deployment set already
/// names the source revision of every target; recording it HERE, after the receiver has
/// positively observed that the target is the active closure, keeps the host the authority
/// while letting identical closures stay identical across commits. A closure shared by several
/// commits is then reported as the newest published commit that names it, which is true.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvergedState {
    version: u32,
    plane: String,
    target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    deployment_set_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_revision: Option<String>,
    recorded_at: u64,
    /// Present when this target became active only through the retry of a failed activation, and
    /// kept by every already-current run of the same target: a host that always needs the retry
    /// must not look like one that converges cleanly (metrics read it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    converged_after_retry: Option<RetryRecord>,
    /// Exactly which publication bytes, and which local inputs, made this record. Present only
    /// when the run that wrote it verified a manifest AND could name the machine boot and the
    /// receiver config it did so under; a record without it simply forces one full check (see
    /// `observe_publication`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified: Option<VerifiedCheck>,
}

/// The reusable part of a successful check: a digest of the exact signed plane entry the check
/// acted on, and every local fact whose change could invalidate it.
///
/// The entry digest covers what this receiver can act on -- the target closure, the signed boot
/// roles, the backend, the identity and the released unit globs -- but NOT the fleet-wide
/// deployment-set id, the source revision or `publishedAt`. Those change whenever any other host
/// is published, and none of them can make this machine do anything different. Treating them as
/// part of the key would put every host back on the full path for every fleet publication; the
/// record's provenance is instead refreshed from the verified target on an unchanged run.
///
/// A byte-level comparison of the whole pointer was rejected for the same reason (and an ETag
/// would be worse: it is derived from the origin's mtime and size, so two publications in the
/// same second with the same length can share one). The signature is still verified on every
/// tick; what the fast path removes is the work whose answer a signed, unchanged plane entry
/// fixes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifiedCheck {
    /// Bound to the configured URL: pointing a plane at a different origin must not inherit
    /// this decision.
    manifest_url: String,
    /// `sha256:` digest of the verified plane entry (see `plane_entry_digest`).
    plane_entry_sha256: String,
    /// Digest of the rendered receiver config. A changed health gate, activator or key is a
    /// different receiver policy and must be exercised, not skipped.
    config_sha256: String,
    /// `/proc/sys/kernel/random/boot_id` at verification time. A record from before a reboot
    /// says nothing about this boot, so the first run after one is always a full check.
    boot_id: String,
    /// The signed artifact's closure digest, kept so an unchanged run still reports the exact
    /// artifact a staged rollout gates on (`report.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closure_digest: Option<String>,
    /// Whether the deferred boot-role reconciliation for this target has already completed.
    ///
    /// A target-changing run DELIBERATELY defers that actuator to the next tick (the new
    /// closure may replace both this config and the command). So the record written by a
    /// `Converged` run is not yet a check that everything for this target is done, and the
    /// first tick after it must still take the full path. False also covers records written
    /// before this field existed.
    #[serde(default)]
    boot_settled: bool,
}

/// The exact signed facts this plane can act on, hashed. Everything that changes what a run
/// would DO is here; provenance that only changes what a run REPORTS is not.
fn plane_entry_digest(target: &manifest::Target) -> String {
    #[derive(Serialize)]
    struct Entry<'a> {
        backend: Backend,
        identity: Option<&'a str>,
        target: &'a str,
        boot: Option<&'a manifest::BootSpec>,
        allow_units: &'a [String],
    }
    let entry = Entry {
        backend: target.backend,
        identity: target.identity.as_deref(),
        target: &target.store_path,
        boot: target.boot.as_ref(),
        allow_units: &target.allow_units,
    };
    crate::release::digest_id(
        &serde_json::to_vec(&entry).expect("a Target's actionable fields always serialize"),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetryRecord {
    /// How the first activation failed.
    first_failure: String,
    /// UNIX seconds of the retry that completed it.
    at: u64,
}

/// What `record_converged` writes about a retry.
enum RetryNote<'a> {
    /// This run activated the target at the first attempt.
    None,
    /// This run activated the target only through the retry; the first attempt failed like this.
    Retried(&'a str),
    /// The target was already current: keep the note the record has for this same target.
    KeepForSameTarget,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RejectedTargetState {
    version: u32,
    plane: String,
    target: String,
    rejected_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReimageOwedState {
    version: u32,
    plane: String,
    role: BootRole,
    target: String,
    artifact: Option<String>,
    image: Option<String>,
    recorded_at: u64,
}

/// Everything a run needs from outside this process. One trait rather than four constructor
/// arguments so a test supplies a whole world in one value, and so adding a dependency later
/// is a change to this trait rather than to every call site.
pub trait Env {
    /// This machine's own hostname -- the first key it looks up before its configured plane.
    fn hostname(&self) -> Result<String, String>;
    /// Where manifest bytes come from.
    fn fetcher(&self) -> &dyn Fetcher;
    /// The two things `delta::compute` asks about the world: what this store already has,
    /// and what the substituters say the rest costs.
    fn delta_sources(&self, cfg: &ReceiverConfig) -> Result<DeltaSources, String>;
    /// Runtime facts used only by schema-v4 artifact compatibility checks. Keeping this
    /// behind Env lets the full receiver test prove incompatibility stops before currentPath.
    fn compatibility_facts(&self, cfg: &ReceiverConfig) -> Result<CompatibilityFacts, String>;
    /// Makes the exact signed `target` closure present in this machine's store by
    /// substitution only (no evaluation, no build), BEFORE any hold check or actuator runs.
    /// An error is a fetch failure: the caller ends the run as `Stage::Realize` without an
    /// activation, a rollback or a rejection pin, because nothing about the machine changed
    /// and the cache or the network may answer on the next tick. A path that is already
    /// present must succeed without fetching.
    fn realize(&self, cfg: &ReceiverConfig, target: &str) -> Result<(), String>;
    /// The receiver config the closure `target` carries for itself, at its backend's fixed
    /// place (`shipped_config_path`): `Ok(None)` when the closure carries no such file, an
    /// error when the file exists but cannot be read. Asked only of a closure that is present
    /// (realized or already current); `resolve_shipped_gate` interprets the text.
    fn shipped_config(&self, cfg: &ReceiverConfig, target: &str) -> Result<Option<String>, String>;
    /// UNIX seconds, for the metrics timestamp. Injected so a test can pin it.
    fn now_unix(&self) -> u64;
    /// This machine's boot identity (`/proc/sys/kernel/random/boot_id`). The unchanged-
    /// publication fast path must not reuse a check from a previous boot, and a test needs a
    /// fixed value instead of the host's real one. A platform that cannot answer this simply
    /// never takes the fast path; it is not an error.
    fn boot_id(&self) -> Result<String, String>;
    /// Waits before the one retry of a failed activation (`activate_with_retry`). Injected so a
    /// test runs the retry without sitting through the real pause.
    fn pause(&self, duration: Duration);
}

pub struct DeltaSources {
    pub store: Box<dyn LocalStore>,
    pub narinfo: Box<dyn NarinfoSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibilityFacts {
    pub system: String,
    pub store_version: String,
}

/// The real world: a real hostname, real HTTPS, and a real `nix` on this machine.
pub struct RealEnv {
    fetcher: HttpFetcher,
}

impl RealEnv {
    pub fn new() -> Self {
        RealEnv {
            fetcher: HttpFetcher,
        }
    }
}

impl Default for RealEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl Env for RealEnv {
    fn hostname(&self) -> Result<String, String> {
        local_hostname()
    }

    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetcher
    }

    fn delta_sources(&self, cfg: &ReceiverConfig) -> Result<DeltaSources, String> {
        let substituters = substituters_from_nix_config(&cfg.nix_binary)?;
        Ok(DeltaSources {
            store: Box::new(delta::NixStore {
                nix_binary: cfg.nix_binary.clone(),
            }),
            narinfo: Box::new(delta::HttpNarinfoSource {
                substituters,
                store_dir: delta::DEFAULT_STORE_DIR.to_string(),
            }),
        })
    }

    fn compatibility_facts(&self, cfg: &ReceiverConfig) -> Result<CompatibilityFacts, String> {
        let output = Command::new(&cfg.nix_binary)
            .args(["store", "info", "--json"])
            .output()
            .map_err(|e| format!("running {:?} store info --json: {}", cfg.nix_binary, e))?;
        if !output.status.success() {
            return Err(format!(
                "{:?} store info --json exited {}: {}",
                cfg.nix_binary,
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        #[derive(Deserialize)]
        struct StoreInfo {
            version: String,
        }
        let info: StoreInfo = serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("parsing nix store info --json: {}", e))?;
        Ok(CompatibilityFacts {
            system: local_system(),
            store_version: info.version,
        })
    }

    fn realize(&self, cfg: &ReceiverConfig, target: &str) -> Result<(), String> {
        realize_with_nix_store(&cfg.nix_binary, target)
    }

    fn shipped_config(&self, cfg: &ReceiverConfig, target: &str) -> Result<Option<String>, String> {
        read_shipped_config(cfg.plane.backend, target)
    }

    fn now_unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            // A clock before the epoch is a machine whose time is unusable; 0 is an
            // obviously-wrong timestamp that a staleness alert fires on immediately, which
            // is the correct outcome for a machine that cannot say when anything happened.
            .unwrap_or(0)
    }

    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn boot_id(&self) -> Result<String, String> {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|id| id.trim().to_string())
            .map_err(|e| format!("reading /proc/sys/kernel/random/boot_id: {}", e))
    }
}

/// The `nix-store` that belongs to the configured `nix` client: the sibling in the same `bin`
/// directory when the config pins a store path (every Nix-rendered config does), else a bare
/// PATH lookup like the bare `nix` it came from.
fn nix_store_binary(nix_binary: &str) -> String {
    match Path::new(nix_binary).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("nix-store").display().to_string(),
        _ => "nix-store".to_string(),
    }
}

/// How much of a failed realization's stderr goes into the outcome: the tail is what names the
/// failing path and the substituter, and a pathological log must not bloat a one-line JSON.
const REALIZE_STDERR_TAIL: usize = 1200;

/// `nix-store --realise <target>` with builders disabled, the same boundary the system-manager
/// adapter draws: configured substituters may copy the prebuilt closure, but neither this
/// machine nor a remote builder may build it. The target is an output path, never a derivation.
/// Realizing an already-valid path is a no-op, so this costs nothing once the closure is there.
fn realize_with_nix_store(nix_binary: &str, target: &str) -> Result<(), String> {
    let nix_store = nix_store_binary(nix_binary);
    let output = Command::new(&nix_store)
        .args(["--option", "builders", "", "--option", "max-jobs", "0"])
        .arg("--realise")
        .arg(target)
        .output()
        .map_err(|e| format!("running {:?} --realise {}: {}", nix_store, target, e))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    let tail_start = stderr
        .char_indices()
        .map(|(i, _)| i)
        .find(|&i| stderr.len() - i <= REALIZE_STDERR_TAIL)
        .unwrap_or(0);
    Err(format!(
        "{:?} --realise {} exited {}: {}",
        nix_store,
        target,
        output.status,
        &stderr[tail_start..]
    ))
}

/// Where a closure of `backend` carries its own rendered receiver config, relative to the
/// closure's store path. The backend adapters in `modules/adapters/` put it there and
/// `checks/emission.nix` holds each of them to this exact place. Three backends own a builder
/// hook that writes into the closure's top directory (NixOS and nix-darwin
/// `system.systemBuilderCommands`, Home Manager `home.extraBuilderCommands`); system-manager's
/// top level is a fixed link farm whose only open directory is `bin/` (`build.scripts`).
pub fn shipped_config_path(backend: Backend) -> &'static str {
    match backend {
        Backend::SystemManager => "bin/nixdeploy-receiver.json",
        Backend::Nixos | Backend::HomeManager | Backend::NixDarwin => "nixdeploy-receiver.json",
    }
}

fn read_shipped_config(backend: Backend, target: &str) -> Result<Option<String>, String> {
    let path = Path::new(target).join(shipped_config_path(backend));
    match fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {}", path.display(), e)),
    }
}

/// The health gate the closure `target` ships for this plane: the `healthGate` of its own
/// rendered receiver config, never this process's. The process running now was started by the
/// PREVIOUS generation's unit with that generation's config; judging a new closure by that
/// gate rejects every target that removes or renames a gated service (the e2-micro on
/// 2026-11-15: a target removing cal.com failed the old gate's cal.com probes, rolled back and
/// stayed pinned). The gate's commands are store paths inside the target's own closure, so
/// they are present once the target is realized and mean the same thing before and after the
/// switch.
///
/// Fails closed: a closure without the file, a file that does not parse, one without a
/// `healthGate` key or one written for another plane is an error, never an empty gate. An
/// explicitly empty `healthGate` is a declared gate and passes vacuously, as it always has.
fn resolve_shipped_gate(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    target: &str,
) -> Result<Vec<String>, String> {
    let shipped = env.shipped_config(cfg, target)?;
    shipped_gate(cfg, target, shipped)
}

/// `resolve_shipped_gate` once the file has been read (`None`: the closure carries none).
fn shipped_gate(
    cfg: &ReceiverConfig,
    target: &str,
    shipped: Option<String>,
) -> Result<Vec<String>, String> {
    // Only what judging needs. Everything else in the target's config is the target's own
    // business and may legitimately be newer than this binary.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Shipped {
        plane: ReceiverPlane,
        health_gate: Vec<String>,
    }

    let place = shipped_config_path(cfg.plane.backend);
    let text =
        shipped.ok_or_else(|| format!("{:?} carries no receiver config at {}", target, place))?;
    let shipped: Shipped = serde_json::from_str(&text).map_err(|e| {
        format!(
            "the receiver config {:?} carries at {} does not state its plane and health gate: {}",
            target, place, e
        )
    })?;
    if shipped.plane.name != cfg.plane.name
        || shipped.plane.backend != cfg.plane.backend
        || shipped.plane.identity != cfg.plane.identity
    {
        return Err(format!(
            "the receiver config {:?} carries at {} is for plane {:?} (backend {}, identity {:?}), \
             not this receiver's plane {:?} (backend {}, identity {:?})",
            target,
            place,
            shipped.plane.name,
            shipped.plane.backend,
            shipped.plane.identity,
            cfg.plane.name,
            cfg.plane.backend,
            cfg.plane.identity
        ));
    }
    Ok(shipped.health_gate)
}

fn local_system() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{}-{}", std::env::consts::ARCH, os)
}

/// Facts about this run that the `Outcome` alone cannot carry, gathered as the run proceeds
/// so the metrics report can be assembled from whatever was actually observed -- never from
/// a default standing in for a measurement that was never taken.
#[derive(Debug, Default, Clone)]
struct Measured {
    delta_bytes: Option<u64>,
    ceiling: Option<u64>,
    reimage_owed: bool,
    /// This machine's own hostname, once determined: the identity its report is filed under.
    host: Option<String>,
    /// What the verified manifest said this run was working on. `None` until a manifest was
    /// fetched and verified -- a run that failed earlier has no exact artifact to report.
    deployment_set_id: Option<String>,
    target: Option<String>,
    closure_digest: Option<String>,
}

/// A run against the real world.
pub fn run(config_path: &Path) -> Outcome {
    run_with(config_path, &RealEnv::new())
}

/// A run against `env`. Always reports to whatever metrics sinks the config names, whatever
/// the outcome -- with one exception it cannot avoid: a config that could not be read names
/// no sinks either, so a run that fails there is invisible to everything except the staleness
/// alarm. That is exactly what the staleness metric exists for (`metrics.rs`), and it is why
/// it is a timestamp rather than an error counter.
pub fn run_with(config_path: &Path, env: &dyn Env) -> Outcome {
    let cfg = match load_config(config_path) {
        Ok(c) => c,
        Err(detail) => {
            return Outcome::Failed {
                stage: Stage::Config,
                detail: format!("{}: {}", config_path.display(), detail),
            }
        }
    };
    // The unchanged-publication fast path reuses a previous check only under the same
    // receiver policy, so a changed config (a new health gate, activator or key) is never
    // skipped. A config whose bytes cannot be read again is simply not reusable: the run
    // still proceeds through the full path.
    let config_digest = fs::read(config_path)
        .ok()
        .map(|bytes| crate::release::digest_id(&bytes));

    let owed = match load_reimage_owed(&cfg) {
        Ok(owed) => owed,
        Err(detail) => {
            let outcome = Outcome::Failed {
                stage: Stage::State,
                detail,
            };
            let measured = Measured {
                ceiling: cfg.max_inplace_delta_bytes,
                ..Measured::default()
            };
            report(&cfg, env, &outcome, &measured);
            return outcome;
        }
    };
    let mut measured = Measured {
        ceiling: cfg.max_inplace_delta_bytes,
        reimage_owed: owed.is_some(),
        ..Measured::default()
    };
    let outcome = converge(&cfg, env, &mut measured, config_digest.as_deref());

    if matches!(
        outcome,
        Outcome::Converged { .. } | Outcome::AlreadyCurrent { .. }
    ) && measured.reimage_owed
    {
        match clear_reimage_owed(&cfg) {
            Ok(()) => measured.reimage_owed = false,
            Err(error) => eprintln!(
                "nixdeploy: {} -- deployment outcome is unchanged, but reimage debt remains",
                error
            ),
        }
    }
    report(&cfg, env, &outcome, &measured);
    outcome
}

/// Emits one run's metrics. Sink failures are printed and discarded: a machine that converged
/// and then could not write a metrics file has still converged, and letting the reporting
/// path decide the reported value is how a monitoring system becomes the most fragile
/// dependency in a system built to have no single point of failure.
fn report(cfg: &ReceiverConfig, env: &dyn Env, outcome: &Outcome, measured: &Measured) {
    let errors = metrics::emit(
        &cfg.metrics,
        &RunReport {
            outcome,
            delta_bytes: measured.delta_bytes,
            ceiling: measured.ceiling,
            reimage_owed: measured.reimage_owed,
            timestamp: env.now_unix(),
        },
    );
    for error in errors {
        eprintln!(
            "nixdeploy: metrics {} -- reporting only; the run's outcome is unchanged",
            error
        );
    }
    send_report(cfg, env, outcome, measured);
}

/// Uploads this run's activation report. Same rule as the metrics sinks: a failed upload is
/// printed and discarded, never allowed to change what the run decided.
fn send_report(cfg: &ReceiverConfig, env: &dyn Env, outcome: &Outcome, measured: &Measured) {
    if !cfg.report.is_enabled() {
        return;
    }
    // Without a hostname there is no identity to file the report under.
    let Some(host) = measured.host.clone() else {
        return;
    };
    let report = Report {
        version: REPORT_VERSION,
        host,
        plane: cfg.plane.name.clone(),
        deployment_set_id: measured.deployment_set_id.clone(),
        target: measured.target.clone(),
        closure_digest: measured.closure_digest.clone(),
        outcome: outcome.clone(),
        reported_at: env.now_unix(),
    };
    if let Err(error) = report::send(&cfg.report, &report) {
        eprintln!(
            "nixdeploy: report {} -- reporting only; the run's outcome is unchanged",
            error
        );
    }
}

fn rejected_target_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.state_directory
        .join(format!("rejected-target-{}.json", cfg.plane.name))
}

fn converged_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.state_directory
        .join(format!("converged-{}.json", cfg.plane.name))
}

/// The path of the landing event file of this plane, `landed-<plane>.json`, beside the converged
/// record. See [`LandedState`].
fn landed_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.state_directory
        .join(format!("landed-{}.json", cfg.plane.name))
}

const LANDED_STATE_VERSION: u32 = 1;

/// What changed when this plane LANDED something: the plane, the target and the source revision.
/// Nothing that moves on every run (`recordedAt`, the verification block, a retry note).
///
/// `converged-<plane>.json` is rewritten on every run on purpose (its `recordedAt` is the
/// liveness series, and the metrics path unit follows it), so a unit that must start when a
/// revision LANDS cannot watch it: it would fire on every run. This file is written only when
/// its content differs (write to a temporary file, compare, rename), so a path unit on it fires
/// exactly when the target or the source revision of this plane changes. Its content is the
/// event, not the authority: the facts (and the removal of a record that cannot be refreshed)
/// stay with `converged-<plane>.json`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LandedState {
    version: u32,
    plane: String,
    target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_revision: Option<String>,
}

/// Writes the landing event file when the target or the source revision differs from what it
/// holds. Reporting only, like the record: a failure is printed and the run's outcome is unchanged.
fn record_landed(cfg: &ReceiverConfig, state: &ConvergedState) {
    let path = landed_path(cfg);
    let landed = LandedState {
        version: LANDED_STATE_VERSION,
        plane: state.plane.clone(),
        target: state.target.clone(),
        source_revision: state.source_revision.clone(),
    };
    let written = serde_json::to_vec_pretty(&landed)
        .map_err(|e| format!("serializing landed state: {}", e))
        .and_then(|mut bytes| {
            bytes.push(b'\n');
            atomicfile::write_atomic_if_changed(&path, &bytes, 0o644)
        });
    if let Err(error) = written {
        eprintln!(
            "nixdeploy: recording {}: {} -- the run's outcome is unchanged",
            path.display(),
            error
        );
    }
}

/// The facts `record_converged` writes. Assembled from a verified [`manifest::Target`] on a
/// full run, or from the previous record on an unchanged-publication run, so both paths write
/// through this one function and a fast-path record can never drift from a full-path one.
struct ConvergedFacts {
    target: String,
    deployment_set_id: Option<String>,
    source_repository: Option<String>,
    source_revision: Option<String>,
    verified: Option<VerifiedCheck>,
}

impl ConvergedFacts {
    fn from_target(
        target: &manifest::Target,
        config_digest: Option<&str>,
        entry_digest: &str,
        url: &str,
        boot_id: Option<String>,
        boot_settled: bool,
    ) -> Self {
        // Every part of the reuse key must be known; a check that cannot name its boot or its
        // config is simply not reusable, which costs one full run on the next tick.
        let verified = match (config_digest, boot_id) {
            (Some(config), Some(boot)) => Some(VerifiedCheck {
                manifest_url: url.to_string(),
                plane_entry_sha256: entry_digest.to_string(),
                config_sha256: config.to_string(),
                boot_id: boot,
                closure_digest: target
                    .artifact
                    .as_ref()
                    .map(|artifact| artifact.closure_digest.clone()),
                boot_settled,
            }),
            _ => None,
        };
        Self {
            target: target.store_path.clone(),
            deployment_set_id: target.deployment_set_id.clone(),
            source_repository: target
                .artifact
                .as_ref()
                .map(|artifact| artifact.provenance.source.repository.clone()),
            source_revision: target.source_revision.clone(),
            verified,
        }
    }
}

/// Records the converged target and its source revision (see `ConvergedState`). Reporting
/// only, like metrics: a machine that converged and then could not write this file has still
/// converged. A record that cannot be refreshed is removed instead, because a stale record
/// names a commit this machine may no longer run, and "unknown" beats a wrong answer.
fn record_converged(cfg: &ReceiverConfig, env: &dyn Env, facts: &ConvergedFacts, retry: RetryNote) {
    let path = converged_path(cfg);
    let converged_after_retry = match retry {
        RetryNote::None => None,
        RetryNote::Retried(first_failure) => Some(RetryRecord {
            first_failure: first_failure.to_string(),
            at: env.now_unix(),
        }),
        RetryNote::KeepForSameTarget => fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ConvergedState>(&bytes).ok())
            .filter(|previous| previous.target == facts.target)
            .and_then(|previous| previous.converged_after_retry),
    };
    let state = ConvergedState {
        version: CONVERGED_STATE_VERSION,
        plane: cfg.plane.name.clone(),
        target: facts.target.clone(),
        deployment_set_id: facts.deployment_set_id.clone(),
        source_repository: facts.source_repository.clone(),
        source_revision: facts.source_revision.clone(),
        recorded_at: env.now_unix(),
        converged_after_retry,
        verified: facts.verified.clone(),
    };
    let written = serde_json::to_vec_pretty(&state)
        .map_err(|e| format!("serializing converged state: {}", e))
        .and_then(|mut bytes| {
            bytes.push(b'\n');
            atomicfile::write_atomic(&path, &bytes, 0o644)
        });
    if written.is_ok() {
        record_landed(cfg, &state);
    }
    if let Err(error) = written {
        let removed = match fs::remove_file(&path) {
            Ok(()) => "the previous record was removed".to_string(),
            Err(e) if e.kind() == ErrorKind::NotFound => "there was no previous record".to_string(),
            Err(e) => format!("the previous record could not be removed either: {}", e),
        };
        eprintln!(
            "nixdeploy: recording {}: {}; {} -- the run's outcome is unchanged",
            path.display(),
            error,
            removed
        );
    }
}

/// The previous converged record, if there is one that is about this plane and this state
/// version. Any failure or mismatch is reported as "no usable record": it only means the next
/// run does full work instead of reusing a check, which is always safe.
fn load_converged(cfg: &ReceiverConfig) -> Option<ConvergedState> {
    let bytes = fs::read(converged_path(cfg)).ok()?;
    let state: ConvergedState = serde_json::from_slice(&bytes).ok()?;
    (state.version == CONVERGED_STATE_VERSION && state.plane == cfg.plane.name).then_some(state)
}

fn reimage_owed_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.state_directory
        .join(format!("reimage-owed-{}.json", cfg.plane.name))
}

fn load_reimage_owed(cfg: &ReceiverConfig) -> Result<Option<ReimageOwedState>, String> {
    fs::create_dir_all(&cfg.state_directory).map_err(|e| {
        format!(
            "preparing declared state directory {}: {}",
            cfg.state_directory.display(),
            e
        )
    })?;
    let path = reimage_owed_path(cfg);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("reading {}: {}", path.display(), e)),
    };
    let state: ReimageOwedState =
        serde_json::from_slice(&bytes).map_err(|e| format!("parsing {}: {}", path.display(), e))?;
    if state.version != REIMAGE_OWED_STATE_VERSION {
        return Err(format!(
            "{} has unsupported reimage-owed state version {}, want {}",
            path.display(),
            state.version,
            REIMAGE_OWED_STATE_VERSION
        ));
    }
    if state.plane != cfg.plane.name {
        return Err(format!(
            "{} belongs to plane {:?}, but this receiver owns {:?}",
            path.display(),
            state.plane,
            cfg.plane.name
        ));
    }
    Ok(Some(state))
}

fn persist_reimage_owed(
    cfg: &ReceiverConfig,
    role: BootRole,
    target: &str,
    artifact: Option<&str>,
    image: Option<&str>,
    recorded_at: u64,
) -> Result<(), String> {
    let state = ReimageOwedState {
        version: REIMAGE_OWED_STATE_VERSION,
        plane: cfg.plane.name.clone(),
        role,
        target: target.to_string(),
        artifact: artifact.map(str::to_string),
        image: image.map(str::to_string),
        recorded_at,
    };
    let mut bytes = serde_json::to_vec_pretty(&state)
        .map_err(|e| format!("serializing reimage-owed state: {}", e))?;
    bytes.push(b'\n');
    let path = reimage_owed_path(cfg);
    atomicfile::write_atomic(&path, &bytes, 0o600)
        .map_err(|e| format!("persisting reimage debt {}: {}", path.display(), e))
}

fn clear_reimage_owed(cfg: &ReceiverConfig) -> Result<(), String> {
    let path = reimage_owed_path(cfg);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("removing reimage debt {}: {}", path.display(), e)),
    }
}

/// Reads this plane's rejection pin. The directory is prepared before activation rather
/// than only after a partial activation or health failure: discovering after rollback that
/// the rejection cannot be persisted would let the next tick repeat the same bad target.
fn load_rejected_target(cfg: &ReceiverConfig) -> Result<Option<RejectedTargetState>, String> {
    fs::create_dir_all(&cfg.state_directory).map_err(|e| {
        format!(
            "preparing declared state directory {}: {}",
            cfg.state_directory.display(),
            e
        )
    })?;

    let path = rejected_target_path(cfg);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("reading {}: {}", path.display(), e)),
    };
    let state: RejectedTargetState =
        serde_json::from_slice(&bytes).map_err(|e| format!("parsing {}: {}", path.display(), e))?;
    if state.version != REJECTED_TARGET_STATE_VERSION {
        return Err(format!(
            "{} has unsupported rejected-target state version {}, want {}",
            path.display(),
            state.version,
            REJECTED_TARGET_STATE_VERSION
        ));
    }
    if state.plane != cfg.plane.name {
        return Err(format!(
            "{} belongs to plane {:?}, but this receiver owns {:?}",
            path.display(),
            state.plane,
            cfg.plane.name
        ));
    }
    Ok(Some(state))
}

fn persist_rejected_target(
    cfg: &ReceiverConfig,
    target: &str,
    rejected_at: u64,
) -> Result<(), String> {
    let state = RejectedTargetState {
        version: REJECTED_TARGET_STATE_VERSION,
        plane: cfg.plane.name.clone(),
        target: target.to_string(),
        rejected_at,
    };
    let mut bytes = serde_json::to_vec_pretty(&state)
        .map_err(|e| format!("serializing rejected-target state: {}", e))?;
    bytes.push(b'\n');
    let path = rejected_target_path(cfg);
    atomicfile::write_atomic(&path, &bytes, 0o600)
        .map_err(|e| format!("persisting rejection pin {}: {}", path.display(), e))
}

fn clear_rejected_target(cfg: &ReceiverConfig) -> Result<(), String> {
    let path = rejected_target_path(cfg);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "removing stale rejection pin {}: {}",
            path.display(),
            e
        )),
    }
}

/// Records a target whose actuator ran but could not be accepted, then tries to restore the
/// exact closure observed before activation. Unchanged `currentPath` is not evidence of no
/// side effects: profile registration and backend writes can precede that final marker. A
/// rollback is complete only when its command exits zero AND `currentPath` is exactly
/// `previous`; merely moving away from the target can land on an arbitrary third generation
/// or leave failed unit jobs.
fn reject_and_rollback(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    target: &str,
    previous: &str,
    failure_stage: Stage,
    failure_detail: String,
) -> Outcome {
    // Pin before rollback. If rollback itself fails and leaves the target active, the next
    // timer tick must still stop before `AlreadyCurrent` can launder it into success.
    let pin_result = persist_rejected_target(cfg, target, env.now_unix());
    let rollback = activate::rollback(&cfg.activation, previous);
    rejection_outcome(
        cfg,
        target,
        previous,
        failure_stage,
        failure_detail,
        pin_result,
        rollback,
    )
}

/// The outcome of a rejection whose pin was attempted and whose rollback ran (or could not):
/// shared by `reject_and_rollback` and the first failure of `activate_with_retry`, which pins and
/// rolls back the same way before it decides whether a retry may follow.
fn rejection_outcome(
    cfg: &ReceiverConfig,
    target: &str,
    previous: &str,
    failure_stage: Stage,
    failure_detail: String,
    pin_result: Result<(), String>,
    rollback: Result<Option<activate::RollbackAttempt>, activate::AdapterError>,
) -> Outcome {
    let pin_path = rejected_target_path(cfg);

    match rollback {
        Ok(Some(rb)) if rb.raw.succeeded() && rb.observed_path == previous => match pin_result {
            Ok(()) => Outcome::Failed {
                stage: failure_stage,
                detail: format!(
                    "{}; rolled back exactly to {:?} (rollback command {}); target {:?} is \
                     pinned in {} and will not be activated again",
                    failure_detail,
                    rb.observed_path,
                    rb.raw,
                    target,
                    pin_path.display()
                ),
            },
            Err(state_detail) => Outcome::Failed {
                stage: Stage::State,
                detail: format!(
                    "{}; rolled back exactly to {:?} (rollback command {}), but target {:?} \
                     could not be pinned: {}",
                    failure_detail, rb.observed_path, rb.raw, target, state_detail
                ),
            },
        },
        Ok(Some(rb)) => {
            let pin_detail = match pin_result {
                Ok(()) => format!("target is pinned in {}", pin_path.display()),
                Err(detail) => format!("target could not be pinned: {}", detail),
            };
            Outcome::Failed {
                stage: Stage::Rollback,
                detail: format!(
                    "{}; rollback command {}, currentPath afterward is {:?}, want exact \
                     previous closure {:?}; {}",
                    failure_detail, rb.raw, rb.observed_path, previous, pin_detail
                ),
            }
        }
        Ok(None) => {
            let pin_detail = match pin_result {
                Ok(()) => format!("target is pinned in {}", pin_path.display()),
                Err(detail) => format!("target could not be pinned: {}", detail),
            };
            Outcome::Failed {
                stage: Stage::Rollback,
                detail: format!(
                    "{}; no rollback command is configured, so target {:?} may have left \
                     partial machine state; {}",
                    failure_detail, target, pin_detail
                ),
            }
        }
        Err(error) => {
            let pin_detail = match pin_result {
                Ok(()) => format!("target is pinned in {}", pin_path.display()),
                Err(detail) => format!("target could not be pinned: {}", detail),
            };
            Outcome::Failed {
                stage: Stage::Rollback,
                detail: format!(
                    "{}; rollback could not run: {}; {}",
                    failure_detail, error, pin_detail
                ),
            }
        }
    }
}

/// The pause before the one retry of a failed activation. A switch can fail for a reason that is
/// gone a moment later: on 2026-11-05 a root ssh session on a Vultr node ended during a switch,
/// logind stopped user@0 (it waits `UserStopDelaySec`, 10 s by default, after the last session)
/// while switch-to-configuration was reloading that user's units, and the switch exited 4; srv
/// lost a good target to another transient failure the same morning. Both targets were pinned for
/// good on that one failure. 30 s outlasts such a stop, and the rollback runs before it as well.
pub const ACTIVATION_RETRY_PAUSE: Duration = Duration::from_secs(30);

/// One run of the activation command, classified for `activate_with_retry`.
enum AttemptResult {
    /// The command exited zero AND currentPath is the target.
    Succeeded,
    /// The command could not even start: nothing on the machine changed, so there is nothing to
    /// roll back and nothing a retry would learn. The run ends with this outcome.
    NotStarted(Outcome),
    /// The command ran and the activation is not complete; the string says how.
    Failed(String),
}

fn attempt_activation(cfg: &ReceiverConfig, target: &str) -> AttemptResult {
    match activate::activate(&cfg.activation, target) {
        Ok(attempt) if attempt.succeeded() => AttemptResult::Succeeded,
        Ok(attempt) => {
            let detail = format!(
                "activate command {}, currentPath afterward is {:?}, want {:?}; activation \
                 requires both a zero exit and the exact target path",
                attempt.raw, attempt.observed_path, target
            );
            // Once the actuator process ran, unchanged currentPath does NOT prove unchanged
            // machine state: adapters register profiles before switching, and some backends
            // write files before their current marker advances. Only a command that could not
            // start is side-effect-free enough to skip rollback.
            if attempt.raw.ran() {
                AttemptResult::Failed(detail)
            } else {
                AttemptResult::NotStarted(Outcome::Failed {
                    stage: Stage::Activate,
                    detail,
                })
            }
        }
        Err(activate::ActivationError::Observe { raw, error }) if raw.ran() => {
            AttemptResult::Failed(format!(
                "activate command {}, then currentPath observation failed: {}",
                raw, error
            ))
        }
        Err(e) => AttemptResult::NotStarted(Outcome::Failed {
            stage: Stage::Activate,
            detail: format!("running activate: {}", e),
        }),
    }
}

/// How `activate_with_retry` ended.
enum ActivationRun {
    /// The target is active and its activation completed (the health gate still follows).
    /// `retried` holds the first attempt's failure when only the retry completed it.
    Activated { retried: Option<String> },
    /// The run's final outcome.
    Ended(Outcome),
    /// The first activation failed and was rolled back exactly (the target stays pinned), and after
    /// the pause the verified manifest names another target: this run starts over for that one.
    PointerMoved { detail: String },
}

/// Lifts a pin after a successful retry. One more try if the first removal fails; then loudly
/// fails closed (the pin stays, the next run reports the target active despite it).
fn lift_pin_after_retry(
    cfg: &ReceiverConfig,
    target: &str,
    first_failure: &str,
) -> Result<(), Outcome> {
    let first = match clear_rejected_target(cfg) {
        Ok(()) => return Ok(()),
        Err(detail) => detail,
    };
    eprintln!(
        "nixdeploy: receive: lifting the pin of {:?} failed ({}); trying once more",
        target, first
    );
    match clear_rejected_target(cfg) {
        Ok(()) => Ok(()),
        Err(second) => {
            eprintln!(
                "nixdeploy: receive: ERROR: the retry activated {:?}, but its pin {} cannot be removed \
                 ({}; {}): the next run will report the active target as rejected until the pin is \
                 removed by hand",
                target,
                rejected_target_path(cfg).display(),
                first,
                second
            );
            Err(Outcome::Failed {
                stage: Stage::State,
                detail: format!(
                    "the retry activated {:?} after a failed first activation ({}), but its pin could \
                     not be lifted (twice: {}; {})",
                    target, first_failure, first, second
                ),
            })
        }
    }
}

/// Activates `target`. After a failed activation whose actuator ran, the target is pinned and
/// rolled back exactly as `reject_and_rollback` does; only when that rollback is exact, the pin
/// is written and `retryFailedActivation` is on (the default), the receiver pauses
/// (`ACTIVATION_RETRY_PAUSE`), fetches and verifies the manifest again (`recheck`), and activates
/// the SAME target once more if the manifest still names it. A manifest that names another target
/// now ends this attempt (`PointerMoved`: the caller starts over for the new pointer); a manifest
/// that cannot be verified now ends the run with the pin lifted (the machine is exactly back on
/// `previous`, the next run starts over). The pin stays in place through the retry, so a crash
/// anywhere in between leaves the target pinned; it is lifted only when the retry activates the
/// target. A retry that fails too ends as a first failure did before this retry existed:
/// rejected, pinned, rolled back.
fn activate_with_retry(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    target: &str,
    previous: &str,
    recheck: &dyn Fn() -> Result<String, String>,
) -> ActivationRun {
    let first_failure = match attempt_activation(cfg, target) {
        AttemptResult::Succeeded => return ActivationRun::Activated { retried: None },
        AttemptResult::NotStarted(outcome) => return ActivationRun::Ended(outcome),
        AttemptResult::Failed(detail) => detail,
    };

    let pin_result = persist_rejected_target(cfg, target, env.now_unix());
    let rollback = activate::rollback(&cfg.activation, previous);
    let exact = matches!(
        &rollback,
        Ok(Some(rb)) if rb.raw.succeeded() && rb.observed_path == previous
    );
    if !cfg.retry_failed_activation || pin_result.is_err() || !exact {
        return ActivationRun::Ended(rejection_outcome(
            cfg,
            target,
            previous,
            Stage::Activate,
            first_failure,
            pin_result,
            rollback,
        ));
    }

    let pause = ACTIVATION_RETRY_PAUSE.as_secs();
    eprintln!(
        "nixdeploy: receive: activating {:?} failed ({}); rolled back exactly to {:?}; the \
         target stays pinned while the same target is retried once in {} s",
        target, first_failure, previous, pause
    );
    env.pause(ACTIVATION_RETRY_PAUSE);

    // The pointer may have moved during the pause: retry only what the verified manifest names now.
    match recheck() {
        Ok(now) if now == target => {}
        Ok(now) => {
            let detail = format!(
                "activating {:?} failed ({}) and was rolled back exactly to {:?} (it stays \
                 pinned); after the pause the verified manifest names {:?}",
                target, first_failure, previous, now
            );
            eprintln!(
                "nixdeploy: receive: {}; no retry, the run starts over for the new target",
                detail
            );
            return ActivationRun::PointerMoved { detail };
        }
        Err(error) => {
            let lifted = match clear_rejected_target(cfg) {
                Ok(()) => "the target is not pinned, the next run starts over".to_string(),
                Err(detail) => format!("its pin could not be lifted either: {}", detail),
            };
            return ActivationRun::Ended(Outcome::Failed {
                stage: Stage::Manifest,
                detail: format!(
                    "activating {:?} failed ({}) and was rolled back exactly to {:?}; after the \
                     pause the manifest could not be verified again ({}), so it was not retried; {}",
                    target, first_failure, previous, error, lifted
                ),
            });
        }
    }

    match attempt_activation(cfg, target) {
        AttemptResult::Succeeded => {
            if let Err(outcome) = lift_pin_after_retry(cfg, target, &first_failure) {
                return ActivationRun::Ended(outcome);
            }
            eprintln!(
                "nixdeploy: receive: converged after a retry: {:?} (the first activation failed: {}); \
                 its pin is lifted",
                target, first_failure
            );
            ActivationRun::Activated {
                retried: Some(first_failure),
            }
        }
        AttemptResult::NotStarted(Outcome::Failed { stage, detail }) => {
            ActivationRun::Ended(Outcome::Failed {
                stage,
                detail: format!(
                    "{}; the first activation had failed ({}) and was rolled back exactly to {:?}; \
                     the target stays pinned",
                    detail, first_failure, previous
                ),
            })
        }
        AttemptResult::NotStarted(outcome) => ActivationRun::Ended(outcome),
        AttemptResult::Failed(second) => ActivationRun::Ended(reject_and_rollback(
            cfg,
            env,
            target,
            previous,
            Stage::Activate,
            format!(
                "{}; rolled back exactly and retried once after {} s: {}",
                first_failure, pause, second
            ),
        )),
    }
}

/// Runs the backend's dry-activate report, when one is configured and at least one unit is
/// protected (units the signed release lists in `allowUnits` for this artifact are released), and turns it into a `Held` outcome if activating `target` would disturb a
/// protected unit.
///
/// Returns `None` when the run should continue to activation. That includes the two
/// deliberate "no prediction, no hold" cases: `holdUnits` is empty (the preflight is not run
/// at all) and the backend declares no preflight command (it cannot predict, so this
/// receiver must not pretend it did). An unavailable or failing preflight while `holdUnits`
/// is non-empty IS a hold: the operator asked for protection and the evidence needed to
/// grant it is missing.
fn held_by_preflight(cfg: &ReceiverConfig, target: &str, allow: &[String]) -> Option<Outcome> {
    if cfg.hold_units.is_empty() && cfg.hold_on_stop.is_empty() {
        return None;
    }
    // A backend without a preflight cannot predict, so it must not pretend it did.
    cfg.activation.preflight.as_ref()?;

    match activate::preflight(&cfg.activation, target) {
        Ok(output) => {
            let reported = hold::parse_dry_activate(&output);
            let units = hold::classify(&reported, &cfg.hold_units, &cfg.hold_on_stop, allow);
            if units.is_empty() {
                None
            } else {
                Some(Outcome::Held {
                    units,
                    reason: HeldReason::RiskyUnits,
                })
            }
        }
        Err(error) => {
            // Printed rather than folded into the typed outcome: `Held` names the reason,
            // and the operator needs the command's own failure text to fix it.
            eprintln!(
                "nixdeploy: preflight for {} could not run, holding because holdUnits is \
                 configured: {}",
                target, error
            );
            Some(Outcome::Held {
                units: Vec::new(),
                reason: HeldReason::PreflightUnavailable,
            })
        }
    }
}

/// Runs `receiver.holdWhile`, the operator's pre-activation gate.
///
/// Returns `None` when no guard is configured or it said yes. A guard that declined, or
/// could not run, yields `Held` and changes nothing else: no pin, no state, no activation.
fn held_by_guard(cfg: &ReceiverConfig) -> Option<Outcome> {
    let command = cfg.hold_while.as_ref()?;
    match activate::run_guard(command) {
        Ok(()) => None,
        Err(detail) => {
            eprintln!(
                "nixdeploy: holdWhile declined this activation ({}): {}; the machine is \
                 untouched, the target is not pinned and the next run asks again",
                command, detail
            );
            Some(Outcome::Held {
                units: Vec::new(),
                reason: HeldReason::Guard,
            })
        }
    }
}

/// Fetches and verifies the publication pointer, selects this plane's signed target, and
/// decides whether this run may reuse the last successful check.
///
/// The pointer is fetched and its signature verified on EVERY tick: that is what "what does
/// the publisher say this plane should be?" costs, and no validator can answer it without the
/// signed document. What the fast path removes is everything a full run does with the answer
/// -- the `nix store info` compatibility query, the health gate, boot-role reconciliation and
/// the delta machinery -- none of which can have changed while this plane's verified entry,
/// this machine's boot, its receiver config and its current path all still agree.
fn observe_publication(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    hostname: &str,
    config_digest: Option<&str>,
    measured: &mut Measured,
) -> Result<Publication, Outcome> {
    let body = env
        .fetcher()
        .get(&cfg.manifest.url)
        .map_err(|detail| Outcome::Failed {
            stage: Stage::Manifest,
            detail: format!("fetching {}: {}", cfg.manifest.url, detail),
        })?;
    let target = manifest::verify_body(
        env.fetcher(),
        &cfg.manifest.url,
        &body,
        &cfg.manifest.public_key,
        hostname,
        &cfg.plane.name,
    )
    .map_err(|error| Outcome::Failed {
        stage: Stage::Manifest,
        detail: error.to_string(),
    })?;

    let entry_digest = plane_entry_digest(&target);
    let previous = load_converged(cfg);
    let reusable = match (&previous, config_digest) {
        (Some(previous), Some(config)) => {
            can_reuse_previous_check(cfg, env, previous, config, &target, &entry_digest)
        }
        _ => false,
    };
    if reusable {
        if let Some(previous) = previous.as_ref() {
            measured.deployment_set_id = target.deployment_set_id.clone();
            measured.target = Some(target.store_path.clone());
            measured.closure_digest = target
                .artifact
                .as_ref()
                .map(|artifact| artifact.closure_digest.clone());
            // The provenance (deployment-set id, source revision) is refreshed from THIS
            // verified target even though nothing is activated: a newer publication naming
            // the same closure is the newest true answer to "which commit am I running?".
            // The record's `recordedAt` also keeps moving, for the liveness series and the
            // metrics path unit.
            let facts = ConvergedFacts::from_target(
                &target,
                config_digest,
                &entry_digest,
                &cfg.manifest.url,
                env.boot_id().ok(),
                // Reuse requires the record's boot role to be settled; the entry is unchanged,
                // so it still is.
                previous
                    .verified
                    .as_ref()
                    .is_some_and(|verified| verified.boot_settled),
            );
            record_converged(cfg, env, &facts, RetryNote::KeepForSameTarget);
            return Ok(Publication::Unchanged {
                target: target.store_path,
            });
        }
    }

    Ok(Publication::Changed {
        target: Box::new(target),
    })
}

/// Whether the previous record may stand in for this run's verification.
///
/// Every condition is a fact whose change could make the old check say something untrue about
/// THIS run: a different signed entry (target, boot roles, identity, backend or released unit
/// globs), a different origin, a different receiver policy, a different boot, an outstanding
/// rejection or reimage debt (the last run did not end in an unqualified success), or a
/// current path that has drifted from the recorded target. Any doubt answers "no", which costs
/// one full run.
fn can_reuse_previous_check(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    previous: &ConvergedState,
    config_digest: &str,
    target: &manifest::Target,
    entry_digest: &str,
) -> bool {
    let Some(verified) = previous.verified.as_ref() else {
        return false;
    };
    if verified.manifest_url != cfg.manifest.url
        || verified.config_sha256 != config_digest
        || verified.plane_entry_sha256 != entry_digest
    {
        return false;
    }
    if !verified.boot_settled {
        return false;
    }
    if target.store_path != previous.target {
        return false;
    }
    match env.boot_id() {
        Ok(boot) if boot == verified.boot_id => {}
        // An unreadable boot identity is not evidence of the same boot.
        _ => return false,
    }
    if !matches!(load_reimage_owed(cfg), Ok(None)) {
        return false;
    }
    if !matches!(load_rejected_target(cfg), Ok(None)) {
        return false;
    }
    matches!(
        activate::current_path(&cfg.activation),
        Ok(current) if current == previous.target
    )
}

/// The whole pipeline, start to finish, returning at the first point that determines the
/// run's outcome. Every early return here is a POSITIVE observation backing the `Outcome`
/// it constructs -- see `outcome.rs`'s module doc for why that matters.
fn converge(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    measured: &mut Measured,
    config_digest: Option<&str>,
) -> Outcome {
    converge_following(cfg, env, measured, config_digest, true)
}

/// What one run learned about the publication before deciding how much work is needed.
enum Publication {
    /// This plane's signed entry is unchanged and nothing local that check depended on has
    /// changed. `target` is the exact current path the record already proved.
    Unchanged { target: String },
    /// The verified target to run the full pipeline on (boxed: the enum travels in a
    /// `Result` and every run pays for its size).
    Changed { target: Box<manifest::Target> },
}

/// `converge`, once; `follow` says whether a pointer that moved during a retry's pause may start
/// one fresh pass for the new target (it may once per run: a pointer that moves again during that
/// pass is left to the next run).
fn converge_following(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    measured: &mut Measured,
    config_digest: Option<&str>,
    follow: bool,
) -> Outcome {
    let hostname = match cfg
        .host_key
        .as_ref()
        .map(|k| Ok(k.clone()))
        .unwrap_or_else(|| env.hostname())
    {
        Ok(h) => h,
        Err(detail) => {
            return Outcome::Failed {
                stage: Stage::Manifest,
                detail: format!("determining this machine's own hostname: {}", detail),
            }
        }
    };

    measured.host = Some(hostname.clone());

    // The publication is read and verified on every tick. Its digest for this plane is then
    // compared with the last successful check: an unchanged signed entry under the same
    // receiver policy, in this boot, with a passing health gate and a reconciled boot role
    // means none of that is repeated. Anything else (a changed entry, a reboot, a changed
    // config, a drift of the current path, an outstanding rejection or reimage debt) falls
    // through to the full pipeline with the verified target already in hand.
    let publication = match observe_publication(cfg, env, &hostname, config_digest, measured) {
        Ok(publication) => publication,
        Err(outcome) => return outcome,
    };
    let target = match publication {
        Publication::Unchanged { target } => return Outcome::AlreadyCurrent { rev: target },
        Publication::Changed { target } => *target,
    };
    let entry_digest = plane_entry_digest(&target);

    measured.deployment_set_id = target.deployment_set_id.clone();
    measured.target = Some(target.store_path.clone());
    measured.closure_digest = target
        .artifact
        .as_ref()
        .map(|artifact| artifact.closure_digest.clone());

    if target.backend != cfg.plane.backend {
        return Outcome::Failed {
            stage: Stage::Manifest,
            detail: format!(
                "manifest host {:?} plane {:?} uses backend {:?}, but this receiver is configured for {:?}",
                hostname, cfg.plane.name, target.backend, cfg.plane.backend
            ),
        };
    }
    if target.identity != cfg.plane.identity {
        return Outcome::Failed {
            stage: Stage::Manifest,
            detail: format!(
                "manifest host {:?} plane {:?} names identity {:?}, but this receiver is configured for {:?}",
                hostname, cfg.plane.name, target.identity, cfg.plane.identity
            ),
        };
    }

    // Schema-v4 artifacts carry the only compatibility contract that matters at receive
    // time. The client banner is provenance, not policy: compare the machine system and the
    // store daemon's own implementation version before even asking what is currently active.
    if let Some(artifact) = &target.artifact {
        let facts = match env.compatibility_facts(cfg) {
            Ok(facts) => facts,
            Err(detail) => {
                return Outcome::Failed {
                    stage: Stage::Compatibility,
                    detail: format!(
                        "deployment set {}: cannot establish receiver compatibility: {}",
                        target.deployment_set_id.as_deref().unwrap_or("<unknown>"),
                        detail
                    ),
                }
            }
        };
        if let Err(incompatible) = artifact
            .requirements
            .check(&facts.system, &facts.store_version)
        {
            return Outcome::Failed {
                stage: Stage::Compatibility,
                detail: format!(
                    "deployment set {} target {:?}: {}",
                    target.deployment_set_id.as_deref().unwrap_or("<unknown>"),
                    target.store_path,
                    incompatible
                ),
            };
        }
    }

    let current = match activate::current_path(&cfg.activation) {
        Ok(p) => p,
        Err(e) => {
            return Outcome::Failed {
                stage: Stage::Activate,
                detail: format!("reading currentPath before activating: {}", e),
            }
        }
    };

    let rejected = match load_rejected_target(cfg) {
        Ok(state) => state,
        Err(detail) => {
            return Outcome::Failed {
                stage: Stage::State,
                detail,
            }
        }
    };

    if let Some(rejected) = rejected.as_ref() {
        if rejected.target == target.store_path {
            let path = rejected_target_path(cfg);
            let current_detail = if current == target.store_path {
                "it is currently active despite that recorded rejection"
            } else {
                "it is not current, so the receiver leaves the current closure untouched"
            };
            return Outcome::Failed {
                stage: Stage::RejectedTarget,
                detail: format!(
                    "target {:?} was rejected at UNIX time {} and pinned in {}; {}. \
                     Publish a different immutable target, or remove that pin explicitly \
                     only after deciding the same target is safe to retry",
                    rejected.target,
                    rejected.rejected_at,
                    path.display(),
                    current_detail
                ),
            };
        }
    }

    if current == target.store_path {
        // The active closure is judged by its own gate as well, not by the config this process
        // was started with: a long-lived watcher keeps the config of the generation that
        // started it across the switches it performs. A gate that cannot be resolved is a
        // probe that cannot run, and leaves the active closure unverified.
        let gate = match resolve_shipped_gate(cfg, env, &current) {
            Ok(gate) => gate,
            Err(detail) => {
                return Outcome::Failed {
                    stage: Stage::HealthCheckUnavailable,
                    detail: format!(
                        "the health gate of already-current closure {:?} cannot be resolved: {}; \
                         no activation occurred in this run",
                        current, detail
                    ),
                }
            }
        };
        match activate::run_health_gate(&gate) {
            activate::HealthGateOutcome::Passed => {}
            activate::HealthGateOutcome::Unavailable { command, detail } => {
                return Outcome::Failed {
                    stage: Stage::HealthCheckUnavailable,
                    detail: format!(
                        "health gate command {:?} could not run for already-current closure \
                         {:?}: {}",
                        command, current, detail
                    ),
                }
            }
            activate::HealthGateOutcome::Failed { command, detail } => {
                return Outcome::Failed {
                    stage: Stage::HealthCheckFailed,
                    detail: format!(
                        "health gate command {:?} failed for already-current closure {:?} \
                         ({}); no activation occurred in this run, so it was not rolled back",
                        command, current, detail
                    ),
                }
            }
        }
        if let Err(detail) = reconcile_boot_role(cfg, &target) {
            return Outcome::Failed {
                stage: Stage::BootReconcile,
                detail,
            };
        }
        let facts = ConvergedFacts::from_target(
            &target,
            config_digest,
            &entry_digest,
            &cfg.manifest.url,
            env.boot_id().ok(),
            // The already-current path just ran (or has nothing to run) the boot actuator.
            true,
        );
        record_converged(cfg, env, &facts, RetryNote::KeepForSameTarget);
        return Outcome::AlreadyCurrent { rev: current };
    }

    let sources = match env.delta_sources(cfg) {
        Ok(s) => s,
        Err(detail) => {
            return Outcome::Failed {
                stage: Stage::Delta,
                detail,
            }
        }
    };

    if let Some(detail) = store_query_is_unreliable(&current, sources.store.as_ref()) {
        return Outcome::Failed {
            stage: Stage::Delta,
            detail,
        };
    }

    let computed = match delta::compute(
        &target.store_path,
        sources.store.as_ref(),
        sources.narinfo.as_ref(),
    ) {
        Ok(d) => d,
        Err(e) => {
            return Outcome::Failed {
                stage: Stage::Delta,
                detail: e.to_string(),
            }
        }
    };
    measured.delta_bytes = Some(computed.bytes);

    if delta::exceeds_ceiling(computed.bytes, cfg.max_inplace_delta_bytes) {
        let ceiling = cfg
            .max_inplace_delta_bytes
            .expect("exceeds_ceiling is never true without a ceiling");
        return route_over_ceiling(cfg, env, measured, &target, computed.bytes, ceiling);
    }

    // Fetch the exact signed closure now, once the ceiling has allowed it and before anything
    // that reads or runs it (the preflight's dry-activate) or changes the machine (the
    // actuator). Without this step the actuator's own `nix-env --set` / `nix-store --realise`
    // did the substitution, so a truncated NAR or an unreachable cache made the actuator exit
    // non-zero and the receiver treated a network error as a failed activation: it pinned the
    // target and then refused it on every later tick (Elitebook, 2026-11-10). A failure here
    // changed nothing on the machine, so there is nothing to roll back and nothing to pin;
    // the next tick simply tries again.
    if let Err(detail) = env.realize(cfg, &target.store_path) {
        return Outcome::Failed {
            stage: Stage::Realize,
            detail: format!(
                "could not make the signed target {:?} present in the local store: {}; nothing \
                 was activated or rolled back and the target is not pinned, so the next run \
                 fetches it again",
                target.store_path, detail
            ),
        };
    }

    // The target is judged by the gate it ships, resolved now -- with its closure present and
    // before anything changes the machine -- so a target that cannot be judged is refused
    // untouched. Not pinned, like every other compatibility refusal: the answer is a fixed
    // property of the immutable target, costs one file read per tick, and a read error that
    // was transient must not condemn the target for good.
    let target_gate = match resolve_shipped_gate(cfg, env, &target.store_path) {
        Ok(gate) => gate,
        Err(detail) => {
            return Outcome::Failed {
                stage: Stage::Compatibility,
                detail: format!(
                    "target {:?} cannot be judged by its own health gate: {}; nothing was \
                     activated and the target is not pinned. Publish a target whose closure \
                     carries its receiver config",
                    target.store_path, detail
                ),
            }
        }
    };

    // After the ceiling decision and before any actuator: a hold must leave the machine
    // untouched, so there is nothing to roll back and nothing to pin. The target is
    // deliberately re-evaluated on the next run (see `hold.rs` and `Outcome::Held`).
    if let Some(outcome) = held_by_preflight(cfg, &target.store_path, &target.allow_units) {
        return outcome;
    }
    // The operator's own "is it my turn / is the cluster safe" question, asked last so that
    // the cheaper, target-specific checks have already spoken. A guard that cannot run holds.
    if let Some(outcome) = held_by_guard(cfg) {
        return outcome;
    }

    let recheck = || {
        manifest::fetch_and_verify(
            env.fetcher(),
            &cfg.manifest.url,
            &cfg.manifest.public_key,
            &hostname,
            &cfg.plane.name,
        )
        .map(|t| t.store_path)
        .map_err(|e| e.to_string())
    };
    let retried = match activate_with_retry(cfg, env, &target.store_path, &current, &recheck) {
        ActivationRun::Activated { retried } => retried,
        ActivationRun::Ended(outcome) => return outcome,
        ActivationRun::PointerMoved { detail } => {
            if follow {
                return converge_following(cfg, env, measured, config_digest, false);
            }
            return Outcome::Failed {
                stage: Stage::Activate,
                detail: format!(
                    "{}; the pointer already moved once during this run, the next run follows it",
                    detail
                ),
            };
        }
    };

    match activate::run_health_gate(&target_gate) {
        activate::HealthGateOutcome::Passed => {
            if rejected.is_some() {
                if let Err(detail) = clear_rejected_target(cfg) {
                    return Outcome::Failed {
                        stage: Stage::State,
                        detail: format!(
                            "converged from {:?} to healthy target {:?}, but could not clear \
                             the previous rejected-target state: {}",
                            current, target.store_path, detail
                        ),
                    };
                }
            }
            let note = match retried.as_deref() {
                Some(first_failure) => RetryNote::Retried(first_failure),
                None => RetryNote::None,
            };
            let facts = ConvergedFacts::from_target(
                &target,
                config_digest,
                &entry_digest,
                &cfg.manifest.url,
                env.boot_id().ok(),
                // This run deliberately deferred the boot actuator; the next tick must take
                // the full path so it runs before any check may be reused.
                cfg.boot_role_reconcile.is_none(),
            );
            record_converged(cfg, env, &facts, note);
            Outcome::Converged {
                from: current,
                to: target.store_path,
            }
        }

        // Deliberately NOT rolling back: a probe that could not run at all says nothing
        // about whether the new closure is healthy, and reverting healthy work because a
        // health-check command had a typo is the exact incident `outcome::Stage`'s doc
        // exists to prevent.
        activate::HealthGateOutcome::Unavailable { command, detail } => Outcome::Failed {
            stage: Stage::HealthCheckUnavailable,
            detail: format!(
                "health gate command {:?} could not run: {} -- closure {} left active, unverified",
                command, detail, target.store_path
            ),
        },

        activate::HealthGateOutcome::Failed { command, detail } => reject_and_rollback(
            cfg,
            env,
            &target.store_path,
            &current,
            Stage::HealthCheckFailed,
            format!("health gate command {:?} failed ({})", command, detail),
        ),
    }
}

/// Reconciles the exact boot artifact selected from the already-verified manifest. The command
/// receives only that immutable store path; role selection stays in typed local configuration and
/// is cross-checked against the signed document before anything runs.
fn reconcile_boot_role(cfg: &ReceiverConfig, target: &manifest::Target) -> Result<(), String> {
    let Some(request) = cfg.boot_role_reconcile.as_ref() else {
        return Ok(());
    };
    let boot = target.boot.as_ref().ok_or_else(|| {
        format!(
            "boot-role reconciler requests {}, but the signed target declares no boot authority",
            request.role
        )
    })?;
    let artifact = boot.artifact(request.role).ok_or_else(|| {
        format!(
            "boot-role reconciler requests {}, but the signed target has no such artifact",
            request.role
        )
    })?;
    let raw = activate::run_with_arguments(&request.command, &[&artifact.artifact])
        .map_err(|e| format!("running {} boot-role reconciler: {}", request.role, e))?;
    if !raw.succeeded() {
        return Err(format!(
            "{} boot-role reconciler {} for signed artifact {:?}",
            request.role, raw, artifact.artifact
        ));
    }
    Ok(())
}

/// The currently running closure must be present in this machine's own store. This known
/// answer is a version-independent backstop under `delta.rs`'s diagnostic classification:
/// if the query says otherwise, no missing-path answer is safe enough to drive reimage.
fn store_query_is_unreliable(current: &str, store: &dyn LocalStore) -> Option<String> {
    let under_store = current
        .strip_prefix(delta::DEFAULT_STORE_DIR)
        .is_some_and(|rest| rest.starts_with('/'));
    if !under_store {
        return None;
    }
    match store.is_present(current) {
        Ok(true) => None,
        Ok(false) => Some(format!(
            "this machine's currentPath {:?} reads as absent from its own store; refusing to size a destructive reimage decision from an unreliable store query",
            current
        )),
        Err(error) => Some(error.to_string()),
    }
}

/// What happens when this machine cannot become the target in place.
///
/// The refusal itself is unconditional and comes first: the numbers that produced it are
/// reported before anything else is attempted, because what follows may end this process.
/// With no reimage command configured, the refusal is also the final answer -- correct, and
/// deliberately still possible, for a machine whose operator has not chosen to have it
/// replaced automatically.
///
/// With one configured, this asks the provider to replace the machine, and here the contract
/// has to be honest about what it can observe. The process making the request is running ON
/// the machine being replaced, so there are three ways the call can end: it returns zero
/// (the provider accepted the request), it returns non-zero (the provider rejected it), or
/// this process is killed mid-call and returns nothing at all. Only the first two produce an
/// `Outcome`, and neither has seen the replaced machine -- it does not exist yet, and when it
/// does it will have no memory of the request. So `Reimaged` claims exactly one thing: a
/// replacement was asked for and the request was accepted. The claim that it LANDED belongs
/// to a later run reporting `Converged` or `AlreadyCurrent` from the replacement.
///
/// The third ending is why the refusal is reported first. A killed process prints no outcome
/// at all, so the last thing this machine ever says is whatever the metrics sinks were told
/// before the call -- a refusal, with `nixdeploy_reimage_owed` at 1 and a timestamp. If the
/// replacement never comes back, that is the record that makes it visible, and it is the same
/// record a staleness alert is already watching.
///
/// One thing this route deliberately does NOT cover: a machine too wedged to run its receiver
/// at all cannot take it, because taking it requires running. That case still needs a
/// publisher-side reimage against an unreachable target (`docs/reimage.md`), which is not
/// something this binary implements.
fn route_over_ceiling(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    measured: &mut Measured,
    target: &manifest::Target,
    bytes: u64,
    ceiling: u64,
) -> Outcome {
    measured.reimage_owed = true;
    let refused = Outcome::Refused {
        reason: RefusedReason::DeltaExceedsCeiling,
        bytes,
        ceiling,
    };

    let role = cfg
        .reimage
        .as_ref()
        .map(|request| request.role)
        .unwrap_or(BootRole::Primary);
    let signed_artifact = target.boot.as_ref().and_then(|boot| boot.artifact(role));
    let artifact = signed_artifact.map(|artifact| artifact.artifact.as_str());
    let image = signed_artifact.and_then(|artifact| artifact.image.as_deref());

    if let Err(detail) = persist_reimage_owed(
        cfg,
        role,
        &target.store_path,
        artifact,
        image,
        env.now_unix(),
    ) {
        return Outcome::Failed {
            stage: Stage::State,
            detail: format!(
                "delta {} bytes exceeds ceiling {}, but {} -- refusing to invoke a destructive provider command without durable debt state",
                bytes, ceiling, detail
            ),
        };
    }

    let Some(request) = cfg.reimage.as_ref() else {
        return refused;
    };

    if request.role != BootRole::Primary {
        return Outcome::Failed {
            stage: Stage::Reimage,
            detail: format!(
                "receiver-side over-ceiling reimage currently supports only role primary; role {} remains a signed delivery target but its materialisation actuator is not implemented",
                request.role
            ),
        };
    }

    let Some(boot) = target.boot.as_ref() else {
        return Outcome::Failed {
            stage: Stage::Reimage,
            detail: "the signed nixos target has no boot object".to_string(),
        };
    };
    let Some(signed_artifact) = boot.artifact(request.role) else {
        return Outcome::Failed {
            stage: Stage::Reimage,
            detail: format!(
                "the signed boot object in mode {:?} names no artifact for role {}",
                boot.mode(),
                request.role
            ),
        };
    };
    let Some(image) = signed_artifact.image.as_deref() else {
        return Outcome::Failed {
            stage: Stage::Reimage,
            detail: format!(
                "delta {} bytes exceeds ceiling {} and a reimage command is configured, but \
                 signed boot role {} names no provider image -- there is nothing to replace it \
                 with, and inventing an image reference is not something this receiver may do",
                bytes, ceiling, request.role
            ),
        };
    };

    // The refusal, on the record, before the call that may not return.
    report(cfg, env, &refused, measured);
    eprintln!(
        "nixdeploy: refusing to activate in place ({} bytes over a ceiling of {}); asking {:?} \
         to replace this machine with image {:?} -- this process may not survive that call",
        bytes, ceiling, request.command, image
    );

    match activate::run_with_arguments(
        &request.command,
        &[request.role.as_str(), &signed_artifact.artifact, image],
    ) {
        Err(e) => Outcome::Failed {
            stage: Stage::Reimage,
            detail: format!(
                "delta {} bytes exceeds ceiling {}, and the reimage command could not be run: \
                 {} -- this machine can neither activate in place nor be replaced",
                bytes, ceiling, e
            ),
        },
        // Unlike `activate`, this exit code is the ONLY immediate verdict. Activation has a
        // second independent observation (`currentPath`); here there is nothing to re-read,
        // since the machine that would answer is the one being replaced.
        Ok(raw) if raw.succeeded() => Outcome::Reimaged {
            role: request.role,
            artifact: signed_artifact.artifact.clone(),
            image: image.to_string(),
        },
        Ok(raw) => Outcome::Failed {
            stage: Stage::Reimage,
            detail: format!(
                "delta {} bytes exceeds ceiling {}, and the reimage command {} -- the provider \
                 did not accept the replacement, so this machine is over its ceiling with no \
                 route left",
                bytes, ceiling, raw
            ),
        },
    }
}

pub fn load_config(path: &Path) -> Result<ReceiverConfig, String> {
    let data = std::fs::read_to_string(path).map_err(|e| format!("reading config: {}", e))?;
    let cfg: ReceiverConfig =
        serde_json::from_str(&data).map_err(|e| format!("parsing config: {}", e))?;
    if !cfg.state_directory.is_absolute() {
        return Err(format!(
            "stateDirectory must be an absolute service-owned path, got {:?}",
            cfg.state_directory
        ));
    }
    if let Some(key) = cfg.host_key.as_deref() {
        if key.is_empty() || key.chars().any(|c| c.is_whitespace() || c == '/') {
            return Err(format!(
                "hostKey must be a non-empty publication name without whitespace or '/', got {:?}",
                key
            ));
        }
    }
    match cfg.plane.backend {
        Backend::HomeManager => {
            if !matches!(cfg.plane.identity.as_deref(), Some(identity) if !identity.trim().is_empty())
            {
                return Err(
                    "plane.identity is required and must be non-empty for home-manager".to_string(),
                );
            }
        }
        _ if cfg.plane.identity.is_some() => {
            return Err("plane.identity is only valid for home-manager".to_string())
        }
        _ => {}
    }
    if cfg.plane.name != cfg.plane.backend.as_str() {
        return Err(format!(
            "plane.name {:?} must equal its backend {:?}",
            cfg.plane.name,
            cfg.plane.backend.as_str()
        ));
    }
    if let Some(reimage) = &cfg.reimage {
        if cfg.plane.backend != Backend::Nixos {
            return Err("reimage is valid only for the nixos plane".to_string());
        }
        if reimage.command.trim().is_empty() {
            return Err("reimage.command must not be empty".to_string());
        }
    }
    if let Some(reconcile) = &cfg.boot_role_reconcile {
        if matches!(cfg.plane.backend, Backend::HomeManager | Backend::NixDarwin) {
            return Err("bootRoleReconcile is valid only for system planes".to_string());
        }
        if reconcile.command.trim().is_empty() {
            return Err("bootRoleReconcile.command must not be empty".to_string());
        }
    }
    Ok(cfg)
}

/// Hand-rolled rather than pulling in a CLI-parsing crate, matching nixnetd's own
/// `-config PATH` convention: this subcommand only ever has this one flag.
pub fn parse_args(args: &[String]) -> PathBuf {
    let mut config_path = PathBuf::from("/etc/nixdeploy/config.json");
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-config" | "--config" => {
                if let Some(v) = args.next() {
                    config_path = PathBuf::from(v);
                }
            }
            s if s.starts_with("-config=") || s.starts_with("--config=") => {
                let v = s.split_once('=').map(|(_, v)| v).unwrap_or_default();
                config_path = PathBuf::from(v);
            }
            _ => {}
        }
    }
    config_path
}

/// This machine's own hostname -- the key this receiver looks itself up by in the
/// manifest's fleet-wide `hosts` map (see `manifest.rs`'s "Wire shape"). A direct
/// `gethostname(2)` call rather than shelling out to a `hostname` binary or reading
/// `networking.hostName` out of some rendered config: it needs no PATH lookup, no extra
/// process, and no assumption that this crate's own config file happens to carry a copy of
/// a fact the kernel already has.
fn local_hostname() -> Result<String, String> {
    // 256 bytes comfortably covers POSIX's HOST_NAME_MAX (64) with room to spare; a
    // hostname that still doesn't fit is not a case worth a resizing retry loop for.
    let mut buf = vec![0u8; 256];
    let ret = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..len].to_vec())
        .map_err(|e| format!("hostname is not valid UTF-8: {}", e))
}

/// One captured command run: whether it exited zero, and what it printed on stdout. `Err`
/// means it could not be run at all, which is a different fact from running and failing --
/// the same distinction `activate.rs` keeps for the health gate, for the same reason.
type CommandRunner<'a> = dyn Fn(&str, &[&str]) -> Result<(bool, String), String> + 'a;

/// The modern spelling. `nix show-config` still works but has been a deprecated alias since
/// Nix 2.20; it prints a deprecation warning on every invocation, and an alias that has been
/// deprecated for years is one that eventually stops existing on a machine this receiver is
/// supposed to keep converging.
const CONFIG_SHOW: [&str; 5] = [
    "--extra-experimental-features",
    "nix-command",
    "config",
    "show",
    "--json",
];

/// The pre-2.20 spelling, tried only if the modern one is not understood.
const SHOW_CONFIG: [&str; 4] = [
    "--extra-experimental-features",
    "nix-command",
    "show-config",
    "--json",
];

/// This machine's own substituters, as Nix itself already has them configured
/// (`nix.settings.substituters` or equivalent -- a standing, system-wide fact this module
/// deliberately does not duplicate with a `nixdeploy`-specific option of its own). Read from
/// Nix's own config dump rather than by parsing `nix.conf` by hand, so this always sees the
/// same merged view of every config file and command-line override Nix itself would use.
fn substituters_from_nix_config(nix_binary: &str) -> Result<Vec<String>, String> {
    substituters_with_runner(nix_binary, &|bin, args| {
        let output = Command::new(bin)
            .args(args)
            .output()
            .map_err(|e| format!("running {} {}: {}", bin, args.join(" "), e))?;
        Ok((
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).to_string(),
        ))
    })
}

/// The version-straddling half of the above, with the command execution injected so both
/// branches are testable without needing two different Nix versions on the machine running
/// the tests.
fn substituters_with_runner(
    nix_binary: &str,
    run: &CommandRunner<'_>,
) -> Result<Vec<String>, String> {
    let (ok, stdout) = run(nix_binary, &CONFIG_SHOW)?;
    if ok {
        return parse_substituters(&stdout);
    }

    // A non-zero exit here means this Nix does not understand `config show`. Falling back is
    // not optional politeness: the alternative is a receiver that cannot size a delta at all
    // on an older Nix, which means it cannot converge, on precisely the machines least likely
    // to have been updated recently.
    let (ok, stdout) = run(nix_binary, &SHOW_CONFIG)?;
    if !ok {
        return Err(format!(
            "neither `{bin} config show --json` nor the deprecated `{bin} show-config --json` \
             exited cleanly -- cannot determine this machine's substituters",
            bin = nix_binary
        ));
    }
    parse_substituters(&stdout)
}

/// Pulls `substituters.value` out of Nix's JSON config dump. Both spellings produce the same
/// shape: every setting is an object with `value`, `defaultValue`, `description` and friends,
/// so the array is one level below the setting name rather than being it.
fn parse_substituters(json: &str) -> Result<Vec<String>, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("parsing nix config JSON: {}", e))?;
    let substituters = parsed
        .get("substituters")
        .and_then(|s| s.get("value"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| "nix config JSON has no substituters.value array".to_string())?;

    Ok(substituters
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn config_parses_from_module_shaped_json() {
        let json = r#"{
            "manifest": { "url": "https://example.org/manifest.json", "publicKey": "k:AAAA" },
            "plane": { "name": "nixos", "backend": "nixos" },
            "stateDirectory": "/var/lib/nixdeploy-test",
            "maxInplaceDeltaBytes": 500000000,
            "holdUnits": ["k3s\\.service"],
            "activation": {
                "activate": "/nix/store/xxx-switch/bin/switch",
                "currentPath": "/nix/store/xxx-switch/bin/current",
                "rollback": null,
                "preflight": "/nix/store/xxx-switch/bin/preflight"
            },
            "healthGate": ["/nix/store/xxx-check/bin/check"],
            "reimage": {
                "command": "/nix/store/xxx-provider/bin/reimage",
                "role": "primary"
            },
            "bootRoleReconcile": {
                "command": "/nix/store/xxx-reconcile/bin/reconcile",
                "role": "nixrescue"
            },
            "metrics": { "textfile": "/var/lib/collector/nixdeploy.prom" }
        }"#;
        let cfg: ReceiverConfig = serde_json::from_str(json).expect("parse");
        assert_eq!(cfg.manifest.url, "https://example.org/manifest.json");
        assert_eq!(cfg.max_inplace_delta_bytes, Some(500_000_000));
        assert_eq!(cfg.hold_units, vec!["k3s\\.service".to_string()]);
        assert_eq!(cfg.state_directory, Path::new("/var/lib/nixdeploy-test"));
        assert_eq!(cfg.health_gate.len(), 1);
        assert_eq!(
            cfg.nix_binary, "nix",
            "nixBinary should default when absent"
        );
        assert!(cfg.activation.rollback.is_none());
        assert_eq!(
            cfg.activation.preflight.as_deref(),
            Some("/nix/store/xxx-switch/bin/preflight")
        );
        let reimage = cfg.reimage.as_ref().expect("reimage request");
        assert_eq!(reimage.command, "/nix/store/xxx-provider/bin/reimage");
        assert_eq!(reimage.role, BootRole::Primary);
        let reconcile = cfg
            .boot_role_reconcile
            .as_ref()
            .expect("boot reconcile request");
        assert_eq!(reconcile.command, "/nix/store/xxx-reconcile/bin/reconcile");
        assert_eq!(reconcile.role, BootRole::Nixrescue);
        assert!(cfg.metrics.is_enabled());
    }

    fn plane_config(plane: &str, identity: Option<&str>) -> ReceiverConfig {
        let mut json = serde_json::json!({
            "manifest": { "url": "https://example.org/manifest.json", "publicKey": "k:AAAA" },
            "plane": { "name": plane, "backend": plane },
            "activation": { "activate": "a", "currentPath": "c" },
            "healthGate": ["/nix/store/xxx-running/bin/old-gate"]
        });
        if let Some(identity) = identity {
            json["plane"]["identity"] = identity.into();
        }
        serde_json::from_value(json).expect("parse plane config")
    }

    const TARGET: &str = "/nix/store/yyy-target";

    #[test]
    fn a_target_is_judged_by_the_gate_it_ships_not_by_the_running_one() {
        let cfg = plane_config("nixos", None);
        let shipped = r#"{
            "manifest": { "url": "https://example.org/manifest.json", "publicKey": "k:AAAA" },
            "plane": { "name": "nixos", "backend": "nixos" },
            "activation": { "activate": "a2", "currentPath": "c2" },
            "healthGate": ["/nix/store/yyy-target-gate/bin/new-gate"],
            "aFieldThisBinaryHasNeverHeardOf": true
        }"#;
        assert_eq!(
            shipped_gate(&cfg, TARGET, Some(shipped.to_string())),
            Ok(vec!["/nix/store/yyy-target-gate/bin/new-gate".to_string()])
        );
        // A declared empty gate is a gate: it passes vacuously, as an empty running gate did.
        let empty = r#"{ "plane": { "name": "nixos", "backend": "nixos" }, "healthGate": [] }"#;
        assert_eq!(
            shipped_gate(&cfg, TARGET, Some(empty.to_string())),
            Ok(vec![])
        );
    }

    #[test]
    fn a_target_that_cannot_be_judged_fails_closed() {
        let cfg = plane_config("nixos", None);
        let absent = shipped_gate(&cfg, TARGET, None).expect_err("no file is no gate");
        assert!(
            absent.contains("carries no receiver config at nixdeploy-receiver.json"),
            "{absent}"
        );

        let no_gate = r#"{ "plane": { "name": "nixos", "backend": "nixos" } }"#;
        let error = shipped_gate(&cfg, TARGET, Some(no_gate.to_string()))
            .expect_err("a config without healthGate is not an empty gate");
        assert!(error.contains("healthGate"), "{error}");

        let garbage =
            shipped_gate(&cfg, TARGET, Some("not json".to_string())).expect_err("unparseable");
        assert!(
            garbage.contains("does not state its plane and health gate"),
            "{garbage}"
        );

        let other_plane = r#"{ "plane": { "name": "home-manager", "backend": "home-manager", "identity": "alice" }, "healthGate": [] }"#;
        let error = shipped_gate(&cfg, TARGET, Some(other_plane.to_string()))
            .expect_err("another plane's gate");
        assert!(error.contains("not this receiver's plane"), "{error}");

        let home = plane_config("home-manager", Some("alice"));
        let other_user = r#"{ "plane": { "name": "home-manager", "backend": "home-manager", "identity": "bob" }, "healthGate": [] }"#;
        let error = shipped_gate(&home, TARGET, Some(other_user.to_string()))
            .expect_err("another identity's gate");
        assert!(error.contains("not this receiver's plane"), "{error}");
    }

    #[test]
    fn the_shipped_config_is_read_from_the_backends_fixed_place_in_the_closure() {
        let target =
            std::env::temp_dir().join(format!("nixdeploy-shipped-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&target);
        std::fs::create_dir_all(target.join("bin")).expect("create fake closure");
        let target_str = target.to_str().expect("utf-8 temp path");

        std::fs::write(target.join("nixdeploy-receiver.json"), "top").expect("write top");
        std::fs::write(target.join("bin/nixdeploy-receiver.json"), "bin").expect("write bin");
        for backend in [Backend::Nixos, Backend::HomeManager, Backend::NixDarwin] {
            assert_eq!(
                read_shipped_config(backend, target_str),
                Ok(Some("top".to_string())),
                "{backend}"
            );
        }
        assert_eq!(
            read_shipped_config(Backend::SystemManager, target_str),
            Ok(Some("bin".to_string()))
        );

        std::fs::remove_file(target.join("nixdeploy-receiver.json")).expect("remove top");
        assert_eq!(read_shipped_config(Backend::Nixos, target_str), Ok(None));
        std::fs::remove_dir_all(&target).ok();
    }

    #[test]
    fn a_config_without_reimage_or_metrics_is_complete() {
        // Both are opt-in. A machine that has neither must still parse, or the module surface
        // would be forced to render policy this repo does not have an opinion about.
        let json = r#"{
            "manifest": { "url": "https://example.org/manifest.json", "publicKey": "k:AAAA" },
            "plane": { "name": "nixos", "backend": "nixos" },
            "activation": { "activate": "a", "currentPath": "c" }
        }"#;
        let cfg: ReceiverConfig = serde_json::from_str(json).expect("parse");
        assert!(cfg.reimage.is_none());
        assert!(!cfg.metrics.is_enabled());
        assert_eq!(cfg.max_inplace_delta_bytes, None);
        assert!(cfg.hold_units.is_empty());
        assert!(cfg.hold_on_stop.is_empty());
        assert!(cfg.activation.preflight.is_none());
        assert_eq!(
            cfg.state_directory,
            Path::new("/var/lib/nixdeploy"),
            "the default must mirror the systemd adapter's StateDirectory"
        );
    }

    #[test]
    fn a_relative_state_directory_is_rejected() {
        let path = std::env::temp_dir().join(format!(
            "nixdeploy-relative-state-config-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"{
                "manifest": { "url": "https://example.org/manifest.json", "publicKey": "k:AAAA" },
                "plane": { "name": "nixos", "backend": "nixos" },
                "stateDirectory": "relative/state",
                "activation": { "activate": "a", "currentPath": "c" }
            }"#,
        )
        .expect("write config");

        let error = load_config(&path).expect_err("relative state must be rejected");
        std::fs::remove_file(&path).ok();
        assert!(
            error.contains("absolute service-owned path"),
            "got: {}",
            error
        );
    }

    #[test]
    fn missing_config_file_is_a_config_stage_failure() {
        let outcome = run(Path::new("/nonexistent/nixdeploy-config.json"));
        assert!(matches!(
            outcome,
            Outcome::Failed {
                stage: Stage::Config,
                ..
            }
        ));
        assert!(outcome.is_error());
    }

    #[test]
    fn config_path_parses_in_both_flag_forms() {
        assert_eq!(
            parse_args(&["-config".to_string(), "/etc/x.json".to_string()]),
            PathBuf::from("/etc/x.json")
        );
        assert_eq!(
            parse_args(&["--config=/etc/y.json".to_string()]),
            PathBuf::from("/etc/y.json")
        );
        assert_eq!(
            parse_args(&[]),
            PathBuf::from("/etc/nixdeploy/config.json"),
            "the default config path is part of the module contract"
        );
    }

    /// Records every argv it is asked to run, and answers from a scripted table.
    struct ScriptedNix {
        calls: RefCell<Vec<Vec<String>>>,
        config_show_ok: bool,
        show_config_ok: bool,
        json: String,
    }

    impl ScriptedNix {
        fn runner(&self) -> impl Fn(&str, &[&str]) -> Result<(bool, String), String> + '_ {
            move |_bin, args| {
                self.calls
                    .borrow_mut()
                    .push(args.iter().map(|s| s.to_string()).collect());
                let is_modern = args.contains(&"config") && args.contains(&"show");
                let ok = if is_modern {
                    self.config_show_ok
                } else {
                    self.show_config_ok
                };
                Ok((ok, if ok { self.json.clone() } else { String::new() }))
            }
        }
    }

    fn nix_config_json() -> String {
        // The shape `nix config show --json` actually prints: each setting is an object, and
        // the value is one level below the name.
        r#"{
            "substituters": {
                "aliases": [],
                "defaultValue": ["https://cache.example.org"],
                "description": "substituters",
                "value": ["https://cache.example.org", "https://cache-2.example.org"]
            },
            "cores": { "value": 0 }
        }"#
        .to_string()
    }

    #[test]
    fn the_modern_spelling_is_used_and_the_deprecated_alias_is_not_reached() {
        let nix = ScriptedNix {
            calls: RefCell::new(Vec::new()),
            config_show_ok: true,
            show_config_ok: true,
            json: nix_config_json(),
        };

        let subs = substituters_with_runner("nix", &nix.runner()).expect("parse");
        assert_eq!(
            subs,
            vec![
                "https://cache.example.org".to_string(),
                "https://cache-2.example.org".to_string()
            ]
        );

        let calls = nix.calls.borrow();
        assert_eq!(
            calls.len(),
            1,
            "a Nix that understands `config show` must never be asked the deprecated \
             `show-config`: {:?}",
            calls
        );
        assert!(
            calls[0].contains(&"config".to_string()) && calls[0].contains(&"show".to_string()),
            "{:?}",
            calls[0]
        );
        assert!(!calls[0].contains(&"show-config".to_string()));
    }

    #[test]
    fn an_older_nix_falls_back_to_show_config() {
        let nix = ScriptedNix {
            calls: RefCell::new(Vec::new()),
            config_show_ok: false,
            show_config_ok: true,
            json: nix_config_json(),
        };

        let subs = substituters_with_runner("nix", &nix.runner()).expect("parse");
        assert_eq!(subs.len(), 2, "the fallback must return real substituters");

        let calls = nix.calls.borrow();
        assert_eq!(calls.len(), 2, "{:?}", calls);
        assert!(calls[0].contains(&"show".to_string()));
        assert!(
            calls[1].contains(&"show-config".to_string()),
            "the fallback must be the deprecated alias, tried second: {:?}",
            calls[1]
        );
    }

    #[test]
    fn units_the_signed_release_allows_are_not_held() {
        let json = r#"{
            "manifest": { "url": "https://x/m.json", "publicKey": "k" },
            "plane": { "name": "nixos", "backend": "nixos" },
            "holdOnStop": ["*.slice"],
            "holdUnits": ["k3s.service"],
            "activation": {
                "activate": "/bin/true",
                "currentPath": "/bin/true",
                "preflight": "/bin/sh -c 'echo would stop the following units: system.slice; echo would restart the following units: k3s.service'"
            }
        }"#;
        let cfg: ReceiverConfig = serde_json::from_str(json).expect("parse");
        let held = |allow: &[&str]| {
            let allow: Vec<String> = allow.iter().map(|a| a.to_string()).collect();
            held_by_preflight(&cfg, "/nix/store/x-system", &allow)
        };
        assert_eq!(
            held(&[]),
            Some(Outcome::Held {
                units: vec!["k3s.service".to_string(), "system.slice".to_string()],
                reason: HeldReason::RiskyUnits
            })
        );
        assert_eq!(
            held(&["system.slice"]),
            Some(Outcome::Held {
                units: vec!["k3s.service".to_string()],
                reason: HeldReason::RiskyUnits
            }),
            "only the allowed unit is released"
        );
        assert_eq!(
            held(&["system.slice", "k3s.*"]),
            None,
            "everything allowed: activation goes ahead"
        );
    }

    #[test]
    fn a_nix_that_understands_neither_spelling_is_an_error_not_an_empty_list() {
        // Silently returning zero substituters would make every narinfo fetch fail with "no
        // substituters configured", reported as a Delta failure that names the wrong cause.
        let nix = ScriptedNix {
            calls: RefCell::new(Vec::new()),
            config_show_ok: false,
            show_config_ok: false,
            json: String::new(),
        };
        let err = substituters_with_runner("nix", &nix.runner()).unwrap_err();
        assert!(err.contains("substituters"), "got: {}", err);
    }

    #[test]
    fn a_nix_that_cannot_be_spawned_at_all_is_reported_immediately() {
        let err = substituters_with_runner("nix", &|_bin, _args| {
            Err("No such file or directory".to_string())
        })
        .unwrap_err();
        assert_eq!(err, "No such file or directory");
    }

    #[test]
    fn the_nix_store_comes_from_the_same_bin_directory_as_the_configured_nix() {
        assert_eq!(
            nix_store_binary("/nix/store/aaaa-nix-2.34.8/bin/nix"),
            "/nix/store/aaaa-nix-2.34.8/bin/nix-store"
        );
        // A bare name stays a PATH lookup, exactly like the bare `nix` it came from.
        assert_eq!(nix_store_binary("nix"), "nix-store");
    }

    /// A throwaway `bin/` with a fake `nix-store` that records its arguments and exits as told.
    /// `@DIR@` in the script is replaced by that directory.
    fn fake_nix_bin(tag: &str, script: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("nixdeploy-realize-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create fake nix bin");
        let nix_store = dir.join("nix-store");
        fs::write(
            &nix_store,
            script.replace("@DIR@", &dir.display().to_string()),
        )
        .expect("write fake nix-store");
        fs::set_permissions(&nix_store, fs::Permissions::from_mode(0o755)).expect("chmod");
        (dir.join("nix"), dir)
    }

    /// Generated executables can race a concurrent fork into `ETXTBSY` (see the pipeline tests);
    /// retry only that one spawn error, never a real failure.
    fn realize_retrying_busy(nix: &Path, target: &str) -> Result<(), String> {
        let mut last = Ok(());
        for _ in 0..20 {
            last = realize_with_nix_store(&nix.display().to_string(), target);
            match &last {
                Err(e) if e.contains("Text file busy") => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                _ => break,
            }
        }
        last
    }

    #[test]
    fn realizing_runs_the_sibling_nix_store_with_builders_off_and_the_exact_target() {
        let target = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-home-manager-generation";
        let (nix, dir) = fake_nix_bin(
            "ok",
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > @DIR@/args\nexit 0\n",
        );
        let outcome = realize_retrying_busy(&nix, target);
        let args = fs::read_to_string(dir.join("args")).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(outcome, Ok(()), "a zero exit is a realized closure");
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "--option",
                "builders",
                "",
                "--option",
                "max-jobs",
                "0",
                "--realise",
                target
            ],
            "substitution only: no builders, an output path, never an expression"
        );
    }

    #[test]
    fn a_failed_realization_reports_the_tail_of_what_nix_said() {
        let target = "/nix/store/cccccccccccccccccccccccccccccccc-cbar-0.1.0";
        let (nix, dir) = fake_nix_bin(
            "fail",
            "#!/bin/sh\n\
             echo 'copying path from http://cache.example:30080/fleet...' >&2\n\
             echo 'error: unable to download: HTTP error 200 (curl error: Failure when receiving data from the peer)' >&2\n\
             exit 1\n",
        );
        let outcome = realize_retrying_busy(&nix, target);
        let _ = fs::remove_dir_all(&dir);
        let error = outcome.expect_err("a non-zero exit is a failed realization");
        assert!(error.contains(target), "names the target: {error}");
        assert!(
            error.contains("Failure when receiving data from the peer"),
            "carries nix's own stderr: {error}"
        );
    }

    #[test]
    fn a_missing_nix_store_is_a_failed_realization_not_a_silent_success() {
        let error = realize_with_nix_store(
            "/nonexistent-nixdeploy-test/bin/nix",
            "/nix/store/dddddddddddddddddddddddddddddddd-x",
        )
        .expect_err("a nix-store that cannot start cannot have realized anything");
        assert!(error.contains("nix-store"), "{error}");
    }

    #[test]
    fn substituters_are_read_from_the_value_field_not_the_setting() {
        assert_eq!(
            parse_substituters(&nix_config_json()).unwrap(),
            vec![
                "https://cache.example.org".to_string(),
                "https://cache-2.example.org".to_string()
            ]
        );
        assert!(parse_substituters(r#"{"cores":{"value":0}}"#).is_err());
        assert!(parse_substituters(r#"{"substituters":["a"]}"#).is_err());
        assert!(parse_substituters("not json").is_err());
    }
}
