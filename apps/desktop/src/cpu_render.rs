//! Drawing on the CPU instead of the GPU (freenet/river#1105). Windows only.
//!
//! On a Windows machine whose graphics card has no Direct3D 12 driver, the only DX12 adapter
//! is WARP ("Microsoft Basic Render Driver", a software adapter). Rune draws on Windows only
//! through DX12, so it draws with WARP, and WARP showed garbage after the first frame (which
//! Rune paints on the CPU). Rune's own CPU renderer draws correctly there.
//!
//! **How the CPU renderer is chosen.** Rune has no setting or option for it. Its adapter
//! picker (`rune-gpu` `pick.rs`) fails when `WGPU_ADAPTER_NAME` names an adapter that does not
//! exist, and a Windows window whose GPU cannot be made stays on the CPU renderer
//! (`window/win32/cpu_frame.rs`). So this module sets `WGPU_ADAPTER_NAME` to a name nothing has
//! ([`NO_ADAPTER`]), before Rune starts. That is a workaround: Rune logs "no GPU adapter
//! matches" and retries the GPU a few times in the background while the window draws on the
//! CPU. A supported switch belongs in Rune. **Only Windows has a CPU window**: elsewhere the
//! same name makes window creation fail, so nothing here runs on other systems (the setting is
//! not offered and `--cpu-render` is ignored). On Windows, a window that is not drawn on the
//! CPU at creation (transparent, or hidden when opened) still needs a GPU; River has none.
//!
//! **The choice** (Settings > Appearance > Graphics, kept in the `render` file):
//! Automatic, Use the CPU, Use the GPU. First match wins:
//! 1. `--cpu-render` on the command line (this run only);
//! 2. Use the CPU / Use the GPU in Settings (the latter drops any kept check, so it is the way
//!    back from a wrong automatic choice);
//! 3. a `WGPU_ADAPTER_NAME` the person set themselves is left alone, and nothing is probed;
//! 4. a Windows remote session (RDP shows only a software adapter): nothing is probed or kept;
//! 5. Automatic: every DX12 adapter is a software one ([`decide`]) means the CPU.
//!
//! **Detection** needs the adapter list, and this process must not make a wgpu instance (Rune
//! serializes its own GPU start behind a private lock), so a child process (`river
//! --gpu-probe`, built like Rune's instance in `system_info`) lists them, with a
//! [`PROBE_TIMEOUT`] timeout. It runs after the single-instance lock is taken (a launch that
//! only shows the running River never probes), and a second launch's wait outlasts it
//! (`single::TRIES`). The result is kept with the OS build and the time, and
//! reused while the OS build is unchanged and it is younger than its lifetime ([`Probe::fresh`]):
//! a CPU result or a "no DX12 adapter" result one day, a GPU result seven, a failed or timed-out
//! probe (kept as unknown, which means not forcing the CPU) one hour. A shorter life for the CPU
//! result limits how long a probe made while only a software adapter was visible can stay wrong,
//! and a CPU result from a start at login (`--background`, the display driver may not be loaded)
//! is not kept at all. The failure is kept only an hour because a slow probe is likeliest on the
//! WARP-only machines this is for, yet a hung or blocked probe should not cost a wait on every
//! launch. Not done: re-probing in the background after start to notice a new driver under the
//! same OS build; the
//! lifetimes above bound it instead.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use river_app::chat::GraphicsChoice;

/// Draw on the CPU for this run.
pub const FLAG: &str = "--cpu-render";
/// The argument that makes `river` print its adapters (one per line) and exit.
pub const PROBE_FLAG: &str = "--gpu-probe";

const FILE: &str = "render";
const KEY_CHOICE: &str = "graphics";
const KEY_RESULT: &str = "probe-result";
const KEY_OS: &str = "probe-os";
const KEY_AT: &str = "probe-at";
const KEY_ADAPTERS: &str = "probe-adapters";

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
/// How long startup waits for the probe child.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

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

