//! Sizes a change against THIS machine's own store, without downloading or evaluating
//! anything -- the mechanism `README.md`'s "Why the receiver decides" section is about.
//!
//! A sender cannot size a change correctly: it would have to keep its own model of what
//! every managed machine's store currently holds, and that model is wrong exactly when it
//! matters (after an unclean run, a garbage collection, or a restore on the receiving
//! machine). So this module asks the machine's actual store what it already has, and asks
//! the substituter for `.narinfo` metadata -- never a NAR body -- for whatever is missing.
//! `NarSize` from that metadata is the true byte cost of fetching a path; nothing here ever
//! downloads a path just to measure it.
//!
//! `compute` and its two dependencies (`LocalStore`, `NarinfoSource`) are split into traits
//! so the closure-walk and byte-summing logic can be unit-tested against fakes, entirely
//! offline, without a real Nix store or network access -- the real implementations
//! (`NixStore`, `HttpNarinfoSource`) are thin; the arithmetic and walk order are what
//! actually needs to be right. The one thing in `HttpNarinfoSource` that is not thin is how
//! a configured substituter becomes a narinfo URL (`narinfo_url`): that is tested directly,
//! and end to end against a loopback HTTP server.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::process::Command;

use url::Url;

use crate::manifest::FETCH_TIMEOUT;

/// Nix's default store directory. Not configurable here: a receiver running a non-default
/// store directory is a genuinely unusual setup this crate does not claim to support, and
/// guessing at a knob nobody asked for would be exactly the kind of invented behaviour this
/// project avoids elsewhere.
pub const DEFAULT_STORE_DIR: &str = "/nix/store";

/// The two `.narinfo` fields this module actually needs. Everything else in a narinfo
/// (`URL`, `Compression`, `FileHash`, `Deriver`, `Sig`, ...) is either irrelevant to sizing
/// a change or is the publisher's/nix's own concern once activation actually fetches the
/// path, not this receiver's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Narinfo {
    pub nar_size: u64,
    /// Full store paths (already joined with the store directory), not bare basenames --
    /// see `parse_narinfo`.
    pub references: Vec<String>,
}

/// Answers "is this store path already present, valid, and (by the store's own invariant)
/// therefore complete down to its own references?" A store never holds a valid path whose
/// own dependencies are missing, so `compute` relies on this to prune the closure walk: once
/// a path is found present, nothing below it needs to be asked about at all.
pub trait LocalStore {
    fn is_present(&self, store_path: &str) -> Result<bool, DeltaError>;
}

/// Fetches `.narinfo` metadata for a store path that is NOT present locally. Implementations
/// must never fetch the NAR body itself -- see the module doc.
pub trait NarinfoSource {
    fn fetch(&self, store_path: &str) -> Result<Narinfo, DeltaError>;
}

/// The result of sizing a change: total new bytes, and which paths they came from.
///
/// `missing` is not reported anywhere -- `receive.rs` reads only `bytes`, and
/// `Outcome::Refused` deliberately carries a fixed, small payload (see `outcome.rs` on why
/// nothing per-run-variable belongs in a value a metrics sink turns into a series). It is
/// populated because the walk has the list in hand anyway, and it is what this module's own
/// tests assert the walk pruned correctly.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Delta {
    pub bytes: u64,
    pub missing: Vec<String>,
}

#[derive(Debug)]
pub enum DeltaError {
    LocalStoreQuery(String, String),
    NarinfoFetch(String, String),
    /// A narinfo that failed to parse. Always an error, NEVER treated as a zero-byte path --
    /// silently skipping an unparseable narinfo would let an arbitrarily large path through
    /// the ceiling check for free, which is precisely the failure a size ceiling exists to
    /// prevent.
    NarinfoParse(String, String),
}

impl fmt::Display for DeltaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeltaError::LocalStoreQuery(path, e) => {
                write!(f, "querying local store for {}: {}", path, e)
            }
            DeltaError::NarinfoFetch(path, e) => write!(f, "fetching narinfo for {}: {}", path, e),
            DeltaError::NarinfoParse(path, e) => write!(f, "parsing narinfo for {}: {}", path, e),
        }
    }
}

impl std::error::Error for DeltaError {}

