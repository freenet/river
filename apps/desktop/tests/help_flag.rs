//! Verify `river --help` and `river -h` print usage to stdout and exit 0
//! without launching the GUI window, both as the first argument and after
//! other flags.

use std::process::Command;

#[test]
fn help_flag_prints_usage_and_exits_zero() {
    let bin = env!("CARGO_BIN_EXE_river");
    for args in [
        &["--help"][..],
        &["-h"],
        &["--node", "127.0.0.1:7509", "--help"],
    ] {
        let out = Command::new(bin)
            .args(args)
            .output()
            .expect("spawn river binary");
        assert!(
            out.status.success(),
            "river {args:?} exited with {:?}, stderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "river {args:?} wrote unexpected stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("Usage: river")
                && stdout.contains(env!("CARGO_PKG_VERSION"))
                && stdout.contains("--version")
                && stdout.contains("--node-check")
                && stdout.contains("Print the resolved Freenet node address"),
            "unexpected stdout for river {args:?}: {stdout}"
        );
    }
}