/// What the adapters mean: the CPU, a hardware adapter, or no DX12 adapter at all.
pub fn classify(adapters: &[Adapter]) -> Outcome {
    if !adapters.iter().any(|a| a.dx12) {
        Outcome::NoAdapter
    } else if decide(adapters) == Draw::Cpu {
        Outcome::Cpu
    } else {
        Outcome::Gpu
    }
}

/// Whether a probe result is kept for later starts. A CPU result from a start at login
/// (`--background`) is used for that run only: the display driver may not be loaded yet then.
pub fn keep_result(outcome: Outcome, background_start: bool) -> bool {
    !(background_start && outcome == Outcome::Cpu)
}

/// What a probe found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Cpu,
    Gpu,
    /// No DX12 adapter at all: Rune finds no GPU and chooses for itself.
    NoAdapter,
    /// The probe failed or timed out. Means the GPU.
    Unknown,
}

/// What the `render` file holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prefs {
    pub choice: GraphicsChoice,
    pub probe: Option<Probe>,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            choice: GraphicsChoice::Automatic,
            probe: None,
        }
    }
}

/// A kept probe result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub outcome: Outcome,
    pub os: String,
    /// Seconds since the Unix epoch.
    pub at: u64,
    /// For a person reading the file; not compared.
    pub adapters: Vec<String>,
}

impl Probe {
    /// How long this result is kept.
    pub fn lifetime(&self) -> u64 {
        match self.outcome {
            Outcome::Gpu => 7 * DAY,
            Outcome::Cpu | Outcome::NoAdapter => DAY,
            Outcome::Unknown => HOUR,
        }
    }

    /// Still good: same OS build, within its lifetime, and not from the future (a clock set
    /// back).
    pub fn fresh(&self, os: &str, now: u64) -> bool {
        self.os == os && now >= self.at && now - self.at < self.lifetime()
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
        let choice = match get(KEY_CHOICE).as_deref() {
            Some("cpu") => GraphicsChoice::Cpu,
            Some("gpu") => GraphicsChoice::Gpu,
            _ => GraphicsChoice::Automatic,
        };
        let probe = (|| {
            let outcome = match get(KEY_RESULT)?.as_str() {
                "cpu" => Outcome::Cpu,
                "gpu" => Outcome::Gpu,
                "unknown" => Outcome::Unknown,
                "none" => Outcome::NoAdapter,
                _ => return None,
            };
            Some(Probe {
                outcome,
                os: get(KEY_OS)?,
                at: get(KEY_AT)?.parse().ok()?,
                adapters: get(KEY_ADAPTERS)
                    .map(|v| v.split(" | ").map(str::to_owned).collect())
                    .unwrap_or_default(),
            })
        })();
        Prefs { choice, probe }
    }

