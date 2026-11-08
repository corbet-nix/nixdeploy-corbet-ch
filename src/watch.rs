//! `nixdeploy watch`: the subscriber side of the event channel.
//!
//! One long-lived process per machine holds an SSE subscription to the site's notifier and
//! runs the ordinary receiver pipeline whenever the signed channel changes. It is the same
//! `receive` code, not a second implementation: the event is a doorbell, and every decision
//! is still made against a freshly fetched and verified signed pointer (`receive.rs`).
//!
//! Two properties are load-bearing:
//!
//! 1. **The channel is not the floor.** A stream that cannot be held, or that ends, is
//!    followed by one recovery read of the signed pointer (the same `receive` run) and an
//!    exponential backoff before reconnecting. A node whose notifier is gone therefore still
//!    converges, at a bounded delay, with no timer configured anywhere. This is `design.md`'s
//!    "push is an accelerator, pull is the floor" with the accelerator made the normal path.
//! 2. **Nothing from the stream is trusted.** The event body is logged and otherwise ignored;
//!    the run that follows fetches the pointer itself and verifies the release signature. A
//!    notifier that lies cannot make this machine activate anything unsigned.
//!
//! The read timeout is deliberately shorter than the notifier's heartbeat interval times
//! three: a silently dead TCP connection (no FIN, no RST) is indistinguishable from an idle
//! one without it, and "idle" is the normal state of this channel.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

use crate::receive;

/// Maximum bytes accepted for one event. The pointer is a few KiB; a broken or hostile
/// server must not be able to grow this process without bound.
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// The notifier's heartbeat is 15 s in the shipped deployment. Three missed beats is a dead
/// link, not a slow one.
pub const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Reconnect backoff: 1 s doubling to 60 s. A channel that is down for an hour costs one
/// head read per minute, which is the bounded price of having no timer at all.
pub const BACKOFF_START: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// A parsed SSE event: the assembled `data` lines. `event`/`id` are not used for decisions but
/// keep the parser honest about the protocol.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub event: String,
    pub id: String,
    pub data: String,
}

/// Feeds one SSE line into a partially built event. Returns `Some(event)` when a blank line
/// completes it; `None` while it is still being assembled or when the line is a comment.
///
/// This is a free function so the wire format can be tested without a socket, which is the
/// part that would otherwise only be exercised by a live notifier.
pub fn feed(line: &str, current: &mut Event) -> Option<Event> {
    if line.is_empty() {
        if current.data.is_empty() {
            // An event with no data is not an event (SSE ignores it). Heartbeats arrive as
            // comments and never reach here.
            *current = Event::default();
            return None;
        }
        let done = std::mem::take(current);
        return Some(done);
    }
    if line.starts_with(':') {
        // Comment, including `: keepalive`.
        return None;
    }
    let (field, value) = match line.split_once(':') {
        Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
        None => (line, ""),
    };
    match field {
        "data" => {
            if !current.data.is_empty() {
                current.data.push('\n');
            }
            current.data.push_str(value);
        }
        "event" => current.event = value.to_string(),
        "id" => current.id = value.to_string(),
        // `retry:` and unknown fields are deliberately ignored: the backoff is this file's
        // policy, not the server's.
        _ => {}
    }
    None
}

