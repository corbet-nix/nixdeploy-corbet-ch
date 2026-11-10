//! Activation reports: the one channel by which the release service learns what a host did
//! with a release.
//!
//! Before this module the answer was "it does not". A receiver's `Outcome` goes to stdout
//! and, as a fixed set of five unlabelled series, to the metrics sinks (`metrics.rs`). The
//! metrics carry no host name, no deployment-set ID and no target on purpose -- a label that
//! varies per run is a series that lives forever on a push gateway -- so they can say "some
//! machine converged" but never "host H is healthy on exactly this artifact". A staged
//! rollout (`rollout.rs`) needs the second sentence, and nothing else in the system could
//! say it.
//!
//! # The smallest channel that says it
//!
//! After every run the receiver `PUT`s one small JSON [`Report`] to
//! `<report.url>/<host>/<plane>.json`. The path is the identity: a second report for the same
//! host and plane replaces the first (a status, not a log), and the release service reads one
//! file per leaf from a reports directory. Nothing else is added to the architecture:
//!
//!   * the receiver still pulls everything it acts on from the signed channel; the report is
//!     an *output* only, and sending it can never change what the run decided, exactly like a
//!     metrics sink (`receive.rs` prints the failure and moves on);
//!   * the release service never contacts a host, and a host that cannot report merely stalls
//!     a rollout -- it still converges on whatever the signed channel says;
//!   * the transport is not nixdeploy's business. Anything that accepts an authenticated
//!     `PUT` and can hand the body to [`store`] (or `nixdeploy rollout ingest`) will do, so
//!     no network daemon is added to this crate.
//!
//! # What a report is worth
//!
//! A report is evidence for a safety gate, not authority. It is unsigned (receivers hold no
//! signing key), so the worst a forged one can do is let a later ring start early. It can never
//! make any machine run something the release key did not sign: every ring is still
//! promoted by the same signed, serialized transaction (`release.rs`). That asymmetry is why
//! an unauthenticated-by-signature channel is acceptable here and would not be for the
//! manifest.
//!
//! # The host's clock
//!
//! A report carries the host's own `reportedAt`, and [`store`] uses it to keep a delayed upload
//! from replacing a newer status. A host clock is not trustworthy, so the stamp is held to two
//! limits rather than believed: it may not be more than [`MAX_FUTURE_SKEW`] ahead of the
//! intake's clock (one stamp from the far future would otherwise make every later honest report
//! look older), and a rejection of the stored report's own artifact always replaces a status
//! that is not a rejection, whatever the stamps say (a clock that stepped backwards between a
//! "converged" and its rollback must not leave the "converged" as the gate's evidence).

use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::atomicfile::write_atomic;
use crate::manifest::{known_backends, looks_like_store_path};
use crate::outcome::{Outcome, Stage};

pub const REPORT_VERSION: u32 = 1;

/// A report is a few hundred bytes. The bound exists so that a misbehaving uploader (or a
/// stray file in the reports directory) cannot make the release service read gigabytes.
pub const MAX_REPORT_BYTES: usize = 64 * 1024;

/// How far ahead of the intake's clock a report's `reportedAt` may be. The stamp orders a
/// host's own reports, so one stamped far in the future would make every later, honest report
/// of that host look older and be refused. Anything beyond this allowance is refused instead;
/// the allowance only has to cover ordinary clock skew between a receiver and the intake.
pub const MAX_FUTURE_SKEW: u64 = 300;

/// The upload must not hold a run open; see `metrics::PUSH_TIMEOUT` for the same argument.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// Where reports go, if anywhere. Off unless configured: this repo ships mechanism, and
/// whether an estate stages its rollouts is policy it supplies.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportConfig {
    /// Base URL. The receiver `PUT`s `<url>/<host>/<plane>.json`.
    #[serde(default)]
    pub url: Option<String>,
    /// File holding a bearer token sent as `Authorization: Bearer <token>`. A path rather than
    /// a value because the rendered receiver config is world-readable on Nix hosts and a
    /// credential must not be.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
}

impl ReportConfig {
    pub fn is_enabled(&self) -> bool {
        self.url.is_some()
    }
}

