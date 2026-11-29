//! Collect the OS build and the graphics adapters for the diagnostics report
//! ([`river_app::system_info`]), once, on a background thread a moment after start. A tester
//! whose window draws garbage can then press "Copy diagnostics" instead of running commands
//! (freenet/river#1105).
//!
//! Rune does not say which adapter it draws with, so this lists every adapter wgpu can see,
//! with its backend, type and driver, plus the overrides that change Rune's choice. Listing
//! them makes a second wgpu instance and can take about a second on Windows, which is why it
//! runs off the UI thread. It never panics into the app: a failure becomes a line saying so.
//!
//! **The probe runs in a child process** (`river --system-info`). Rune serializes its own
//! instance and device creation behind a private lock (`GPU_INIT` in rune's
//! `render/device.rs`) because concurrent initialization has crashed Vulkan loaders, and a
//! native crash is not a panic `catch_unwind` can stop. The app cannot take that lock, so it
//! never makes a second instance itself: a child does, with the same descriptor and backends
//! Rune uses, and if a driver crashes it, only the child dies and the report says collection
//! failed. The child is started after the updater's `CONFIRM_AFTER` delay so it does not
//! compete with startup, and it is killed if it has not answered in [`CHILD_TIMEOUT`].

use std::panic::{AssertUnwindSafe, catch_unwind};

/// The argument that makes `river` print these lines and exit.
pub const FLAG: &str = "--system-info";

/// How long the child may take before it is killed and the report says so.
const CHILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The child's side: print the lines and exit.
pub fn print() {
    use std::io::Write;
    let lines = catch_unwind(AssertUnwindSafe(collect))
        .unwrap_or_else(|_| vec!["System details: collecting them failed".to_owned()]);
    let mut out = std::io::stdout().lock();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

/// Start the child after `delay` and record what it prints. Returns at once.
pub fn spawn_after(delay: std::time::Duration) {
    let _ = std::thread::Builder::new()
        .name("river-system-info".into())
        .spawn(move || {
            std::thread::sleep(delay);
            let mut lines = run_child(FLAG, CHILD_TIMEOUT).unwrap_or_else(|why| {
                vec![format!("System details: collecting them failed ({why})")]
            });
            if let Some(d) = crate::cpu_render::decision() {
                lines.insert(0, d.diagnostics_line());
            }
            river_app::system_info::set(lines);
        });
}

/// Run `river <flag>` as a child and return the lines it printed. Killed after `timeout`.
pub fn run_child(flag: &str, timeout: std::time::Duration) -> Result<Vec<String>, String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe().map_err(|e| format!("no path to River: {e}"))?;
    let mut cmd = Command::new(exe);
    // All three handles explicit: a GUI River may have no valid ones to inherit.
    crate::cpu_render::keep_sentinel_out(&mut cmd);
    cmd.arg(flag)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start: {e}"))?;
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer in {} s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("lost the child: {e}")),
        }
    };
    let mut text = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.by_ref().take(64 * 1024).read_to_string(&mut text);
    }
    if !status.success() {
        return Err(format!("the probe exited with {status}"));
    }
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.chars().take(300).collect())
        .filter(|l: &String| !l.trim().is_empty())
        .take(40)
        .collect();
    if lines.is_empty() {
        return Err("the probe printed nothing".into());
    }
    Ok(lines)
}

fn collect() -> Vec<String> {
    let mut out = Vec::new();
    if let Some(os) = os_build() {
        out.push(format!("OS build: {os}"));
    }
    for name in ["WGPU_ADAPTER_NAME", "WGPU_POWER_PREF", "RUNE_GPU_BACKEND"] {
        // The name River itself sets to draw on the CPU is the "Drawing:" line, not a setting.
        if let Some(v) = std::env::var_os(name).filter(|v| !crate::cpu_render::is_sentinel(v)) {
            out.push(format!("{name} is set: {}", v.to_string_lossy()));
        }
    }
    let adapters = adapters();
    if adapters.is_empty() {
        out.push("Graphics adapter: none found".to_owned());
    }
    out.extend(adapters);
    out
}

/// The backends Rune itself draws with, and no others: on Windows only DX12, because loading
/// Vulkan drivers has crashed processes there (rune `render/device.rs::wgpu_instance`), and a
/// diagnostics probe must not load a driver River never uses.
#[cfg(windows)]
const BACKENDS: wgpu::Backends = wgpu::Backends::DX12;
#[cfg(not(windows))]
const BACKENDS: wgpu::Backends = wgpu::Backends::all();

/// The same descriptor Rune builds (rune `render/device.rs::instance_descriptor`), so the probe
/// loads nothing Rune does not: notably FXC rather than a `dxcompiler.dll` found on PATH, whose
/// incompatible copies crash the first compile.
fn descriptor(allow_noncompliant: bool) -> wgpu::InstanceDescriptor {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = BACKENDS;
    desc.flags
        .remove(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL);
    if allow_noncompliant {
        desc.flags
            .insert(wgpu::InstanceFlags::ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER);
    }
    desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    desc
}

/// Every adapter wgpu can see on the backends Rune uses.
pub fn enumerate() -> Vec<wgpu::AdapterInfo> {
    let mut found =
        pollster::block_on(wgpu::Instance::new(descriptor(false)).enumerate_adapters(BACKENDS));
    // Rune retries with non-conformant Vulkan drivers allowed when none are found (Mesa
    // Honeykrisp on Apple silicon Linux reports conformance 0.0.0.0); so does the probe.
    if found.is_empty() && cfg!(target_os = "linux") {
        found =
            pollster::block_on(wgpu::Instance::new(descriptor(true)).enumerate_adapters(BACKENDS));
    }
    found.iter().map(|a| a.get_info()).collect()
}

