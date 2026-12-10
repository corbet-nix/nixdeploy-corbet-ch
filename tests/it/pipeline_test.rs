//! The assembly, not the parts: publish a real signed manifest, then run a real receiver
//! against those exact bytes, all the way through delta sizing to an activation that actually
//! changes something observable.
//!
//! Every stage of this pipeline already had unit tests against its own fakes, and the wiring
//! between them had none -- which is the shape of bug a green suite survives, because each
//! part works and the assembly is what is wrong. These tests exist to make the seams fail:
//! a signature that covers different bytes than the verifier checks, a delta computed against
//! the wrong path, an activation that runs when the receiver should have refused, a refusal
//! that is never routed anywhere, a metrics write that happens too late to survive the call
//! that kills the process.
//!
//! Nothing here mocks the receiver's own logic. The `Env` implementation below supplies only
//! what is genuinely outside this process -- a hostname, manifest bytes, a store's contents,
//! a substituter's narinfo answers and a clock. Signature verification, closure walking,
//! ceiling arithmetic, command execution and outcome construction are all the real code.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_dalek::SigningKey;

use nixdeploy::delta::{Delta, DeltaError, LocalStore, Narinfo, NarinfoSource};
use nixdeploy::manifest::{BootRole, Fetcher};
use nixdeploy::publish::{publish, PublishArgs};
use nixdeploy::receive::{CompatibilityFacts, DeltaSources, Env, ReceiverConfig};
use nixdeploy::{HeldReason, Outcome, RefusedReason, Stage};

const OLD_PATH: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-system-old";
const NEW_PATH: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-system-new";
const DEP_PATH: &str = "/nix/store/cccccccccccccccccccccccccccccccc-dependency";
const BOOT_ARTIFACT: &str = "/nix/store/dddddddddddddddddddddddddddddddd-primary-boot";
const RESCUE_ARTIFACT: &str = "/nix/store/ffffffffffffffffffffffffffffffff-nixrescue-boot";
const RESCUE_IMAGE: &str = "image-host-a-nixrescue-2026-08";
const MANIFEST_URL: &str = "https://example.org/nixdeploy/manifest.json";
const IMAGE: &str = "image-host-a-2026-08";
/// A second target used only by tests that move the published pointer.
const OTHER_PATH: &str = "/nix/store/11111111111111111111111111111111-system-other";

// ---------------------------------------------------------------------------------------
// The world outside the process
// ---------------------------------------------------------------------------------------

/// Serves the bytes `publish` actually wrote, from disk, the way an HTTP origin would.
struct FileFetcher {
    manifest: PathBuf,
    /// Applied to the manifest body after reading it -- how a tampering test puts different
    /// bytes in front of the receiver than the ones the publisher signed.
    tamper: Option<fn(String) -> String>,
}

impl Fetcher for FileFetcher {
    fn get(&self, url: &str) -> Result<String, String> {
        let path = if let Some(base) = url.strip_suffix(".sig") {
            assert_eq!(base, MANIFEST_URL, "unexpected signature URL {}", url);
            let mut p = self.manifest.clone().into_os_string();
            p.push(".sig");
            PathBuf::from(p)
        } else {
            assert_eq!(url, MANIFEST_URL, "unexpected manifest URL {}", url);
            self.manifest.clone()
        };

        let body = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        if url.ends_with(".sig") {
            return Ok(body);
        }
        Ok(match self.tamper {
            Some(f) => f(body),
            None => body,
        })
    }
}

struct FakeStore {
    present: HashSet<String>,
    unanswerable: Option<String>,
}

impl LocalStore for FakeStore {
    fn is_present(&self, store_path: &str) -> Result<bool, DeltaError> {
        match &self.unanswerable {
            Some(detail) => Err(DeltaError::LocalStoreQuery(
                store_path.to_string(),
                detail.clone(),
            )),
            None => Ok(self.present.contains(store_path)),
        }
    }
}

struct FakeNarinfo {
    info: HashMap<String, Narinfo>,
}

impl NarinfoSource for FakeNarinfo {
    fn fetch(&self, store_path: &str) -> Result<Narinfo, DeltaError> {
        self.info.get(store_path).cloned().ok_or_else(|| {
            DeltaError::NarinfoFetch(store_path.to_string(), "no such path in fake cache".into())
        })
    }
}

struct TestEnv {
    hostname: String,
    fetcher: FileFetcher,
    /// Paths this machine's store already holds.
    present: HashSet<String>,
    /// What the substituter says everything else costs.
    sizes: HashMap<String, Narinfo>,
    /// Every path `delta_sources` was asked to build sources for, so a test can prove the
    /// delta stage was reached (or was not).
    delta_calls: RefCell<usize>,
    store_error: Option<String>,
    /// Every pause the receiver asked for (the retry of a failed activation), recorded instead
    /// of slept through.
    pauses: RefCell<Vec<Duration>>,
    /// Run at each pause: how a test changes the world while the receiver waits to retry.
    on_pause: RefCell<Option<Box<dyn Fn()>>>,
    boot_id: String,
    /// Every target the receiver asked to realize (substitute) before it activated anything.
    realize_calls: RefCell<Vec<String>>,
    /// When set, `realize` fails with this detail: a truncated NAR or an unreachable cache.
    realize_error: RefCell<Option<String>>,
    /// The receiver config each fake closure carries for itself (`Some(text)`, or `None`: the
    /// closure carries none). A closure not listed ships the receiving config's own plane and
    /// health gate -- the ordinary publication, which does not change the gate.
    shipped: RefCell<HashMap<String, Option<String>>>,
    /// Every closure whose shipped config the receiver asked for.
    shipped_reads: RefCell<Vec<String>>,
}

/// The receiver config a closure ships, reduced to what judging reads, in the module's shape.
fn shipped_config(plane: &str, identity: Option<&str>, gate: &[String]) -> String {
    let mut plane_json = serde_json::json!({ "name": plane, "backend": plane });
    if let Some(identity) = identity {
        plane_json["identity"] = identity.into();
    }
    serde_json::json!({ "plane": plane_json, "healthGate": gate }).to_string()
}

impl Env for TestEnv {
    fn hostname(&self) -> Result<String, String> {
        Ok(self.hostname.clone())
    }

    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetcher
    }

    fn delta_sources(&self, _cfg: &ReceiverConfig) -> Result<DeltaSources, String> {
        *self.delta_calls.borrow_mut() += 1;
        Ok(DeltaSources {
            store: Box::new(FakeStore {
                present: self.present.clone(),
                unanswerable: self.store_error.clone(),
            }),
            narinfo: Box::new(FakeNarinfo {
                info: self.sizes.clone(),
            }),
        })
    }

    fn compatibility_facts(&self, _cfg: &ReceiverConfig) -> Result<CompatibilityFacts, String> {
        Ok(CompatibilityFacts {
            system: "x86_64-linux".to_string(),
            store_version: "2.35.1".to_string(),
        })
    }

    fn realize(&self, _cfg: &ReceiverConfig, target: &str) -> Result<(), String> {
        self.realize_calls.borrow_mut().push(target.to_string());
        match self.realize_error.borrow().as_ref() {
            Some(detail) => Err(detail.clone()),
            None => Ok(()),
        }
    }

    fn shipped_config(&self, cfg: &ReceiverConfig, target: &str) -> Result<Option<String>, String> {
        self.shipped_reads.borrow_mut().push(target.to_string());
        Ok(match self.shipped.borrow().get(target) {
            Some(shipped) => shipped.clone(),
            None => {
                let mut plane = serde_json::json!({
                    "name": cfg.plane.name,
                    "backend": cfg.plane.backend.as_str(),
                });
                if let Some(identity) = &cfg.plane.identity {
                    plane["identity"] = identity.as_str().into();
                }
                Some(
                    serde_json::json!({ "plane": plane, "healthGate": cfg.health_gate })
                        .to_string(),
                )
            }
        })
    }

    fn now_unix(&self) -> u64 {
        1_785_758_400
    }

    fn pause(&self, duration: Duration) {
        self.pauses.borrow_mut().push(duration);
        if let Some(hook) = self.on_pause.borrow().as_ref() {
            hook();
        }
    }

    fn boot_id(&self) -> Result<String, String> {
        Ok(self.boot_id.clone())
    }
}

// ---------------------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------------------

struct Fixture {
    dir: PathBuf,
    public_key: String,
    /// The file the fake activation adapter reads and writes. Holding the "currently running"
    /// store path in a file is what makes activation OBSERVABLE: a receiver that refuses must
    /// leave it untouched, and one that converges must have changed it.
    state: PathBuf,
    manifest: PathBuf,
}

impl Fixture {
    /// Publishes a real manifest for `host-a` and returns everything a receiver needs to be
    /// pointed at it.
    fn new(tag: &str, image: Option<&str>) -> Fixture {
        Self::new_for_plane(tag, "nixos", None, image)
    }

    fn new_home_manager(tag: &str, identity: &str) -> Fixture {
        Self::new_for_plane(tag, "home-manager", Some(identity), None)
    }

    fn new_for_plane(
        tag: &str,
        plane: &str,
        identity: Option<&str>,
        image: Option<&str>,
    ) -> Fixture {
        let dir =
            std::env::temp_dir().join(format!("nixdeploy-pipeline-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create tmpdir");

        let seed = [23u8; 32];
        let signing = SigningKey::from_bytes(&seed);
        let mut secret = Vec::with_capacity(64);
        secret.extend_from_slice(&seed);
        secret.extend_from_slice(&signing.verifying_key().to_bytes());
        let key_file = dir.join("signing.key");
        fs::write(&key_file, format!("cache-1:{}", BASE64.encode(secret))).expect("write key");
        fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).expect("chmod key");

        let targets_file = dir.join("targets.json");
        let boot_json = if plane == "nixos" {
            let mut primary = serde_json::json!({ "artifact": BOOT_ARTIFACT });
            if let Some(image) = image {
                primary
                    .as_object_mut()
                    .unwrap()
                    .insert("image".to_string(), image.into());
            }
            format!(
                ",\"boot\":{}",
                serde_json::json!({
                    "mode": "managed",
                    "roles": {
                        "primary": primary,
                        "nixrescue": {
                            "artifact": RESCUE_ARTIFACT,
                            "image": RESCUE_IMAGE
                        }
                    }
                })
            )
        } else {
            String::new()
        };
        let identity_json = match identity {
            Some(i) => format!(",\"identity\":\"{}\"", i),
            None => String::new(),
        };
        fs::write(
            &targets_file,
            format!(
                r#"{{"host-a":{{"planes":{{"{plane}":{{"backend":"{plane}","target":"{target}"{identity}{boot}}}}}}}}}"#,
                plane = plane,
                target = NEW_PATH,
                identity = identity_json,
                boot = boot_json,
            ),
        )
        .expect("write targets");

        let manifest = dir.join("manifest.json");
        publish(
            &PublishArgs {
                targets_file,
                base_manifest: None,
                hosts: Default::default(),
                planes: Default::default(),
                revision: "rev-1".to_string(),
                built_at: Some("2026-08-03T12:00:00Z".to_string()),
                signing_key_file: key_file,
                out: manifest.clone(),
            },
            0,
        )
        .expect("publish");

        let state = dir.join("current-path");
        fs::write(&state, OLD_PATH).expect("seed state");

        Fixture {
            dir,
            public_key: format!(
                "cache-1:{}",
                BASE64.encode(signing.verifying_key().to_bytes())
            ),
            state,
            manifest,
        }
    }

    fn textfile(&self) -> PathBuf {
        self.dir.join("nixdeploy.prom")
    }

    /// A receiver config in exactly the JSON shape a Nix module renders. Written to disk and
    /// loaded back through the real `load_config`, so a field this crate cannot actually
    /// parse fails here rather than in production.
    fn config(&self, ceiling: Option<u64>, reimage: Option<&str>, metrics: bool) -> PathBuf {
        self.config_for_plane("nixos", None, ceiling, reimage, metrics)
    }

    fn boot_reconcile_config(&self, command: &str) -> PathBuf {
        let path = self.config(Some(10_000), None, true);
        let mut document: serde_json::Value = serde_json::from_slice(
            &fs::read(&path).expect("read receiver config for boot reconciler"),
        )
        .expect("parse receiver config for boot reconciler");
        document.as_object_mut().expect("config object").insert(
            "bootRoleReconcile".to_string(),
            serde_json::json!({ "command": command, "role": "nixrescue" }),
        );
        fs::write(
            &path,
            serde_json::to_vec_pretty(&document).expect("serialize boot reconciler config"),
        )
        .expect("write boot reconciler config");
        path
    }