/// Walks the closure of `target`, starting only from `target` itself -- never from a
/// separately-supplied reference list, because a local store that has never seen `target`
/// has no way to know its references without asking the substituter, which is exactly what
/// this function does for every path it finds missing.
///
/// A path already present locally is never descended into (see `LocalStore`'s doc): this is
/// what keeps the walk bounded by the NEW part of the closure, not the whole tree, on every
/// run after the first.
pub fn compute(
    target: &str,
    store: &dyn LocalStore,
    narinfo: &dyn NarinfoSource,
) -> Result<Delta, DeltaError> {
    let mut total: u64 = 0;
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();

    queue.push_back(target.to_string());
    seen.insert(target.to_string());

    while let Some(path) = queue.pop_front() {
        if store.is_present(&path)? {
            continue;
        }

        let info = narinfo.fetch(&path)?;
        // Saturating rather than panicking on overflow: a real closure will never approach
        // u64::MAX bytes, so this only ever fires on a corrupt/adversarial narinfo, and
        // saturating just guarantees such a thing reads as "way over ceiling" instead of
        // wrapping around to something that looks small.
        total = total.saturating_add(info.nar_size);
        missing.push(path.clone());

        for reference in info.references {
            if seen.insert(reference.clone()) {
                queue.push_back(reference);
            }
        }
    }

    Ok(Delta {
        bytes: total,
        missing,
    })
}

/// The one comparison `nixdeploy.receiver.maxInplaceDeltaBytes` exists for. `None` means no
/// ceiling -- see that option's doc in `modules/default.nix`: a deliberate "this machine is
/// large enough that size is not a survival question," not a placeholder for "not yet
/// tuned," so it must never cause a refusal.
pub fn exceeds_ceiling(bytes: u64, ceiling: Option<u64>) -> bool {
    ceiling.is_some_and(|limit| bytes > limit)
}

/// Queries the machine's OWN Nix store via the `nix` CLI. This is a query against the
/// store's database, not an evaluation and not a build -- no flake is loaded, nothing is
/// derived, nothing is fetched; it answers exactly one question, "is this path already
/// registered valid here."
pub struct NixStore {
    /// Absolute path or bare name of the `nix` binary to invoke -- see
    /// `ReceiverConfig::nix_binary` in `receive.rs`.
    pub nix_binary: String,
}

impl LocalStore for NixStore {
    fn is_present(&self, store_path: &str) -> Result<bool, DeltaError> {
        let output = Command::new(&self.nix_binary)
            .args([
                "--extra-experimental-features",
                "nix-command",
                "path-info",
                store_path,
            ])
            .output()
            .map_err(|e| DeltaError::LocalStoreQuery(store_path.to_string(), e.to_string()))?;
        classify_path_info(
            store_path,
            output.status.success(),
            &String::from_utf8_lossy(&output.stderr),
        )
        .map_err(|detail| DeltaError::LocalStoreQuery(store_path.to_string(), detail))
    }
}

/// A non-zero `nix path-info` result does not necessarily mean "absent". A stopped daemon,
/// locked store database, incompatible client, or broken config also exits non-zero. Treating
/// those failures as absence measures the whole closure as missing and can route an otherwise
/// healthy machine to destructive replacement. Absence is therefore recognised positively
/// from Nix's path-specific diagnostic; every other non-zero result is an error.
fn classify_path_info(store_path: &str, success: bool, stderr: &str) -> Result<bool, String> {
    if success {
        return Ok(true);
    }
    let names_the_path = stderr.contains(store_path);
    let says_absent = ABSENCE_PHRASES.iter().any(|phrase| stderr.contains(phrase));
    if names_the_path && says_absent {
        return Ok(false);
    }
    Err(format!(
        "`nix path-info` exited non-zero without saying the requested path is absent: {}",
        stderr.trim()
    ))
}

const ABSENCE_PHRASES: [&str; 2] = ["is not valid", "does not exist"];

/// Fetches `.narinfo` files over HTTP(S) from a fixed list of substituter base URLs, trying
/// each in order until one answers. The base URLs come from the SAME substituters this
/// machine's Nix is already configured to trust for everything else (see
/// `substituters_from_nix_config` in `receive.rs`) -- this module intentionally has no
/// substituter option of its own, because one already exists system-wide and duplicating it
/// here would just create a second place for the two to drift apart.
pub struct HttpNarinfoSource {
    pub substituters: Vec<String>,
    pub store_dir: String,
}

