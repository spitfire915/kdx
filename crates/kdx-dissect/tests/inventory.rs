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