    fn home_manager_config(&self, identity: &str) -> PathBuf {
        self.config_for_plane("home-manager", Some(identity), Some(10_000), None, false)
    }

    /// The ordinary config with one health-gate command, so a test can count how many runs
    /// actually reached the full pipeline's post-check.
    fn config_with_health_gate(&self, gate: &str) -> PathBuf {
        let path = self.config(Some(10_000), None, true);
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("read receiver config"))
                .expect("parse receiver config");
        document
            .as_object_mut()
            .expect("config object")
            .insert("healthGate".to_string(), serde_json::json!([gate]));
        fs::write(
            &path,
            serde_json::to_vec_pretty(&document).expect("serialize config"),
        )
        .expect("write config with health gate");
        path
    }

    fn config_for_plane(
        &self,
        plane: &str,
        identity: Option<&str>,
        ceiling: Option<u64>,
        reimage: Option<&str>,
        metrics: bool,
    ) -> PathBuf {
        let receiver_state = self.dir.join("receiver-state");
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let activate = sh(&format!("printf %s $0 > {}", self.state.display()));
        let current = sh(&format!("cat {}", self.state.display()));
        let metrics_json = if metrics {
            format!(r#"{{"textfile":"{}"}}"#, self.textfile().display())
        } else {
            "{}".to_string()
        };
        let identity_json = identity
            .map(|i| format!(", \"identity\": \"{}\"", i))
            .unwrap_or_default();

        let json = format!(
            r#"{{
                "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                "plane": {{ "name": "{plane}", "backend": "{plane}"{identity} }},
                "stateDirectory": "{state_directory}",
                {ceiling}
                "activation": {{ "activate": "{activate}", "currentPath": "{current}" }},
                "healthGate": [],
                {reimage}
                "metrics": {metrics_json}
            }}"#,
            url = MANIFEST_URL,
            key = self.public_key,
            plane = plane,
            identity = identity_json,
            state_directory = receiver_state.display(),
            ceiling = ceiling
                .map(|c| format!("\"maxInplaceDeltaBytes\": {},", c))
                .unwrap_or_default(),
            activate = activate,
            current = current,
            reimage = reimage
                .map(|c| format!(
                    "\"reimage\": {{ \"command\": {}, \"role\": \"primary\" }},",
                    serde_json::to_string(c).expect("serialize reimage command")
                ))
                .unwrap_or_default(),
            metrics_json = metrics_json,
        );

        let path = self.dir.join("config.json");
        fs::write(&path, json).expect("write config");
        path
    }

    /// A receiver config with a dry-activate preflight and the given hold patterns. The
    /// activate command still writes the synthetic current-path marker, so every test here
    /// can prove whether activation ran.
    fn hold_config(&self, hold_units: &[&str], preflight: &str) -> PathBuf {
        self.hold_config_stop(hold_units, &[], preflight)
    }

    /// `hold_config` with the stop-only list (`holdOnStop`) as well.
    fn hold_config_stop(
        &self,
        hold_units: &[&str],
        hold_on_stop: &[&str],
        preflight: &str,
    ) -> PathBuf {
        let receiver_state = self.dir.join("hold-state");
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let activate = sh(&format!("printf %s $0 > {}", self.state.display()));
        let current = sh(&format!("cat {}", self.state.display()));

        let json = format!(
            r#"{{
                "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                "plane": {{ "name": "nixos", "backend": "nixos" }},
                "stateDirectory": "{state_directory}",
                "maxInplaceDeltaBytes": 10000,
                "holdUnits": {hold_units},
                "holdOnStop": {hold_on_stop},
                "activation": {{
                    "activate": "{activate}",
                    "currentPath": "{current}",
                    "preflight": {preflight}
                }},
                "healthGate": [],
                "metrics": {{}}
            }}"#,
            url = MANIFEST_URL,
            key = self.public_key,
            state_directory = receiver_state.display(),
            hold_units = serde_json::to_string(hold_units).expect("serialize hold patterns"),
            hold_on_stop = serde_json::to_string(hold_on_stop).expect("serialize hold patterns"),
            activate = activate,
            current = current,
            preflight = serde_json::to_string(preflight).expect("serialize preflight command"),
        );

        let path = self.dir.join("hold-config.json");
        fs::write(&path, json).expect("write hold config");
        path
    }

    /// A receiver whose candidate really activates, fails its health gate, and can roll
    /// back to the previously observed closure. The attempt file makes a repeat activation
    /// observable independently of the current-path file that rollback restores.
    fn poison_config(&self) -> (PathBuf, PathBuf, PathBuf) {
        let receiver_state = self.dir.join("poison-state");
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let attempts = self.dir.join("activation-attempts");
        let activate = sh(&format!(
            "printf %s $0 > {state}; printf x >> {attempts}",
            state = self.state.display(),
            attempts = attempts.display(),
        ));
        let current = sh(&format!("cat {}", self.state.display()));
        let rollback = sh(&format!(
            "printf %s {old} > {state}",
            old = OLD_PATH,
            state = self.state.display()
        ));

        let json = format!(
            r#"{{
                "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                "plane": {{ "name": "nixos", "backend": "nixos" }},
                "stateDirectory": "{state_directory}",
                "maxInplaceDeltaBytes": 10000,
                "activation": {{
                    "activate": "{activate}",
                    "currentPath": "{current}",
                    "rollback": "{rollback}"
                }},
                "healthGate": ["{health_gate}"],
                "metrics": {{}}
            }}"#,
            url = MANIFEST_URL,
            key = self.public_key,
            state_directory = receiver_state.display(),
            activate = activate,
            current = current,
            rollback = rollback,
            health_gate = sh("exit 1"),
        );
        let config = self.dir.join("poison-config.json");
        fs::write(&config, json).expect("write poison config");
        (config, receiver_state, attempts)
    }

    /// The e2-micro's shape (2026-11-15): the running generation runs a service (`service`, a
    /// marker file present while it runs) and its health gate probes it. Activating the target
    /// removes the service; rolling back restores the old closure and the service. Every
    /// activation is counted. Returns (config, receiver state, activation attempts, the running
    /// gate command).
    fn gated_service_config(&self, service: &Path) -> (PathBuf, PathBuf, PathBuf, String) {
        let receiver_state = self.dir.join("gated-service-state");
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        fs::write(service, "active").expect("start the gated service");
        let attempts = self.dir.join("gated-service-attempts");
        let activate = sh(&format!(
            "printf %s $0 > {state}; printf x >> {attempts}; rm -f {service}",
            state = self.state.display(),
            attempts = attempts.display(),
            service = service.display(),
        ));
        let current = sh(&format!("cat {}", self.state.display()));
        let rollback = sh(&format!(
            "printf %s {old} > {state}; printf active > {service}",
            old = OLD_PATH,
            state = self.state.display(),
            service = service.display(),
        ));
        let running_gate = sh(&format!("test -e {}", service.display()));

        let json = serde_json::json!({
            "manifest": { "url": MANIFEST_URL, "publicKey": self.public_key },
            "plane": { "name": "nixos", "backend": "nixos" },
            "stateDirectory": receiver_state,
            "maxInplaceDeltaBytes": 10000,
            "activation": { "activate": activate, "currentPath": current, "rollback": rollback },
            "healthGate": [running_gate],
            "metrics": {}
        });
        let config = self.dir.join("gated-service-config.json");
        fs::write(
            &config,
            serde_json::to_vec_pretty(&json).expect("serialize config"),
        )
        .expect("write gated service config");
        (config, receiver_state, attempts, running_gate)
    }

    /// Models switch-to-configuration's partial-success shape: it selects the target, then
    /// exits 4 because one or more unit jobs failed. `rollback_status` lets tests distinguish
    /// a fully completed rollback from one that merely moved the current-path marker.
    fn partial_activation_config(
        &self,
        rollback_status: i32,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let receiver_state = self.dir.join(format!("partial-state-{rollback_status}"));
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let attempts = self
            .dir
            .join(format!("partial-activation-attempts-{rollback_status}"));
        let health_attempts = self
            .dir
            .join(format!("partial-health-attempts-{rollback_status}"));
        let activate = sh(&format!(
            "printf %s $0 > {state}; printf x >> {attempts}; exit 4",
            state = self.state.display(),
            attempts = attempts.display(),
        ));
        let current = sh(&format!("cat {}", self.state.display()));
        let rollback = sh(&format!(
            "printf %s {old} > {state}; exit {status}",
            old = OLD_PATH,
            state = self.state.display(),
            status = rollback_status,
        ));

        let json = format!(
            r#"{{
                "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                "plane": {{ "name": "nixos", "backend": "nixos" }},
                "stateDirectory": "{state_directory}",
                "maxInplaceDeltaBytes": 10000,
                "activation": {{
                    "activate": "{activate}",
                    "currentPath": "{current}",
                    "rollback": "{rollback}"
                }},
                "healthGate": ["{health_gate}"],
                "metrics": {{}}
            }}"#,
            url = MANIFEST_URL,
            key = self.public_key,
            state_directory = receiver_state.display(),
            activate = activate,
            current = current,
            rollback = rollback,
            health_gate = sh(&format!("printf x >> {}", health_attempts.display())),
        );
        let config = self
            .dir
            .join(format!("partial-config-{rollback_status}.json"));
        fs::write(&config, json).expect("write partial activation config");
        (config, receiver_state, attempts, health_attempts)
    }

    /// A switch that selects the target and exits 4 on its first `fail_times` runs, then completes
    /// (exit 0): a transient failure (`fail_times` 1) or a real one (`fail_times` beyond the one
    /// retry). Every activation records whether the target's pin existed while it ran, every
    /// rollback that it ran. Returns (config, receiver state, attempts, pin seen, rollbacks, health).
    fn flaky_activation_config(
        &self,
        fail_times: usize,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let receiver_state = self.dir.join(format!("flaky-state-{fail_times}"));
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let attempts = self.dir.join(format!("flaky-attempts-{fail_times}"));
        let pin_seen = self.dir.join(format!("flaky-pin-seen-{fail_times}"));
        let rollbacks = self.dir.join(format!("flaky-rollbacks-{fail_times}"));
        let health_attempts = self.dir.join(format!("flaky-health-{fail_times}"));
        let pin = receiver_state.join("rejected-target-nixos.json");
        let activate = sh(&format!(
            "printf x >> {attempts}; if [ -e {pin} ]; then printf p >> {seen}; else printf - >> {seen}; fi; \
             printf %s $0 > {state}; [ $(wc -c < {attempts}) -gt {fail_times} ] || exit 4",
            attempts = attempts.display(),
            pin = pin.display(),
            seen = pin_seen.display(),
            state = self.state.display(),
            fail_times = fail_times,
        ));
        let current = sh(&format!("cat {}", self.state.display()));
        let rollback = sh(&format!(
            "printf r >> {rollbacks}; printf %s {old} > {state}",
            rollbacks = rollbacks.display(),
            old = OLD_PATH,
            state = self.state.display(),
        ));
        let json = format!(
            r#"{{
                "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                "plane": {{ "name": "nixos", "backend": "nixos" }},
                "stateDirectory": "{state_directory}",
                "maxInplaceDeltaBytes": 10000,
                "activation": {{
                    "activate": "{activate}",
                    "currentPath": "{current}",
                    "rollback": "{rollback}"
                }},
                "healthGate": ["{health_gate}"],
                "metrics": {{}}
            }}"#,
            url = MANIFEST_URL,
            key = self.public_key,
            state_directory = receiver_state.display(),
            activate = activate,
            current = current,
            rollback = rollback,
            health_gate = sh(&format!("printf x >> {}", health_attempts.display())),
        );
        let config = self.dir.join(format!("flaky-config-{fail_times}.json"));
        fs::write(&config, json).expect("write flaky activation config");
        (
            config,
            receiver_state,
            attempts,
            pin_seen,
            rollbacks,
            health_attempts,
        )
    }

    /// Models Home Manager's dangerous ordering: the target profile is registered and
    /// activation mutates state, but the final current marker never advances. The rollback
    /// command records the exact previous path it receives from the engine.
    fn hidden_side_effect_config(&self) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let receiver_state = self.dir.join("hidden-side-effect-state");
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let profile = self.dir.join("hidden-profile");
        let side_effect = self.dir.join("hidden-side-effect");
        let rollback_argument = self.dir.join("hidden-rollback-argument");
        fs::write(&profile, OLD_PATH).expect("seed profile");
        fs::write(&side_effect, OLD_PATH).expect("seed managed state");

        let activate = sh(&format!(
            "printf %s $0 > {profile}; printf partial > {side_effect}; exit 4",
            profile = profile.display(),
            side_effect = side_effect.display(),
        ));
        let current = sh(&format!("cat {}", self.state.display()));
        let rollback = sh(&format!(
            "printf %s $0 > {profile}; printf %s $0 > {side_effect}; printf %s $0 > {argument}",
            profile = profile.display(),
            side_effect = side_effect.display(),
            argument = rollback_argument.display(),
        ));
        let config = self.dir.join("hidden-side-effect-config.json");
        fs::write(
            &config,
            format!(
                r#"{{
                    "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                    "plane": {{ "name": "nixos", "backend": "nixos" }},
                    "stateDirectory": "{state_directory}",
                    "maxInplaceDeltaBytes": 10000,
                    "activation": {{
                        "activate": "{activate}",
                        "currentPath": "{current}",
                        "rollback": "{rollback}"
                    }},
                    "healthGate": [],
                    "metrics": {{}}
                }}"#,
                url = MANIFEST_URL,
                key = self.public_key,
                state_directory = receiver_state.display(),
                activate = activate,
                current = current,
                rollback = rollback,
            ),
        )
        .expect("write hidden side-effect config");
        (config, profile, side_effect, rollback_argument)
    }

    /// Makes the post-activation currentPath read fail, but allows the post-rollback read.
    /// This proves a broken observer cannot erase the fact that the actuator already ran.
    fn post_activation_observer_failure_config(&self) -> (PathBuf, PathBuf) {
        let receiver_state = self.dir.join("observer-failure-state");
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let activation_marker = self.dir.join("observer-activation-marker");
        let rollback_argument = self.dir.join("observer-rollback-argument");
        let activate = sh(&format!(
            "printf x > {}; exit 4",
            activation_marker.display()
        ));
        let current = sh(&format!(
            "if [ -e {marker} ] && [ ! -e {rollback} ]; then exit 9; else cat {state}; fi",
            marker = activation_marker.display(),
            rollback = rollback_argument.display(),
            state = self.state.display(),
        ));
        let rollback = sh(&format!(
            "printf %s $0 > {argument}; printf %s $0 > {state}",
            argument = rollback_argument.display(),
            state = self.state.display(),
        ));
        let config = self.dir.join("observer-failure-config.json");
        fs::write(
            &config,
            format!(
                r#"{{
                    "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                    "plane": {{ "name": "nixos", "backend": "nixos" }},
                    "stateDirectory": "{state_directory}",
                    "maxInplaceDeltaBytes": 10000,
                    "activation": {{
                        "activate": "{activate}",
                        "currentPath": "{current}",
                        "rollback": "{rollback}"
                    }},
                    "healthGate": [],
                    "metrics": {{}}
                }}"#,
                url = MANIFEST_URL,
                key = self.public_key,
                state_directory = receiver_state.display(),
                activate = activate,
                current = current,
                rollback = rollback,
            ),
        )
        .expect("write observer failure config");
        (config, rollback_argument)
    }

    fn env(&self, tamper: Option<fn(String) -> String>) -> TestEnv {
        // The target is missing and pulls in one dependency (200 + 300 bytes); the old
        // system is present, so a walk that ever asked about it would fail the fake cache.
        let mut sizes = HashMap::new();
        sizes.insert(
            NEW_PATH.to_string(),
            Narinfo {
                nar_size: 200,
                references: vec![DEP_PATH.to_string(), OLD_PATH.to_string()],
            },
        );
        sizes.insert(
            DEP_PATH.to_string(),
            Narinfo {
                nar_size: 300,
                references: vec![],
            },
        );

        TestEnv {
            hostname: "host-a".to_string(),
            fetcher: FileFetcher {
                manifest: self.manifest.clone(),
                tamper,
            },
            present: [OLD_PATH.to_string()].into_iter().collect(),
            sizes,
            delta_calls: RefCell::new(0),
            store_error: None,
            pauses: RefCell::new(Vec::new()),
            on_pause: RefCell::new(None),
            boot_id: "test-boot".to_string(),
            realize_calls: RefCell::new(Vec::new()),
            realize_error: RefCell::new(None),
            shipped: RefCell::new(HashMap::new()),
            shipped_reads: RefCell::new(Vec::new()),
        }
    }

    fn current_path(&self) -> String {
        fs::read_to_string(&self.state).expect("read state")
    }

    fn metrics_text(&self) -> String {
        fs::read_to_string(self.textfile()).expect("read metrics textfile")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Same reasoning as `activate.rs`'s own test helper: `/bin/sh` is a long-lived binary
/// nothing here writes to, so exec'ing it cannot race a freshly-written script file the way
/// a generated temp executable can (a real, reproducible `ETXTBSY` during this crate's
/// development).
/// Publishes the fixture's manifest again, naming `target` for host-a's plane instead of NEW_PATH
/// (signed with the same key, revision "rev-2"): the pointer moving while a receiver waits.
fn republish(dir: &Path, manifest: &Path, target: &str) {
    let targets_file = dir.join("targets.json");
    let targets = fs::read_to_string(&targets_file).expect("read targets");
    let moved = dir.join("targets-moved.json");
    fs::write(&moved, targets.replace(NEW_PATH, target)).expect("write moved targets");
    publish(
        &PublishArgs {
            targets_file: moved,
            base_manifest: None,
            hosts: Default::default(),
            planes: Default::default(),
            revision: "rev-2".to_string(),
            built_at: Some("2026-08-03T12:05:00Z".to_string()),
            signing_key_file: dir.join("signing.key"),
            out: manifest.to_path_buf(),
        },
        0,
    )
    .expect("republish");
}

fn sh(body: &str) -> String {
    format!("/bin/sh -c '{}'", body)
}

// ---------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------

/// The Elitebook incident (2026-11-10): five truncated downloads of one NAR made the Home
/// Manager actuator exit non-zero, which the receiver treated as a failed activation and pinned
/// the target for good. A fetch failure is not a verdict on the closure: it must end the run
/// before any actuator, leave no pin, and let the next tick fetch again.
#[test]
fn a_fetch_failure_is_retried_next_tick_and_never_pins_the_target() {
    let fixture = Fixture::new("realize-fails", None);
    let config = fixture.config(Some(10_000), None, false);
    let env = fixture.env(None);
    let pin = fixture
        .dir
        .join("receiver-state")
        .join("rejected-target-nixos.json");
    *env.realize_error.borrow_mut() =
        Some("HTTP error 200 (curl error: Failure when receiving data from the peer)".to_string());

    // Two ticks in a row hit the broken cache: both are fetch failures, neither is "rejected".
    for tick in 1..=2 {
        let outcome = nixdeploy::receive::run_with(&config, &env);
        match &outcome {
            Outcome::Failed {
                stage: Stage::Realize,
                detail,
            } => {
                assert!(
                    detail.contains(NEW_PATH)
                        && detail.contains("Failure when receiving data from the peer")
                        && detail.contains("not pinned"),
                    "tick {tick}: the outcome names the target, the cause and that nothing was pinned: {detail}"
                );
            }
            other => {
                panic!("tick {tick}: a fetch failure must be a Realize failure, got {other:?}")
            }
        }
        assert!(outcome.is_error(), "a fetch failure is loud, not silent");
        assert_eq!(
            fixture.current_path(),
            OLD_PATH,
            "tick {tick}: no actuator may run when the closure could not be fetched"
        );
        assert!(
            !pin.exists(),
            "tick {tick}: a fetch failure must not write a rejection pin"
        );
    }
    assert_eq!(
        *env.realize_calls.borrow(),
        vec![NEW_PATH.to_string(), NEW_PATH.to_string()],
        "every tick asks to realize exactly the signed target"
    );
    assert!(
        env.pauses.borrow().is_empty(),
        "a fetch failure is not an activation: no rollback, no retry pause"
    );

    // The cache recovers: the very same target converges, no human clears anything.
    *env.realize_error.borrow_mut() = None;
    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        },
        "the next tick after the cache recovered must converge to the same target"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert!(!pin.exists());
}

