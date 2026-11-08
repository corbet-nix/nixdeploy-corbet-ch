//! The `nixdeploy` binary: a dispatcher over the two halves of one delivery mechanism.
//!
//! ```text
//! nixdeploy receive [-config PATH]   the machine deciding what it can become
//! nixdeploy publish  --targets ...   the builder saying what every host plane should be
//! ```
//!
//! One binary, two subcommands, rather than two crates -- see `lib.rs` for why. There is
//! deliberately no default subcommand: a bare `nixdeploy` that quietly meant `receive` would
//! be a footgun on the publisher, which is a machine that must never activate anything.
//!
//! Everything below is argument handling and printing. The pipelines themselves live in
//! `receive.rs` and `publish.rs`, where they are reachable from tests without a process.

use std::env;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use nixdeploy::promote;
use nixdeploy::publish;
use nixdeploy::receive;
use nixdeploy::rollout;
use nixdeploy::verify_release;
use nixdeploy::{notify, watch};

/// `EX_USAGE` from `sysexits.h`. Deliberately outside the 0-5 range `Outcome::exit_code`
/// uses: "you called this binary wrong" must not be mistakable for "the machine refused" or
/// any other outcome a run can produce, since those are the codes a supervisor is configured
/// to interpret.
const EXIT_USAGE: u8 = 64;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((subcommand, rest)) = args.split_first() else {
        eprintln!("{}", USAGE);
        return ExitCode::from(EXIT_USAGE);
    };

    match subcommand.as_str() {
        "receive" => receive_main(rest),
        "publish" => publish_main(rest),
        "promote" => promote_main(rest),
        "rollout" => rollout_main(rest),
        "notify" => notify_main(rest),
        "watch" => watch_main(rest),
        "recover" => recover_main(rest),
        "verify-release" => verify_release_main(rest),
        "-h" | "--help" | "help" => {
            println!("{}", USAGE);
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("nixdeploy: unknown subcommand {:?}\n\n{}", other, USAGE);
            ExitCode::from(EXIT_USAGE)
        }
    }
}

