//! Global hardware preferences and backend inventory.

use std::process::Command;

fn run_list(extra_args: &[&str]) -> String {
    let bin = env!("CARGO_BIN_EXE_oxideav");
    let output = Command::new(bin)
        .args(extra_args)
        .arg("list")
        .output()
        .expect("spawn oxideav binary");
    assert!(
        output.status.success(),
        "oxideav {extra_args:?} list failed: status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("non-utf8 stdout from `oxideav list`")
}

#[test]
fn no_hwaccel_keeps_the_backend_inventory_visible() {
    let listing = run_list(&["--no-hwaccel"]);
    assert!(listing.contains("Video codecs:") && listing.contains("h264"));
    assert_eq!(listing, run_list(&[]));
}

/// `--help` must mention `--no-hwaccel` so the flag is discoverable.
/// Catches accidental visibility regressions (e.g. someone adds
/// `hide = true` to the `#[arg]` attribute).
#[test]
fn help_mentions_no_hwaccel() {
    let bin = env!("CARGO_BIN_EXE_oxideav");
    let output = Command::new(bin)
        .arg("--help")
        .output()
        .expect("spawn oxideav binary");
    assert!(
        output.status.success(),
        "oxideav --help failed: status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    let help = String::from_utf8(output.stdout).expect("non-utf8 stdout");
    assert!(
        help.contains("--no-hwaccel"),
        "expected `--no-hwaccel` in `oxideav --help` output, got:\n{help}"
    );
}