/// The counterpart of the test above: realization succeeding does not weaken the pin. A
/// target whose ACTIVATION fails is still rejected and pinned.
#[test]
fn a_failed_activation_after_a_successful_fetch_is_still_pinned() {
    let fixture = Fixture::new("realize-ok-activate-fails", None);
    let config = fixture.config(Some(10_000), None, false);
    // Replace the activate command with one that always fails after the fetch step.
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("parse config");
    document["activation"]["activate"] = serde_json::Value::String(sh("exit 3"));
    document["retryFailedActivation"] = serde_json::Value::Bool(false);
    fs::write(&config, serde_json::to_vec(&document).unwrap()).expect("write config");
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(
        matches!(
            outcome,
            Outcome::Failed {
                stage: Stage::Activate,
                ..
            } | Outcome::Failed {
                stage: Stage::Rollback,
                ..
            }
        ),
        "an actuator that ran and failed is an activation failure, got {outcome:?}"
    );
    assert_eq!(*env.realize_calls.borrow(), vec![NEW_PATH.to_string()]);
    assert!(
        fixture
            .dir
            .join("receiver-state")
            .join("rejected-target-nixos.json")
            .exists(),
        "a failed activation still pins its target"
    );
}

#[test]
fn a_published_manifest_drives_a_real_convergence() {
    let fixture = Fixture::new("converge", None);
    let config = fixture.config(Some(10_000), None, true);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        },
        "publish -> verify -> size -> activate should end in a confirmed convergence"
    );
    assert_eq!(
        fixture.current_path(),
        NEW_PATH,
        "the activate command must actually have been given the target path"
    );

    // The delta the receiver measured is the one an operator watching this machine sees,
    // and it must be the sum of only the MISSING paths -- 200 + 300, never the present old
    // system too.
    let metrics = fixture.metrics_text();
    assert!(
        metrics.contains("nixdeploy_delta_bytes 500\n"),
        "delta should be the two missing paths only:\n{}",
        metrics
    );
    assert!(metrics.contains("nixdeploy_run_outcome{outcome=\"converged\"} 1\n"));
    assert!(metrics.contains("nixdeploy_run_outcome{outcome=\"refused\"} 0\n"));
    assert!(metrics.contains("nixdeploy_reimage_owed 0\n"));
    assert!(metrics.contains("nixdeploy_delta_ceiling_bytes 10000\n"));
    assert!(metrics.contains("nixdeploy_run_timestamp_seconds 1785758400\n"));
}

/// A declared `hostKey` replaces the OS hostname as the manifest key: the machine is
/// called something else by `gethostname(2)`, yet finds its own entry, and a key that is
/// not in the manifest is NOT rescued by the matching OS hostname.
#[test]
fn a_declared_host_key_is_the_manifest_key_instead_of_the_os_hostname() {
    let fixture = Fixture::new("host-key", None);
    let config = fixture.config(Some(10_000), None, true);
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("parse config");
    document
        .as_object_mut()
        .expect("config object")
        .insert("hostKey".to_string(), serde_json::json!("host-a"));
    fs::write(
        &config,
        serde_json::to_vec_pretty(&document).expect("serialize"),
    )
    .expect("write");
    let mut env = fixture.env(None);
    env.hostname = "some-other-os-hostname".to_string();

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(
        matches!(outcome, Outcome::Converged { .. }),
        "the declared key host-a is in the manifest: {:?}",
        outcome
    );

    document
        .as_object_mut()
        .expect("config object")
        .insert("hostKey".to_string(), serde_json::json!("not-in-manifest"));
    fs::write(
        &config,
        serde_json::to_vec_pretty(&document).expect("serialize"),
    )
    .expect("write");
    let mut env = fixture.env(None);
    env.hostname = "host-a".to_string();
    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(
        matches!(outcome, Outcome::Failed { .. }),
        "an undeclared key must not fall back to the OS hostname: {:?}",
        outcome
    );
}