/// One line per adapter wgpu can see on the backends Rune uses.
fn adapters() -> Vec<String> {
    enumerate()
        .iter()
        .map(|i| describe(&i.name, i.backend, i.device_type, &i.driver, &i.driver_info))
        .collect()
}

fn describe(
    name: &str,
    backend: wgpu::Backend,
    device_type: wgpu::DeviceType,
    driver: &str,
    driver_info: &str,
) -> String {
    let kind = match device_type {
        wgpu::DeviceType::IntegratedGpu => "integrated GPU",
        wgpu::DeviceType::DiscreteGpu => "discrete GPU",
        wgpu::DeviceType::VirtualGpu => "virtual GPU",
        wgpu::DeviceType::Cpu => "software",
        wgpu::DeviceType::Other => "other",
    };
    let driver = [driver.trim(), driver_info.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let driver = if driver.is_empty() {
        String::new()
    } else {
        format!(", driver {driver}")
    };
    format!(
        "Graphics adapter: {} ({:?}, {kind}{driver})",
        name.trim(),
        backend
    )
}

/// The OS name, release and build, as the OS reports it.
#[cfg(windows)]
pub fn os_build() -> Option<String> {
    let build = reg::string("CurrentBuild").unwrap_or_else(|| "?".into());
    let product = windows_name(&reg::string("ProductName")?, &build);
    let build = match reg::dword("UBR") {
        Some(ubr) => format!("build {build}.{ubr}"),
        None => format!("build {build}"),
    };
    Some(
        match reg::string("DisplayVersion").or_else(|| reg::string("ReleaseId")) {
            Some(release) => format!("{product} ({release}, {build})"),
            None => format!("{product} ({build})"),
        },
    )
}

/// The registry's ProductName still says "Windows 10" on Windows 11; build 22000 is the first
/// Windows 11 release.
#[cfg(any(windows, test))]
fn windows_name(product: &str, build: &str) -> String {
    match (product.strip_prefix("Windows 10"), build.parse::<u32>()) {
        (Some(rest), Ok(b)) if b >= 22000 => format!("Windows 11{rest}"),
        _ => product.to_owned(),
    }
}

#[cfg(target_os = "macos")]
pub fn os_build() -> Option<String> {
    let run = |arg: &str| {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg(arg)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    Some(format!(
        "macOS {} (build {})",
        run("-productVersion")?,
        run("-buildVersion").unwrap_or_else(|| "?".into())
    ))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn os_build() -> Option<String> {
    let text = std::fs::read_to_string("/etc/os-release").ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim_matches('"').to_owned())
}

#[cfg(windows)]
mod reg {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
    };

    const KEY: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn string(name: &str) -> Option<String> {
        let (key, name) = (wide(KEY), wide(name));
        let mut buf = [0u16; 512];
        let mut bytes = std::mem::size_of_val(&buf) as u32;
        // SAFETY: both strings are NUL-terminated; `buf` and `bytes` describe the same
        // writable memory, which outlives the call. RRF_RT_REG_SZ makes the call fail on any
        // other value type, and it NUL-terminates what it returns.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let units = (bytes as usize / 2).min(buf.len());
        let end = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
        let s = String::from_utf16_lossy(&buf[..end]).trim().to_owned();
        (!s.is_empty()).then_some(s)
    }

    pub fn dword(name: &str) -> Option<u32> {
        let (key, name) = (wide(KEY), wide(name));
        let mut value = 0u32;
        let mut bytes = std::mem::size_of::<u32>() as u32;
        // SAFETY: both strings are NUL-terminated; `value` and `bytes` describe four writable
        // bytes that outlive the call; RRF_RT_REG_DWORD refuses any other type.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut value as *mut u32).cast(),
                &mut bytes,
            )
        };
        (status == ERROR_SUCCESS).then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_adapter_line_names_the_backend_kind_and_driver() {
        assert_eq!(
            describe(
                "Microsoft Basic Render Driver",
                wgpu::Backend::Dx12,
                wgpu::DeviceType::Cpu,
                "",
                "10.0.19041.1"
            ),
            "Graphics adapter: Microsoft Basic Render Driver (Dx12, software, driver 10.0.19041.1)"
        );
        assert_eq!(
            describe(
                "llvmpipe",
                wgpu::Backend::Vulkan,
                wgpu::DeviceType::Cpu,
                "",
                ""
            ),
            "Graphics adapter: llvmpipe (Vulkan, software)"
        );
    }

    #[test]
    fn windows_11_is_not_reported_as_windows_10() {
        assert_eq!(windows_name("Windows 10 Pro", "22631"), "Windows 11 Pro");
        assert_eq!(
            windows_name("Windows 10 Enterprise LTSC 2021", "19044"),
            "Windows 10 Enterprise LTSC 2021"
        );
        assert_eq!(windows_name("Windows 10 Pro", "?"), "Windows 10 Pro");
    }

    #[test]
    fn collecting_never_panics_and_always_says_something() {
        let lines = collect();
        assert!(!lines.is_empty());
        assert!(
            lines.iter().any(|l| l.starts_with("Graphics adapter")),
            "an adapter line or the none-found line: {lines:?}"
        );
    }
}
