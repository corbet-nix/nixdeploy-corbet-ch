use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_dalek::SigningKey;

use nixdeploy::manifest::Backend;
use nixdeploy::manifest::Fetcher;
use nixdeploy::promote::{promote, recover, PromoteArgs, RecoverArgs};
use nixdeploy::release::{
    verify_release, Artifact, ArtifactProvenance, ArtifactRequirements, BuilderProvenance,
    DeploymentSet, PromotionRequest, PromotionStatus, ReleaseBootSpec, ReleaseHostEntry,
    ReleasePlaneEntry, ReleaseStore, SourceProvenance,
};
use nixdeploy::verify_release::{inventory, verify, VerifyReleaseArgs};

const PATH_A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-system-a";
const PATH_B: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-system-b";
const PATH_C: &str = "/nix/store/cccccccccccccccccccccccccccccccc-system-c";
const PATH_D: &str = "/nix/store/dddddddddddddddddddddddddddddddd-system-d";
const WHEN_1: &str = "2026-08-12T06:00:00Z";
const WHEN_2: &str = "2026-08-12T07:00:00Z";
const WHEN_3: &str = "2026-08-12T08:00:00Z";

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let serial = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "nixdeploy-release-{}-{}-{}",
        tag,
        std::process::id(),
        serial
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create test directory");
    path
}

fn keys() -> (String, SigningKey) {
    let key = SigningKey::from_bytes(&[47u8; 32]);
    let public = format!(
        "release-1:{}",
        BASE64.encode(key.verifying_key().to_bytes())
    );
    (public, key)
}