#[test]
fn a_target_selected_before_switch_exit_4_is_rolled_back_not_converged() {
    let fixture = Fixture::new("partial-activation", None);
    let (config, receiver_state, attempts, health_attempts) = fixture.partial_activation_config(0);
    let env = fixture.env(None);

    let first = nixdeploy::receive::run_with(&config, &env);
    match &first {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Activate);
            assert!(
                detail.contains("exited 4 (non-zero)"),
                "detail was: {detail}"
            );
            assert!(
                detail.contains("rolled back exactly"),
                "detail was: {detail}"
            );
            assert!(
                detail.contains("retried once after 30 s"),
                "a failed switch is retried once before the target is pinned: {detail}"
            );
        }
        other => panic!("partial switch must fail, got {other:?}"),
    }
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "a partial switch must restore the exact pre-activation closure"
    );
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "xx",
        "the first activation and exactly one retry"
    );
    assert_eq!(
        *env.pauses.borrow(),
        vec![nixdeploy::receive::ACTIVATION_RETRY_PAUSE],
        "one pause, before the retry"
    );
    assert!(
        !health_attempts.exists(),
        "health checks cannot turn an incomplete activation into convergence"
    );

    let pin = receiver_state.join("rejected-target-nixos.json");
    assert!(
        pin.exists(),
        "the partial target must be pinned before rollback"
    );
    let second = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(
        second,
        Outcome::Failed {
            stage: Stage::RejectedTarget,
            ..
        }
    ));
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "xx",
        "the same partial target must not be activated again"
    );
}

#[test]
fn a_transient_switch_failure_is_retried_once_and_converges_unpinned() {
    let fixture = Fixture::new("transient-switch", None);
    let (config, receiver_state, attempts, pin_seen, rollbacks, health_attempts) =
        fixture.flaky_activation_config(1);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Converged { from, to } => {
            assert_eq!(from, OLD_PATH);
            assert_eq!(to, NEW_PATH);
        }
        other => panic!("a switch that fails once and then completes must converge, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "xx");
    assert_eq!(
        fs::read_to_string(&rollbacks).unwrap(),
        "r",
        "the failed first activation is rolled back exactly before the retry"
    );
    assert_eq!(
        fs::read_to_string(&pin_seen).unwrap(),
        "-p",
        "no pin before the first activation; the target stays pinned while the retry runs"
    );
    assert!(
        !receiver_state.join("rejected-target-nixos.json").exists(),
        "a retry that converged lifts the pin"
    );
    assert_eq!(
        fs::read_to_string(&health_attempts).unwrap(),
        "x",
        "the health gate judges the retried activation once"
    );
    assert_eq!(
        *env.pauses.borrow(),
        vec![nixdeploy::receive::ACTIVATION_RETRY_PAUSE]
    );

    let record = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(receiver_state.join("converged-nixos.json")).unwrap())
            .unwrap()
    };
    let note = record()["convergedAfterRetry"].clone();
    assert!(
        note["firstFailure"]
            .as_str()
            .is_some_and(|f| f.contains("exited 4 (non-zero)")),
        "the converged record says the target needed the retry: {note}"
    );

    let again = nixdeploy::receive::run_with(&config, &env);
    assert!(
        matches!(again, Outcome::AlreadyCurrent { .. }),
        "the next tick finds the target current and unpinned: {again:?}"
    );
    assert_eq!(
        record()["convergedAfterRetry"],
        note,
        "an already-current run of the same target keeps the note"
    );
}

#[test]
fn a_pointer_that_moves_during_the_pause_is_followed_not_retried() {
    let fixture = Fixture::new("pointer-moved", None);
    let (config, receiver_state, attempts, _pin_seen, rollbacks, _health_attempts) =
        fixture.flaky_activation_config(1);
    let env = fixture.env(None);
    let (dir, manifest) = (fixture.dir.clone(), fixture.manifest.clone());
    // during the pause the publisher points host-a back at the closure it runs
    *env.on_pause.borrow_mut() = Some(Box::new(move || republish(&dir, &manifest, OLD_PATH)));

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::AlreadyCurrent { rev } => assert_eq!(rev, OLD_PATH),
        other => panic!("the run must start over for the new pointer, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "x",
        "the old target is not retried once the manifest names another one"
    );
    assert_eq!(fs::read_to_string(&rollbacks).unwrap(), "r");
    assert_eq!(fixture.current_path(), OLD_PATH);
    let pin = fs::read_to_string(receiver_state.join("rejected-target-nixos.json"))
        .expect("the failed old target stays pinned");
    assert!(pin.contains(NEW_PATH), "pin was: {pin}");
}

#[test]
fn a_manifest_that_cannot_be_verified_after_the_pause_ends_the_run_unpinned() {
    let fixture = Fixture::new("recheck-unverified", None);
    let (config, receiver_state, attempts, _pin_seen, _rollbacks, _health_attempts) =
        fixture.flaky_activation_config(1);
    let env = fixture.env(None);
    let manifest = fixture.manifest.clone();
    *env.on_pause.borrow_mut() = Some(Box::new(move || {
        fs::remove_file(&manifest).expect("remove manifest");
    }));

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Manifest);
            assert!(
                detail.contains("could not be verified again"),
                "detail was: {detail}"
            );
            assert!(detail.contains("not pinned"), "detail was: {detail}");
        }
        other => panic!("an unverifiable manifest after the pause must end the run, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "x",
        "no retry without a verified pointer"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert!(
        !receiver_state.join("rejected-target-nixos.json").exists(),
        "the machine is exactly back on the old closure: a network failure must not condemn the target"
    );
}

#[test]
fn a_pin_that_cannot_be_lifted_after_a_successful_retry_fails_closed() {
    let fixture = Fixture::new("pin-stuck", None);
    let (config, receiver_state, attempts, _pin_seen, _rollbacks, health_attempts) =
        fixture.flaky_activation_config(1);
    let env = fixture.env(None);
    // root ignores directory permissions: then this failure cannot be staged here
    fs::set_permissions(&receiver_state, fs::Permissions::from_mode(0o555)).unwrap();
    let writable = fs::write(receiver_state.join("probe"), b"").is_ok();
    fs::set_permissions(&receiver_state, fs::Permissions::from_mode(0o755)).unwrap();
    if writable {
        eprintln!("skipped: running as root, a read-only directory does not stop removals");
        return;
    }
    let state_dir = receiver_state.clone();
    // the pin is in place while the receiver waits; then its directory stops accepting removals
    *env.on_pause.borrow_mut() = Some(Box::new(move || {
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o555)).unwrap();
    }));

    let outcome = nixdeploy::receive::run_with(&config, &env);
    fs::set_permissions(&receiver_state, fs::Permissions::from_mode(0o755)).unwrap();
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::State);
            assert!(
                detail.contains("could not be lifted (twice"),
                "detail was: {detail}"
            );
        }
        other => panic!("a pin that cannot be lifted must fail closed, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "xx");
    assert_eq!(
        fixture.current_path(),
        NEW_PATH,
        "the retried target is active"
    );
    assert!(
        receiver_state.join("rejected-target-nixos.json").exists(),
        "and still pinned"
    );
    assert!(
        !health_attempts.exists(),
        "no health gate after a state failure"
    );
}

#[test]
fn with_retry_failed_activation_off_a_failed_switch_is_pinned_after_one_attempt() {
    let fixture = Fixture::new("retry-off", None);
    let (config, receiver_state, attempts, _pin_seen, rollbacks, _health_attempts) =
        fixture.flaky_activation_config(1);
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    document["retryFailedActivation"] = serde_json::json!(false);
    fs::write(&config, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Activate);
            assert!(!detail.contains("retried"), "detail was: {detail}");
        }
        other => panic!("without the retry a failed switch is rejected, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "x");
    assert_eq!(fs::read_to_string(&rollbacks).unwrap(), "r");
    assert!(receiver_state.join("rejected-target-nixos.json").exists());
    assert!(env.pauses.borrow().is_empty());
}

#[test]
fn a_real_unit_failure_fails_the_retry_too_and_is_pinned() {
    let fixture = Fixture::new("real-unit-failure", None);
    let (config, receiver_state, attempts, pin_seen, rollbacks, health_attempts) =
        fixture.flaky_activation_config(usize::MAX);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Activate);
            assert!(
                detail.contains("retried once after 30 s"),
                "detail was: {detail}"
            );
            assert!(
                detail.contains("will not be activated again"),
                "detail was: {detail}"
            );
        }
        other => panic!("a switch that fails twice must be rejected, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "xx",
        "one retry, not more"
    );
    assert_eq!(
        fs::read_to_string(&rollbacks).unwrap(),
        "rr",
        "both attempts rolled back"
    );
    assert_eq!(fs::read_to_string(&pin_seen).unwrap(), "-p");
    assert!(receiver_state.join("rejected-target-nixos.json").exists());
    assert!(!health_attempts.exists());

    let again = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(
        again,
        Outcome::Failed {
            stage: Stage::RejectedTarget,
            ..
        }
    ));
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "xx",
        "the pinned target is not activated a third time"
    );
}

#[test]
fn rollback_nonzero_is_not_called_complete_even_if_the_old_path_reappears() {
    let fixture = Fixture::new("partial-rollback-failed", None);
    let (config, receiver_state, attempts, _health_attempts) = fixture.partial_activation_config(5);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Rollback);
            assert!(
                detail.contains("exited 5 (non-zero)"),
                "detail was: {detail}"
            );
            assert!(
                detail.contains("want exact previous closure"),
                "detail was: {detail}"
            );
            assert!(
                !detail.contains("rolled back exactly"),
                "detail was: {detail}"
            );
        }
        other => panic!("incomplete rollback must be loud, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert!(
        receiver_state.join("rejected-target-nixos.json").exists(),
        "rollback failure must not leave the partial target eligible for a green next tick"
    );
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "x",
        "no retry on top of a rollback that was not exact"
    );
    assert!(env.pauses.borrow().is_empty());
}

#[test]
fn unchanged_current_path_does_not_hide_profile_or_filesystem_side_effects() {
    let fixture = Fixture::new("hidden-side-effects", None);
    let (config, profile, side_effect, rollback_argument) = fixture.hidden_side_effect_config();
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Activate);
            assert!(
                detail.contains("rolled back exactly"),
                "detail was: {detail}"
            );
        }
        other => panic!("hidden partial activation must be rolled back, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert_eq!(fs::read_to_string(profile).unwrap(), OLD_PATH);
    assert_eq!(fs::read_to_string(side_effect).unwrap(), OLD_PATH);
    assert_eq!(
        fs::read_to_string(rollback_argument).unwrap(),
        OLD_PATH,
        "rollback must receive the exact path observed before activation"
    );
}