/// Reads one subscription to its end, calling `on_event` for every complete event.
///
/// Returns `(connected, result)`: whether a stream was established at all, and `Ok(())` on a
/// clean end of stream / an error for anything else. Both endings mean "reconnect"; the
/// `connected` flag is what tells the caller whether the backoff may start over. A channel
/// that accepts a connection and then drops it after a week must not resume at the ceiling a
/// previous outage left it at.
fn subscribe_once(url: &str, mut on_event: impl FnMut(&Event)) -> (bool, Result<(), String>) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(READ_TIMEOUT)
        .build();
    let response = match agent.get(url).set("accept", "text/event-stream").call() {
        Ok(response) => response,
        Err(error) => return (false, Err(format!("subscribing to {}: {}", url, error))),
    };
    if response.status() != 200 {
        return (
            false,
            Err(format!(
                "subscribing to {}: status {}",
                url,
                response.status()
            )),
        );
    }
    let mut reader = BufReader::new(response.into_reader());
    let mut current = Event::default();
    let mut line = String::new();
    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(error) => return (true, Err(format!("reading {}: {}", url, error))),
        };
        if n == 0 {
            return (true, Ok(()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if current.data.len() + trimmed.len() > MAX_EVENT_BYTES {
            return (
                true,
                Err(format!(
                    "event from {} exceeds {} bytes; reconnecting",
                    url, MAX_EVENT_BYTES
                )),
            );
        }
        if let Some(event) = feed(trimmed, &mut current) {
            on_event(&event);
        }
    }
}

/// Runs the receiver once and prints its outcome in the journal. The watcher does not
/// interpret the outcome: `receive` already reports, gates and rolls back by itself.
fn run_receiver(config_path: &Path) {
    let outcome = receive::run(config_path);
    match serde_json::to_string(&outcome) {
        Ok(json) => println!("nixdeploy watch: {}", json),
        Err(_) => println!("nixdeploy watch: outcome {:?}", outcome),
    }
}

/// The whole watcher. Never returns: a config that cannot be read is retried, because a
/// transient read error at boot must not leave the machine without a trigger.
pub fn run(config_path: &Path) -> ! {
    let mut announced = false;
    let mut backoff = BACKOFF_START;
    loop {
        let url = match receive::load_config(config_path) {
            Ok(cfg) => match cfg.notify.as_ref() {
                Some(notify) => notify.url.clone(),
                None => {
                    eprintln!(
                        "nixdeploy watch: {} has no notify.url; a watcher needs a channel to \
                         subscribe to (use `nixdeploy receive` for a timer-driven receiver)",
                        config_path.display()
                    );
                    std::process::exit(64);
                }
            },
            Err(detail) => {
                eprintln!(
                    "nixdeploy watch: reading {}: {}; retrying in {:?}",
                    config_path.display(),
                    detail,
                    backoff
                );
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };
        if !announced {
            println!("nixdeploy watch: subscribing to {}", url);
            announced = true;
        }
        let started = std::time::Instant::now();
        let (connected, result) = subscribe_once(&url, |event| {
            // The body is evidence that something changed, never authority: the run below
            // re-reads and verifies the signed pointer. Its size is logged because a sudden
            // change there is the first symptom of a publisher writing the wrong file.
            println!(
                "nixdeploy watch: channel event ({} bytes) after {:?}; converging",
                event.data.len(),
                started.elapsed()
            );
            run_receiver(config_path);
        });
        match result {
            Ok(()) => eprintln!("nixdeploy watch: the subscription ended; re-reading the head"),
            Err(detail) => eprintln!("nixdeploy watch: {}; re-reading the head", detail),
        }
        // The pull floor: one verified read after every lost subscription, before the wait.
        // When the notifier is up again its first event triggers a run anyway; this read is
        // what keeps a machine converging while it is not.
        run_receiver(config_path);
        // A stream that was actually established and held for a while resets the backoff: the
        // wait is for a channel that cannot be reached, not a penalty carried by a machine that
        // reconnects once a week. A server that accepts and immediately closes is NOT a healthy
        // channel, so that case keeps doubling (otherwise a broken notifier would be hit once a
        // second forever).
        let held = connected && started.elapsed() >= Duration::from_secs(30);
        backoff = if held {
            BACKOFF_START
        } else {
            (backoff * 2).min(BACKOFF_MAX)
        };
        std::thread::sleep(backoff);
    }
}

pub const USAGE: &str = "\
nixdeploy watch -config PATH

  Holds a subscription to the signed-head event channel named by `notify.url` in
  the receiver config and runs the ordinary receive pipeline on every event.

  No timer is required. A subscription that cannot be held, or that ends, is
  followed by one verified read of the signed pointer and an exponential backoff
  (1 s .. 60 s) before reconnecting.";

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(stream: &str) -> Vec<Event> {
        let mut events = Vec::new();
        let mut current = Event::default();
        for line in stream.split('\n') {
            if let Some(event) = feed(line, &mut current) {
                events.push(event);
            }
        }
        events
    }

    #[test]
    fn a_multiline_data_block_is_one_event() {
        let events = collect("event: head\nid: 7\ndata: {\"a\":\ndata: 1}\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "head");
        assert_eq!(events[0].id, "7");
        assert_eq!(events[0].data, "{\"a\":\n1}");
    }

    #[test]
    fn heartbeats_and_comments_do_not_complete_an_event() {
        let events = collect(": keepalive\n\n: keepalive\n\n");
        assert!(events.is_empty());
    }

    #[test]
    fn a_blank_line_without_data_is_ignored() {
        let events = collect("\n\nevent: head\n\n");
        assert!(events.is_empty());
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let mut backoff = BACKOFF_START;
        let mut seen = Vec::new();
        for _ in 0..10 {
            seen.push(backoff.as_secs());
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
        assert_eq!(seen[0], 1);
        assert_eq!(seen[1], 2);
        assert_eq!(seen[2], 4);
        assert_eq!(*seen.last().unwrap(), BACKOFF_MAX.as_secs());
    }
}
