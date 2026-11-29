//! `river --gpu-probe`, the child the CPU-renderer decision reads (see `src/cpu_render.rs`),
//! through the real binary. Whatever adapters the machine has, the output must end with `end`
//! so a probe that died is told apart from one that found nothing.

use std::process::Command;

#[test]
fn the_probe_prints_its_adapters_and_ends_with_end() {
    let out = Command::new(env!("CARGO_BIN_EXE_river"))
        .arg("--gpu-probe")
        .output()
        .expect("river runs");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert_eq!(text.lines().last(), Some("end"), "{text}");
    for line in text.lines().filter(|l| *l != "end") {
        assert_eq!(
            line.splitn(3, '\t').count(),
            3,
            "backend, kind, name: {line}"
        );
    }
}