    pub fn render(&self) -> String {
        let mut out = format!("{KEY_CHOICE}={}\n", self.choice.key());
        if let Some(p) = &self.probe {
            let one_line = |s: &str| s.replace(['\n', '\r'], " ");
            out.push_str(&format!(
                "{KEY_RESULT}={}\n{KEY_OS}={}\n{KEY_AT}={}\n{KEY_ADAPTERS}={}\n",
                match p.outcome {
                    Outcome::Cpu => "cpu",
                    Outcome::Gpu => "gpu",
                    Outcome::Unknown => "unknown",
                    Outcome::NoAdapter => "none",
                },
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

/// Why River draws the way it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Flag,
    /// Chosen in Settings.
    Chosen,
    /// Automatic: every DX12 adapter is a software one.
    OnlySoftware,
    /// Automatic: a hardware adapter exists.
    HasGpu,
    /// Automatic: no DX12 adapter was found, so Rune chooses.
    NoDx12,
    /// The person set `WGPU_ADAPTER_NAME`.
    UserAdapter,
    RemoteSession,
    /// Automatic, and the check failed or timed out.
    CheckFailed,
    /// Not Windows, or `--cpu-render` where it does nothing.
    NotAvailable,
}

/// What River drew with at this start, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub draw: Draw,
    pub why: Why,
}

impl Decision {
    fn why_text(&self) -> Option<&'static str> {
        Some(match self.why {
            Why::Flag => "asked for with --cpu-render, this run only",
            Why::Chosen => "chosen in Settings",
            Why::OnlySoftware => "only a software graphics adapter was found",
            Why::HasGpu => "a hardware graphics adapter was found",
            Why::NoDx12 => "no DX12 adapter was found, so Rune chooses",
            Why::UserAdapter => "you set WGPU_ADAPTER_NAME",
            Why::RemoteSession => "remote session, graphics not checked",
            Why::CheckFailed => "the graphics check did not finish",
            Why::NotAvailable => return None,
        })
    }

    /// What River decided, as a sentence. A decision, not a claim about what Rune then does:
    /// "not forcing the CPU" leaves the choice of adapter to Rune.
    pub fn describe(&self) -> String {
        let what = if self.draw == Draw::Cpu {
            "Drawing on the CPU"
        } else {
            "River is not forcing the CPU"
        };
        match self.why_text() {
            Some(why) if self.draw == Draw::Cpu => format!("{what}: {why}"),
            Some(why) => format!("{what} ({why})"),
            None => what.to_owned(),
        }
    }

    /// The Copy diagnostics line, the same words: "Drawing: CPU (chosen in Settings)".
    pub fn diagnostics_line(&self) -> String {
        let what = if self.draw == Draw::Cpu {
            "CPU"
        } else {
            "not forced to the CPU"
        };
        match self.why_text() {
            Some(why) => format!("Drawing: {what} ({why})"),
            None => format!("Drawing: {what}"),
        }
    }
}

static DECISION: OnceLock<Decision> = OnceLock::new();
/// The choice in the `render` file when this River started, to tell a change made since.
static STARTED_WITH: OnceLock<GraphicsChoice> = OnceLock::new();

/// What this start decided, once [`apply_at_startup`] has run.
pub fn decision() -> Option<Decision> {
    DECISION.get().copied()
}

/// What the start has to do, decided without touching the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Leave Rune's own choice alone.
    Leave(Why),
    Cpu(Why),
    /// Detection is needed: run the probe, then [`decide`] and keep the result.
    Probe,
}

/// The order of the rules above.
pub fn plan(
    flag: bool,
    prefs: &Prefs,
    user_chose_adapter: bool,
    remote_session: bool,
    os: &str,
    now: u64,
) -> Plan {
    if flag {
        return Plan::Cpu(Why::Flag);
    }
    match prefs.choice {
        GraphicsChoice::Cpu => return Plan::Cpu(Why::Chosen),
        GraphicsChoice::Gpu => return Plan::Leave(Why::Chosen),
        GraphicsChoice::Automatic => {}
    }
    if user_chose_adapter {
        return Plan::Leave(Why::UserAdapter);
    }
    if remote_session {
        return Plan::Leave(Why::RemoteSession);
    }
    match &prefs.probe {
        Some(p) if p.fresh(os, now) => match p.outcome {
            Outcome::Cpu => Plan::Cpu(Why::OnlySoftware),
            Outcome::Gpu => Plan::Leave(Why::HasGpu),
            Outcome::Unknown => Plan::Leave(Why::CheckFailed),
            Outcome::NoAdapter => Plan::Leave(Why::NoDx12),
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

#[cfg(windows)]
fn remote_session() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
    // SAFETY: a plain query with no pointers.
    unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
}

#[cfg(not(windows))]
fn remote_session() -> bool {
    false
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

/// Whether River can draw on the CPU here at all: only Windows has a CPU window in Rune.
pub const fn available() -> bool {
    cfg!(windows)
}

/// Called once at startup, before Rune starts and before the single-instance lock: make the
/// window draw on the CPU when the rules say so. Returns a line for the log.
pub fn apply_at_startup(dir: Option<&Path>) -> Option<String> {
    // A River that restarted into this one (an update) passed on the name this module set: it
    // is not the person's choice, so forget it and decide afresh.
    strip_sentinel();
    let flag = std::env::args_os().any(|a| a == FLAG);
    if !available() {
        let _ = DECISION.set(Decision {
            draw: Draw::Gpu,
            why: Why::NotAvailable,
        });
        return flag.then(|| format!("{FLAG} is ignored: only Windows can draw on the CPU"));
    }
    let prefs = dir.map(Prefs::load).unwrap_or_default();
    let user_adapter = std::env::var_os("WGPU_ADAPTER_NAME").is_some();
    let os = crate::system_info::os_build().unwrap_or_default();
    let now = now();
    let mut note = None;
    let decision = match plan(flag, &prefs, user_adapter, remote_session(), &os, now) {
        Plan::Leave(why) => Decision {
            draw: Draw::Gpu,
            why,
        },
        Plan::Cpu(why) => Decision {
            draw: Draw::Cpu,
            why,
        },
        Plan::Probe => {
            let (outcome, names) = match run_probe() {
                Ok(adapters) => (
                    classify(&adapters),
                    adapters.iter().map(|a| a.name.clone()).collect(),
                ),
                Err(why) => {
                    note = Some(format!("graphics check failed ({why}); using the GPU"));
                    (Outcome::Unknown, Vec::new())
                }
            };
            let background = std::env::args_os().any(|a| a == crate::autostart::BACKGROUND_FLAG);
            if let Some(dir) = dir.filter(|_| keep_result(outcome, background)) {
                let mut prefs = prefs.clone();
                prefs.probe = Some(Probe {
                    outcome,
                    os,
                    at: now,
                    adapters: names,
                });
                if let Err(e) = prefs.save(dir) {
                    river_app::diag!("river: couldn't keep the graphics check: {e}");
                }
            }
            match outcome {
                Outcome::Cpu => Decision {
                    draw: Draw::Cpu,
                    why: Why::OnlySoftware,
                },
                Outcome::Gpu => Decision {
                    draw: Draw::Gpu,
                    why: Why::HasGpu,
                },
                Outcome::NoAdapter => Decision {
                    draw: Draw::Gpu,
                    why: Why::NoDx12,
                },
                Outcome::Unknown => Decision {
                    draw: Draw::Gpu,
                    why: Why::CheckFailed,
                },
            }
        }
    };
    if decision.draw == Draw::Cpu {
        use_cpu_renderer();
    }
    let _ = DECISION.set(decision);
    let _ = STARTED_WITH.set(prefs.choice);
    Some(note.unwrap_or_else(|| decision.describe()))
}

/// Whether `WGPU_ADAPTER_NAME` holds the name this module sets (see [`NO_ADAPTER`]).
fn sentinel_set() -> bool {
    std::env::var_os("WGPU_ADAPTER_NAME").is_some_and(|v| is_sentinel(&v))
}

/// Whether this is the name this module sets, which is not the person's choice.
fn is_sentinel(value: &std::ffi::OsStr) -> bool {
    value == NO_ADAPTER
}

/// Remove the name this module set from this process's environment, if it is there.
fn strip_sentinel() {
    if sentinel_set() {
        // SAFETY: called from `main` before Rune and before any thread of River's own exists
        // (`DesktopHost::new` and `DesktopUpdate::new` start none; the listener, log and
        // updater threads come later); on Windows the environment is OS-serialized anyway.
        unsafe { std::env::remove_var("WGPU_ADAPTER_NAME") };
    }
}

/// Every child River starts must not inherit the name this module set, or turning the setting
/// off (or a rollback to an older River) would not bring the GPU back.
pub fn keep_sentinel_out(cmd: &mut std::process::Command) {
    if sentinel_set() {
        cmd.env_remove("WGPU_ADAPTER_NAME");
    }
}

/// Name an adapter that does not exist (see the module comment).
fn use_cpu_renderer() {
    // SAFETY: as in `strip_sentinel`: before Rune starts and before this process's own threads
    // (the single-instance listener, the updater, the log) exist.
    unsafe { std::env::set_var("WGPU_ADAPTER_NAME", NO_ADAPTER) };
}

/// Keep the Settings choice. Choosing Automatic or the GPU drops the kept check, so the next
/// start looks again: that is the way back from a wrong automatic choice.
pub fn save_choice(dir: &Path, choice: GraphicsChoice) -> Result<(), String> {
    let mut prefs = Prefs::load(dir);
    prefs.choice = choice;
    if choice != GraphicsChoice::Cpu {
        prefs.probe = None;
    }
    prefs.save(dir)
}

/// What the Settings line says: what River did at this start and why, and that a choice made
/// since applies at the next start.
pub fn status_line(dir: Option<&Path>) -> String {
    let saved = dir.map(|d| Prefs::load(d).choice);
    status_text(decision(), STARTED_WITH.get().copied(), saved)
}

fn status_text(
    decision: Option<Decision>,
    started: Option<GraphicsChoice>,
    saved: Option<GraphicsChoice>,
) -> String {
    let Some(d) = decision else {
        return String::new();
    };
    let mut text = d.describe();
    if started.is_some() && saved.is_some() && started != saved {
        text.push_str(". The choice you just made applies the next time River starts.");
    }
    text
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

    fn probe(outcome: Outcome, at: u64) -> Probe {
        Probe {
            outcome,
            os: "w10".into(),
            at,
            adapters: vec![],
        }
    }

    fn prefs(choice: GraphicsChoice, probe: Option<Probe>) -> Prefs {
        Prefs { choice, probe }
    }

    const AUTO: GraphicsChoice = GraphicsChoice::Automatic;

    #[test]
    fn only_a_software_dx12_adapter_means_the_cpu() {
        let warp = a("Microsoft Basic Render Driver", true, true);
        assert_eq!(decide(std::slice::from_ref(&warp)), Draw::Cpu);
        assert_eq!(
            decide(&[warp.clone(), a("Other software", true, true)]),
            Draw::Cpu
        );
        assert_eq!(
            decide(&[warp.clone(), a("GeForce", true, false)]),
            Draw::Gpu
        );
        assert_eq!(decide(&[a("GeForce", true, false)]), Draw::Gpu);
        // Nothing found: Rune falls back to the CPU renderer by itself, nothing to change.
        assert_eq!(decide(&[]), Draw::Gpu);
        // Only DX12 counts.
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
        let cpu = prefs(GraphicsChoice::Cpu, None);
        let gpu = prefs(GraphicsChoice::Gpu, Some(probe(Outcome::Cpu, now)));
        assert_eq!(
            plan(true, &gpu, true, true, "w10", now),
            Plan::Cpu(Why::Flag)
        );
        assert_eq!(
            plan(false, &cpu, true, true, "w10", now),
            Plan::Cpu(Why::Chosen)
        );
        // "Use the GPU" beats a kept CPU check and the person's own adapter name is not asked.
        assert_eq!(
            plan(false, &gpu, false, false, "w10", now),
            Plan::Leave(Why::Chosen)
        );
        assert_eq!(
            plan(false, &none, true, false, "w10", now),
            Plan::Leave(Why::UserAdapter)
        );
        assert_eq!(
            plan(false, &none, false, true, "w10", now),
            Plan::Leave(Why::RemoteSession)
        );
        assert_eq!(plan(false, &none, false, false, "w10", now), Plan::Probe);
        let kept = |o| prefs(AUTO, Some(probe(o, now - 10)));
        assert_eq!(
            plan(false, &kept(Outcome::Cpu), false, false, "w10", now),
            Plan::Cpu(Why::OnlySoftware)
        );
        assert_eq!(
            plan(false, &kept(Outcome::Gpu), false, false, "w10", now),
            Plan::Leave(Why::HasGpu)
        );
        assert_eq!(
            plan(false, &kept(Outcome::Unknown), false, false, "w10", now),
            Plan::Leave(Why::CheckFailed)
        );
    }

    #[test]
    fn kept_checks_expire_by_outcome_and_follow_the_os_build() {
        let at = 1000;
        let cpu = probe(Outcome::Cpu, at);
        assert!(cpu.fresh("w10", at + DAY - 1));
        assert!(!cpu.fresh("w10", at + DAY), "a CPU result lasts a day");
        assert!(
            !probe(Outcome::Unknown, at).fresh("w10", at + DAY),
            "so does a failure"
        );
        let gpu = probe(Outcome::Gpu, at);
        assert!(gpu.fresh("w10", at + 7 * DAY - 1));
        assert!(!gpu.fresh("w10", at + 7 * DAY));
        assert!(!cpu.fresh("w11", at + 1), "the OS build changed");
        assert!(!cpu.fresh("w10", at - 1), "a clock set back");
        let old = prefs(AUTO, Some(cpu));
        assert_eq!(
            plan(false, &old, false, false, "w10", at + DAY),
            Plan::Probe
        );
    }

    #[test]
    fn prefs_round_trip_and_survive_junk() {
        for outcome in [Outcome::Cpu, Outcome::Gpu, Outcome::Unknown] {
            let p = prefs(
                GraphicsChoice::Cpu,
                Some(Probe {
                    outcome,
                    os: "Windows 10 (build 19044.3324)".into(),
                    at: 1_700_000_000,
                    adapters: vec!["Microsoft Basic Render Driver".into()],
                }),
            );
            assert_eq!(Prefs::parse(&p.render()), p);
        }
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Prefs::load(dir.path()), Prefs::default(), "no file");
        let p = prefs(GraphicsChoice::Gpu, None);
        p.save(dir.path()).unwrap();
        assert_eq!(Prefs::load(dir.path()), p);
        assert_eq!(
            Prefs::parse("garbage\n=\nprobe-result=maybe\n"),
            Prefs::default()
        );
        assert_eq!(
            Prefs::parse("graphics=cpu\nprobe-result=cpu\n"),
            prefs(GraphicsChoice::Cpu, None),
            "a cut-off check is dropped, the choice kept"
        );
    }

    #[test]
    fn choosing_automatic_or_the_gpu_drops_the_kept_check() {
        let dir = tempfile::tempdir().unwrap();
        let kept = probe(Outcome::Cpu, 5);
        for (choice, keeps) in [
            (GraphicsChoice::Cpu, true),
            (GraphicsChoice::Gpu, false),
            (GraphicsChoice::Automatic, false),
        ] {
            prefs(AUTO, Some(kept.clone())).save(dir.path()).unwrap();
            save_choice(dir.path(), choice).unwrap();
            let p = Prefs::load(dir.path());
            assert_eq!(p.choice, choice);
            assert_eq!(p.probe.is_some(), keeps, "{choice:?}");
        }
    }

    #[test]
    fn what_river_does_is_said_with_its_reason() {
        let d = |draw, why| Decision { draw, why };
        assert_eq!(
            d(Draw::Cpu, Why::OnlySoftware).describe(),
            "Drawing on the CPU: only a software graphics adapter was found"
        );
        assert_eq!(
            d(Draw::Cpu, Why::Chosen).describe(),
            "Drawing on the CPU: chosen in Settings"
        );
        assert_eq!(
            d(Draw::Gpu, Why::NotAvailable).describe(),
            "River is not forcing the CPU"
        );
        assert_eq!(
            d(Draw::Gpu, Why::RemoteSession).describe(),
            "River is not forcing the CPU (remote session, graphics not checked)"
        );
        assert_eq!(
            d(Draw::Gpu, Why::UserAdapter).diagnostics_line(),
            "Drawing: not forced to the CPU (you set WGPU_ADAPTER_NAME)"
        );
        assert_eq!(
            d(Draw::Gpu, Why::NoDx12).describe(),
            "River is not forcing the CPU (no DX12 adapter was found, so Rune chooses)"
        );
        assert_eq!(
            d(Draw::Gpu, Why::HasGpu).describe(),
            "River is not forcing the CPU (a hardware graphics adapter was found)"
        );
        assert_eq!(
            d(Draw::Cpu, Why::Flag).diagnostics_line(),
            "Drawing: CPU (asked for with --cpu-render, this run only)"
        );
        assert_eq!(
            d(Draw::Gpu, Why::NotAvailable).diagnostics_line(),
            "Drawing: not forced to the CPU"
        );
    }

    #[test]
    fn a_failed_probe_is_kept_an_hour_not_a_day() {
        let at = 1000;
        let failed = probe(Outcome::Unknown, at);
        assert!(failed.fresh("w10", at + HOUR - 1));
        assert!(!failed.fresh("w10", at + HOUR));
    }

    #[test]
    fn adapters_are_classified_and_a_login_start_does_not_keep_a_cpu_result() {
        let warp = a("WARP", true, true);
        assert_eq!(classify(std::slice::from_ref(&warp)), Outcome::Cpu);
        assert_eq!(classify(&[a("GeForce", true, false)]), Outcome::Gpu);
        assert_eq!(classify(&[]), Outcome::NoAdapter);
        assert_eq!(classify(&[a("llvmpipe", false, true)]), Outcome::NoAdapter);
        assert_eq!(
            plan(
                false,
                &prefs(AUTO, Some(probe(Outcome::NoAdapter, 5))),
                false,
                false,
                "w10",
                6
            ),
            Plan::Leave(Why::NoDx12)
        );
        assert!(
            !keep_result(Outcome::Cpu, true),
            "login start: this run only"
        );
        assert!(keep_result(Outcome::Cpu, false));
        assert!(keep_result(Outcome::Gpu, true));
        assert!(keep_result(Outcome::Unknown, true));
    }

    #[test]
    fn the_status_says_when_a_new_choice_waits_for_the_next_start() {
        let d = Some(Decision {
            draw: Draw::Gpu,
            why: Why::HasGpu,
        });
        let plain = status_text(d, Some(AUTO), Some(AUTO));
        assert_eq!(
            plain,
            "River is not forcing the CPU (a hardware graphics adapter was found)"
        );
        let changed = status_text(d, Some(AUTO), Some(GraphicsChoice::Cpu));
        assert!(
            changed.starts_with(&plain) && changed.contains("applies the next time River starts")
        );
        assert_eq!(status_text(None, None, None), "");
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

    /// The sentinel is not the person's adapter choice: stripped, the plan is what it is with
    /// the variable unset.
    #[test]
    fn the_sentinel_is_not_a_users_adapter_choice() {
        // SAFETY: the only test that touches this variable.
        unsafe { std::env::set_var("WGPU_ADAPTER_NAME", NO_ADAPTER) };
        assert!(sentinel_set());
        let mut cmd = std::process::Command::new("x");
        keep_sentinel_out(&mut cmd);
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "WGPU_ADAPTER_NAME" && v.is_none())
        );
        strip_sentinel();
        assert!(std::env::var_os("WGPU_ADAPTER_NAME").is_none());
        let user = std::env::var_os("WGPU_ADAPTER_NAME").is_some();
        let old = prefs(AUTO, Some(probe(Outcome::Cpu, 0)));
        let now = 2 * DAY;
        assert_eq!(
            plan(false, &old, user, false, "w10", now),
            plan(false, &old, false, false, "w10", now)
        );
        assert_eq!(plan(false, &old, user, false, "w10", now), Plan::Probe);
        // A name the person set is kept, and a command is not told to drop it.
        unsafe { std::env::set_var("WGPU_ADAPTER_NAME", "GeForce") };
        strip_sentinel();
        assert_eq!(std::env::var("WGPU_ADAPTER_NAME").as_deref(), Ok("GeForce"));
        let mut cmd = std::process::Command::new("x");
        keep_sentinel_out(&mut cmd);
        assert_eq!(cmd.get_envs().count(), 0);
        unsafe { std::env::remove_var("WGPU_ADAPTER_NAME") };
    }

    /// Rune matches the name as a case-insensitive part of an adapter's name.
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