#[test]
fn failed_post_activation_observation_still_rolls_back_a_ran_actuator() {
    let fixture = Fixture::new("observer-failure", None);
    let (config, rollback_argument) = fixture.post_activation_observer_failure_config();
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Activate);
            assert!(
                detail.contains("currentPath observation failed"),
                "detail was: {detail}"
            );
            assert!(
                detail.contains("rolled back exactly"),
                "detail was: {detail}"
            );
        }
        other => panic!("observer failure after exec must roll back, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(rollback_argument).unwrap(), OLD_PATH);
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn actuator_that_could_not_start_does_not_roll_back_an_untouched_machine() {
    let fixture = Fixture::new("activate-spawn-failure", None);
    let config = fixture.config(Some(10_000), None, false);
    let rollback_marker = fixture.dir.join("unexpected-rollback");
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    document["activation"]["activate"] =
        serde_json::json!("/nonexistent/nixdeploy-activation-command");
    document["activation"]["rollback"] =
        serde_json::json!(sh(&format!("printf %s $0 > {}", rollback_marker.display())));
    fs::write(&config, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(
        outcome,
        Outcome::Failed {
            stage: Stage::Activate,
            ..
        }
    ));
    assert!(!rollback_marker.exists());
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn a_second_run_against_the_same_manifest_reports_already_current() {
    let fixture = Fixture::new("already", None);
    let config = fixture.config(Some(10_000), None, true);
    let env = fixture.env(None);

    let first = nixdeploy::receive::run_with(&config, &env);
    assert!(
        matches!(first, Outcome::Converged { .. }),
        "the first run should have converged, got {:?}",
        first
    );
    let second = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        second,
        Outcome::AlreadyCurrent {
            rev: NEW_PATH.to_string()
        },
        "a machine already on the target must not report the same thing as one that changed"
    );
    assert_eq!(
        *env.delta_calls.borrow(),
        1,
        "a machine that is already current must not size a delta at all"
    );

    // The delta metric from the first run must not be restated as if it were measured now:
    // an unmeasured delta is absent, not zero and not stale.
    let metrics = fixture.metrics_text();
    assert!(
        !metrics.contains("nixdeploy_delta_bytes"),
        "no delta was measured on this run:\n{}",
        metrics
    );
    assert!(metrics.contains("nixdeploy_run_outcome{outcome=\"alreadyCurrent\"} 1\n"));

    // Both runs record which source revision the active target came from, so the machine
    // answers "which commit am I running?" without that commit being inside the closure.
    let record: serde_json::Value = serde_json::from_slice(
        &fs::read(
            fixture
                .dir
                .join("receiver-state")
                .join("converged-nixos.json"),
        )
        .expect("a converged run records its target"),
    )
    .unwrap();
    assert_eq!(record["plane"], "nixos");
    assert_eq!(record["target"], NEW_PATH);
    assert_eq!(record["sourceRevision"], "rev-1");
    assert!(
        record.get("convergedAfterRetry").is_none(),
        "a clean convergence carries no retry note: {record}"
    );
}

// ---------------------------------------------------------------------------------------
// The unchanged-publication fast path
// ---------------------------------------------------------------------------------------

/// The gate file a test uses to count full-pipeline runs: the health gate only runs on the
/// full path, so one byte per invocation is the proof.
fn counting_gate(fixture: &Fixture) -> (PathBuf, String) {
    let gate = fixture.dir.join("gate-runs");
    let command = sh(&format!("printf x >> {}", gate.display()));
    (gate, command)
}

fn gate_runs(gate: &Path) -> usize {
    fs::read(gate).map(|bytes| bytes.len()).unwrap_or(0)
}

#[test]
fn an_unchanged_publication_after_convergence_does_no_full_check() {
    let fixture = Fixture::new("fast-unchanged", None);
    let (gate, command) = counting_gate(&fixture);
    let config = fixture.config_with_health_gate(&command);
    let env = fixture.env(None);

    let first = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(first, Outcome::Converged { .. }), "got {first:?}");
    assert_eq!(gate_runs(&gate), 1, "the converging run checks health");

    let second = nixdeploy::receive::run_with(&config, &env);
    assert_eq!(
        second,
        Outcome::AlreadyCurrent {
            rev: NEW_PATH.to_string()
        }
    );
    assert_eq!(
        gate_runs(&gate),
        1,
        "an unchanged publication must not run the health gate again"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
}

#[test]
fn a_new_publication_still_converges_on_the_very_next_tick() {
    let fixture = Fixture::new("fast-new-publication", None);
    let (gate, command) = counting_gate(&fixture);
    let config = fixture.config_with_health_gate(&command);
    let mut env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
    let gate_before = gate_runs(&gate);

    // A real publication moved the pointer to another target. The receiver must not treat
    // "same as last time" as "same as now": the next tick has to verify and act.
    republish(&fixture.dir, &fixture.manifest, OTHER_PATH);
    env.present.insert(NEW_PATH.to_string());
    env.present.insert(OTHER_PATH.to_string());

    let third = nixdeploy::receive::run_with(&config, &env);
    assert_eq!(
        third,
        Outcome::Converged {
            from: NEW_PATH.to_string(),
            to: OTHER_PATH.to_string(),
        },
        "a new publication must converge on the next tick, not be skipped"
    );
    assert_eq!(fixture.current_path(), OTHER_PATH);
    assert_eq!(
        gate_runs(&gate),
        gate_before + 1,
        "a new target is a full check"
    );
}

#[test]
fn a_new_publication_for_other_planes_does_not_recheck_this_one() {
    let fixture = Fixture::new("fast-other-plane", None);
    let (gate, command) = counting_gate(&fixture);
    let config = fixture.config_with_health_gate(&command);
    let env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
    let gate_before = gate_runs(&gate);

    // A new publication whose signed entry for THIS plane is unchanged (the revision moved,
    // the target did not). The receiver still verifies it, but nothing this machine would do
    // has changed, so the health gate and boot reconciliation must not run again.
    republish(&fixture.dir, &fixture.manifest, NEW_PATH);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(
        matches!(outcome, Outcome::AlreadyCurrent { .. }),
        "got {outcome:?}"
    );
    assert_eq!(gate_runs(&gate), gate_before);

    // ...while the record still tells the truth about which published commit names this
    // closure: the newest one that does.
    let record: serde_json::Value = serde_json::from_slice(
        &fs::read(
            fixture
                .dir
                .join("receiver-state")
                .join("converged-nixos.json"),
        )
        .expect("read record"),
    )
    .expect("parse record");
    assert_eq!(record["sourceRevision"], "rev-2");
    assert_eq!(record["target"], NEW_PATH);
}

#[test]
fn a_current_path_that_drifted_forces_a_full_check() {
    let fixture = Fixture::new("fast-drift", None);
    let (gate, command) = counting_gate(&fixture);
    let config = fixture.config_with_health_gate(&command);
    let env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
    let gate_before = gate_runs(&gate);

    // Simulate a manual rollback: the current path no longer matches the verified record.
    fs::write(&fixture.state, OLD_PATH).expect("roll the current path back");

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        },
        "a drift from the verified target must be repaired, not assumed away"
    );
    assert_eq!(gate_runs(&gate), gate_before + 1);
}

#[test]
fn a_reboot_forces_a_full_check_of_the_same_publication() {
    let fixture = Fixture::new("fast-reboot", None);
    let (gate, command) = counting_gate(&fixture);
    let config = fixture.config_with_health_gate(&command);
    let mut env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    let gate_before = gate_runs(&gate);

    // Same publication, same target, but a different boot: the previous check cannot stand
    // for this boot's health and boot-role state.
    env.boot_id = "another-boot".to_string();
    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(outcome, Outcome::AlreadyCurrent { .. }));
    assert_eq!(gate_runs(&gate), gate_before + 1);
}

#[test]
fn a_changed_receiver_config_forces_a_full_check() {
    let fixture = Fixture::new("fast-config", None);
    let (gate, command) = counting_gate(&fixture);
    let config = fixture.config_with_health_gate(&command);
    let env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    let gate_before = gate_runs(&gate);

    // Same bytes but a different policy document: the operator changed the receiver, so the
    // old check says nothing about the new one.
    let mut bytes = fs::read(&config).expect("read config");
    bytes.push(b' ');
    fs::write(&config, bytes).expect("rewrite config");

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(outcome, Outcome::AlreadyCurrent { .. }));
    assert_eq!(gate_runs(&gate), gate_before + 1);
}

#[test]
fn a_record_from_before_the_fast_path_forces_one_full_check() {
    let fixture = Fixture::new("fast-old-record", None);
    let (gate, command) = counting_gate(&fixture);
    let config = fixture.config_with_health_gate(&command);
    let env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
    let gate_before = gate_runs(&gate);

    // Exactly what an older binary wrote: the same record without the reuse block.
    let record_path = fixture
        .dir
        .join("receiver-state")
        .join("converged-nixos.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&record_path).expect("read record"))
            .expect("parse record");
    record
        .as_object_mut()
        .expect("record object")
        .remove("verified");
    fs::write(
        &record_path,
        serde_json::to_vec_pretty(&record).expect("serialize record"),
    )
    .expect("write old-shaped record");

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(matches!(outcome, Outcome::AlreadyCurrent { .. }));
    assert_eq!(
        gate_runs(&gate),
        gate_before + 1,
        "a record that cannot name its publication must be re-established by a full check"
    );
    let refreshed: serde_json::Value =
        serde_json::from_slice(&fs::read(&record_path).expect("read record"))
            .expect("parse record");
    assert!(
        refreshed.get("verified").is_some(),
        "the full check upgrades the record: {refreshed}"
    );
}

/// `converged-nixos.json` is rewritten by every run (its `recordedAt` is the liveness series), so a
/// systemd path unit that must start when a revision LANDS watches `landed-nixos.json` instead:
/// two runs with the same revision write it once; a new revision, and a new target, write it once each.
#[test]
fn the_landing_file_is_written_only_when_the_target_or_the_revision_changes() {
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::new("landed-event", None);
    let config = fixture.config(None, None, false);
    let mut env = fixture.env(None);
    let state = fixture.dir.join("receiver-state");
    let landed = state.join("landed-nixos.json");
    let converged = state.join("converged-nixos.json");
    let identity = |path: &Path| {
        let meta = fs::metadata(path).expect("stat");
        (
            meta.ino(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        )
    };
    let content = |path: &Path| -> serde_json::Value {
        serde_json::from_slice(&fs::read(path).expect("read")).expect("parse")
    };

    // the first landing writes it: plane, target, revision, nothing that moves on every run
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    let first = content(&landed);
    assert_eq!(first["plane"], "nixos");
    assert_eq!(first["target"], NEW_PATH);
    assert_eq!(first["sourceRevision"], "rev-1");
    assert!(
        first.get("recordedAt").is_none() && first.get("verified").is_none(),
        "{first}"
    );
    assert_eq!(
        fs::metadata(&landed).expect("stat").permissions().mode() & 0o7777,
        0o644
    );
    let after_first = identity(&landed);
    let record_first = identity(&converged);

    // two more runs with the same revision: the record is rewritten each time, the event file is not
    for _ in 0..2 {
        std::thread::sleep(Duration::from_millis(20));
        assert!(matches!(
            nixdeploy::receive::run_with(&config, &env),
            Outcome::AlreadyCurrent { .. }
        ));
    }
    assert_ne!(
        identity(&converged),
        record_first,
        "the record is rewritten by every run"
    );
    assert_eq!(
        identity(&landed),
        after_first,
        "two runs with the same revision must write the landing file once"
    );

    // a new publication naming the same closure moves the revision: one write
    republish(&fixture.dir, &fixture.manifest, NEW_PATH);
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
    assert_eq!(content(&landed)["sourceRevision"], "rev-2");
    assert_eq!(content(&landed)["target"], NEW_PATH);
    let after_second = identity(&landed);
    assert_ne!(after_second, after_first, "a new revision is one write");
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
    assert_eq!(
        identity(&landed),
        after_second,
        "the same revision again writes nothing"
    );

    // a new target: one more write
    republish(&fixture.dir, &fixture.manifest, OTHER_PATH);
    env.present.insert(NEW_PATH.to_string());
    env.present.insert(OTHER_PATH.to_string());
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert_eq!(content(&landed)["target"], OTHER_PATH);
    assert_ne!(identity(&landed), after_second, "a new target is one write");

    // nothing else is left in the state directory by it
    let leftovers: Vec<_> = fs::read_dir(&state)
        .expect("list")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.') || name.ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary files stayed behind: {leftovers:?}"
    );
}

#[test]
fn a_refused_run_records_no_converged_revision() {
    let fixture = Fixture::new("refused-no-record", None);
    let config = fixture.config(Some(1), None, false);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    assert!(
        matches!(outcome, Outcome::Refused { .. }),
        "a one-byte ceiling must refuse, got {:?}",
        outcome
    );
    assert!(
        !fixture
            .dir
            .join("receiver-state")
            .join("converged-nixos.json")
            .exists(),
        "a machine that did not become the target must not claim its revision"
    );
}

#[test]
fn already_current_is_not_green_when_its_health_gate_fails() {
    let fixture = Fixture::new("already-unhealthy", None);
    let config = fixture.config(Some(10_000), None, false);
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    document["healthGate"] = serde_json::json!([sh("exit 9")]);
    fs::write(&config, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    fs::write(&fixture.state, NEW_PATH).unwrap();
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);
    match outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::HealthCheckFailed);
            assert!(
                detail.contains("already-current closure"),
                "detail was: {detail}"
            );
            assert!(detail.contains("not rolled back"), "detail was: {detail}");
        }
        other => panic!("an unhealthy current target must not be AlreadyCurrent: {other:?}"),
    }
    assert_eq!(*env.delta_calls.borrow(), 0);
}

