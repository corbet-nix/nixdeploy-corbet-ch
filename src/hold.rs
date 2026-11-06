//! Reading a dry-activate report and deciding whether activating the target would disturb a
//! unit this machine is configured to protect (`nixdeploy.receiver.holdUnits` and
//! `holdOnStop`).
//!
//! The report is `switch-to-configuration dry-activate`'s output. Only the lines that say
//! what would happen to units are read; the rest (including `would activate the
//! configuration...`) is intentionally ignored, so a backend adding new prose cannot turn
//! into a spurious hold.
//!
//! Patterns are shell-style globs over WHOLE unit names, with `*` as the only wildcard
//! (`k3s.service`, `bird*.service`, `*.mount`). Nothing is a regex: a protection list is read
//! by operators under pressure, `*` is all a unit name needs, and a matcher of this size can
//! be checked by eye. Matching is anchored at both ends, so `k3s.service` matches neither
//! `k3s.service.d` nor `xk3s.service`.
//!
//! Two lists, because two different questions:
//! * `holdUnits`: any change at all (restart, stop, start or reload) of a matching unit holds.
//! * `holdOnStop`: only a STOP or RESTART holds. For parents such as `*.slice` and `*.target`:
//!   stopping one takes every unit in it down (a drop-in on `system.slice` reported "would
//!   stop system.slice" and would have taken k3s with it), while starting one disturbs nothing.
//!
//! An allow pattern (stage 1b feeds it from the signed release) releases a unit from both.

/// What the dry-activate report says would happen to a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Restart,
    Stop,
    Start,
    Reload,
}

/// One unit change named by the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub action: Action,
    pub unit: String,
}

/// The four report lines that name units. `would activate the configuration...` is absent on
/// purpose: it is the constant preface every dry-activate prints, not a unit transition.
const UNIT_LINES: [(&str, Action); 4] = [
    ("would restart the following units:", Action::Restart),
    ("would stop the following units:", Action::Stop),
    ("would start the following units:", Action::Start),
    ("would reload the following units:", Action::Reload),
];

/// Every unit change named on a `would ... the following units:` line (comma separated,
/// trimmed), deduplicated and sorted. Unknown lines contribute nothing.
pub fn parse_dry_activate(output: &str) -> Vec<Change> {
    let mut changes: Vec<(String, u8, Action)> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        for (prefix, action) in UNIT_LINES {
            if let Some(rest) = line.strip_prefix(prefix) {
                for unit in rest.split(',').map(str::trim).filter(|u| !u.is_empty()) {
                    changes.push((unit.to_string(), action as u8, action));
                }
            }
        }
    }
    changes.sort_by(|a, b| (a.0.as_str(), a.1).cmp(&(b.0.as_str(), b.1)));
    changes.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    changes
        .into_iter()
        .map(|(unit, _, action)| Change { action, unit })
        .collect()
}

/// `*` matches any run of characters (including none); every other character is literal and
/// the whole name must match.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if name.len() < first.len() + last.len() || !name.starts_with(first) || !name.ends_with(last) {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for middle in &parts[1..parts.len() - 1] {
        match rest.find(middle) {
            Some(at) => rest = &rest[at + middle.len()..],
            None => return false,
        }
    }
    true
}

fn any_match(patterns: &[String], unit: &str) -> bool {
    patterns.iter().any(|p| glob_match(p, unit))
}

/// The units the report would disturb that this machine protects: sorted, deduplicated.
/// A malformed or empty pattern cannot exist in this syntax, so there is no fail-open path;
/// an EMPTY pattern is a literal that matches only the empty name.
pub fn classify(
    changes: &[Change],
    hold: &[String],
    hold_on_stop: &[String],
    allow: &[String],
) -> Vec<String> {
    let mut held: Vec<String> = changes
        .iter()
        .filter(|c| {
            let by_hold = any_match(hold, &c.unit);
            let by_stop = matches!(c.action, Action::Stop | Action::Restart)
                && any_match(hold_on_stop, &c.unit);
            (by_hold || by_stop) && !any_match(allow, &c.unit)
        })
        .map(|c| c.unit.clone())
        .collect();
    held.sort();
    held.dedup();
    held
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| i.to_string()).collect()
    }

    fn change(action: Action, unit: &str) -> Change {
        Change {
            action,
            unit: unit.to_string(),
        }
    }

    #[test]
    fn parses_every_unit_line_and_ignores_the_rest() {
        let out = "would activate the configuration...\n\
                   would restart the following units: b.service, a.service\n\
                   would stop the following units: system.slice\n\
                   would start the following units: c.service\n\
                   would reload the following units: d.service\n\
                   something else entirely\n";
        assert_eq!(
            parse_dry_activate(out),
            vec![
                change(Action::Restart, "a.service"),
                change(Action::Restart, "b.service"),
                change(Action::Start, "c.service"),
                change(Action::Reload, "d.service"),
                change(Action::Stop, "system.slice"),
            ]
        );
    }

    #[test]
    fn empty_and_unrelated_output_names_nothing() {
        assert!(parse_dry_activate("").is_empty());
        assert!(parse_dry_activate("would activate the configuration...\n").is_empty());
    }

    #[test]
    fn duplicates_collapse_per_action() {
        let out = "would restart the following units: a.service, a.service\n\
                   would restart the following units: a.service\n";
        assert_eq!(
            parse_dry_activate(out),
            vec![change(Action::Restart, "a.service")]
        );
    }

    #[test]
    fn globs_are_anchored_and_star_is_the_only_wildcard() {
        assert!(glob_match("k3s.service", "k3s.service"));
        assert!(!glob_match("k3s.service", "k3s.service.d"));
        assert!(!glob_match("k3s.service", "xk3s.service"));
        assert!(glob_match("*.mount", "var-lib.mount"));
        assert!(!glob_match("*.mount", "var-lib.mount.d"));
        assert!(glob_match("bird*.service", "bird.service"));
        assert!(glob_match("bird*.service", "bird-ospf.service"));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXcYYb"));
        assert!(glob_match("*", "anything"));
        assert!(!glob_match("a.b", "aXb")); // `.` is a literal, not a regex dot
    }

    #[test]
    fn hold_matches_any_action_and_allow_releases() {
        let changes = vec![
            change(Action::Start, "k3s.service"),
            change(Action::Restart, "x.service"),
        ];
        assert_eq!(
            classify(&changes, &s(&["k3s.service"]), &[], &[]),
            s(&["k3s.service"])
        );
        assert!(classify(&changes, &s(&["k3s.service"]), &[], &s(&["k3s.service"])).is_empty());
    }

    #[test]
    fn the_system_slice_stop_that_would_take_k3s_down_is_held() {
        let out = "would stop the following units: system.slice\n";
        let changes = parse_dry_activate(out);
        assert_eq!(
            classify(&changes, &[], &s(&["*.slice", "*.target"]), &[]),
            s(&["system.slice"])
        );
        assert!(classify(&changes, &[], &s(&["*.slice"]), &s(&["system.slice"])).is_empty());
    }

    #[test]
    fn starting_a_slice_or_a_target_is_not_held_but_restarting_is() {
        let start = parse_dry_activate("would start the following units: foo.slice\n");
        assert!(classify(&start, &[], &s(&["*.slice"]), &[]).is_empty());
        let restart = parse_dry_activate("would restart the following units: multi-user.target\n");
        assert_eq!(
            classify(&restart, &[], &s(&["*.target"]), &[]),
            s(&["multi-user.target"])
        );
    }
}