fn verify_release_main(args: &[String]) -> ExitCode {
    let parsed = match verify_release::parse_args(args) {
        Ok(args) => args,
        Err(error) => {
            eprintln!(
                "nixdeploy verify-release: {}\n\n{}",
                error,
                verify_release::USAGE
            );
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match verify_release::verify(&parsed) {
        Ok(inventory) => {
            println!("{}", inventory.serialize());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("nixdeploy verify-release: {}", error);
            ExitCode::FAILURE
        }
    }
}

fn recover_main(args: &[String]) -> ExitCode {
    let parsed = match promote::parse_recover_args(args) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("nixdeploy recover: {}\n\n{}", error, promote::RECOVER_USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match promote::recover(&parsed) {
        Ok(recovered) => {
            println!(
                "{}",
                serde_json::to_string(&recovered).expect("Recovered always serializes")
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("nixdeploy recover: {}", error);
            ExitCode::FAILURE
        }
    }
}

fn promote_main(args: &[String]) -> ExitCode {
    let parsed = match promote::parse_args(args) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("nixdeploy promote: {}\n\n{}", error, promote::USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    match promote::promote(&parsed, now) {
        Ok(result) => {
            println!("{}", result.serialize());
            ExitCode::SUCCESS
        }
        Err(promote::PromoteError::RolloutOpen(view)) => {
            println!("{}", view.serialize());
            ExitCode::from(rollout::exit_code(&view))
        }
        Err(error) => {
            eprintln!("nixdeploy promote: {}", error);
            ExitCode::FAILURE
        }
    }
}

fn rollout_main(args: &[String]) -> ExitCode {
    let command = match rollout::parse_command(args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("nixdeploy rollout: {}\n\n{}", error, rollout::USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    match rollout::run_command(&command, &mut std::io::stdin(), now) {
        Ok(output) => {
            println!("{}", output.json);
            if output.exit == rollout::EXIT_FAILED {
                eprintln!("nixdeploy rollout: a rollout log is untrusted or failed to step; see `errors` above");
            }
            ExitCode::from(output.exit)
        }
        Err(error) => {
            eprintln!("nixdeploy rollout: {}", error);
            ExitCode::FAILURE
        }
    }
}

fn receive_main(args: &[String]) -> ExitCode {
    let config_path = receive::parse_args(args);
    let outcome = receive::run(&config_path);
    println!("{}", outcome.serialize());
    if outcome.is_error() {
        // Only a genuine failure is noisy on stderr -- AlreadyCurrent, Refused and
        // Reimaged are all legitimate outcomes an operator watching logs should not have
        // to triage, so they never print anything beyond the JSON line above.
        eprintln!("nixdeploy: run failed, see the JSON on stdout for which stage");
    }
    ExitCode::from(outcome.exit_code())
}

fn notify_main(args: &[String]) -> ExitCode {
    let options = match notify::parse_args(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("nixdeploy notify: {}\n\n{}", error, notify::USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let listen = notify::parse_listen(args);
    let listener = match notify::bind(&listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("nixdeploy notify: binding {}: {}", listen, error);
            return ExitCode::FAILURE;
        }
    };
    let addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or(listen);
    println!(
        "nixdeploy notify: serving {} on http://{}/events",
        options.dir.join(&options.file).display(),
        addr
    );
    notify::serve(listener, options);
    // serve() only returns if the listener's incoming stream ends, which cannot happen for a
    // bound listener except on a fatal error inside it.
    ExitCode::FAILURE
}

fn watch_main(args: &[String]) -> ExitCode {
    // `watch` reads the same config file `receive` does (its `notify.url` names the channel),
    // so there is one rendered file and one place a plane's policy lives.
    let config_path = receive::parse_args(args);
    watch::run(&config_path)
}

fn publish_main(args: &[String]) -> ExitCode {
    let parsed = match publish::parse_args(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nixdeploy publish: {}\n\n{}", e, publish::USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    match publish::publish(&parsed, now) {
        Ok(published) => {
            for warning in &published.warnings {
                eprintln!("nixdeploy publish: {}", warning);
            }
            // The same convention the receiver follows: one machine-readable line on stdout
            // naming what actually happened, so a caller never has to infer it from an exit
            // code alone.
            println!("{}", published.serialize());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("nixdeploy publish: {}", e);
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "\
nixdeploy -- deliver a prebuilt closure to a machine that did not build it.

  nixdeploy receive [-config PATH]
      Read the manifest, size the change against THIS machine's own store, and
      activate, refuse, or route the refusal to a reimage. Prints one JSON outcome.
      Config defaults to /etc/nixdeploy/config.json.

  nixdeploy publish --targets FILE --revision REV --signing-key-file FILE --out FILE
      Render the manifest, sign it, write it and its detached signature.
      Builds nothing and uploads nothing. `nixdeploy publish` with no arguments
      prints its own flags.

  nixdeploy promote --targets FILE --origin DIR --expected-base ID|none ...
      Trusted release-service boundary: content-address, sign, journal and atomically move
      the stable channel. Prints and durably records a terminal result.

  nixdeploy promote ... --rings FILE --reports DIR
      Staged rollout: deliver the release ring by ring, each ring opening only after the
      previous one reported healthy. Exit 75 = waiting, 79 = halted; see `nixdeploy rollout`.

  nixdeploy rollout advance|resume|abort|status|ingest ...
      Drive, re-open, end or inspect staged rollouts, and install receiver reports.

  nixdeploy recover --origin DIR --signing-key-file FILE
      Restore stable from the signed immutable journal without replaying queued work.

  nixdeploy notify --dir DIR [--file stable.json] [--listen ADDR] ...
      Serve the signed channel to subscribers as Server-Sent Events (one process
      per site; read-only, holds no key). See `nixdeploy notify --help`.

  nixdeploy watch -config PATH
      Hold a subscription to `notify.url` from the receiver config and run the
      ordinary receive pipeline on every event. Reconnect + one head read is the
      fallback, so no timer is required.

  nixdeploy verify-release --release FILE --public-key KEY
      Verify a signed release and print every Nix store root it names.";