#[test]
fn a_boot_role_is_reconciled_only_after_the_new_target_owns_the_next_run() {
    let fixture = Fixture::new("boot-reconcile", None);
    let seen = fixture.dir.join("boot-reconcile-arguments");
    let command = sh(&format!("printf \"%s\\n\" \"$0\" >> {}", seen.display()));
    let config = fixture.boot_reconcile_config(&command);
    let env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    assert!(
        !seen.exists(),
        "the process configured by the old closure must not reconcile media for the new closure"
    );
    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent { .. }
    ));
    assert_eq!(
        fs::read_to_string(&seen).expect("boot reconciler should have run"),
        format!("{}\n", RESCUE_ARTIFACT),
        "the next run owned by the active target receives the exact signed role"
    );
}

#[test]
fn a_failed_boot_reconcile_is_loud_without_rolling_back_a_healthy_system() {
    let fixture = Fixture::new("boot-reconcile-failed", None);
    let config = fixture.boot_reconcile_config(&sh("exit 23"));
    let env = fixture.env(None);

    assert!(matches!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged { .. }
    ));
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::BootReconcile);
            assert!(
                detail.contains("nixrescue boot-role reconciler"),
                "{detail}"
            );
        }
        other => panic!("want boot reconciliation failure, got {other:?}"),
    }
    assert_eq!(
        fixture.current_path(),
        NEW_PATH,
        "boot durability failure must not roll back a system that passed health checks"
    );
}

#[test]
fn a_health_rejected_immutable_target_is_rolled_back_once_and_never_activated_again() {
    let fixture = Fixture::new("poison-pin", None);
    let (config, receiver_state, attempts) = fixture.poison_config();
    let env = fixture.env(None);

    let first = nixdeploy::receive::run_with(&config, &env);
    match &first {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::HealthCheckFailed);
            assert!(detail.contains("rolled back"), "detail was: {}", detail);
        }
        other => panic!("want the first health rejection, got {:?}", other),
    }
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "the failed target must be rolled back"
    );
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "x");
    assert!(
        env.pauses.borrow().is_empty(),
        "a completed activation that fails its health gate is not retried"
    );

    let pin = receiver_state.join("rejected-target-nixos.json");
    let pin_json = fs::read_to_string(&pin).expect("health rejection must be persisted");
    assert!(pin_json.contains(NEW_PATH), "pin was: {}", pin_json);
    assert_eq!(
        fs::metadata(&pin).unwrap().permissions().mode() & 0o777,
        0o600,
        "receiver safety state is private service state"
    );

    let second = nixdeploy::receive::run_with(&config, &env);
    match &second {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::RejectedTarget);
            assert!(detail.contains(NEW_PATH), "detail was: {}", detail);
            assert!(
                detail.contains(&pin.display().to_string()),
                "detail was: {}",
                detail
            );
        }
        other => panic!("want a typed rejected-target outcome, got {:?}", other),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert_eq!(
        fs::read_to_string(&attempts).unwrap(),
        "x",
        "the pinned immutable target must not be activated a second time"
    );
    assert_eq!(
        *env.delta_calls.borrow(),
        1,
        "the pin must stop a repeat before even recomputing the same delta"
    );
}

// ---------------------------------------------------------------------------------------
// A target is judged by the health gate it ships, never by the running generation's
// ---------------------------------------------------------------------------------------

/// The e2-micro on 2026-11-15: the running gate required cal.com; the published target removed
/// cal.com and the gate's cal.com probes with it. Judged by the RUNNING gate it activated, failed
/// after 240 s, rolled back and stayed pinned, so no commit removing a gated service could ever
/// land. Judged by the gate it ships, it converges.
#[test]
fn a_target_that_removes_a_gated_service_and_its_probe_converges() {
    let fixture = Fixture::new("gate-removed-service", None);
    let service = fixture.dir.join("calcom.service");
    let (config, receiver_state, attempts, running_gate) = fixture.gated_service_config(&service);
    let target_gate_runs = fixture.dir.join("target-gate-runs");
    let target_gate = sh(&format!(
        "printf x >> {runs}; test \"$(cat {state})\" = {new}",
        runs = target_gate_runs.display(),
        state = fixture.state.display(),
        new = NEW_PATH,
    ));
    let env = fixture.env(None);
    env.shipped.borrow_mut().insert(
        NEW_PATH.to_string(),
        Some(shipped_config(
            "nixos",
            None,
            std::slice::from_ref(&target_gate),
        )),
    );

    assert_eq!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        }
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert!(!service.exists(), "the target removed the gated service");
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "x");
    assert_eq!(
        fs::read_to_string(&target_gate_runs).unwrap(),
        "x",
        "the target's own gate judged it, once, after the switch"
    );
    assert!(
        !receiver_state.join("rejected-target-nixos.json").exists(),
        "a healthy target must not be pinned"
    );
    // The running generation's gate (`test -e <service>`) would have rejected this healthy
    // machine: the service it probes is gone with the target that removed it.
    assert!(running_gate.contains("test -e"), "{running_gate}");
}

/// A publication that leaves the gate as it is behaves exactly as before: the same gate judges
/// the target after the switch, and a failure rolls back exactly and pins the target.
#[test]
fn a_target_with_an_unchanged_gate_is_judged_as_before() {
    // The gate passes: converged.
    let fixture = Fixture::new("gate-unchanged-healthy", None);
    let runs = fixture.dir.join("unchanged-gate-runs");
    let gate = sh(&format!("printf x >> {}", runs.display()));
    let config = fixture.config_with_health_gate(&gate);
    let env = fixture.env(None);
    env.shipped.borrow_mut().insert(
        NEW_PATH.to_string(),
        Some(shipped_config("nixos", None, std::slice::from_ref(&gate))),
    );
    assert_eq!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        }
    );
    assert_eq!(fs::read_to_string(&runs).unwrap(), "x");

    // The gate fails after the switch: the target still probes the service it removes, so the
    // rejection, exact rollback and pin are what they always were.
    let fixture = Fixture::new("gate-unchanged-unhealthy", None);
    let service = fixture.dir.join("calcom.service");
    let (config, receiver_state, attempts, running_gate) = fixture.gated_service_config(&service);
    let env = fixture.env(None);
    env.shipped.borrow_mut().insert(
        NEW_PATH.to_string(),
        Some(shipped_config(
            "nixos",
            None,
            std::slice::from_ref(&running_gate),
        )),
    );
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::HealthCheckFailed);
            assert!(detail.contains("rolled back exactly"), "{detail}");
            assert!(detail.contains("test -e"), "{detail}");
        }
        other => panic!("want the health rejection, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), OLD_PATH, "rolled back exactly");
    assert!(service.exists(), "the rollback restored the service");
    assert_eq!(fs::read_to_string(&attempts).unwrap(), "x");
    let pin = fs::read_to_string(receiver_state.join("rejected-target-nixos.json"))
        .expect("the rejected target is pinned");
    assert!(pin.contains(NEW_PATH), "{pin}");
}

/// The other direction: a target whose OWN gate fails is rejected even when the running
/// generation's gate would have passed it.
#[test]
fn a_target_failing_its_own_gate_is_rolled_back_even_if_the_running_gate_passes() {
    let fixture = Fixture::new("gate-target-stricter", None);
    let config = fixture.config_with_health_gate(&sh("exit 0"));
    let env = fixture.env(None);
    env.shipped.borrow_mut().insert(
        NEW_PATH.to_string(),
        Some(shipped_config("nixos", None, &[sh("exit 7")])),
    );
    // `config_with_health_gate` declares no rollback command: the rejection says so loudly.
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::Rollback);
            assert!(detail.contains("exit 7"), "{detail}");
            assert!(detail.contains("health gate command"), "{detail}");
        }
        other => panic!("want the target's own gate to reject it, got {other:?}"),
    }
    let pin = fs::read_to_string(
        fixture
            .dir
            .join("receiver-state/rejected-target-nixos.json"),
    )
    .expect("the rejected target is pinned");
    assert!(pin.contains(NEW_PATH), "{pin}");
}

/// Fail closed: a target whose closure carries no receiver config for this plane cannot be
/// judged, so it is refused before anything changes the machine, and is not pinned.
#[test]
fn a_target_that_ships_no_gate_is_refused_untouched() {
    for (tag, shipped, want) in [
        (
            "gate-absent",
            None,
            "carries no receiver config at nixdeploy-receiver.json",
        ),
        (
            "gate-key-missing",
            Some(r#"{ "plane": { "name": "nixos", "backend": "nixos" } }"#.to_string()),
            "healthGate",
        ),
        (
            "gate-other-plane",
            Some(shipped_config("home-manager", Some("alice"), &[])),
            "not this receiver's plane",
        ),
    ] {
        let fixture = Fixture::new(tag, None);
        let service = fixture.dir.join("calcom.service");
        let (config, receiver_state, attempts, _) = fixture.gated_service_config(&service);
        let env = fixture.env(None);
        env.shipped
            .borrow_mut()
            .insert(NEW_PATH.to_string(), shipped);

        match nixdeploy::receive::run_with(&config, &env) {
            Outcome::Failed { stage, detail } => {
                assert_eq!(stage, Stage::Compatibility, "{tag}");
                assert!(detail.contains(want), "{tag}: {detail}");
                assert!(detail.contains("nothing was activated"), "{tag}: {detail}");
            }
            other => panic!("{tag}: want a compatibility refusal, got {other:?}"),
        }
        assert_eq!(
            *env.realize_calls.borrow(),
            vec![NEW_PATH.to_string()],
            "{tag}: the gate is read from the realized closure"
        );
        assert_eq!(fixture.current_path(), OLD_PATH, "{tag}");
        assert!(!attempts.exists(), "{tag}: nothing may be activated");
        assert!(service.exists(), "{tag}");
        assert!(
            !receiver_state.join("rejected-target-nixos.json").exists(),
            "{tag}: an unjudgeable target is refused, not pinned"
        );
    }
}

/// An already-current closure is judged by its own gate too: a watcher started by the previous
/// generation still holds that generation's config after the switches it performs.
#[test]
fn an_already_current_closure_is_judged_by_its_own_gate() {
    let fixture = Fixture::new("gate-current-own", None);
    let config = fixture.config_with_health_gate(&sh("exit 9"));
    fs::write(&fixture.state, NEW_PATH).unwrap();
    let env = fixture.env(None);
    env.shipped.borrow_mut().insert(
        NEW_PATH.to_string(),
        Some(shipped_config("nixos", None, &[sh("exit 0")])),
    );
    assert_eq!(
        nixdeploy::receive::run_with(&config, &env),
        Outcome::AlreadyCurrent {
            rev: NEW_PATH.to_string()
        }
    );
    assert_eq!(*env.shipped_reads.borrow(), vec![NEW_PATH.to_string()]);

    // Its gate cannot be resolved: unverified, never green, and nothing is changed.
    let fixture = Fixture::new("gate-current-absent", None);
    let config = fixture.config_with_health_gate(&sh("exit 0"));
    fs::write(&fixture.state, NEW_PATH).unwrap();
    let env = fixture.env(None);
    env.shipped.borrow_mut().insert(NEW_PATH.to_string(), None);
    match nixdeploy::receive::run_with(&config, &env) {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::HealthCheckUnavailable);
            assert!(detail.contains("cannot be resolved"), "{detail}");
        }
        other => panic!("want an unverified current closure, got {other:?}"),
    }
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert_eq!(*env.delta_calls.borrow(), 0);
}

#[test]
fn unreadable_rejection_state_fails_closed_before_delta_or_activation() {
    let fixture = Fixture::new("poison-state-corrupt", None);
    let config = fixture.config(Some(10_000), None, false);
    let pin = fixture
        .dir
        .join("receiver-state")
        .join("rejected-target-nixos.json");
    fs::write(&pin, "not json").expect("seed corrupt pin");
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::State);
            assert!(detail.contains("parsing"), "detail was: {}", detail);
            assert!(
                detail.contains(&pin.display().to_string()),
                "detail was: {}",
                detail
            );
        }
        other => panic!("want a persistent-state failure, got {:?}", other),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);
    assert_eq!(
        *env.delta_calls.borrow(),
        0,
        "unknown poison-pin state must stop before the candidate is touched"
    );
}

#[test]
fn a_different_target_that_converges_clears_the_stale_poison_pin() {
    let fixture = Fixture::new("poison-pin-clear", None);
    let config = fixture.config(Some(10_000), None, false);
    let pin = fixture
        .dir
        .join("receiver-state")
        .join("rejected-target-nixos.json");
    fs::write(
        &pin,
        r#"{
            "version": 1,
            "plane": "nixos",
            "target": "/nix/store/dddddddddddddddddddddddddddddddd-older-bad-target",
            "rejectedAt": 1785758300
        }"#,
    )
    .expect("seed stale poison pin");

    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        }
    );
    assert!(
        !pin.exists(),
        "a different target that passes health supersedes the old poison pin"
    );
}

