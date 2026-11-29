//! Drawing on the CPU instead of the GPU (freenet/river#1105).
//!
//! On a Windows machine whose graphics card has no Direct3D 12 driver, the only DX12 adapter
//! is WARP ("Microsoft Basic Render Driver", a software adapter). Rune draws on Windows only
//! through DX12, so it draws with WARP, and WARP showed garbage after the first frame (which
//! Rune paints on the CPU). Rune's own CPU renderer draws correctly there.
//!
//! **How the CPU renderer is chosen.** Rune has no setting or option for it. Its adapter
//! picker (`rune-gpu` `pick.rs`) fails when `WGPU_ADAPTER_NAME` names an adapter that does not
//! exist, and a window whose GPU cannot be made stays on the CPU renderer. So this module sets
//! `WGPU_ADAPTER_NAME` to a name nothing has, before Rune starts. That is a workaround: it
//! works through Rune's failure path, so Rune logs "no GPU adapter matches" and retries the GPU
//! a few times in the background (each fails the same way) while the window draws on the CPU.
//! A supported switch belongs in Rune.
//!
//! **When it applies**, first match wins:
//! 1. `--cpu-render` on the command line (this run only);
//! 2. "Draw on the CPU" in Settings, kept in the `render` file in the config directory;
//! 3. a `WGPU_ADAPTER_NAME` the person set themselves is left alone, and nothing is probed;
//! 4. on Windows, every DX12 adapter is a software one ([`decide`]).
//!
//! **Detection** needs the adapter list, and this process must not make a wgpu instance (Rune
//! serializes its own GPU start behind a private lock), so a child process (`river
//! --gpu-probe`, built like Rune's instance in `system_info`) lists them with a short
//! timeout. The result is kept in the `render` file with the OS build and the time. It is
//! used while the OS build is unchanged and it is less than [`MAX_AGE_SECS`] old (7 days: a
//! driver install is the usual change and it does not change the OS build, so a week bounds how
//! long a new driver goes unnoticed). The adapter list itself cannot be compared without
//! probing, which is what the cache avoids. A probe that fails or times out is not kept, and
//! the GPU is used: a wrong guess toward the CPU costs speed on every machine, a wrong guess
//! toward the GPU only costs what happened before this existed.

use std::path::Path;
use std::time::Duration;

/// Draw on the CPU for this run.
pub const FLAG: &str = "--cpu-render";
/// The argument that makes `river` print its adapters (one per line) and exit.
pub const PROBE_FLAG: &str = "--gpu-probe";

const FILE: &str = "render";
const KEY_MANUAL: &str = "draw-on-cpu";
const KEY_RESULT: &str = "probe-result";
const KEY_OS: &str = "probe-os";
const KEY_AT: &str = "probe-at";
const KEY_ADAPTERS: &str = "probe-adapters";

/// How long a probe result is trusted.
pub const MAX_AGE_SECS: u64 = 7 * 24 * 3600;
/// How long startup waits for the probe child.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// A name no adapter has: Rune's picker then fails and the window stays on the CPU renderer.
const NO_ADAPTER: &str = "river-cpu-render (no GPU adapter has this name)";

/// One adapter, as the probe reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub dx12: bool,
    /// wgpu `DeviceType::Cpu`: WARP, llvmpipe.
    pub software: bool,
}

/// What to draw with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Draw {
    Gpu,
    Cpu,
}

/// The rule: on the DX12 adapters, if there are any and all are software, draw on the CPU.
/// With no DX12 adapter at all Rune finds no GPU and uses the CPU renderer itself, so `Gpu`
/// (change nothing) is the answer there.
pub fn decide(adapters: &[Adapter]) -> Draw {
    let mut dx12 = adapters.iter().filter(|a| a.dx12).peekable();
    if dx12.peek().is_some() && dx12.all(|a| a.software) {
        Draw::Cpu
    } else {
        Draw::Gpu
    }
}

/// What the `render` file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prefs {
    /// "Draw on the CPU" in Settings.
    pub manual: bool,
    pub probe: Option<Probe>,
}

