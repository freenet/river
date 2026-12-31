// Test code stamps arbitrary times; the rule is for what production signs (freenet/river#971).
#![allow(clippy::disallowed_methods)]
//! The update keys River's releases trust are committed in `update-keyset.hex` and
//! `update-recovery-keyset.hex` and compiled in by the release workflow. These tests fail a pull
//! request that breaks the workflow's half; `src/update/committed_keys.rs` tests the files.

const WORKFLOW: &str = include_str!("../../../.github/workflows/release-desktop.yml");

/// Every release job that builds river-desktop reads the committed key sets into the build's
/// environment before it builds, and compares the binary with the same files after.
#[test]
fn every_release_build_job_uses_the_committed_keys() {
    let wf = WORKFLOW.replace("\r\n", "\n");
    let jobs = wf.split("\njobs:\n").nth(1).expect("a jobs: section");
    let mut checked = 0;
    let mut starts: Vec<usize> = jobs
        .match_indices("\n  ")
        .filter(|(i, _)| {
            let rest = &jobs[i + 3..];
            !rest.starts_with(' ') && rest.lines().next().is_some_and(|l| l.ends_with(':'))
        })
        .map(|(i, _)| i)
        .collect();
    starts.push(jobs.len());
    for w in starts.windows(2) {
        let job = &jobs[w[0]..w[1]];
        let Some(build) = job.find("cargo build --release --locked -p river-desktop") else {
            continue;
        };
        let name = job.lines().nth(1).unwrap_or("").trim();
        let export = job
            .find("run: bash desktop/packaging/update-keys.sh export\n")
            .unwrap_or_else(|| panic!("{name} never reads the update keys"));
        assert!(export < build, "{name} reads the keys after it builds");
        let checks = [
            "check target/release/river\n",
            "contains target/x86_64-apple-darwin/release/river\n",
        ];
        assert!(
            checks
                .iter()
                .any(|c| job[build..].contains(&format!("update-keys.sh {c}"))),
            "{name} does not check the keys in the binary it built"
        );
        assert!(
            !job.contains("RIVER_UPDATE_"),
            "{name} must take the keys from the committed files alone"
        );
        checked += 1;
    }
    assert_eq!(
        checked, 4,
        "expected the linux, macos-arm64, macos-x86_64 and windows build jobs"
    );
}