#[test]
fn over_the_ceiling_with_no_reimage_command_refuses_and_stops() {
    let fixture = Fixture::new("refuse", Some(IMAGE));
    let config = fixture.config(Some(499), None, true);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Refused {
            reason: RefusedReason::DeltaExceedsCeiling,
            bytes: 500,
            ceiling: 499,
        },
        "refusing with the numbers is the whole point; it must stay possible with no \
         reimage configured"
    );
    assert!(!outcome.is_error(), "refusing is not a failure");
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "a refusal must never have activated anything"
    );

    let metrics = fixture.metrics_text();
    assert!(
        metrics.contains("nixdeploy_reimage_owed 1\n"),
        "{}",
        metrics
    );
    assert!(
        metrics.contains("nixdeploy_delta_bytes 500\n"),
        "{}",
        metrics
    );
    assert!(
        metrics.contains("nixdeploy_delta_ceiling_bytes 499\n"),
        "{}",
        metrics
    );
}

#[test]
fn a_stop_of_system_slice_holds_the_target_but_a_start_of_a_slice_does_not() {
    // The dry-activate line of a system.slice drop-in on the Frankfurt nodes: it would have taken k3s down.
    let fixture = Fixture::new("hold-slice", None);
    let config = fixture.hold_config_stop(
        &[],
        &["*.slice", "*.target"],
        &sh(r#"echo "would stop the following units: system.slice""#),
    );
    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));
    assert_eq!(
        outcome,
        Outcome::Held {
            units: vec!["system.slice".to_string()],
            reason: HeldReason::RiskyUnits,
        }
    );
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "a hold must leave the machine where it was"
    );

    let fixture = Fixture::new("hold-slice-start", None);
    let config = fixture.hold_config_stop(
        &[],
        &["*.slice", "*.target"],
        &sh(r#"echo "would start the following units: foo.slice""#),
    );
    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));
    assert!(
        !matches!(outcome, Outcome::Held { .. }),
        "starting a slice disturbs nothing, got {:?}",
        outcome
    );
}

#[test]
fn a_risky_unit_holds_the_target_and_never_runs_activate() {
    let fixture = Fixture::new("hold-risky", None);
    let config = fixture.hold_config(
        &["k3s.service"],
        &sh(r#"echo "would restart the following units: k3s.service, unrelated.service""#),
    );
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Held {
            units: vec!["k3s.service".to_string()],
            reason: HeldReason::RiskyUnits,
        },
        "the report names a protected unit, so the run must decline instead of activating"
    );
    assert!(!outcome.is_error(), "a hold is a deliberate decline");
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "a hold must leave the machine exactly where it was"
    );

    // Nothing was pinned, so the next run evaluates the same target again. Pinning a hold
    // would turn a temporary unit transition into a permanent refusal.
    let again = nixdeploy::receive::run_with(&config, &fixture.env(None));
    assert!(
        matches!(again, Outcome::Held { .. }),
        "the next run must re-evaluate the same target, got {:?}",
        again
    );
}

#[test]
fn a_non_risky_report_activates_as_before() {
    let fixture = Fixture::new("hold-clear", None);
    let config = fixture.hold_config(
        &["k3s.service"],
        &sh(r#"echo "would restart the following units: unrelated.service""#),
    );
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        },
        "no reported unit matches holdUnits, so activation proceeds"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
}

#[test]
fn a_preflight_that_cannot_run_holds_the_target() {
    let fixture = Fixture::new("hold-unavailable", None);
    let config = fixture.hold_config(&["k3s.service"], &sh("exit 3"));
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Held {
            units: Vec::new(),
            reason: HeldReason::PreflightUnavailable,
        },
        "an unavailable prediction is not evidence that activation is safe"
    );
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "a hold must leave the machine untouched"
    );
}

#[test]
fn an_empty_hold_list_never_invokes_the_preflight() {
    let fixture = Fixture::new("hold-empty", None);
    let marker = fixture.dir.join("preflight-ran");
    let config = fixture.hold_config(&[], &sh(&format!("printf ran > {}", marker.display())));
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        },
        "with no hold patterns, activation must behave exactly as before"
    );
    assert!(
        !marker.exists(),
        "holdUnits = [] must not run the preflight at all"
    );
}

#[test]
fn over_the_ceiling_with_a_reimage_command_records_the_refusal_before_invoking_it() {
    let fixture = Fixture::new("reimage", Some(IMAGE));
    // The reimage command copies the metrics textfile aside and records the signed
    // role/artifact/image tuple.
    // Copying it PROVES the refusal was written before the command ran -- which is the
    // whole contract, because on a real provider this call can kill the process that made
    // it, and whatever was written before it is the last thing the machine ever says.
    let seen = fixture.dir.join("reimage-argument");
    let snapshot = fixture.dir.join("metrics-at-reimage-time");
    let command = sh(&format!(
        "printf \"%s\\n%s\\n%s\" \"$0\" \"$1\" \"$2\" > {seen} && cp {textfile} {snapshot}",
        seen = seen.display(),
        textfile = fixture.textfile().display(),
        snapshot = snapshot.display(),
    ));
    let config = fixture.config(Some(499), Some(&command), true);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert_eq!(
        outcome,
        Outcome::Reimaged {
            role: BootRole::Primary,
            artifact: BOOT_ARTIFACT.to_string(),
            image: IMAGE.to_string()
        },
        "a refusal with a reimage command configured must route to a reimage"
    );
    assert!(!outcome.is_error(), "being replaced is not a failure");
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "reimaging must never have activated in place as well"
    );
    assert_eq!(
        fs::read_to_string(&seen).expect("reimage command should have run"),
        format!("primary\n{}\n{}", BOOT_ARTIFACT, IMAGE),
        "the reimage command must receive the signed role, artifact, and image"
    );

    let at_reimage_time =
        fs::read_to_string(&snapshot).expect("metrics must exist BEFORE the reimage runs");
    assert!(
        at_reimage_time.contains("nixdeploy_run_outcome{outcome=\"refused\"} 1\n"),
        "the refusal must be on the record before the call that may not return:\n{}",
        at_reimage_time
    );
    assert!(
        at_reimage_time.contains("nixdeploy_reimage_owed 1\n"),
        "{}",
        at_reimage_time
    );

    // And after a surviving call, the final report says a reimage was asked for -- while
    // still saying one is owed, because nothing here has observed the replacement.
    let after = fixture.metrics_text();
    assert!(
        after.contains("nixdeploy_run_outcome{outcome=\"reimaged\"} 1\n"),
        "{}",
        after
    );
    assert!(
        after.contains("nixdeploy_run_outcome{outcome=\"refused\"} 0\n"),
        "the earlier refusal must be retired, not left standing:\n{}",
        after
    );
    assert!(
        after.contains("nixdeploy_reimage_owed 1\n"),
        "a requested reimage is still owed until some later run converges:\n{}",
        after
    );
}

#[test]
fn a_reimage_command_the_provider_rejects_is_a_loud_failure() {
    let fixture = Fixture::new("reimage-rejected", Some(IMAGE));
    let config = fixture.config(Some(499), Some(&sh("exit 1")), true);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Reimage);
            assert!(detail.contains("no route left"), "detail was: {}", detail);
        }
        other => panic!("want Failed at the reimage stage, got {:?}", other),
    }
    assert!(
        outcome.is_error(),
        "a machine that can neither activate nor be replaced is not a healthy outcome"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn a_reimage_command_with_no_image_in_the_manifest_is_a_failure_not_an_invention() {
    // host-a's signed primary role has no provider image, but this machine has a reimage
    // command configured: the operator wired a route that cannot be taken. The receiver must
    // say so rather than calling the command with an empty or guessed image.
    let fixture = Fixture::new("reimage-no-image", None);
    let ran = fixture.dir.join("reimage-ran");
    let command = sh(&format!("printf ran > {}", ran.display()));
    let config = fixture.config(Some(499), Some(&command), true);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Reimage);
            assert!(
                detail.contains("names no provider image"),
                "detail was: {}",
                detail
            );
        }
        other => panic!("want Failed at the reimage stage, got {:?}", other),
    }
    assert!(
        !ran.exists(),
        "the reimage command must not be invoked with no image to name"
    );
}

#[test]
fn nixrescue_is_signed_but_the_unimplemented_actuator_refuses_without_running() {
    let fixture = Fixture::new("nixrescue-refusal", Some(IMAGE));
    let ran = fixture.dir.join("nixrescue-reimage-ran");
    let command = sh(&format!("printf ran > {}", ran.display()));
    let config = fixture.config(Some(499), Some(&command), true);
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        text.replace(r#""role": "primary""#, r#""role": "nixrescue""#),
    )
    .unwrap();

    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));

    match outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::Reimage);
            assert!(detail.contains("supports only role primary"), "{detail}");
            assert!(detail.contains("nixrescue"), "{detail}");
        }
        other => panic!("want a typed nixrescue actuator refusal, got {other:?}"),
    }
    assert!(
        !ran.exists(),
        "an unsupported actuator must never be invoked"
    );
}

#[test]
fn reimage_debt_is_private_durable_state_and_survives_a_later_failed_run() {
    let fixture = Fixture::new("sticky-reimage-debt", Some(IMAGE));
    let config = fixture.config(Some(499), None, true);

    let refused = nixdeploy::receive::run_with(&config, &fixture.env(None));
    assert!(matches!(refused, Outcome::Refused { .. }));

    let marker = fixture
        .dir
        .join("receiver-state")
        .join("reimage-owed-nixos.json");
    assert!(
        marker.exists(),
        "over-ceiling refusal must persist its debt"
    );
    assert_eq!(
        fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let state = fs::read_to_string(&marker).unwrap();
    assert!(state.contains("\"role\": \"primary\""), "{state}");
    assert!(state.contains(BOOT_ARTIFACT), "{state}");

    let failed =
        nixdeploy::receive::run_with(&config, &fixture.env(Some(|body| format!("{} ", body))));
    assert!(matches!(
        failed,
        Outcome::Failed {
            stage: Stage::Manifest,
            ..
        }
    ));
    assert!(
        fixture
            .metrics_text()
            .contains("nixdeploy_reimage_owed 1\n"),
        "debt must stay alertable across unrelated failed ticks"
    );
}

#[test]
fn a_later_observed_convergence_clears_reimage_debt() {
    let fixture = Fixture::new("clear-reimage-debt", Some(IMAGE));
    let refused_config = fixture.config(Some(499), None, true);
    assert!(matches!(
        nixdeploy::receive::run_with(&refused_config, &fixture.env(None)),
        Outcome::Refused { .. }
    ));

    let marker = fixture
        .dir
        .join("receiver-state")
        .join("reimage-owed-nixos.json");
    assert!(marker.exists());

    let converge_config = fixture.config(Some(10_000), None, true);
    let outcome = nixdeploy::receive::run_with(&converge_config, &fixture.env(None));
    assert!(matches!(outcome, Outcome::Converged { .. }));
    assert!(!marker.exists());
    assert!(fixture
        .metrics_text()
        .contains("nixdeploy_reimage_owed 0\n"));
}

#[test]
fn an_unanswerable_store_query_never_reaches_reimage() {
    let fixture = Fixture::new("store-unanswerable", Some(IMAGE));
    let ran = fixture.dir.join("unsafe-reimage-ran");
    let command = sh(&format!("printf ran > {}", ran.display()));
    let config = fixture.config(Some(1), Some(&command), true);
    let mut env = fixture.env(None);
    env.store_error = Some("store database is unavailable".to_string());

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(stage, Stage::Delta);
            assert!(detail.contains("store database is unavailable"), "{detail}");
        }
        other => panic!("want a fail-closed delta error, got {other:?}"),
    }
    assert!(!ran.exists());
    assert!(!fixture
        .dir
        .join("receiver-state")
        .join("reimage-owed-nixos.json")
        .exists());
}

