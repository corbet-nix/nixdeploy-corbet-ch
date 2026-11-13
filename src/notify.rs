//! `nixdeploy notify`: the fan-out side of the event channel.
//!
//! One process per site watches the signed channel file the publication already writes and
//! serves it to every receiver that holds a subscription. It holds **no key, no state and no
//! authority**: the bytes it sends are the publisher's, unmodified, and a receiver that acts
//! on them has verified the publisher's signature itself. A compromised notifier can withhold
//! an event or send an old signed one; it cannot make any machine run a closure the release
//! key did not sign. That is the whole reason this is allowed to be a plain read-only socket
//! server next to the cache front instead of another credential-bearing service.
//!
//! The protocol is Server-Sent Events over HTTP/1.1: a long-lived response, one `data:` block
//! carrying the current signed envelope when a subscriber connects, the same block whenever
//! the file changes, and a comment line as a heartbeat. SSE is chosen because it is the
//! smallest thing that is genuinely event-driven and can be read by the receiver's existing
//! synchronous HTTP client -- no second runtime, no broker, no new protocol library.
//!
//! Why a local stat loop instead of inotify: the file is on the same filesystem as the
//! process, the loop costs one `stat` per second regardless of fleet size, and it cannot miss
//! a change that a rename-based atomic write would hide from a path watcher. No network
//! request is made by this thread.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use sha2::{Digest, Sha256};

/// What the notifier serves, and how often it looks.
pub struct Options {
    /// Directory the publication writes into (the origin's `channels/` parent).
    pub dir: PathBuf,
    /// File inside `dir` that is the channel. Relative, so the same option works when the
    /// directory is a mount point in a pod and a path on a host.
    pub file: String,
    /// Silence on a subscription is indistinguishable from a dead connection without this.
    /// The receiver's watchdog is three times this value.
    pub heartbeat: Duration,
    /// Local stat interval. Not a network poll: it never leaves the machine.
    pub poll: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("."),
            file: "stable.json".to_string(),
            heartbeat: Duration::from_secs(15),
            poll: Duration::from_secs(1),
        }
    }
}

/// One immutable view of the channel. `version` changes only when the bytes change, so a
/// subscriber that has sent `version` can be skipped without comparing bodies again.
#[derive(Clone)]
struct Snapshot {
    version: u64,
    bytes: Vec<u8>,
    digest: String,
}

impl Snapshot {
    fn empty() -> Self {
        Self {
            version: 0,
            bytes: Vec::new(),
            digest: String::new(),
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{}", hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
fn now_unix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Binds `addr` and returns the listener, so a caller (and a test) can learn the actual port
/// when `:0` was requested. The serving itself is [`serve`].
pub fn bind(addr: &str) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr)
}

/// Serves forever. Acceptance is one thread per subscriber: a site is tens to a few hundred
/// receivers, and a thread per idle response is cheaper to reason about than a poll loop that
/// must never miss a write. A subscriber that stops reading is bounded by its write timeout
/// and its thread exits; the broadcast never waits for it.
pub fn serve(listener: TcpListener, options: Options) {
    let shared = Arc::new((Mutex::new(Snapshot::empty()), Condvar::new()));
    let heartbeat = options.heartbeat;
    let watcher = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || watch_file(shared, options))
    };
    // The watcher never returns; joining is not part of the contract, but keeping the handle
    // named documents that it is one thread, not a detached surprise.
    let _watcher = watcher;

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            let _ = handle(stream, shared, heartbeat);
        });
    }
}

fn watch_file(shared: Arc<(Mutex<Snapshot>, Condvar)>, options: Options) {
    let path = options.dir.join(&options.file);
    let mut version = 0u64;
    loop {
        let bytes = fs::read(&path);
        let Ok(bytes) = bytes else {
            thread::sleep(options.poll);
            continue;
        };
        let new_digest = digest(&bytes);
        let mut state = shared.0.lock().expect("notify state poisoned");
        if new_digest != state.digest {
            version += 1;
            *state = Snapshot {
                version,
                bytes,
                digest: new_digest,
            };
            // Wake every subscriber: they all send the new bytes.
            shared.1.notify_all();
        }
        drop(state);
        thread::sleep(options.poll);
    }
}

