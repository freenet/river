//! Verify `river --help` and `river -h` print usage to stdout and exit 0
//! without launching the GUI window.

use std::process::Command;

#[test]
fn help_flag_prints_usage_and_exits_zero() {
    let bin = env!("CARGO_BIN_EXE_river");
    for flag in ["--help", "-h"] {
        let out = Command::new(bin)
            .arg(flag)
            .output()
            .expect("spawn river binary");
        assert!(
            out.status.success(),
            "river {flag} exited with {:?}, stderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("Usage: river")
                && stdout.contains("--version")
                && stdout.contains("--node"),
            "unexpected stdout for river {flag}: {stdout}"
        );
    }
}