impl NarinfoSource for HttpNarinfoSource {
    fn fetch(&self, store_path: &str) -> Result<Narinfo, DeltaError> {
        let hash = store_hash(store_path, &self.store_dir).ok_or_else(|| {
            DeltaError::NarinfoParse(
                store_path.to_string(),
                format!(
                    "not a store path under {} -- cannot derive a narinfo hash from it",
                    self.store_dir
                ),
            )
        })?;

        // Every substituter's failure is kept, not only the last one's: the detail is what an
        // operator reads in the journal, and when the error text named only the final
        // substituter (cache.nixos.org, which never has a fleet path) the real cause -- the
        // first substituter's URL being malformed -- was invisible for days.
        let mut errors: Vec<String> = Vec::new();
        for base in &self.substituters {
            let url = match narinfo_url(base, hash) {
                Ok(url) => url,
                Err(detail) => {
                    errors.push(format!("{}: {}", base, detail));
                    continue;
                }
            };
            match ureq::get(&url).timeout(FETCH_TIMEOUT).call() {
                Ok(response) => {
                    let body = response
                        .into_string()
                        .map_err(|e| DeltaError::NarinfoFetch(url.clone(), e.to_string()))?;
                    return parse_narinfo(&body, &self.store_dir).map_err(|detail| {
                        DeltaError::NarinfoParse(store_path.to_string(), detail)
                    });
                }
                Err(ureq::Error::Status(code, _)) => {
                    errors.push(format!("{}: status code {}", url, code));
                }
                Err(e) => {
                    errors.push(format!("{}: {}", url, e));
                }
            }
        }

        Err(DeltaError::NarinfoFetch(
            store_path.to_string(),
            if errors.is_empty() {
                "no substituters configured".to_string()
            } else {
                errors.join("; ")
            },
        ))
    }
}

/// The URL of `<hash>.narinfo` under the substituter `base`.
///
/// A substituter in `nix.conf` is a Nix store URL, not a bare directory: Nix itself reads
/// its query parameters (`?priority=20`, `?trusted=1`, `?compression=zstd`, ...) as store
/// settings, and the fleet's mirrored hosts list `https://nix.cache.corbet.ch/fleet?priority=20`
/// first (`lib/nix-cache-endpoints.nix`). Appending `/<hash>.narinfo` to that string verbatim
/// asks for `.../fleet?priority=20/<hash>.narinfo` -- a path no cache serves -- so every
/// narinfo fetch 404ed and a receiver whose closure was not already local could never size
/// its delta, and therefore never converge. The base is parsed as a URL instead: its query and
/// fragment are Nix's own settings and are dropped, the path is kept (trailing slashes
/// trimmed), and the narinfo name is appended to the path.
///
/// Only `http` and `https` are fetched here. The other store URL kinds Nix accepts
/// (`daemon`, `file://`, `s3://`, `ssh://`, ...) cannot be reached over HTTP; they are
/// reported as such instead of being sent to the HTTP client to fail with an unrelated error.
fn narinfo_url(base: &str, hash: &str) -> Result<String, String> {
    let mut url = Url::parse(base).map_err(|e| format!("not a URL ({})", e))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "scheme {:?} is not fetched over HTTP, only http and https substituters are asked for a narinfo",
            url.scheme()
        ));
    }
    url.set_query(None);
    url.set_fragment(None);
    let path = format!("{}/{}.narinfo", url.path().trim_end_matches('/'), hash);
    url.set_path(&path);
    Ok(url.into())
}

/// Extracts the 32-character nix-base32 hash prefix a narinfo is named after, e.g.
/// `/nix/store/abcd...wxyz-hello-2.12` -> `abcd...wxyz`.
fn store_hash<'a>(store_path: &'a str, store_dir: &str) -> Option<&'a str> {
    let base = store_path.strip_prefix(store_dir)?;
    let base = base.strip_prefix('/')?;
    let (hash, _rest) = base.split_once('-')?;
    if hash.len() == 32 {
        Some(hash)
    } else {
        None
    }
}