fn handle(
    mut stream: TcpStream,
    shared: Arc<(Mutex<Snapshot>, Condvar)>,
    heartbeat: Duration,
) -> std::io::Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    stream.set_nodelay(true)?;

    let mut request = [0u8; 4096];
    let mut seen = 0usize;
    // Read only enough of the request to know the method and path; a subscriber sends no body.
    loop {
        if seen == request.len() {
            break;
        }
        let n = stream.read(&mut request[seen..])?;
        if n == 0 {
            break;
        }
        seen += n;
        if request[..seen].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&request[..seen]);
    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    if method != "GET" {
        return respond_error(&mut stream, 405, "method not allowed");
    }
    if path == "/healthz" {
        let state = shared.0.lock().expect("notify state poisoned");
        let body = format!(
            "{{\"version\":{},\"digest\":\"{}\"}}\n",
            state.version, state.digest
        );
        drop(state);
        return respond(&mut stream, 200, "application/json", body.as_bytes());
    }
    if path != "/events" && !path.starts_with("/events?") {
        return respond_error(&mut stream, 404, "not found");
    }

    stream.write_all(
        b"HTTP/1.1 200 OK\r\n\
          Content-Type: text/event-stream\r\n\
          Cache-Control: no-store\r\n\
          Connection: keep-alive\r\n\
          X-Accel-Buffering: no\r\n\
          \r\n",
    )?;
    // A subscriber that connects to a channel that has never been written gets an empty
    // stream (heartbeats only) rather than an error: "there is no publication yet" is not a
    // failure of the channel.
    let mut sent_version = 0u64;
    loop {
        let (snapshot, timed_out) = {
            let (lock, cvar) = &*shared;
            let state = lock.lock().expect("notify state poisoned");
            if state.version != sent_version {
                (Some(state.clone()), false)
            } else {
                let (state, timeout) = cvar
                    .wait_timeout(state, heartbeat)
                    .expect("notify state poisoned");
                if state.version != sent_version {
                    (Some(state.clone()), false)
                } else {
                    (None, timeout.timed_out())
                }
            }
        };
        match snapshot {
            Some(snapshot) => {
                write_event(&mut stream, &snapshot)?;
                sent_version = snapshot.version;
            }
            None if timed_out => {
                stream.write_all(b": keepalive\n\n")?;
                stream.flush()?;
            }
            None => {}
        }
    }
}

fn write_event(stream: &mut TcpStream, snapshot: &Snapshot) -> std::io::Result<()> {
    // Every byte the publication wrote, line by line, because SSE data is newline-delimited
    // and a `data:` prefix must be on each line. The receiver joins them back with `\n`; it
    // does not need byte identity, because it verifies the signature over the payload it
    // decodes, not over the envelope's whitespace.
    stream.write_all(b"event: head\n")?;
    stream.write_all(format!("id: {}\n", snapshot.version).as_bytes())?;
    for line in snapshot.bytes.split(|b| *b == b'\n') {
        stream.write_all(b"data: ")?;
        stream.write_all(line)?;
        stream.write_all(b"\n")?;
    }
    stream.write_all(b"\n")?;
    stream.flush()
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    stream.write_all(
        format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status,
            reason,
            content_type,
            body.len()
        )
        .as_bytes(),
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn respond_error(stream: &mut TcpStream, status: u16, message: &str) -> std::io::Result<()> {
    respond(
        stream,
        status,
        "text/plain",
        format!("{}\n", message).as_bytes(),
    )
}

/// Parses the arguments of `nixdeploy notify`. Kept here so `main.rs` stays a dispatcher.
pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let value = |i: usize| -> Result<&str, String> {
            args.get(i + 1)
                .map(|s| s.as_str())
                .ok_or_else(|| format!("{} needs a value", flag))
        };
        match flag {
            "--dir" => {
                options.dir = PathBuf::from(value(i)?);
                i += 2;
            }
            "--file" => {
                options.file = value(i)?.to_string();
                i += 2;
            }
            "--listen" => {
                // Validated by parse_listen/bind; checked here so a trailing flag is an error
                // rather than a silent fall back to the default address.
                let _ = value(i)?;
                i += 2;
            }
            "--heartbeat" => {
                options.heartbeat = Duration::from_secs(
                    value(i)?
                        .parse()
                        .map_err(|_| "--heartbeat needs seconds".to_string())?,
                );
                i += 2;
            }
            "--poll-ms" => {
                options.poll = Duration::from_millis(
                    value(i)?
                        .parse()
                        .map_err(|_| "--poll-ms needs milliseconds".to_string())?,
                );
                i += 2;
            }
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument {:?}", other)),
        }
    }
    Ok(options)
}