/// One run's reportable facts, as the release service reads them back.
///
/// `target` and `closure_digest` are the exact signed artifact the run was working on, taken
/// from the verified manifest; they are `None` when the run ended before a manifest was
/// verified. They are what lets the gate separate "this host is healthy on the release being
/// rolled out" from "this host is healthy on whatever it ran before".
///
/// Unknown fields are tolerated on read: receivers are updated on their own schedule and a
/// newer receiver must not make the release service refuse its report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub version: u32,
    pub host: String,
    pub plane: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_set_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closure_digest: Option<String>,
    pub outcome: Outcome,
    /// UNIX seconds on the host's clock. Three uses, none of them trusted further than that:
    /// [`store`] refuses a stamp that is ahead of the intake's own clock by more than
    /// [`MAX_FUTURE_SKEW`], and refuses to replace a stored status by an older-stamped one
    /// (with one exception, see [`store`]); the gate discards reports older than the last
    /// `rollout resume`. Whether a report is about the release being rolled out is decided by
    /// the artifact it names, never by this stamp.
    pub reported_at: u64,
}

impl Report {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != REPORT_VERSION {
            return Err(format!(
                "report version {} is not {}",
                self.version, REPORT_VERSION
            ));
        }
        if !is_path_component(&self.host) {
            return Err(format!("report host {:?} is not a safe name", self.host));
        }
        if !known_backends().iter().any(|plane| plane == &self.plane) {
            return Err(format!(
                "report plane {:?} is not a known plane",
                self.plane
            ));
        }
        if let Some(target) = &self.target {
            if !looks_like_store_path(target) {
                return Err(format!("report target {:?} is not a store path", target));
            }
        }
        Ok(())
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("Report contains only serializable fields")
    }
}

/// A host or plane name that is safe to use as one path segment. Both come from the signed
/// deployment set on one side and from a receiver on the other, so neither is trusted to be
/// free of `/` or `..` until checked here.
pub fn is_path_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('.')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn report_path(dir: &Path, host: &str, plane: &str) -> Option<PathBuf> {
    (is_path_component(host) && is_path_component(plane))
        .then(|| dir.join(host).join(format!("{}.json", plane)))
}

/// Uploads `report`. Errors never contain the URL or the token: either may be a credential,
/// and this text ends up in a journal.
pub fn send(cfg: &ReportConfig, report: &Report) -> Result<(), String> {
    let Some(base) = cfg.url.as_deref() else {
        return Ok(());
    };
    report.validate()?;
    let url = format!(
        "{}/{}/{}.json",
        base.trim_end_matches('/'),
        report.host,
        report.plane
    );
    let mut request = ureq::put(&url)
        .timeout(SEND_TIMEOUT)
        .set("Content-Type", "application/json");
    if let Some(path) = &cfg.token_file {
        let token = fs::read_to_string(path)
            .map_err(|e| format!("reading report token file {}: {}", path.display(), e))?;
        let token = token.trim();
        if token.is_empty() {
            return Err(format!("report token file {} is empty", path.display()));
        }
        request = request.set("Authorization", &format!("Bearer {}", token));
    }
    match request.send_bytes(&report.to_bytes()) {
        Ok(response) if response.status() < 300 => Ok(()),
        Ok(response) => Err(format!("report upload answered {}", response.status())),
        Err(ureq::Error::Status(code, _)) => Err(format!("report upload answered {}", code)),
        Err(ureq::Error::Transport(transport)) => Err(format!(
            "report upload failed ({:?}): {}",
            transport.kind(),
            transport.message().unwrap_or("no detail")
        )),
    }
}

/// Whether a failed run proves that THIS target will not be accepted by THIS host. Written
/// without a wildcard arm so that adding a [`Stage`] forces a decision here: guessing wrong
/// in one direction halts a healthy rollout, in the other opens a ring on a sick one.
pub fn stage_rejects_target(stage: Stage) -> bool {
    match stage {
        // The receiver rolled the target back and pinned it, or will never be able to take it.
        Stage::Activate
        | Stage::HealthCheckFailed
        | Stage::Rollback
        | Stage::RejectedTarget
        | Stage::Compatibility
        | Stage::Reimage => true,
        // The run did not get far enough to say anything about the target, or its probe
        // never ran, or only boot durability is unreconciled: not (yet) healthy, but a later
        // tick can still turn it into a verdict either way.
        Stage::Config
        | Stage::Manifest
        | Stage::State
        | Stage::Delta
        // The closure could not be fetched (cache or network): nothing ran, nothing was
        // pinned, and the next tick tries again. It says nothing about the artifact, so it
        // must not halt a rollout the way a rolled-back activation does.
        | Stage::Realize
        | Stage::HealthCheckUnavailable
        | Stage::BootReconcile => false,
    }
}