/// Parses the subset of the narinfo text format this module needs. Narinfo is a flat
/// `Key: value` list, one per line -- see
/// <https://nixos.org/manual/nix/stable/protocols/tarball-fetcher.html> for the fuller
/// format; only `NarSize` and `References` matter here.
fn parse_narinfo(body: &str, store_dir: &str) -> Result<Narinfo, String> {
    let mut nar_size: Option<u64> = None;
    let mut references: Vec<String> = Vec::new();

    for line in body.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "NarSize" => {
                nar_size = Some(
                    value
                        .parse::<u64>()
                        .map_err(|e| format!("NarSize {:?}: {}", value, e))?,
                );
            }
            "References" => {
                references = value
                    .split_whitespace()
                    .map(|basename| format!("{}/{}", store_dir, basename))
                    .collect();
            }
            _ => {}
        }
    }

    // A leaf path legitimately has no References line at all -- that is not an error. A
    // missing NarSize is: every valid narinfo has one, so its absence means either a
    // truncated response or a substituter answering with something that is not actually a
    // narinfo, and treating that as "0 bytes" would defeat the ceiling entirely.
    let nar_size = nar_size.ok_or_else(|| "missing NarSize field".to_string())?;

    Ok(Narinfo {
        nar_size,
        references,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    struct FakeStore {
        present: HashSet<String>,
    }
    impl LocalStore for FakeStore {
        fn is_present(&self, store_path: &str) -> Result<bool, DeltaError> {
            Ok(self.present.contains(store_path))
        }
    }

    struct FakeNarinfo {
        info: HashMap<String, Narinfo>,
        // Records which paths were actually asked for, so a test can assert a present path
        // was never queried -- proving the "never download/fetch what you already have"
        // pruning actually happens, not just that the final byte total looks right.
        fetched: RefCell<Vec<String>>,
    }
    impl NarinfoSource for FakeNarinfo {
        fn fetch(&self, store_path: &str) -> Result<Narinfo, DeltaError> {
            self.fetched.borrow_mut().push(store_path.to_string());
            self.info.get(store_path).cloned().ok_or_else(|| {
                DeltaError::NarinfoFetch(store_path.to_string(), "no such fake path".into())
            })
        }
    }

    #[test]
    fn sums_only_missing_paths_and_prunes_present_subtrees() {
        // target -> dep_missing -> dep_of_missing (also missing)
        //        -> dep_present (already valid locally; its own reference must never be
        //           fetched, because a valid path's closure is always already complete)
        let target = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target";
        let dep_missing = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-missing";
        let dep_of_missing = "/nix/store/cccccccccccccccccccccccccccccccc-deeper";
        let dep_present = "/nix/store/dddddddddddddddddddddddddddddddd-present";
        let unreachable_below_present = "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-unreached";

        let store = FakeStore {
            present: [dep_present.to_string()].into_iter().collect(),
        };

        let mut info = HashMap::new();
        info.insert(
            target.to_string(),
            Narinfo {
                nar_size: 100,
                references: vec![dep_missing.to_string(), dep_present.to_string()],
            },
        );
        info.insert(
            dep_missing.to_string(),
            Narinfo {
                nar_size: 50,
                references: vec![dep_of_missing.to_string()],
            },
        );
        info.insert(
            dep_of_missing.to_string(),
            Narinfo {
                nar_size: 25,
                references: vec![],
            },
        );
        // Deliberately no entry for dep_present or unreachable_below_present: if the walk
        // ever tried to fetch either, FakeNarinfo::fetch would return an Err and fail the
        // test, since a present path must never be descended into.
        let _ = unreachable_below_present;

        let narinfo = FakeNarinfo {
            info,
            fetched: RefCell::new(Vec::new()),
        };

        let delta = compute(target, &store, &narinfo).expect("compute");
        assert_eq!(delta.bytes, 100 + 50 + 25);
        assert_eq!(
            delta.missing.len(),
            3,
            "want target + dep_missing + dep_of_missing, got {:?}",
            delta.missing
        );
        assert!(!narinfo.fetched.borrow().contains(&dep_present.to_string()));
    }

    #[test]
    fn already_present_target_costs_nothing() {
        let target = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target";
        let store = FakeStore {
            present: [target.to_string()].into_iter().collect(),
        };
        let narinfo = FakeNarinfo {
            info: HashMap::new(),
            fetched: RefCell::new(Vec::new()),
        };
        let delta = compute(target, &store, &narinfo).expect("compute");
        assert_eq!(delta.bytes, 0);
        assert!(delta.missing.is_empty());
    }

    #[test]
    fn narinfo_missing_narsize_is_an_error_not_zero() {
        let body = "StorePath: /nix/store/xxxx-name\nReferences: \n";
        let err = parse_narinfo(body, DEFAULT_STORE_DIR).unwrap_err();
        assert!(err.contains("NarSize"), "error was: {}", err);
    }

    #[test]
    fn narinfo_unparseable_narsize_is_an_error_not_zero() {
        let body = "NarSize: not-a-number\n";
        assert!(parse_narinfo(body, DEFAULT_STORE_DIR).is_err());
    }

    #[test]
    fn narinfo_references_join_store_dir() {
        let body = "NarSize: 10\nReferences: aaa-dep1 bbb-dep2\n";
        let info = parse_narinfo(body, "/nix/store").expect("parse");
        assert_eq!(
            info.references,
            vec![
                "/nix/store/aaa-dep1".to_string(),
                "/nix/store/bbb-dep2".to_string(),
            ]
        );
    }

    #[test]
    fn store_hash_extraction() {
        let path = "/nix/store/abcdefghijklmnopqrstuvwxyz012345-hello-2.12";
        assert_eq!(
            store_hash(path, DEFAULT_STORE_DIR),
            Some("abcdefghijklmnopqrstuvwxyz012345")
        );
        assert_eq!(store_hash("/not/the/store/dir-x", DEFAULT_STORE_DIR), None);
    }

    #[test]
    fn local_store_query_fails_closed_when_nix_could_not_answer() {
        let path = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target";
        assert_eq!(classify_path_info(path, true, ""), Ok(true));
        assert_eq!(
            classify_path_info(path, false, &format!("error: path '{}' is not valid", path)),
            Ok(false)
        );
        assert_eq!(
            classify_path_info(
                path,
                false,
                &format!("error: path '{}' does not exist", path)
            ),
            Ok(false)
        );

        for stderr in [
            "error: cannot connect to socket at '/nix/var/nix/daemon-socket/socket': No such file or directory",
            "error: SQLite database '/nix/var/nix/db/db.sqlite' is busy",
            "error: unrecognised flag '--extra-experimental-features'",
            "",
        ] {
            assert!(classify_path_info(path, false, stderr).is_err(), "{stderr:?}");
        }
        assert!(classify_path_info(
            path,
            false,
            "error: file '/etc/nix/extra.conf' does not exist"
        )
        .is_err());
    }

    const HASH: &str = "abcdefghijklmnopqrstuvwxyz012345";

    #[test]
    fn narinfo_url_drops_the_nix_query_of_the_substituter() {
        // The exact string a mirrored host lists first (lib/nix-cache-endpoints.nix).
        assert_eq!(
            narinfo_url("https://nix.cache.corbet.ch/fleet?priority=20", HASH).unwrap(),
            format!("https://nix.cache.corbet.ch/fleet/{HASH}.narinfo")
        );
        assert_eq!(
            narinfo_url(
                "https://c.example/fleet?priority=20&trusted=1&compression=zstd",
                HASH
            )
            .unwrap(),
            format!("https://c.example/fleet/{HASH}.narinfo")
        );
        // A query on a trailing-slash base, and a fragment, go the same way.
        assert_eq!(
            narinfo_url("https://c.example/fleet/?priority=20#frag", HASH).unwrap(),
            format!("https://c.example/fleet/{HASH}.narinfo")
        );
    }

    #[test]
    fn narinfo_url_keeps_plain_and_trailing_slash_bases_as_before() {
        assert_eq!(
            narinfo_url("https://c.example/fleet", HASH).unwrap(),
            format!("https://c.example/fleet/{HASH}.narinfo")
        );
        assert_eq!(
            narinfo_url("https://c.example/fleet/", HASH).unwrap(),
            format!("https://c.example/fleet/{HASH}.narinfo")
        );
        assert_eq!(
            narinfo_url("https://c.example/fleet//", HASH).unwrap(),
            format!("https://c.example/fleet/{HASH}.narinfo")
        );
        // The bare host, with and without the root slash (cache.nixos.org is listed both ways
        // on the fleet's hosts).
        for base in ["https://cache.nixos.org", "https://cache.nixos.org/"] {
            assert_eq!(
                narinfo_url(base, HASH).unwrap(),
                format!("https://cache.nixos.org/{HASH}.narinfo"),
                "{base}"
            );
        }
        // A nested path and a port survive untouched.
        assert_eq!(
            narinfo_url("http://10.0.0.1:8080/a/b", HASH).unwrap(),
            format!("http://10.0.0.1:8080/a/b/{HASH}.narinfo")
        );
    }

    #[test]
    fn narinfo_url_refuses_what_is_not_an_http_substituter() {
        for base in [
            "daemon",
            "",
            "file:///var/cache/nix",
            "s3://bucket?region=eu",
            "ssh-ng://root@host",
            "not a url",
        ] {
            assert!(narinfo_url(base, HASH).is_err(), "{base:?}");
        }
    }

    /// Serves `GET /<path>` with `body` for exactly one path and 404 for everything else, for
    /// `connections` connections, recording each request target. Std-only on purpose: the
    /// point is the bytes the real HTTP client sends, not a fake of the client.
    fn serve_one_narinfo(
        connections: usize,
        path: String,
        body: String,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        std::thread::spawn(move || {
            for _ in 0..connections {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut request_line = String::new();
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                // Drain the headers so the client sees a clean exchange.
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line == "\r\n" => break,
                        Ok(_) => {}
                    }
                }
                let target = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                record.lock().expect("lock").push(target.clone());
                let response = if target == path {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (addr, seen)
    }

    #[test]
    fn a_substituter_with_a_priority_query_is_asked_for_the_clean_narinfo_path() {
        let target = format!("/nix/store/{HASH}-nixos-system-host");
        let (addr, seen) = serve_one_narinfo(
            1,
            format!("/fleet/{HASH}.narinfo"),
            "StorePath: x\nNarSize: 4242\nReferences: \n".to_string(),
        );
        let source = HttpNarinfoSource {
            substituters: vec![format!("http://{addr}/fleet?priority=20")],
            store_dir: DEFAULT_STORE_DIR.to_string(),
        };
        let info = source
            .fetch(&target)
            .expect("fetch through the query-carrying substituter");
        assert_eq!(info.nar_size, 4242);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [format!("/fleet/{HASH}.narinfo")]
        );
    }

    #[test]
    fn a_failed_fetch_names_every_substituter_not_only_the_last() {
        let target = format!("/nix/store/{HASH}-nixos-system-host");
        // Nothing is served at the asked path: both answer 404.
        let (first, _) = serve_one_narinfo(1, "/nothing".to_string(), String::new());
        let (second, _) = serve_one_narinfo(1, "/nothing".to_string(), String::new());
        let source = HttpNarinfoSource {
            substituters: vec![
                format!("http://{first}/fleet?priority=20"),
                "daemon".to_string(),
                format!("http://{second}"),
            ],
            store_dir: DEFAULT_STORE_DIR.to_string(),
        };
        let err = source.fetch(&target).unwrap_err().to_string();
        assert!(
            err.contains(&format!(
                "http://{first}/fleet/{HASH}.narinfo: status code 404"
            )),
            "{err}"
        );
        assert!(err.contains("daemon: not a URL"), "{err}");
        assert!(
            err.contains(&format!("http://{second}/{HASH}.narinfo: status code 404")),
            "{err}"
        );
        assert!(
            !err.contains("priority=20"),
            "the Nix query must not reach the request: {err}"
        );
    }

    #[test]
    fn ceiling_comparison() {
        assert!(
            !exceeds_ceiling(1_000_000, None),
            "no ceiling never refuses"
        );
        assert!(
            !exceeds_ceiling(100, Some(100)),
            "exactly at the ceiling is not over it"
        );
        assert!(exceeds_ceiling(101, Some(100)));
    }
}