/// A kept probe result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub draw: Draw,
    pub os: String,
    /// Seconds since the Unix epoch.
    pub at: u64,
    /// For a person reading the file; not compared.
    pub adapters: Vec<String>,
}

impl Probe {
    /// Still good: same OS build, not older than [`MAX_AGE_SECS`], and not from the future
    /// (a clock set back).
    pub fn fresh(&self, os: &str, now: u64) -> bool {
        self.os == os && now >= self.at && now - self.at < MAX_AGE_SECS
    }
}

impl Prefs {
    pub fn parse(text: &str) -> Prefs {
        let get = |key: &str| {
            text.lines()
                .filter_map(|l| l.split_once('='))
                .find(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim().to_owned())
        };
        let manual =
            get(KEY_MANUAL).is_some_and(|v| matches!(v.as_str(), "on" | "true" | "yes" | "1"));
        let probe = (|| {
            let draw = match get(KEY_RESULT)?.as_str() {
                "cpu" => Draw::Cpu,
                "gpu" => Draw::Gpu,
                _ => return None,
            };
            Some(Probe {
                draw,
                os: get(KEY_OS)?,
                at: get(KEY_AT)?.parse().ok()?,
                adapters: get(KEY_ADAPTERS)
                    .map(|v| v.split(" | ").map(str::to_owned).collect())
                    .unwrap_or_default(),
            })
        })();
        Prefs { manual, probe }
    }

    pub fn render(&self) -> String {
        let mut out = format!("{KEY_MANUAL}={}\n", if self.manual { "on" } else { "off" });
        if let Some(p) = &self.probe {
            let one_line = |s: &str| s.replace(['\n', '\r'], " ");
            out.push_str(&format!(
                "{KEY_RESULT}={}\n{KEY_OS}={}\n{KEY_AT}={}\n{KEY_ADAPTERS}={}\n",
                if p.draw == Draw::Cpu { "cpu" } else { "gpu" },
                one_line(&p.os),
                p.at,
                one_line(&p.adapters.join(" | ")),
            ));
        }
        out
    }

    pub fn load(dir: &Path) -> Prefs {
        std::fs::read_to_string(dir.join(FILE))
            .map(|t| Prefs::parse(&t))
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("couldn't create {}: {e}", dir.display()))?;
        let path = dir.join(FILE);
        let tmp = dir.join(format!(".{FILE}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, self.render())
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("couldn't save the setting: {e}")
            })
    }
}

/// Why the start draws on the CPU, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Flag,
    Setting,
    OnlySoftware,
}

/// What the start has to do, decided without touching the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Leave Rune's own choice alone.
    Leave,
    Cpu(Why),
    /// Detection is needed: run the probe, then [`decide`] and keep the result.
    Probe,
}

/// The order of the rules above. `detect` is whether detection applies on this OS.
pub fn plan(
    flag: bool,
    prefs: &Prefs,
    user_chose_adapter: bool,
    detect: bool,
    os: &str,
    now: u64,
) -> Plan {
    if flag {
        return Plan::Cpu(Why::Flag);
    }
    if prefs.manual {
        return Plan::Cpu(Why::Setting);
    }
    if user_chose_adapter || !detect {
        return Plan::Leave;
    }
    match &prefs.probe {
        Some(p) if p.fresh(os, now) => match p.draw {
            Draw::Cpu => Plan::Cpu(Why::OnlySoftware),
            Draw::Gpu => Plan::Leave,
        },
        _ => Plan::Probe,
    }
}