#[test]
fn a_tampered_manifest_never_reaches_the_store_or_the_activation() {
    let fixture = Fixture::new("tampered", None);
    let config = fixture.config(Some(10_000), None, true);
    // Same signature, different bytes underneath it: the store path is swapped for one the
    // publisher never signed. This is the whole reason the manifest is verified before
    // anything in it is trusted.
    let env = fixture.env(Some(|body: String| {
        body.replace(NEW_PATH, "/nix/store/dddddddddddddddddddddddddddddddd-evil")
    }));

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Manifest);
            assert!(detail.contains("signature"), "detail was: {}", detail);
        }
        other => panic!("want a Manifest failure, got {:?}", other),
    }
    assert_eq!(
        *env.delta_calls.borrow(),
        0,
        "nothing may be sized, fetched or activated from a manifest that did not verify"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn a_home_manager_manifest_activates_only_for_its_signed_identity() {
    let fixture = Fixture::new_home_manager("home-identity", "alice");
    let wrong_config = fixture.home_manager_config("bob");
    let env = fixture.env(None);

    let rejected = nixdeploy::receive::run_with(&wrong_config, &env);

    match &rejected {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Manifest);
            assert!(detail.contains("identity"), "detail was: {}", detail);
            assert!(detail.contains("alice"), "detail was: {}", detail);
            assert!(detail.contains("bob"), "detail was: {}", detail);
        }
        other => panic!("want a signed-identity mismatch, got {:?}", other),
    }
    assert_eq!(
        *env.delta_calls.borrow(),
        0,
        "an identity mismatch must be rejected before sizing or activation"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);

    let matching_config = fixture.home_manager_config("alice");
    let accepted = nixdeploy::receive::run_with(&matching_config, &env);

    assert_eq!(
        accepted,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        },
        "the same signed Home Manager target must converge for its declared owner"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
}

#[test]
fn a_host_missing_from_the_manifest_is_reported_and_changes_nothing() {
    let fixture = Fixture::new("unknown-host", None);
    let config = fixture.config(Some(10_000), None, true);
    let mut env = fixture.env(None);
    env.hostname = "host-z".to_string();

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Manifest);
            assert!(detail.contains("host-z"), "detail was: {}", detail);
        }
        other => panic!("want a Manifest failure, got {:?}", other),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);

    // A machine the publisher does not know about still reports -- and reports a fresh
    // timestamp -- because "nobody is publishing for me" is exactly the silent failure a
    // staleness alert has to be able to see.
    let metrics = fixture.metrics_text();
    assert!(metrics.contains("nixdeploy_run_timestamp_seconds 1785758400\n"));
    assert!(metrics.contains("nixdeploy_run_outcome{outcome=\"failed\"} 1\n"));
}

#[test]
fn a_receiver_plane_name_that_disagrees_with_its_backend_is_a_config_failure() {
    let fixture = Fixture::new("backend-mismatch", None);
    let config = fixture.config(Some(10_000), None, true);
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        text.replace(
            r#""plane": { "name": "nixos", "backend": "nixos" }"#,
            r#""plane": { "name": "nixos", "backend": "system-manager" }"#,
        ),
    )
    .unwrap();
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Config);
            assert!(detail.contains("must equal"), "detail was: {}", detail);
        }
        other => panic!("want a config mismatch, got {:?}", other),
    }
    assert_eq!(*env.delta_calls.borrow(), 0);
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn no_ceiling_means_no_refusal_however_large_the_change() {
    let fixture = Fixture::new("no-ceiling", Some(IMAGE));
    let config = fixture.config(None, Some(&sh("exit 0")), true);
    let env = fixture.env(None);

    let outcome = nixdeploy::receive::run_with(&config, &env);

    assert!(
        matches!(outcome, Outcome::Converged { .. }),
        "a null ceiling is a deliberate 'this machine is large enough', not an untuned \
         placeholder that should refuse: got {:?}",
        outcome
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert!(
        fixture
            .metrics_text()
            .contains("nixdeploy_reimage_owed 0\n"),
        "nothing is owed when nothing refused"
    );
    assert!(
        !fixture
            .metrics_text()
            .contains("nixdeploy_delta_ceiling_bytes"),
        "no ceiling configured is not a ceiling of zero"
    );
}

#[test]
fn broken_metrics_sinks_never_change_the_outcome() {
    let fixture = Fixture::new("broken-sinks", None);
    let state = fixture.state.display().to_string();
    let receiver_state = fixture.dir.join("broken-metrics-state");
    let json = format!(
        r#"{{
            "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
            "plane": {{ "name": "nixos", "backend": "nixos" }},
            "stateDirectory": "{state_directory}",
            "maxInplaceDeltaBytes": 10000,
            "activation": {{ "activate": "{activate}", "currentPath": "{current}" }},
            "metrics": {{
                "textfile": "/nonexistent-nixdeploy-dir/collector/nixdeploy.prom",
                "pushUrl": "http://127.0.0.1:1/metrics"
            }}
        }}"#,
        url = MANIFEST_URL,
        key = fixture.public_key,
        state_directory = receiver_state.display(),
        activate = sh(&format!("printf %s $0 > {}", state)),
        current = sh(&format!("cat {}", state)),
    );
    let config = fixture.dir.join("config.json");
    fs::write(&config, json).expect("write config");

    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        },
        "a machine that converged and then could not report it has still converged"
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
}

#[test]
fn an_unparseable_config_fails_before_touching_the_machine() {
    let fixture = Fixture::new("bad-config", None);
    let config = fixture.dir.join("config.json");
    fs::write(&config, "{ not json").expect("write config");

    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));

    assert!(
        matches!(
            outcome,
            Outcome::Failed {
                stage: Stage::Config,
                ..
            }
        ),
        "got {:?}",
        outcome
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn the_receiver_verifies_against_the_key_it_was_given_not_the_one_that_signed() {
    let fixture = Fixture::new("wrong-key", None);
    let other = SigningKey::from_bytes(&[99u8; 32]);
    let state = fixture.state.display().to_string();
    let receiver_state = fixture.dir.join("wrong-key-state");
    let json = format!(
        r#"{{
            "manifest": {{ "url": "{url}", "publicKey": "other:{key}" }},
            "plane": {{ "name": "nixos", "backend": "nixos" }},
            "stateDirectory": "{state_directory}",
            "activation": {{ "activate": "{activate}", "currentPath": "{current}" }}
        }}"#,
        url = MANIFEST_URL,
        key = BASE64.encode(other.verifying_key().to_bytes()),
        state_directory = receiver_state.display(),
        activate = sh(&format!("printf %s $0 > {}", state)),
        current = sh(&format!("cat {}", state)),
    );
    let config = fixture.dir.join("config-wrong-key.json");
    fs::write(&config, json).expect("write config");

    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));

    match &outcome {
        Outcome::Failed { stage, detail } => {
            assert_eq!(*stage, Stage::Manifest);
            assert!(detail.contains("signature"), "detail was: {}", detail);
        }
        other => panic!("want a Manifest failure, got {:?}", other),
    }
    assert_eq!(fixture.current_path(), OLD_PATH);
}

/// `delta::compute` is exercised through the receiver above; this pins the one property the
/// pipeline depends on and no single stage owns: what the receiver sizes is the target from
/// the manifest, walked from the target itself, pruned at what this store already holds.
#[test]
fn the_delta_the_receiver_sizes_is_the_manifest_target_pruned_at_the_local_store() {
    let fixture = Fixture::new("delta-shape", None);
    let env = fixture.env(None);
    let sources = env
        .delta_sources(
            &nixdeploy::receive::load_config(&fixture.config(Some(10_000), None, false))
                .expect("config"),
        )
        .expect("sources");

    let delta: Delta =
        nixdeploy::delta::compute(NEW_PATH, sources.store.as_ref(), sources.narinfo.as_ref())
            .expect("compute");

    assert_eq!(delta.bytes, 500);
    assert_eq!(
        delta.missing,
        vec![NEW_PATH.to_string(), DEP_PATH.to_string()]
    );
    assert!(
        !delta.missing.contains(&OLD_PATH.to_string()),
        "a path already in the store costs nothing and must not be listed"
    );
}

/// Guards the one file path the module surface has to render correctly.
#[test]
fn the_default_config_path_is_the_documented_one() {
    assert_eq!(
        nixdeploy::receive::parse_args(&[]),
        Path::new("/etc/nixdeploy/config.json")
    );
}

// ---------------------------------------------------------------------------------------
// holdWhile: the operator's pre-activation gate
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// The ordinary fixture config plus `holdWhile`. No hold lists, so the preflight is
    /// never invoked and the guard is the only thing that can hold this run.
    fn guard_config(&self, guard: &str) -> PathBuf {
        let receiver_state = self.dir.join("guard-state");
        fs::create_dir_all(&receiver_state).expect("create receiver state directory");
        let activate = sh(&format!("printf %s $0 > {}", self.state.display()));
        let current = sh(&format!("cat {}", self.state.display()));
        let json = format!(
            r#"{{
                "manifest": {{ "url": "{url}", "publicKey": "{key}" }},
                "plane": {{ "name": "nixos", "backend": "nixos" }},
                "stateDirectory": "{state_directory}",
                "maxInplaceDeltaBytes": 10000,
                "holdWhile": {guard},
                "activation": {{ "activate": "{activate}", "currentPath": "{current}" }},
                "healthGate": [],
                "metrics": {{}}
            }}"#,
            url = MANIFEST_URL,
            key = self.public_key,
            state_directory = receiver_state.display(),
            guard = serde_json::to_string(guard).expect("serialize guard"),
            activate = activate,
            current = current,
        );
        let path = self.dir.join("guard-config.json");
        fs::write(&path, json).expect("write guard config");
        path
    }
}

#[test]
fn a_guard_that_declines_holds_and_pins_nothing() {
    let fixture = Fixture::new("guard-hold", None);
    let config = fixture.guard_config(&sh("exit 7"));
    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));

    assert_eq!(
        outcome,
        Outcome::Held {
            units: Vec::new(),
            reason: HeldReason::Guard,
        },
        "a guard that exits non-zero must hold, whatever the target looks like"
    );
    assert_eq!(
        fixture.current_path(),
        OLD_PATH,
        "a hold must leave the machine exactly where it was"
    );
    // A hold is about the surroundings, not the target: it must not pin, or a transient
    // cluster condition would strand the node on a released-but-untaken build forever.
    let again = nixdeploy::receive::run_with(&config, &fixture.env(None));
    assert!(
        matches!(
            again,
            Outcome::Held {
                reason: HeldReason::Guard,
                ..
            }
        ),
        "the next run must ask the guard again, got {:?}",
        again
    );
}

#[test]
fn a_guard_that_cannot_run_holds_rather_than_guessing() {
    let fixture = Fixture::new("guard-unavailable", None);
    let config = fixture.guard_config("/nix/store/does-not-exist/nixdeploy-guard");
    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));
    assert_eq!(
        outcome,
        Outcome::Held {
            units: Vec::new(),
            reason: HeldReason::Guard,
        },
        "an unanswerable question is not a yes"
    );
    assert_eq!(fixture.current_path(), OLD_PATH);
}

#[test]
fn a_guard_that_says_yes_changes_nothing_about_activation() {
    let fixture = Fixture::new("guard-clear", None);
    let marker = fixture.dir.join("guard-ran");
    let config = fixture.guard_config(&sh(&format!("printf ran > {}", marker.display())));
    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));

    assert_eq!(
        outcome,
        Outcome::Converged {
            from: OLD_PATH.to_string(),
            to: NEW_PATH.to_string(),
        }
    );
    assert_eq!(fixture.current_path(), NEW_PATH);
    assert!(marker.exists(), "the guard must have been asked");
}

#[test]
fn an_already_current_machine_never_asks_the_guar() {
    let fixture = Fixture::new("guard-current", None);
    // The machine already runs the published target: a guard that would decline must not
    // even be consulted, or a healthy node would report `Held` forever.
    fs::write(&fixture.state, NEW_PATH).expect("put the machine on the new target");
    let marker = fixture.dir.join("guard-ran-anyway");
    let config = fixture.guard_config(&sh(&format!("printf ran > {}; exit 1", marker.display())));
    let outcome = nixdeploy::receive::run_with(&config, &fixture.env(None));
    assert!(
        matches!(outcome, Outcome::AlreadyCurrent { .. }),
        "expected AlreadyCurrent, got {:?}",
        outcome
    );
    assert!(!marker.exists(), "the guard must not run for a no-op run");
}