/// Whether this outcome says the receiver has definitively not accepted the artifact the
/// report names (a rollback, a refusal, an incompatibility). The gate halts on it
/// (`rollout::verdict`), and [`store`] never lets an older-stamped status hide it.
pub fn rejects_target(outcome: &Outcome) -> bool {
    match outcome {
        Outcome::Refused { .. } => true,
        Outcome::Failed { stage, .. } => stage_rejects_target(*stage),
        // A hold says something about the MACHINE's current units, not about the artifact:
        // the next run asks again, and a hold is never pinned. Treating it as a rejection
        // would halt a rollout over a condition that may clear itself.
        Outcome::Held { .. } => false,
        Outcome::Converged { .. } | Outcome::AlreadyCurrent { .. } | Outcome::Reimaged { .. } => {
            false
        }
    }
}

/// Whether `incoming` is a rejection of the exact artifact `stored` is about, while `stored` is
/// not itself a rejection. That is the one case in which the host's clock cannot be trusted to
/// say which of the two is newer, and in which guessing wrong is not symmetric: keeping the
/// rejection can at worst stop a rollout that an operator resumes, keeping the other status
/// can open a ring on top of a rollback.
fn rejection_outranks(stored: &Report, incoming: &Report) -> bool {
    incoming.target.is_some()
        && incoming.target == stored.target
        && incoming.closure_digest == stored.closure_digest
        && rejects_target(&incoming.outcome)
        && !rejects_target(&stored.outcome)
}

/// Validates `report` and atomically installs it as the current status of its host and plane.
/// `now` is the intake's own clock (UNIX seconds).
///
/// The host's `reportedAt` is a claim, not a fact, and it orders reports of one host only:
///
///   * A stamp more than [`MAX_FUTURE_SKEW`] ahead of `now` is refused. Stored, it would make
///     every later report of that host and plane look older, and they would all be refused.
///   * A report older than the stored one is refused. Uploads can be delayed, retried or
///     replayed, so arrival order is not the order the host said things in: without this a
///     late "converged" from before a rollback would replace the rollback and let a ring open
///     on stale evidence. Equal stamps replace, so re-sending a report is harmless.
///   * ... except that a rejection of the stored report's own artifact (a rollback, a refusal)
///     is never refused for being older than a status that is not a rejection. A host whose
///     clock stepped backwards between its "converged" and its rollback would otherwise leave
///     the "converged" standing as the gate's evidence. Delay can only make this keep a
///     failure, which halts a rollout until an operator resumes it; it can never hide one.
///
/// A stored file that cannot be read back is no evidence and is replaced.
pub fn store(dir: &Path, report: &Report, now: u64) -> Result<PathBuf, String> {
    report.validate()?;
    if report.reported_at > now.saturating_add(MAX_FUTURE_SKEW) {
        return Err(format!(
            "report for {}/{} is dated {}, more than {}s ahead of the intake clock ({}); a \
             stamp from the future would make every later report of this host look older",
            report.host, report.plane, report.reported_at, MAX_FUTURE_SKEW, now
        ));
    }
    let path = report_path(dir, &report.host, &report.plane)
        .ok_or_else(|| "report host or plane is not a safe name".to_string())?;
    let parent = path.parent().expect("report path has a parent");
    fs::create_dir_all(parent).map_err(|e| format!("creating {}: {}", parent.display(), e))?;
    // Two intakes racing on the same slot must not both pass the check and then write in the
    // wrong order, so the compare-and-replace holds a per-host lock.
    let _slot = SlotLock::acquire(&parent.join(".ingest.lock"))?;
    if let Ok(Some(stored)) = load(dir, &report.host, &report.plane) {
        if stored.reported_at > report.reported_at && !rejection_outranks(&stored, report) {
            return Err(format!(
                "report for {}/{} is older (reportedAt {}) than the stored one ({}); \
                 a newer status is never replaced by an older one",
                report.host, report.plane, report.reported_at, stored.reported_at
            ));
        }
    }
    write_atomic(&path, &report.to_bytes(), 0o644)?;
    Ok(path)
}