fn artifact(path: &str, byte: u8, revision_digit: char) -> Artifact {
    Artifact {
        target: path.to_string(),
        nar_hash: format!("sha256-{}", BASE64.encode([byte; 32])),
        closure_digest: format!("sha256:{}", format!("{:02x}", byte + 64).repeat(32)),
        provenance: ArtifactProvenance {
            source: SourceProvenance {
                repository: "https://github.com/example/infra".to_string(),
                revision: std::iter::repeat(revision_digit).take(40).collect(),
                lock_digest: format!("sha256:{}", format!("{:02x}", byte).repeat(32)),
            },
            builder: BuilderProvenance {
                id: "corbet-builder/x86_64-linux".to_string(),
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

fn host(path: &str, byte: u8, revision_digit: char) -> ReleaseHostEntry {
    ReleaseHostEntry {
        planes: [(
            "nixos".to_string(),
            ReleasePlaneEntry {
                backend: Backend::Nixos,
                identity: None,
                artifact: artifact(path, byte, revision_digit),
                boot: Some(ReleaseBootSpec::None),
                allow_units: Vec::new(),
            },
        )]
        .into_iter()
        .collect(),
    }
}

fn two_hosts() -> BTreeMap<String, ReleaseHostEntry> {
    [
        ("host-a".to_string(), host(PATH_A, 1, 'a')),
        ("host-b".to_string(), host(PATH_B, 2, 'b')),
    ]
    .into_iter()
    .collect()
}

#[test]
fn system_manager_plane_may_attest_unmanaged_boot() {
    let set = DeploymentSet::new(
        [(
            "corbet-archlxc".to_string(),
            ReleaseHostEntry {
                planes: [(
                    "system-manager".to_string(),
                    ReleasePlaneEntry {
                        backend: Backend::SystemManager,
                        identity: None,
                        artifact: artifact(PATH_A, 1, 'a'),
                        boot: Some(ReleaseBootSpec::None),
                        allow_units: Vec::new(),
                    },
                )]
                .into_iter()
                .collect(),
            },
        )]
        .into_iter()
        .collect(),
    );

    assert_eq!(set.validate(), Vec::<String>::new());
}

fn request(
    candidates: BTreeMap<String, ReleaseHostEntry>,
    expected_base: Option<String>,
    when: &str,
) -> PromotionRequest {
    PromotionRequest {
        candidates,
        hosts: BTreeSet::new(),
        planes: BTreeSet::new(),
        expected_base,
        published_at: when.to_string(),
    }
}

#[test]
fn deployment_set_identity_is_composition_not_timestamp_or_map_insertion_order() {
    let ordered = DeploymentSet::new(two_hosts());
    let mut reverse = BTreeMap::new();
    reverse.insert("host-b".to_string(), host(PATH_B, 2, 'b'));
    reverse.insert("host-a".to_string(), host(PATH_A, 1, 'a'));
    let reversed = DeploymentSet::new(reverse);

    assert_eq!(ordered.id(), reversed.id());

    let (_, key) = keys();
    let first = nixdeploy::release::sign_release(
        ordered.clone(),
        None,
        WHEN_1.to_string(),
        "release-1",
        &key,
    )
    .expect("sign first");
    let second =
        nixdeploy::release::sign_release(ordered, None, WHEN_2.to_string(), "release-1", &key)
            .expect("sign second");
    let public = format!(
        "release-1:{}",
        BASE64.encode(key.verifying_key().to_bytes())
    );
    let first_doc = verify_release(&first.canonical_bytes(), &public).expect("verify first");
    let second_doc = verify_release(&second.canonical_bytes(), &public).expect("verify second");
    assert_eq!(first_doc.deployment_set_id, second_doc.deployment_set_id);
    assert_ne!(first.canonical_bytes(), second.canonical_bytes());
}

#[test]
fn provenance_is_part_of_identity_even_when_the_store_path_is_unchanged() {
    let first = DeploymentSet::new(two_hosts());
    let mut changed = two_hosts();
    changed
        .get_mut("host-a")
        .unwrap()
        .planes
        .get_mut("nixos")
        .unwrap()
        .artifact
        .provenance
        .builder
        .store_version = "2.36.0".to_string();
    let second = DeploymentSet::new(changed);

    assert_ne!(first.id(), second.id());
}

#[test]
fn partial_promotion_preserves_every_unselected_artifact_and_its_provenance() {
    let dir = tmpdir("partial");
    let (public, key) = keys();
    let store = ReleaseStore::new(&dir);

    let initial = store
        .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
        .expect("initial promotion");
    assert_eq!(initial.status, PromotionStatus::Promoted);
    let initial_id = initial.deployment_set_id.clone().unwrap();
    let initial_bytes = fs::read(dir.join("channels/stable.json")).expect("read initial");
    let initial_doc = verify_release(&initial_bytes, &public).expect("verify initial");
    let preserved = initial_doc.deployment_set.hosts["host-b"].clone();

    let mut partial = request(
        [("host-a".to_string(), host(PATH_C, 3, 'c'))]
            .into_iter()
            .collect(),
        Some(initial_id.clone()),
        WHEN_2,
    );
    partial.hosts.insert("host-a".to_string());
    let promoted = store
        .promote(&partial, "release-1", &key)
        .expect("partial promotion");
    assert_eq!(promoted.status, PromotionStatus::Promoted);

    let stable = fs::read(dir.join("channels/stable.json")).expect("read stable");
    let doc = verify_release(&stable, &public).expect("verify stable");
    assert_eq!(
        doc.parent_deployment_set_id.as_deref(),
        Some(initial_id.as_str())
    );
    assert_eq!(doc.deployment_set.hosts["host-b"], preserved);
    assert_eq!(
        doc.deployment_set.hosts["host-a"].planes["nixos"]
            .artifact
            .target,
        PATH_C
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn stale_partial_promotion_rebases_when_every_selected_leaf_is_unchanged() {
    let dir = tmpdir("disjoint-rebase");
    let (public, key) = keys();
    let store = ReleaseStore::new(&dir);

    let initial = store
        .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
        .expect("initial promotion");
    let initial_id = initial
        .deployment_set_id
        .expect("initial deployment-set ID");

    let mut host_a = request(
        [("host-a".to_string(), host(PATH_C, 3, 'c'))]
            .into_iter()
            .collect(),
        Some(initial_id.clone()),
        WHEN_2,
    );
    host_a.hosts.insert("host-a".to_string());

    let mut host_b = request(
        [("host-b".to_string(), host(PATH_D, 4, 'd'))]
            .into_iter()
            .collect(),
        Some(initial_id),
        WHEN_2,
    );
    host_b.hosts.insert("host-b".to_string());
    let first = store
        .promote(&host_b, "release-1", &key)
        .expect("first disjoint promotion");
    let first_id = first
        .deployment_set_id
        .expect("first disjoint deployment-set ID");

    let rebased = store
        .promote(&host_a, "release-1", &key)
        .expect("stale disjoint promotion rebases");
    assert_eq!(rebased.status, PromotionStatus::Promoted);
    assert_eq!(
        rebased.previous_deployment_set_id.as_deref(),
        Some(first_id.as_str()),
        "the rebased release must continue from current stable"
    );

    let stable = fs::read(dir.join("channels/stable.json")).expect("read rebased stable");
    let doc = verify_release(&stable, &public).expect("verify rebased stable");
    assert_eq!(
        doc.deployment_set.hosts["host-a"].planes["nixos"]
            .artifact
            .target,
        PATH_C
    );
    assert_eq!(
        doc.deployment_set.hosts["host-b"].planes["nixos"]
            .artifact
            .target,
        PATH_D,
        "the intervening disjoint leaf must survive rebasing"
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn stale_partial_promotion_with_a_changed_selected_leaf_is_superseded() {
    let dir = tmpdir("overlapping-rebase");
    let (_public, key) = keys();
    let store = ReleaseStore::new(&dir);

    let initial = store
        .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
        .expect("initial promotion");
    let initial_id = initial
        .deployment_set_id
        .expect("initial deployment-set ID");

    let mut first = request(
        [("host-a".to_string(), host(PATH_C, 3, 'c'))]
            .into_iter()
            .collect(),
        Some(initial_id.clone()),
        WHEN_2,
    );
    first.hosts.insert("host-a".to_string());
    assert_eq!(
        store
            .promote(&first, "release-1", &key)
            .expect("first overlapping promotion")
            .status,
        PromotionStatus::Promoted
    );

    let mut stale = request(
        [("host-a".to_string(), host(PATH_D, 4, 'd'))]
            .into_iter()
            .collect(),
        Some(initial_id),
        WHEN_3,
    );
    stale.hosts.insert("host-a".to_string());
    assert_eq!(
        store
            .promote(&stale, "release-1", &key)
            .expect("overlapping stale request has a terminal outcome")
            .status,
        PromotionStatus::Superseded
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn stale_full_replacement_remains_strictly_superseded() {
    let dir = tmpdir("full-cas");
    let (_public, key) = keys();
    let store = ReleaseStore::new(&dir);

    let initial = store
        .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
        .expect("initial promotion");
    let initial_id = initial
        .deployment_set_id
        .expect("initial deployment-set ID");

    let mut partial = request(
        [("host-b".to_string(), host(PATH_C, 3, 'c'))]
            .into_iter()
            .collect(),
        Some(initial_id.clone()),
        WHEN_2,
    );
    partial.hosts.insert("host-b".to_string());
    assert_eq!(
        store
            .promote(&partial, "release-1", &key)
            .expect("intervening partial promotion")
            .status,
        PromotionStatus::Promoted
    );

    let mut replacement = two_hosts();
    replacement.insert("host-a".to_string(), host(PATH_D, 4, 'd'));
    assert_eq!(
        store
            .promote(
                &request(replacement, Some(initial_id), WHEN_3),
                "release-1",
                &key,
            )
            .expect("stale full replacement has a terminal outcome")
            .status,
        PromotionStatus::Superseded
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn stale_partial_rebase_fails_closed_when_the_expected_release_is_missing_or_tampered() {
    for (tag, replacement) in [
        ("missing", None),
        ("tampered", Some(b"not a signed release".as_slice())),
    ] {
        let dir = tmpdir(tag);
        let (_public, key) = keys();
        let store = ReleaseStore::new(&dir);

        let initial = store
            .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
            .expect("initial promotion");
        let initial_id = initial
            .deployment_set_id
            .expect("initial deployment-set ID");

        let mut host_b = request(
            [("host-b".to_string(), host(PATH_D, 4, 'd'))]
                .into_iter()
                .collect(),
            Some(initial_id.clone()),
            WHEN_2,
        );
        host_b.hosts.insert("host-b".to_string());
        store
            .promote(&host_b, "release-1", &key)
            .expect("intervening promotion");
        let stable_before = fs::read(dir.join("channels/stable.json")).expect("read stable");

        let expected_release = dir
            .join("releases")
            .join(format!("{}.json", initial_id.trim_start_matches("sha256:")));
        match replacement {
            Some(bytes) => fs::write(&expected_release, bytes).expect("tamper expected release"),
            None => fs::remove_file(&expected_release).expect("remove expected release"),
        }

        let mut stale = request(
            [("host-a".to_string(), host(PATH_C, 3, 'c'))]
                .into_iter()
                .collect(),
            Some(initial_id),
            WHEN_3,
        );
        stale.hosts.insert("host-a".to_string());
        store
            .promote(&stale, "release-1", &key)
            .expect_err("an unverified expected release must stop rebasing");
        assert_eq!(
            fs::read(dir.join("channels/stable.json")).expect("read unchanged stable"),
            stable_before,
            "failed rebase must not move stable"
        );

        fs::remove_dir_all(dir).ok();
    }
}

#[test]
fn one_atomic_envelope_verifies_exact_payload_bytes_and_detects_mutation() {
    let (public, key) = keys();
    let envelope = nixdeploy::release::sign_release(
        DeploymentSet::new(two_hosts()),
        None,
        WHEN_1.to_string(),
        "release-1",
        &key,
    )
    .expect("sign");
    let bytes = envelope.canonical_bytes();
    verify_release(&bytes, &public).expect("valid envelope");

    let mut value: serde_json::Value = serde_json::from_slice(&bytes).expect("parse envelope");
    let payload = value["payload"].as_str().unwrap().to_string();
    let replacement = if payload.starts_with('A') { 'B' } else { 'A' };
    value["payload"] = format!("{}{}", replacement, &payload[1..]).into();
    let tampered = serde_json::to_vec(&value).unwrap();
    assert!(verify_release(&tampered, &public).is_err());
}

#[test]
fn verified_inventory_contains_every_plane_and_managed_boot_root_once() {
    let dir = tmpdir("inventory");
    let (public, key) = keys();
    let mut hosts = two_hosts();
    hosts
        .get_mut("host-a")
        .unwrap()
        .planes
        .get_mut("nixos")
        .unwrap()
        .boot = Some(ReleaseBootSpec::Managed {
        roles: nixdeploy::release::ReleaseBootRoles {
            primary: nixdeploy::release::ReleaseBootArtifact {
                artifact: artifact(PATH_B, 2, 'b'),
                image: Some("provider-image-id".to_string()),
            },
            nixrescue: Some(nixdeploy::release::ReleaseBootArtifact {
                artifact: artifact(PATH_C, 3, 'c'),
                image: None,
            }),
        },
    });
    let envelope = nixdeploy::release::sign_release(
        DeploymentSet::new(hosts),
        None,
        WHEN_1.to_string(),
        "release-1",
        &key,
    )
    .expect("sign");
    let release_file = dir.join("release.json");
    fs::write(&release_file, envelope.canonical_bytes()).expect("write release");

    let verified = verify(&VerifyReleaseArgs {
        release_file: release_file.clone(),
        public_key: public.clone(),
    })
    .expect("verify inventory");
    assert_eq!(verified.targets, vec![PATH_A, PATH_B, PATH_C]);

    let document = verify_release(&fs::read(&release_file).unwrap(), &public).unwrap();
    assert_eq!(inventory(&document), verified);

    fs::write(&release_file, b"not a signed release").expect("tamper release");
    assert!(verify(&VerifyReleaseArgs {
        release_file,
        public_key: public,
    })
    .is_err());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn promotion_is_cas_idempotent_and_stale_completion_is_terminally_superseded() {
    let dir = tmpdir("cas");
    let (_public, key) = keys();
    let store = ReleaseStore::new(&dir);
    let first_request = request(two_hosts(), None, WHEN_1);

    let first = store
        .promote(&first_request, "release-1", &key)
        .expect("first promotion");
    assert_eq!(first.status, PromotionStatus::Promoted);
    assert_eq!(first.generation, Some(1));

    let retry = store
        .promote(&first_request, "release-1", &key)
        .expect("idempotent retry");
    assert_eq!(retry.status, PromotionStatus::Unchanged);
    assert_eq!(retry.generation, Some(1));

    let stale = store
        .promote(
            &request(
                [("host-a".to_string(), host(PATH_C, 3, 'c'))]
                    .into_iter()
                    .collect(),
                None,
                WHEN_2,
            ),
            "release-1",
            &key,
        )
        .expect("stale completion has a terminal outcome");
    assert_eq!(stale.status, PromotionStatus::Superseded);
    assert_eq!(
        fs::read_dir(dir.join("promotions")).unwrap().count(),
        1,
        "superseded work must not poison or advance the promotion journal"
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn recovery_restores_exact_channel_bytes_from_signed_immutable_journal() {
    let dir = tmpdir("recovery");
    let (public, key) = keys();
    let store = ReleaseStore::new(&dir);
    let first = store
        .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
        .expect("promotion");
    let wanted = fs::read(dir.join("channels/stable.json")).expect("read stable");

    fs::write(dir.join("channels/stable.json"), b"interrupted publish").expect("damage channel");
    assert_eq!(store.recover(&key).unwrap(), first.deployment_set_id);
    let restored = fs::read(dir.join("channels/stable.json")).expect("read restored");
    assert_eq!(restored, wanted);
    verify_release(&restored, &public).expect("restored channel remains trusted");

    fs::remove_dir_all(dir).ok();
}

/// The deployment-set IDs named by the journal, in generation order.
fn journal_ids(dir: &std::path::Path) -> Vec<String> {
    let mut names = fs::read_dir(dir.join("promotions"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
        .iter()
        .map(|name| {
            let id = name
                .split_once('-')
                .and_then(|(_, rest)| rest.strip_suffix(".json"))
                .expect("journal file name is <generation>-<set>.json");
            format!("sha256:{}", id)
        })
        .collect()
}

/// A second fleet composition, different from `two_hosts()` on both hosts.
fn changed_hosts() -> BTreeMap<String, ReleaseHostEntry> {
    [
        ("host-a".to_string(), host(PATH_C, 3, 'c')),
        ("host-b".to_string(), host(PATH_D, 4, 'd')),
    ]
    .into_iter()
    .collect()
}

#[test]
fn reverting_to_an_earlier_set_keeps_promote_and_recover_working() {
    let dir = tmpdir("aba");
    let (public, key) = keys();
    let store = ReleaseStore::new(&dir);
    let a = DeploymentSet::new(two_hosts()).id();
    let b = DeploymentSet::new(changed_hosts()).id();

    let first = store
        .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
        .expect("A");
    assert_eq!(first.status, PromotionStatus::Promoted);
    let second = store
        .promote(
            &request(changed_hosts(), Some(a.clone()), WHEN_2),
            "release-1",
            &key,
        )
        .expect("B");
    assert_eq!(second.status, PromotionStatus::Promoted);
    // The revert: exactly the set that was stable before B.
    let revert = request(two_hosts(), Some(b.clone()), WHEN_3);
    let third = store.promote(&revert, "release-1", &key).expect("A again");
    assert_eq!(third.status, PromotionStatus::Promoted);
    assert_eq!(third.generation, Some(3));
    assert_eq!(third.deployment_set_id.as_deref(), Some(a.as_str()));
    assert_eq!(
        third.previous_deployment_set_id.as_deref(),
        Some(b.as_str())
    );

    // The reverted release is what is served, byte for byte the original immutable file.
    let channel = fs::read(dir.join("channels/stable.json")).unwrap();
    let doc = verify_release(&channel, &public).expect("channel verifies");
    assert_eq!(doc.deployment_set_id, a);
    assert_eq!(
        channel,
        fs::read(dir.join(format!("releases/{}.json", a.trim_start_matches("sha256:")))).unwrap()
    );
    // The reused release keeps the parent it was first signed with; the journal is the history.
    assert_eq!(doc.parent_deployment_set_id, None);
    assert_eq!(journal_ids(&dir), vec![a.clone(), b.clone(), a.clone()]);

    // Nothing is wedged: a retry of the revert is idempotent, recovery works, and so does
    // every later promotion, including a second revert.
    let retry = store.promote(&revert, "release-1", &key).expect("retry");
    assert_eq!(retry.status, PromotionStatus::Unchanged);
    assert_eq!(retry.generation, Some(3));
    assert_eq!(store.recover(&key).unwrap(), Some(a.clone()));

    let c_hosts: BTreeMap<_, _> = [
        ("host-a".to_string(), host(PATH_D, 4, 'd')),
        ("host-b".to_string(), host(PATH_C, 3, 'c')),
    ]
    .into_iter()
    .collect();
    let c = DeploymentSet::new(c_hosts.clone()).id();
    let fourth = store
        .promote(
            &request(c_hosts, Some(a.clone()), "2026-08-12T09:00:00Z"),
            "release-1",
            &key,
        )
        .expect("a new set after the revert");
    assert_eq!(fourth.status, PromotionStatus::Promoted);
    assert_eq!(fourth.generation, Some(4));
    assert_eq!(
        fourth.previous_deployment_set_id.as_deref(),
        Some(a.as_str())
    );
    assert_eq!(store.recover(&key).unwrap(), Some(c.clone()));

    let fifth = store
        .promote(
            &request(two_hosts(), Some(c.clone()), "2026-08-12T10:00:00Z"),
            "release-1",
            &key,
        )
        .expect("A reverted to a second time");
    assert_eq!(fifth.status, PromotionStatus::Promoted);
    assert_eq!(fifth.generation, Some(5));
    assert_eq!(store.recover(&key).unwrap(), Some(a.clone()));
    assert_eq!(
        journal_ids(&dir),
        vec![a.clone(), b, a.clone(), c, a.clone()]
    );
    let channel = fs::read(dir.join("channels/stable.json")).unwrap();
    assert_eq!(
        verify_release(&channel, &public).unwrap().deployment_set_id,
        a
    );

    fs::remove_dir_all(dir).ok();
}

#[test]
fn one_host_flip_flopping_between_two_releases_keeps_promote_and_recover_working() {
    let dir = tmpdir("flip-flop");
    let (public, key) = keys();
    let store = ReleaseStore::new(&dir);
    let s1 = DeploymentSet::new(two_hosts()).id();

    let only_a = |path: &str, byte: u8, digit: char| {
        let mut r = request(
            [("host-a".to_string(), host(path, byte, digit))]
                .into_iter()
                .collect(),
            None,
            WHEN_2,
        );
        r.hosts.insert("host-a".to_string());
        r
    };

    store
        .promote(&request(two_hosts(), None, WHEN_1), "release-1", &key)
        .expect("v1 everywhere");
    // host-a v1 -> v2.
    let mut to_v2 = only_a(PATH_C, 3, 'c');
    to_v2.expected_base = Some(s1.clone());
    let v2 = store.promote(&to_v2, "release-1", &key).expect("v2");
    assert_eq!(v2.status, PromotionStatus::Promoted);
    let s2 = v2.deployment_set_id.clone().unwrap();
    assert_ne!(s1, s2);
    // host-a v2 -> v1: the composed set is byte-identical to the first one.
    let mut back_to_v1 = only_a(PATH_A, 1, 'a');
    back_to_v1.expected_base = Some(s2.clone());
    back_to_v1.published_at = WHEN_3.to_string();
    let v1 = store
        .promote(&back_to_v1, "release-1", &key)
        .expect("v1 again");
    assert_eq!(v1.status, PromotionStatus::Promoted);
    assert_eq!(v1.deployment_set_id.as_deref(), Some(s1.as_str()));
    assert_eq!(v1.previous_deployment_set_id.as_deref(), Some(s2.as_str()));

    let channel = fs::read(dir.join("channels/stable.json")).unwrap();
    let doc = verify_release(&channel, &public).unwrap();
    assert_eq!(doc.deployment_set_id, s1, "the reverted release is served");
    assert_eq!(
        doc.deployment_set.hosts["host-a"].planes["nixos"]
            .artifact
            .target,
        PATH_A
    );
    assert_eq!(journal_ids(&dir), vec![s1.clone(), s2.clone(), s1.clone()]);

    // The next promotion, on the other host, and recovery both still work.
    assert_eq!(store.recover(&key).unwrap(), Some(s1.clone()));
    let mut host_b = request(
        [("host-b".to_string(), host(PATH_D, 4, 'd'))]
            .into_iter()
            .collect(),
        Some(s1.clone()),
        "2026-08-12T09:00:00Z",
    );
    host_b.hosts.insert("host-b".to_string());
    let next = store.promote(&host_b, "release-1", &key).expect("next");
    assert_eq!(next.status, PromotionStatus::Promoted);
    assert_eq!(next.generation, Some(4));
    assert_eq!(
        next.previous_deployment_set_id.as_deref(),
        Some(s1.as_str())
    );
    assert_eq!(store.recover(&key).unwrap(), next.deployment_set_id);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn compatibility_is_based_on_system_and_store_daemon_not_determinate_branding() {
    let requirements = ArtifactRequirements {
        system: "x86_64-linux".to_string(),
        minimum_store_version: "2.35.0".to_string(),
    };

    requirements
        .check("x86_64-linux", "2.35.1")
        .expect("new enough upstream or Determinate daemon is compatible");
    assert!(requirements.check("aarch64-linux", "2.35.1").is_err());
    assert!(requirements.check("x86_64-linux", "2.34.9").is_err());
}

#[test]
fn invalid_candidate_is_terminally_rejected_without_a_release_or_journal() {
    let dir = tmpdir("rejected");
    let (_public, key) = keys();
    let store = ReleaseStore::new(&dir);
    let mut invalid = two_hosts();
    invalid
        .get_mut("host-a")
        .unwrap()
        .planes
        .get_mut("nixos")
        .unwrap()
        .artifact
        .provenance
        .source
        .revision = "moving-main".to_string();

    let outcome = store
        .promote(&request(invalid, None, WHEN_1), "release-1", &key)
        .expect("invalid work has a terminal outcome");
    assert_eq!(outcome.status, PromotionStatus::Rejected);
    assert!(!outcome.details.is_empty());
    assert_eq!(fs::read_dir(dir.join("releases")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(dir.join("promotions")).unwrap().count(), 0);

    fs::remove_dir_all(dir).ok();
}

#[test]
fn trusted_promote_boundary_writes_a_terminal_result_and_signed_channel() {
    let dir = tmpdir("promote-command");
    let (public, key) = keys();
    let targets = dir.join("targets.json");
    fs::write(&targets, serde_json::to_vec(&two_hosts()).unwrap()).expect("write targets");
    let mut secret = Vec::with_capacity(64);
    secret.extend_from_slice(&key.to_bytes());
    secret.extend_from_slice(&key.verifying_key().to_bytes());
    let key_file = dir.join("release.key");
    fs::write(&key_file, format!("release-1:{}", BASE64.encode(secret))).expect("write key");
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).expect("chmod key");
    let result_file = dir.join("terminal/request-17.json");
    fs::create_dir_all(result_file.parent().unwrap()).expect("create result directory");

    let result = promote(
        &PromoteArgs {
            targets_file: targets,
            origin: dir.join("origin"),
            expected_base: None,
            hosts: BTreeSet::new(),
            planes: BTreeSet::new(),
            signing_key_file: key_file.clone(),
            published_at: Some(WHEN_1.to_string()),
            request_id: "request-17".to_string(),
            result_file: result_file.clone(),
            allow_units: Vec::new(),
            rings: None,
        },
        0,
    )
    .expect("promote command");

    assert_eq!(result.outcome.status, PromotionStatus::Promoted);
    let terminal: serde_json::Value =
        serde_json::from_slice(&fs::read(&result_file).expect("read terminal result"))
            .expect("parse terminal result");
    assert_eq!(terminal["requestId"], "request-17");
    assert_eq!(terminal["outcome"]["status"], "promoted");
    let stable = fs::read(dir.join("origin/channels/stable.json")).expect("read channel");
    verify_release(&stable, &public).expect("channel verifies");

    fs::write(
        dir.join("origin/channels/stable.json"),
        b"simulated interrupted channel move",
    )
    .expect("damage channel");
    let recovered = recover(&RecoverArgs {
        origin: dir.join("origin"),
        signing_key_file: key_file,
    })
    .expect("recover command");
    assert_eq!(
        recovered.recovered_deployment_set_id,
        result.outcome.deployment_set_id
    );
    assert_eq!(
        fs::read(dir.join("origin/channels/stable.json")).expect("read repaired channel"),
        stable
    );

    fs::remove_dir_all(dir).ok();
}

struct OneFileFetcher {
    body: String,
    urls: RefCell<Vec<String>>,
}

impl Fetcher for OneFileFetcher {
    fn get(&self, url: &str) -> Result<String, String> {
        self.urls.borrow_mut().push(url.to_string());
        Ok(self.body.clone())
    }
}

#[test]
fn receiver_reads_v4_as_one_file_and_selects_the_exact_artifact() {
    let (public, key) = keys();
    let envelope = nixdeploy::release::sign_release(
        DeploymentSet::new(two_hosts()),
        None,
        WHEN_1.to_string(),
        "release-1",
        &key,
    )
    .expect("sign release");
    let fetcher = OneFileFetcher {
        body: String::from_utf8(envelope.canonical_bytes()).unwrap(),
        urls: RefCell::new(Vec::new()),
    };

    let target = nixdeploy::manifest::fetch_and_verify(
        &fetcher,
        "https://releases.example/channels/stable.json",
        &public,
        "host-a",
        "nixos",
    )
    .expect("select v4 target");
    assert_eq!(target.store_path, PATH_A);
    assert!(target.deployment_set_id.is_some());
    assert_eq!(
        target.artifact.unwrap().provenance.source.revision,
        "a".repeat(40)
    );
    assert_eq!(
        fetcher.urls.into_inner(),
        vec!["https://releases.example/channels/stable.json"],
        "v4 must never fetch a detached .sig sibling"
    );
}

#[test]
fn allow_units_are_part_of_the_signed_identity_and_absent_sets_keep_their_bytes() {
    // A set without exemptions is byte-identical to what it was before the field existed.
    let plain = DeploymentSet::new(two_hosts());
    assert!(
        !String::from_utf8(plain.canonical_bytes())
            .unwrap()
            .contains("allowUnits"),
        "an empty allowUnits must not be serialized"
    );

    let mut hosts = two_hosts();
    hosts
        .get_mut("host-a")
        .unwrap()
        .planes
        .get_mut("nixos")
        .unwrap()
        .allow_units = vec!["system.slice".to_string()];
    let allowed = DeploymentSet::new(hosts);
    assert_ne!(
        plain.id(),
        allowed.id(),
        "the exemption changes the signed identity"
    );
    assert!(String::from_utf8(allowed.canonical_bytes())
        .unwrap()
        .contains("\"allowUnits\":[\"system.slice\"]"));
    assert!(allowed.validate().is_empty(), "{:?}", allowed.validate());

    // Round trip through serde keeps it.
    let back: DeploymentSet = serde_json::from_slice(&allowed.canonical_bytes()).unwrap();
    assert_eq!(back, allowed);
}

#[test]
fn a_malformed_allow_unit_glob_is_refused_before_signing() {
    for bad in ["", "has space", "a;b", "k3s.service\n", "(x|y)"] {
        let mut hosts = two_hosts();
        hosts
            .get_mut("host-a")
            .unwrap()
            .planes
            .get_mut("nixos")
            .unwrap()
            .allow_units = vec![bad.to_string()];
        let problems = DeploymentSet::new(hosts).validate();
        assert!(
            problems.iter().any(|p| p.contains("allowUnits")),
            "{:?} must be refused, got {:?}",
            bad,
            problems
        );
    }
}

#[test]
fn promote_writes_allow_units_into_the_named_plane_only_and_refuses_unknown_ones() {
    use nixdeploy::promote::parse_args;
    let dir = tmpdir("allow-units");
    let (_public, key) = keys();
    let key_file = dir.join("key");
    fs::write(
        &key_file,
        format!("release-1:{}\n", BASE64.encode(key.to_bytes())),
    )
    .unwrap();
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
    let targets = dir.join("targets.json");
    fs::write(&targets, serde_json::to_vec(&two_hosts()).unwrap()).unwrap();
    let result_file = dir.join("result.json");

    let args = |allow: Vec<(String, String, Vec<String>)>| PromoteArgs {
        targets_file: targets.clone(),
        origin: dir.join("origin"),
        expected_base: None,
        hosts: BTreeSet::new(),
        planes: BTreeSet::new(),
        signing_key_file: key_file.clone(),
        published_at: Some(WHEN_1.to_string()),
        request_id: "request-allow".to_string(),
        result_file: result_file.clone(),
        allow_units: allow,
        rings: None,
    };

    // an unknown plane and a bad glob are usage errors and sign nothing
    assert!(promote(
        &args(vec![(
            "host-z".into(),
            "nixos".into(),
            vec!["k3s.service".into()]
        )]),
        0
    )
    .is_err());
    assert!(promote(
        &args(vec![("host-a".into(), "nixos".into(), vec!["a b".into()])]),
        0
    )
    .is_err());
    assert!(!dir.join("origin/channels/stable.json").exists());

    promote(
        &args(vec![(
            "host-a".into(),
            "nixos".into(),
            vec![
                "system.slice".into(),
                "k3s.service".into(),
                "k3s.service".into(),
            ],
        )]),
        0,
    )
    .expect("promote with an exemption");
    let stable: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("origin/channels/stable.json")).unwrap())
            .unwrap();
    let payload =
        String::from_utf8(BASE64.decode(stable["payload"].as_str().unwrap()).unwrap()).unwrap();
    let set: serde_json::Value = serde_json::from_str(&payload).unwrap();
    let hosts = &set["deploymentSet"]["hosts"];
    assert_eq!(
        hosts["host-a"]["planes"]["nixos"]["allowUnits"],
        serde_json::json!(["k3s.service", "system.slice"]),
        "sorted, deduplicated, on the named plane"
    );
    assert!(hosts["host-b"]["planes"]["nixos"]
        .get("allowUnits")
        .is_none());

    // the command line spelling
    let parsed = parse_args(
        &[
            "--targets",
            "t",
            "--origin",
            "o",
            "--expected-base",
            "none",
            "--signing-key-file",
            "k",
            "--result",
            "r",
            "--request-id",
            "x",
            "--allow-units",
            "h/nixos=a.service,b*",
        ]
        .map(String::from),
    );
    let parsed = parsed.expect("parse");
    assert_eq!(
        parsed.allow_units,
        vec![(
            "h".to_string(),
            "nixos".to_string(),
            vec!["a.service".to_string(), "b*".to_string()]
        )]
    );
    assert!(parse_args(&["--allow-units", "nonsense"].map(String::from)).is_err());

    fs::remove_dir_all(dir).ok();
}

#[test]
fn the_receiver_target_carries_the_signed_allow_units_of_its_own_plane() {
    let (public, key) = keys();
    let mut hosts = two_hosts();
    hosts
        .get_mut("host-a")
        .unwrap()
        .planes
        .get_mut("nixos")
        .unwrap()
        .allow_units = vec!["system.slice".to_string()];
    let envelope = nixdeploy::release::sign_release(
        DeploymentSet::new(hosts),
        None,
        WHEN_1.to_string(),
        "release-1",
        &key,
    )
    .expect("sign release");
    let fetcher = OneFileFetcher {
        body: String::from_utf8(envelope.canonical_bytes()).unwrap(),
        urls: RefCell::new(Vec::new()),
    };
    let select = |host: &str| {
        nixdeploy::manifest::fetch_and_verify(
            &fetcher,
            "https://r/stable.json",
            &public,
            host,
            "nixos",
        )
        .expect("select")
    };
    assert_eq!(
        select("host-a").allow_units,
        vec!["system.slice".to_string()]
    );
    assert!(
        select("host-b").allow_units.is_empty(),
        "another host's exemption never reaches this one"
    );
}