fn now() -> u64 {
    // Only the age of a kept probe is measured; nothing is signed (freenet/river#971).
    #[allow(clippy::disallowed_methods)]
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The child's side of `--gpu-probe`: one line per adapter, `backend<TAB>kind<TAB>name`.
pub fn print_probe() {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    for i in crate::system_info::enumerate() {
        let software = i.device_type == wgpu::DeviceType::Cpu;
        let _ = writeln!(
            out,
            "{:?}\t{}\t{}",
            i.backend,
            if software { "software" } else { "hardware" },
            i.name.trim().replace(['\t', '\n', '\r'], " ")
        );
    }
    // A probe that found nothing must still be told apart from one that died: say so.
    let _ = writeln!(out, "end");
}

/// Parse [`print_probe`]'s output. `None` when it did not finish (no `end` line).
pub fn parse_probe(lines: &[String]) -> Option<Vec<Adapter>> {
    if lines.last().map(String::as_str) != Some("end") {
        return None;
    }
    Some(
        lines[..lines.len() - 1]
            .iter()
            .filter_map(|l| {
                let mut f = l.splitn(3, '\t');
                let (backend, kind, name) = (f.next()?, f.next()?, f.next()?);
                Some(Adapter {
                    name: name.to_owned(),
                    dx12: backend == "Dx12",
                    software: kind == "software",
                })
            })
            .collect(),
    )
}

fn run_probe() -> Result<Vec<Adapter>, String> {
    let lines = crate::system_info::run_child(PROBE_FLAG, PROBE_TIMEOUT)?;
    parse_probe(&lines).ok_or_else(|| "the probe did not finish".to_owned())
}

/// Called once at startup, before Rune starts: make the window draw on the CPU when the rules
/// say so. Returns a line for the log.
pub fn apply_at_startup(dir: Option<&Path>) -> Option<String> {
    let flag = std::env::args_os().any(|a| a == FLAG);
    let prefs = dir.map(Prefs::load).unwrap_or_default();
    // A River that restarted into this one (an update) passed on the name this module set: it
    // is not the person's choice, so forget it and decide afresh.
    strip_sentinel();
    let user_adapter = std::env::var_os("WGPU_ADAPTER_NAME").is_some();
    let os = crate::system_info::os_build().unwrap_or_default();
    let detect = cfg!(windows);
    let now = now();
    let (draw, note) = match plan(flag, &prefs, user_adapter, detect, &os, now) {
        Plan::Leave => return None,
        Plan::Cpu(Why::Flag) => (Draw::Cpu, "drawing on the CPU (--cpu-render)".to_owned()),
        Plan::Cpu(Why::Setting) => (
            Draw::Cpu,
            "drawing on the CPU (set in Settings > Appearance)".to_owned(),
        ),
        Plan::Cpu(Why::OnlySoftware) => (
            Draw::Cpu,
            "drawing on the CPU: the only graphics adapter is a software one (kept from an earlier check)"
                .to_owned(),
        ),
        Plan::Probe => match run_probe() {
            Err(why) => return Some(format!("graphics check failed ({why}); using the GPU")),
            Ok(adapters) => {
                let draw = decide(&adapters);
                if let Some(dir) = dir {
                    let mut prefs = prefs.clone();
                    prefs.probe = Some(Probe {
                        draw,
                        os,
                        at: now,
                        adapters: adapters.iter().map(|a| a.name.clone()).collect(),
                    });
                    if let Err(e) = prefs.save(dir) {
                        river_app::diag!("river: couldn't keep the graphics check: {e}");
                    }
                }
                match draw {
                    Draw::Cpu => (
                        Draw::Cpu,
                        "drawing on the CPU: the only graphics adapter is a software one"
                            .to_owned(),
                    ),
                    Draw::Gpu => return None,
                }
            }
        },
    };
    if draw == Draw::Cpu {
        use_cpu_renderer();
    }
    Some(note)
}

/// Whether `WGPU_ADAPTER_NAME` holds the name this module sets (see [`NO_ADAPTER`]).
fn sentinel_set() -> bool {
    std::env::var_os("WGPU_ADAPTER_NAME").is_some_and(|v| v == NO_ADAPTER)
}

/// Remove the name this module set from this process's environment, if it is there.
fn strip_sentinel() {
    if sentinel_set() {
        // SAFETY: called from `main` before this process starts Rune or any thread of its own.
        unsafe { std::env::remove_var("WGPU_ADAPTER_NAME") };
    }
}

/// A replacement River (self-update, restart) must not inherit the name this module set, or
/// turning the setting off would not bring the GPU back.
pub fn keep_sentinel_out(cmd: &mut std::process::Command) {
    if sentinel_set() {
        cmd.env_remove("WGPU_ADAPTER_NAME");
    }
}

/// Name an adapter that does not exist (see the module comment).
fn use_cpu_renderer() {
    // SAFETY: called from `main` before this process starts Rune or any thread of its own;
    // nothing else reads or writes the environment yet.
    unsafe { std::env::set_var("WGPU_ADAPTER_NAME", NO_ADAPTER) };
}

/// Keep the Settings choice: the value in the `render` file, probe result untouched.
pub fn save_manual(dir: &Path, on: bool) -> Result<(), String> {
    let mut prefs = Prefs::load(dir);
    prefs.manual = on;
    prefs.save(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(name: &str, dx12: bool, software: bool) -> Adapter {
        Adapter {
            name: name.into(),
            dx12,
            software,
        }
    }

    #[test]
    fn only_a_software_dx12_adapter_means_the_cpu() {
        let warp = a("Microsoft Basic Render Driver", true, true);
        assert_eq!(decide(std::slice::from_ref(&warp)), Draw::Cpu);
        assert_eq!(
            decide(&[warp.clone(), a("Other software", true, true)]),
            Draw::Cpu
        );
        // A real GPU beside WARP keeps the GPU.
        assert_eq!(
            decide(&[warp.clone(), a("GeForce", true, false)]),
            Draw::Gpu
        );
        assert_eq!(decide(&[a("GeForce", true, false)]), Draw::Gpu);
        // Nothing found: Rune falls back to the CPU renderer by itself, nothing to change.
        assert_eq!(decide(&[]), Draw::Gpu);
        // Only DX12 counts: a software adapter on another backend decides nothing.
        assert_eq!(decide(&[a("llvmpipe", false, true)]), Draw::Gpu);
        assert_eq!(
            decide(&[warp, a("llvmpipe", false, true), a("x", false, false)]),
            Draw::Cpu
        );
    }

    #[test]
    fn the_rules_apply_in_order() {
        let now = 1_000_000;
        let none = Prefs::default();
        let manual = Prefs {
            manual: true,
            probe: None,
        };
        let cpu_probe = |at| Prefs {
            manual: false,
            probe: Some(Probe {
                draw: Draw::Cpu,
                os: "w10".into(),
                at,
                adapters: vec![],
            }),
        };
        assert_eq!(
            plan(true, &none, true, true, "w10", now),
            Plan::Cpu(Why::Flag)
        );
        assert_eq!(
            plan(false, &manual, true, true, "w10", now),
            Plan::Cpu(Why::Setting)
        );
        // The person's own adapter choice is left alone, and nothing is probed.
        assert_eq!(plan(false, &none, true, true, "w10", now), Plan::Leave);
        assert_eq!(
            plan(false, &cpu_probe(now), true, true, "w10", now),
            Plan::Leave
        );
        // Where detection does not apply (not Windows).
        assert_eq!(plan(false, &none, false, false, "x", now), Plan::Leave);
        assert_eq!(plan(false, &none, false, true, "w10", now), Plan::Probe);
        assert_eq!(
            plan(false, &cpu_probe(now - 10), false, true, "w10", now),
            Plan::Cpu(Why::OnlySoftware)
        );
        let gpu = Prefs {
            manual: false,
            probe: Some(Probe {
                draw: Draw::Gpu,
                os: "w10".into(),
                at: now,
                adapters: vec![],
            }),
        };
        assert_eq!(plan(false, &gpu, false, true, "w10", now), Plan::Leave);
    }

    #[test]
    fn a_kept_probe_expires_and_follows_the_os_build() {
        let p = Probe {
            draw: Draw::Cpu,
            os: "w10".into(),
            at: 1000,
            adapters: vec![],
        };
        assert!(p.fresh("w10", 1000 + MAX_AGE_SECS - 1));
        assert!(!p.fresh("w10", 1000 + MAX_AGE_SECS), "too old");
        assert!(!p.fresh("w11", 1001), "the OS build changed");
        assert!(!p.fresh("w10", 999), "a clock set back");
        let old = Prefs {
            manual: false,
            probe: Some(p),
        };
        assert_eq!(
            plan(false, &old, false, true, "w10", 1000 + MAX_AGE_SECS),
            Plan::Probe
        );
    }

    #[test]
    fn prefs_round_trip_and_survive_junk() {
        let prefs = Prefs {
            manual: true,
            probe: Some(Probe {
                draw: Draw::Cpu,
                os: "Windows 10 (build 19044.3324)".into(),
                at: 1_700_000_000,
                adapters: vec!["Microsoft Basic Render Driver".into()],
            }),
        };
        assert_eq!(Prefs::parse(&prefs.render()), prefs);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Prefs::load(dir.path()), Prefs::default(), "no file");
        prefs.save(dir.path()).unwrap();
        assert_eq!(Prefs::load(dir.path()), prefs);
        assert_eq!(
            Prefs::parse("garbage\n=\nprobe-result=maybe\n"),
            Prefs::default()
        );
        // Missing pieces of a probe drop the probe, not the manual choice.
        assert_eq!(
            Prefs::parse("draw-on-cpu=on\nprobe-result=cpu\n"),
            Prefs {
                manual: true,
                probe: None
            }
        );
    }

    #[test]
    fn the_settings_choice_keeps_the_probe_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Probe {
            draw: Draw::Gpu,
            os: "o".into(),
            at: 5,
            adapters: vec!["g".into()],
        };
        Prefs {
            manual: false,
            probe: Some(probe.clone()),
        }
        .save(dir.path())
        .unwrap();
        save_manual(dir.path(), true).unwrap();
        let p = Prefs::load(dir.path());
        assert!(p.manual);
        assert_eq!(p.probe, Some(probe));
        save_manual(dir.path(), false).unwrap();
        assert!(!Prefs::load(dir.path()).manual);
    }

    #[test]
    fn the_probe_output_is_parsed_and_a_cut_off_one_is_refused() {
        let lines = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let got = parse_probe(&lines(&[
            "Dx12\tsoftware\tMicrosoft Basic Render Driver",
            "Vulkan\thardware\tGeForce 210",
            "end",
        ]))
        .unwrap();
        assert_eq!(got.len(), 2);
        assert!(got[0].dx12 && got[0].software);
        assert!(!got[1].dx12 && !got[1].software);
        assert_eq!(parse_probe(&lines(&["end"])), Some(vec![]));
        assert_eq!(
            parse_probe(&lines(&["Dx12\tsoftware\tWARP"])),
            None,
            "died before end"
        );
    }

    /// With the sentinel stripped, the plan is the same as with the variable unset: the setting
    /// off and an old probe means a new probe, not "the person chose an adapter".
    #[test]
    fn the_sentinel_is_not_a_users_adapter_choice() {
        // SAFETY: the only test that touches this variable.
        unsafe { std::env::set_var("WGPU_ADAPTER_NAME", NO_ADAPTER) };
        assert!(sentinel_set());
        strip_sentinel();
        assert!(std::env::var_os("WGPU_ADAPTER_NAME").is_none());
        let user = std::env::var_os("WGPU_ADAPTER_NAME").is_some();
        let old = Prefs {
            manual: false,
            probe: Some(Probe {
                draw: Draw::Cpu,
                os: "o".into(),
                at: 0,
                adapters: vec![],
            }),
        };
        assert_eq!(
            plan(false, &old, user, true, "o", MAX_AGE_SECS + 1),
            plan(false, &old, false, true, "o", MAX_AGE_SECS + 1)
        );
        assert_eq!(
            plan(false, &old, user, true, "o", MAX_AGE_SECS + 1),
            Plan::Probe
        );
        // A name the person set is kept.
        unsafe { std::env::set_var("WGPU_ADAPTER_NAME", "GeForce") };
        strip_sentinel();
        assert_eq!(std::env::var("WGPU_ADAPTER_NAME").as_deref(), Ok("GeForce"));
        unsafe { std::env::remove_var("WGPU_ADAPTER_NAME") };
    }

    /// The name must not match any adapter: Rune matches it as a case-insensitive part of the
    /// adapter's name, so it must not be a part of "Microsoft Basic Render Driver".
    #[test]
    fn the_no_adapter_name_matches_nothing_real() {
        for real in [
            "Microsoft Basic Render Driver",
            "NVIDIA GeForce 210",
            "llvmpipe (LLVM 15)",
        ] {
            assert!(!real.to_lowercase().contains(&NO_ADAPTER.to_lowercase()));
        }
    }
}