/// Exclusive lock on one host's report directory while a report is compared and replaced.
struct SlotLock {
    file: fs::File,
}

impl SlotLock {
    /// The reports directory is written by an intake the release service does not control, so
    /// the lock file is treated like any other entry in it: opened read-only (`flock` needs no
    /// write access), without following a symbolic link and without blocking on a FIFO, and
    /// required to be a regular file. When it is absent it is created exclusively (`O_EXCL`
    /// never follows a link either) and reopened the same way.
    fn acquire(path: &Path) -> Result<Self, String> {
        let open = || {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(path)
        };
        let describe = |e: std::io::Error| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                format!("{} is a symbolic link", path.display())
            } else {
                format!("opening {}: {}", path.display(), e)
            }
        };
        let file = match open() {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o644)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(path)
                {
                    // Another intake may have created it first, and a symbolic link in the
                    // way also reports "exists": the reopen below decides which it was.
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(describe(e)),
                }
                open().map_err(describe)?
            }
            Err(e) => return Err(describe(e)),
        };
        let metadata = file
            .metadata()
            .map_err(|e| format!("reading {}: {}", path.display(), e))?;
        if !metadata.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "locking {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { file })
    }
}

impl Drop for SlotLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Parses an uploaded body. Bounded, so the intake can be pointed at an untrusted stream.
pub fn parse(bytes: &[u8]) -> Result<Report, String> {
    if bytes.len() > MAX_REPORT_BYTES {
        return Err(format!("report exceeds {} bytes", MAX_REPORT_BYTES));
    }
    let report: Report =
        serde_json::from_slice(bytes).map_err(|e| format!("parsing report: {}", e))?;
    report.validate()?;
    Ok(report)
}

pub fn read_bounded(reader: &mut dyn std::io::Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_REPORT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("reading report: {}", e))?;
    Ok(bytes)
}

