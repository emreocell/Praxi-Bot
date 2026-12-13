//! Every schedule phrase the English and Turkish guides show must parse: the guides promise it.

use std::path::PathBuf;

use crate::nl::parse_natural_language_with_tz;

const NOW: i64 = 1_700_000_000_000;

fn guide(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/guide")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The text between pairs of `delim` in `line`.
fn spans(line: &str, delim: char) -> Vec<String> {
    line.split(delim)
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// The phrases a guide file shows: the "When phrases" table rows, the sentence that lists
/// examples for the "Other" choice, and the `bot schedules add` command lines.
fn phrases_of(rel: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in guide(rel).lines() {
        let table_row = [
            "| Interval",
            "| Daily",
            "| Monthly",
            "| One-shot",
            "| Aral",
            "| Günlük",
            "| Aylık",
            "| Tek seferlik",
        ]
        .iter()
        .any(|p| line.starts_with(p));
        if table_row {
            out.extend(spans(line, '`'));
        } else if line.starts_with("bot schedules add <bot-id> \"") {
            out.extend(spans(line, '"').into_iter().take(1));
        }
    }
    out
}

/// The examples of the "Other" paragraph of the plain-words guide: `every weekday at 9`, ...
fn typed_in_words(rel: &str) -> Vec<String> {
    let text = guide(rel);
    let mut lines = text.lines();
    let mut out = Vec::new();
    while let Some(line) = lines.next() {
        if line.contains("`every weekday at 9`") {
            out.extend(spans(line, '`'));
            if let Some(next) = lines.next() {
                out.extend(spans(next, '`').into_iter().take(1));
            }
        }
    }
    out
}

#[test]
fn every_example_phrase_of_the_guides_parses() {
    let mut phrases = Vec::new();
    for rel in ["scheduled-tasks.md", "tr/scheduled-tasks.md"] {
        phrases.extend(phrases_of(rel));
    }
    for rel in ["schedules.md", "tr/schedules.md"] {
        phrases.extend(typed_in_words(rel));
    }
    // The guides must still contain what this test reads, or it would pass on nothing.
    assert!(phrases.len() >= 30, "found only {} phrases", phrases.len());
    for must in [
        "hafta içi her sabah 8",
        "every weekday at 9",
        "her gün 09:00",
    ] {
        assert!(
            phrases.iter().any(|p| p == must),
            "{must} is not in the guides any more"
        );
    }
    let failed: Vec<&String> = phrases
        .iter()
        .filter(|p| parse_natural_language_with_tz(p, NOW, Some("Europe/Istanbul")).is_none())
        .collect();
    assert!(
        failed.is_empty(),
        "the guides show phrases that do not parse: {failed:?}"
    );
}

#[test]
fn weekday_groups_take_a_part_of_the_day_and_a_time() {
    let cron = |p: &str| match parse_natural_language_with_tz(p, NOW, None) {
        Some(crate::ScheduleSpec::Cron(c)) => c,
        other => panic!("{p}: {other:?}"),
    };
    assert_eq!(cron("hafta içi her sabah 8"), "0 8 * * 1-5");
    assert_eq!(cron("Hafta içi her sabah 08:30"), "30 8 * * 1-5");
    assert_eq!(cron("hafta içi her akşam 7"), "0 19 * * 1-5");
    assert_eq!(cron("hafta sonu her sabah 10"), "0 10 * * 0,6");
    assert_eq!(cron("hafta içi her gün 9"), "0 9 * * 1-5");
}