/// Extracts `--listen` separately because it is not part of `Options` (the bind happens
/// before serving, and a test may pass its own listener).
pub fn parse_listen(args: &[String]) -> String {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--listen" {
            if let Some(value) = args.get(i + 1) {
                return value.clone();
            }
        }
        i += 1;
    }
    "127.0.0.1:9119".to_string()
}

pub const USAGE: &str = "\
nixdeploy notify --dir DIR [--file stable.json] [--listen ADDR] [--heartbeat SECONDS] [--poll-ms N]

  Serves the signed channel to subscribers as Server-Sent Events.

  GET /events   the current signed envelope on connect, then one event per change;
                `: keepalive` every --heartbeat seconds of silence
  GET /healthz  the current version and digest (for a probe)

  Reads --file under --dir once per --poll-ms (a local stat/read, never a network
  request) and sends the file's bytes unchanged. It holds no key: subscribers
  verify the publisher's signature themselves, so a wrong or withheld event
  cannot cause a wrong activation.";

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nixdeploy-notify-{}-{}-{}",
            name,
            std::process::id(),
            now_unix()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn read_block(reader: &mut BufReader<TcpStream>) -> Vec<String> {
        let mut block = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read event line");
            assert!(n > 0, "stream ended before a complete block");
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            if line.is_empty() {
                return block;
            }
            block.push(line);
        }
    }

    /// Reads blocks until one carries the `expected` line, and returns it. The stream interleaves
    /// event blocks with `: keepalive` heartbeats, and a rewrite of the watched file is not
    /// atomic, so "the next block after the write" is whichever of those the scheduler delivers
    /// first: on a loaded machine (six CI slots building at once) a heartbeat or a torn read
    /// arrived before the new head and `two_subscribers_both_receive_every_change` failed 11
    /// times in 400 contended runs. Waiting for the awaited event is the contract the tests mean.
    fn read_until(reader: &mut BufReader<TcpStream>, expected: &str) -> Vec<String> {
        let mut seen = Vec::new();
        for _ in 0..200 {
            let block = read_block(reader);
            if block.iter().any(|l| l == expected) {
                return block;
            }
            seen.push(block);
        }
        panic!("no block carried {:?}; saw {:?}", expected, seen);
    }

    fn connect(addr: std::net::SocketAddr, path: &str) -> BufReader<TcpStream> {
        let mut stream = TcpStream::connect(addr).expect("connect");
        // A missing event is a failed test, not a hung one (the clone below shares the socket).
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("read timeout");
        stream
            .write_all(format!("GET {} HTTP/1.1\r\nHost: t\r\n\r\n", path).as_bytes())
            .expect("write request");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        // consume response headers
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header");
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        reader
    }

    #[test]
    fn a_subscriber_receives_the_current_head_on_connect_and_each_change() {
        let dir = tempdir("serve");
        fs::write(dir.join("stable.json"), b"{\"first\":true}\n").expect("write channel");
        let listener = bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let options = Options {
            dir: dir.clone(),
            heartbeat: Duration::from_millis(200),
            poll: Duration::from_millis(20),
            ..Options::default()
        };
        thread::spawn(move || serve(listener, options));
        // Let the watcher take its first snapshot before the subscriber connects, so the test
        // exercises the "current head on connect" path rather than a race with the first read.
        thread::sleep(Duration::from_millis(120));

        let mut reader = connect(addr, "/events");
        let block = read_block(&mut reader);
        assert_eq!(block[0], "event: head");
        assert!(
            block.iter().any(|l| l == "data: {\"first\":true}"),
            "{:?}",
            block
        );

        fs::write(dir.join("stable.json"), b"{\"second\":true}\n").expect("rewrite channel");
        let block = read_until(&mut reader, "data: {\"second\":true}");
        assert_eq!(block[0], "event: head");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_subscribers_both_receive_every_change() {
        let dir = tempdir("fanout");
        fs::write(dir.join("stable.json"), b"{\"a\":1}\n").expect("write channel");
        let listener = bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let options = Options {
            dir: dir.clone(),
            heartbeat: Duration::from_millis(200),
            poll: Duration::from_millis(20),
            ..Options::default()
        };
        thread::spawn(move || serve(listener, options));
        thread::sleep(Duration::from_millis(120));

        let mut one = connect(addr, "/events");
        let mut two = connect(addr, "/events");
        assert!(read_block(&mut one).iter().any(|l| l == "data: {\"a\":1}"));
        assert!(read_block(&mut two).iter().any(|l| l == "data: {\"a\":1}"));

        fs::write(dir.join("stable.json"), b"{\"b\":2}\n").expect("rewrite channel");
        read_until(&mut one, "data: {\"b\":2}");
        read_until(&mut two, "data: {\"b\":2}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_silent_channel_sends_heartbeats_so_a_dead_link_is_detectable() {
        let dir = tempdir("heartbeat");
        fs::write(dir.join("stable.json"), b"{\"only\":1}\n").expect("write channel");
        let listener = bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let options = Options {
            dir: dir.clone(),
            heartbeat: Duration::from_millis(80),
            poll: Duration::from_millis(20),
            ..Options::default()
        };
        thread::spawn(move || serve(listener, options));
        thread::sleep(Duration::from_millis(120));
        let mut reader = connect(addr, "/events");
        let _ = read_block(&mut reader);
        let block = read_block(&mut reader);
        assert_eq!(block, vec![": keepalive".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn healthz_reports_the_current_digest_and_unknown_paths_are_404() {
        let dir = tempdir("health");
        fs::write(dir.join("stable.json"), b"{\"x\":1}\n").expect("write channel");
        let listener = bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let watched = dir.clone();
        thread::spawn(move || {
            serve(
                listener,
                Options {
                    dir: watched,
                    heartbeat: Duration::from_millis(200),
                    poll: Duration::from_millis(20),
                    ..Options::default()
                },
            )
        });
        thread::sleep(Duration::from_millis(120));
        let mut reader = connect(addr, "/healthz");
        let mut line = String::new();
        reader.read_line(&mut line).expect("read body");
        let value: serde_json::Value = serde_json::from_str(line.trim()).expect("json body");
        assert_eq!(value["version"], 1);
        assert!(value["digest"].as_str().unwrap().starts_with("sha256:"));
        let mut raw = TcpStream::connect(addr).expect("connect");
        raw.write_all(b"GET /nope HTTP/1.1\r\nHost: t\r\n\r\n")
            .expect("write request");
        let mut reader = BufReader::new(raw);
        let mut first = String::new();
        reader.read_line(&mut first).expect("read status");
        assert!(first.contains("404"), "{}", first);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_channel_file_is_heartbeats_not_an_error() {
        let dir = tempdir("empty");
        let listener = bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let watched = dir.clone();
        thread::spawn(move || {
            serve(
                listener,
                Options {
                    dir: watched,
                    heartbeat: Duration::from_millis(80),
                    poll: Duration::from_millis(20),
                    ..Options::default()
                },
            )
        });
        let mut reader = connect(addr, "/events");
        let block = read_block(&mut reader);
        assert_eq!(block, vec![": keepalive".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }
}
