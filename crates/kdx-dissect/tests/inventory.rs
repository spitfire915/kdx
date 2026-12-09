//! `--inventory` prints one line per hello, proof, message and registration.

use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn inventory(capture: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_kdx-dissect"))
        .arg(root().join(format!("captures/{capture}.pcapng")))
        .args(["--inventory", "--password", "lab-only-pw!1"])
        .args(["--password", "lab-tracker-pw!1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{capture}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn inventory_is_one_line_per_message_in_frame_order() {
    let text = inventory("linux-first-connect");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "```");
    assert_eq!(
        lines[1],
        "8  C->S  127.0.0.1:35552 -> 127.0.0.1:10700  hello"
    );
    assert!(lines.contains(&"46  S->C  127.0.0.1:50104 -> 127.0.0.1:10700  215 Chat List (reply)"));
    assert_eq!(*lines.last().unwrap(), "```");
    let frames: Vec<usize> = lines[1..lines.len() - 1]
        .iter()
        .map(|l| l.split("  ").next().unwrap().parse().unwrap())
        .collect();
    assert!(frames.windows(2).all(|w| w[0] <= w[1]));
}

#[test]
fn inventory_names_stops_data_headers_and_registrations() {
    let first = inventory("linux-first-connect");
    assert!(first.lines().any(|l| l
        == "13  S->C  127.0.0.1:35552 -> 127.0.0.1:10700  \
            stopped: no candidate key matches the client's proof; try --password"));
    let files = inventory("linux-files");
    for line in [
        "69  S->C  127.0.0.1:54196 -> 127.0.0.1:10700  414 Download File (D) data header, 6 bytes",
        "71  S->C  127.0.0.1:54196 -> 127.0.0.1:10700  414 Download File (D) data header, 0 bytes",
    ] {
        assert!(files.lines().any(|l| l == line), "{line}");
    }
    assert!(!files.contains("stopped:"));
    let tracker = inventory("linux-tracker");
    assert!(tracker
        .lines()
        .any(|l| l == "23  C->T  127.0.0.1:47738 -> 127.0.0.1:10800  UDP registration"));
    // Every line has the same four columns.
    for line in first.lines().chain(files.lines()).chain(tracker.lines()) {
        if line != "```" {
            assert!(line.splitn(4, "  ").count() == 4, "{line}");
        }
    }
}