/// The current report of one host plane. `Ok(None)` is "never reported"; `Err` is a file that
/// exists but cannot be trusted as a report (too large, unparsable, or naming a different
/// host or plane than its path), which the gate treats as no evidence rather than as a
/// failure of the release.
///
/// The reports directory is written by an intake the release service does not control, and it
/// is read while a promotion lock may be held, so a hostile entry must not be able to stall
/// the reader. The file is opened without following a symbolic link and without blocking (a
/// FIFO or device would otherwise block `open` or `read` indefinitely), must be a regular
/// file, and is read through a hard size cap whatever its length claims to be.
pub fn load(dir: &Path, host: &str, plane: &str) -> Result<Option<Report>, String> {
    let Some(path) = report_path(dir, host, plane) else {
        return Err(format!("{:?}/{:?} is not a safe report path", host, plane));
    };
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!("{} is a symbolic link", path.display()))
        }
        Err(e) => return Err(format!("reading {}: {}", path.display(), e)),
    };
    let metadata = file
        .metadata()
        .map_err(|e| format!("reading {}: {}", path.display(), e))?;
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > MAX_REPORT_BYTES as u64 {
        return Err(format!(
            "{} exceeds {} bytes",
            path.display(),
            MAX_REPORT_BYTES
        ));
    }
    // The length above can be stale by the time of the read (the file may be appended to), so
    // the read is capped on its own and one byte over the limit is an error.
    let mut bytes = Vec::new();
    file.take(MAX_REPORT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("reading {}: {}", path.display(), e))?;
    if bytes.len() > MAX_REPORT_BYTES {
        return Err(format!(
            "{} exceeds {} bytes",
            path.display(),
            MAX_REPORT_BYTES
        ));
    }
    let report = parse(&bytes).map_err(|e| format!("{}: {}", path.display(), e))?;
    if report.host != host || report.plane != plane {
        return Err(format!(
            "{} names host {:?} plane {:?}, not the host and plane its path claims",
            path.display(),
            report.host,
            report.plane
        ));
    }
    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nixdeploy-report-{}-{}-{}",
            tag,
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create tmpdir");
        dir
    }

    /// The intake's clock in these tests: after every stamp they use.
    const NOW: u64 = 1_800_000_000;

    const TARGET: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-system";

    fn report() -> Report {
        Report {
            version: REPORT_VERSION,
            host: "host-a".to_string(),
            plane: "nixos".to_string(),
            deployment_set_id: Some(format!("sha256:{}", "1".repeat(64))),
            target: Some(TARGET.to_string()),
            closure_digest: Some(format!("sha256:{}", "2".repeat(64))),
            outcome: Outcome::Converged {
                from: "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-old".to_string(),
                to: TARGET.to_string(),
            },
            reported_at: 1_700_000_000,
        }
    }

    #[test]
    fn a_report_round_trips_and_carries_the_typed_outcome_unchanged() {
        let original = report();
        let parsed = parse(&original.to_bytes()).expect("parse");
        assert_eq!(parsed, original);
        let text = String::from_utf8(original.to_bytes()).unwrap();
        assert!(text.contains("\"outcome\":\"converged\""), "{}", text);

        let failed = Report {
            outcome: Outcome::Failed {
                stage: Stage::HealthCheckFailed,
                detail: "exited 1".to_string(),
            },
            ..report()
        };
        assert_eq!(parse(&failed.to_bytes()).unwrap(), failed);
    }

    #[test]
    fn unknown_fields_from_a_newer_receiver_are_tolerated() {
        let mut value: serde_json::Value = serde_json::from_slice(&report().to_bytes()).unwrap();
        value["somethingNew"] = serde_json::json!(7);
        parse(&serde_json::to_vec(&value).unwrap()).expect("newer receiver's report still parses");
    }

    #[test]
    fn path_traversal_and_unknown_planes_are_refused_before_any_file_is_touched() {
        for host in ["", ".", "..", "../etc", "a/b", ".hidden", "a b"] {
            let bad = Report {
                host: host.to_string(),
                ..report()
            };
            assert!(bad.validate().is_err(), "host {:?} must be refused", host);
        }
        let bad_plane = Report {
            plane: "../nixos".to_string(),
            ..report()
        };
        assert!(bad_plane.validate().is_err());
        let bad_target = Report {
            target: Some("/etc/passwd".to_string()),
            ..report()
        };
        assert!(bad_target.validate().is_err());
        let wrong_version = Report {
            version: 2,
            ..report()
        };
        assert!(wrong_version.validate().is_err());
        assert_eq!(report_path(Path::new("/r"), "../x", "nixos"), None);
    }

    #[test]
    fn store_replaces_the_previous_status_and_load_reads_it_back() {
        let dir = tmpdir("store");
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), None);

        let first = report();
        store(&dir, &first, NOW).expect("store first");
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), Some(first));

        let second = Report {
            reported_at: 1_700_000_300,
            outcome: Outcome::AlreadyCurrent {
                rev: TARGET.to_string(),
            },
            ..report()
        };
        store(&dir, &second, NOW).expect("store second");
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), Some(second));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_file_whose_content_disagrees_with_its_path_is_no_evidence() {
        let dir = tmpdir("mismatch");
        store(&dir, &report(), NOW).expect("store");
        // Another host's report copied into host-b's slot must not count for host-b.
        let stolen = dir.join("host-a/nixos.json");
        fs::create_dir_all(dir.join("host-b")).unwrap();
        fs::copy(&stolen, dir.join("host-b/nixos.json")).unwrap();
        assert!(load(&dir, "host-b", "nixos").is_err());

        fs::write(dir.join("host-a/nixos.json"), b"{not json").unwrap();
        assert!(load(&dir, "host-a", "nixos").is_err());

        fs::write(
            dir.join("host-a/nixos.json"),
            vec![b' '; MAX_REPORT_BYTES + 1],
        )
        .unwrap();
        assert!(load(&dir, "host-a", "nixos").is_err());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_older_report_never_replaces_a_newer_one() {
        let dir = tmpdir("order");
        let rollback = Report {
            reported_at: 1_600,
            outcome: Outcome::Failed {
                stage: Stage::Rollback,
                detail: "rolled back".to_string(),
            },
            ..report()
        };
        let late_converged = Report {
            reported_at: 1_500,
            ..report()
        };
        store(&dir, &rollback, NOW).expect("store the newer status");
        let error = store(&dir, &late_converged, NOW).expect_err("a replayed older upload");
        assert!(error.contains("older"), "{}", error);
        assert_eq!(
            load(&dir, "host-a", "nixos").unwrap(),
            Some(rollback.clone())
        );

        // The same timestamp replaces (re-sending is harmless), a newer one replaces, and
        // another plane or host has its own slot with its own clock.
        store(&dir, &rollback, NOW).expect("same report again");
        let newer = Report {
            reported_at: 1_700,
            ..late_converged.clone()
        };
        store(&dir, &newer, NOW).expect("newer replaces");
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), Some(newer));
        let other_host = Report {
            host: "host-b".to_string(),
            reported_at: 1,
            ..report()
        };
        store(&dir, &other_host, NOW).expect("independent slot");

        // A stored file that cannot be read back is no evidence and does not block a report.
        fs::write(dir.join("host-a/nixos.json"), b"{broken").unwrap();
        store(&dir, &late_converged, NOW).expect("an unreadable file is replaced");
        fs::remove_dir_all(dir).ok();
    }

    fn failed(stage: Stage) -> Outcome {
        Outcome::Failed {
            stage,
            detail: "x".to_string(),
        }
    }

    #[test]
    fn a_stamp_from_the_future_is_refused_and_cannot_poison_the_slot() {
        let dir = tmpdir("future");
        let now = 1_000;
        let wild = Report {
            reported_at: 4_000_000_000,
            ..report()
        };
        let error = store(&dir, &wild, now).expect_err("far ahead of the intake clock");
        assert!(error.contains("ahead"), "{}", error);
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), None);

        // The refusal left nothing behind, so the host's honest reports go through.
        let honest = Report {
            reported_at: 990,
            ..report()
        };
        store(&dir, &honest, now).expect("honest report");
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), Some(honest));

        // The allowance is exactly MAX_FUTURE_SKEW: ordinary skew is fine, one more is not.
        let edge = Report {
            reported_at: now + MAX_FUTURE_SKEW,
            ..report()
        };
        store(&dir, &edge, now).expect("within the allowance");
        let over = Report {
            reported_at: now + MAX_FUTURE_SKEW + 1,
            ..report()
        };
        assert!(store(&dir, &over, now).is_err());
        // An intake clock at the end of time cannot overflow the comparison.
        store(&dir, &wild, u64::MAX).expect("nothing is ahead of the end of time");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_rejection_of_the_stored_artifact_is_never_hidden_by_an_older_stamp() {
        let dir = tmpdir("stepped-back");
        let now = 1_500;
        let other_target = "/nix/store/cccccccccccccccccccccccccccccccc-other";
        let converged = Report {
            reported_at: 1_400,
            ..report()
        };
        let rollback = |stage: Stage, at: u64| Report {
            reported_at: at,
            outcome: failed(stage),
            ..report()
        };

        // Not a rejection of THIS artifact, or not a rejection at all: still refused as older.
        store(&dir, &converged, now).expect("converged at 1400");
        let elsewhere = Report {
            target: Some(other_target.to_string()),
            ..rollback(Stage::Rollback, 1_200)
        };
        assert!(store(&dir, &elsewhere, now).is_err(), "another artifact");
        let unverified = Report {
            target: None,
            closure_digest: None,
            ..rollback(Stage::Rollback, 1_200)
        };
        assert!(store(&dir, &unverified, now).is_err(), "no verified target");
        assert!(
            store(&dir, &rollback(Stage::HealthCheckUnavailable, 1_200), now).is_err(),
            "an inconclusive run does not reject the target"
        );
        assert_eq!(
            load(&dir, "host-a", "nixos").unwrap(),
            Some(converged.clone())
        );

        // The host's clock stepped back: its rollback is stamped BEFORE its earlier "converged".
        // The converged status must not stand as the gate's evidence.
        let stepped_back = rollback(Stage::Rollback, 1_200);
        store(&dir, &stepped_back, now).expect("a rejection replaces an older-stamped status");
        assert_eq!(
            load(&dir, "host-a", "nixos").unwrap(),
            Some(stepped_back.clone())
        );

        // From then on the ordinary rule applies: an older healthy report cannot undo it ...
        let replay = Report {
            reported_at: 1_100,
            ..report()
        };
        assert!(store(&dir, &replay, now).is_err());
        // ... nor can an older rejection replace a newer one.
        assert!(store(&dir, &rollback(Stage::Activate, 1_000), now).is_err());
        assert_eq!(
            load(&dir, "host-a", "nixos").unwrap(),
            Some(stepped_back.clone())
        );

        // A refusal counts as a rejection too.
        let current = Report {
            reported_at: 1_450,
            outcome: Outcome::AlreadyCurrent {
                rev: TARGET.to_string(),
            },
            ..report()
        };
        store(&dir, &current, now).expect("newer healthy status");
        let refused = Report {
            reported_at: 1_300,
            outcome: Outcome::Refused {
                reason: crate::outcome::RefusedReason::DeltaExceedsCeiling,
                bytes: 10,
                ceiling: 5,
            },
            ..report()
        };
        store(&dir, &refused, now).expect("a refusal outranks an older-stamped healthy status");
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), Some(refused));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_ingest_lock_is_opened_read_only_without_following_links_or_blocking() {
        let dir = tmpdir("lock");
        let lock = dir.join("host-a/.ingest.lock");
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let store_in_time = |dir: PathBuf, report: Report| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(store(&dir, &report, NOW));
            });
            rx.recv_timeout(Duration::from_secs(10))
                .expect("store must never block on the lock file")
        };

        // A symbolic link is not followed, whatever it points at, and the target is not touched.
        let victim = dir.join("victim");
        fs::write(&victim, b"precious").unwrap();
        std::os::unix::fs::symlink(&victim, &lock).unwrap();
        let error = store_in_time(dir.clone(), report()).expect_err("a link is no lock");
        assert!(error.contains("symbolic link"), "{}", error);
        assert_eq!(fs::read(&victim).unwrap(), b"precious");
        assert_eq!(load(&dir, "host-a", "nixos").unwrap(), None);
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(dir.join("missing"), &lock).unwrap();
        let error = store_in_time(dir.clone(), report()).expect_err("not even a dangling one");
        assert!(error.contains("symbolic link"), "{}", error);
        assert!(
            !dir.join("missing").exists(),
            "a dangling link is not created through"
        );
        fs::remove_file(&lock).unwrap();

        // A FIFO nobody writes to would block an ordinary open.
        let c_path = std::ffi::CString::new(lock.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let error = store_in_time(dir.clone(), report()).expect_err("a FIFO is no lock");
        assert!(error.contains("not a regular file"), "{}", error);
        fs::remove_file(&lock).unwrap();

        // Absent, it is created as a plain file and reused afterwards.
        store_in_time(dir.clone(), report()).expect("creates the lock file");
        assert!(fs::symlink_metadata(&lock).unwrap().is_file());
        store_in_time(dir.clone(), report()).expect("reuses it");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn load_refuses_symlinks_fifos_and_oversized_files_without_blocking() {
        use std::time::Duration;

        let dir = tmpdir("hostile");
        let slot = dir.join("host-a/nixos.json");
        fs::create_dir_all(slot.parent().unwrap()).unwrap();
        let load_in_time = |dir: PathBuf| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(load(&dir, "host-a", "nixos"));
            });
            rx.recv_timeout(Duration::from_secs(10))
                .expect("load must never block on what it finds")
        };

        // A FIFO nobody writes to would block `open` or `read` forever.
        let c_path = std::ffi::CString::new(slot.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let error = load_in_time(dir.clone()).expect_err("a FIFO is no report");
        assert!(error.contains("not a regular file"), "{}", error);
        fs::remove_file(&slot).unwrap();

        // A symlink is not followed, whatever it points at (here: a stream that never ends).
        std::os::unix::fs::symlink("/dev/zero", &slot).unwrap();
        let error = load_in_time(dir.clone()).expect_err("a symlink is no report");
        assert!(error.contains("symbolic link"), "{}", error);
        fs::remove_file(&slot).unwrap();
        std::os::unix::fs::symlink(dir.join("missing"), &slot).unwrap();
        assert!(load_in_time(dir.clone()).is_err(), "even a dangling one");
        fs::remove_file(&slot).unwrap();

        // Over the cap is refused; exactly at the cap is read (and then fails to parse).
        fs::write(&slot, vec![b' '; MAX_REPORT_BYTES + 1]).unwrap();
        let error = load_in_time(dir.clone()).expect_err("too large");
        assert!(error.contains("exceeds"), "{}", error);
        fs::write(&slot, vec![b' '; MAX_REPORT_BYTES]).unwrap();
        let error = load_in_time(dir.clone()).expect_err("blank");
        assert!(error.contains("parsing report"), "{}", error);
        fs::remove_file(&slot).unwrap();
        assert_eq!(load_in_time(dir.clone()), Ok(None));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn config_is_off_unless_a_url_is_given() {
        let empty: ReportConfig = serde_json::from_str("{}").unwrap();
        assert!(!empty.is_enabled());
        let full: ReportConfig = serde_json::from_str(
            r#"{"url":"https://reports.example/nixdeploy","tokenFile":"/run/secrets/report"}"#,
        )
        .unwrap();
        assert!(full.is_enabled());
        assert_eq!(full.token_file, Some(PathBuf::from("/run/secrets/report")));
        assert_eq!(
            send(&empty, &report()),
            Ok(()),
            "unconfigured sink does nothing"
        );
    }

    /// One-shot HTTP server: answers the first request with `status` and hands the request
    /// line, headers and body to the test.
    type Captured = (String, Vec<String>, Vec<u8>);

    fn one_shot_server(status: u16) -> (String, mpsc::Receiver<Captured>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut headers = Vec::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end().to_string();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push(line);
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            write!(
                stream,
                "HTTP/1.1 {} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                status
            )
            .unwrap();
            tx.send((request_line.trim_end().to_string(), headers, body))
                .unwrap();
        });
        (format!("http://{}/nixdeploy", address), rx)
    }

    #[test]
    fn send_puts_the_report_at_its_identity_path_with_the_bearer_token() {
        let dir = tmpdir("send");
        let token = dir.join("token");
        fs::write(&token, "s3cret-token\n").unwrap();
        let (url, rx) = one_shot_server(201);
        let cfg = ReportConfig {
            url: Some(url),
            token_file: Some(token),
        };

        send(&cfg, &report()).expect("upload");

        let (request_line, headers, body) = rx.recv().unwrap();
        assert_eq!(request_line, "PUT /nixdeploy/host-a/nixos.json HTTP/1.1");
        assert!(
            headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case("authorization: Bearer s3cret-token")),
            "{:?}",
            headers
        );
        assert_eq!(parse(&body).unwrap(), report());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_rejected_upload_is_an_error_that_leaks_neither_url_nor_token() {
        let dir = tmpdir("reject");
        let token = dir.join("token");
        fs::write(&token, "s3cret-token").unwrap();
        let (url, _rx) = one_shot_server(403);
        let cfg = ReportConfig {
            url: Some(url.clone()),
            token_file: Some(token),
        };

        let error = send(&cfg, &report()).expect_err("403 is a failed upload");
        assert!(error.contains("403"), "{}", error);
        assert!(!error.contains("s3cret-token"), "{}", error);
        assert!(!error.contains(&url), "{}", error);

        // Nothing listens on port 1: a transport failure, also without the URL.
        let unreachable = ReportConfig {
            url: Some("http://127.0.0.1:1/secret-path".to_string()),
            token_file: None,
        };
        let error = send(&unreachable, &report()).expect_err("connection refused");
        assert!(!error.contains("secret-path"), "{}", error);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_unreadable_or_empty_token_file_stops_the_upload_instead_of_sending_it_bare() {
        let dir = tmpdir("token");
        let empty = dir.join("empty");
        fs::write(&empty, "\n").unwrap();
        for token_file in [empty, dir.join("missing")] {
            let cfg = ReportConfig {
                url: Some("http://127.0.0.1:1/x".to_string()),
                token_file: Some(token_file),
            };
            let error = send(&cfg, &report()).expect_err("must not fall back to anonymous");
            assert!(error.contains("token file"), "{}", error);
        }
        fs::remove_dir_all(dir).ok();
    }
}
