//! The Windows-specific parts: inventory sources, elevation, processes, PATH.
//! On other platforms (unit tests, `cargo check` on Linux) every entry point
//! fails with "Windows only".

use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;

use super::inventory::Item;

/// `%SCOOP%`, else `%USERPROFILE%\scoop`.
pub fn scoop_root() -> PathBuf {
    match std::env::var_os("SCOOP") {
        Some(s) => PathBuf::from(s),
        None => home().join("scoop"),
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default()
}

/// Every match for `name` on PATH, in PATH order, trying the extensions
/// CreateProcess and cmd would (.exe, .cmd, .bat). Like `Get-Command -All`.
pub fn which_all(name: &str) -> Vec<PathBuf> {
    let Some(path) = std::env::var_os("PATH") else { return vec![] };
    let mut out = vec![];
    for dir in std::env::split_paths(&path) {
        for ext in ["exe", "cmd", "bat"] {
            let candidate = dir.join(format!("{name}.{ext}"));
            // App execution aliases (winget.exe in WindowsApps) are reparse
            // points that metadata() cannot follow; they still run.
            if candidate.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                out.push(candidate);
            }
        }
    }
    out
}

pub fn which(name: &str) -> Option<PathBuf> {
    which_all(name).into_iter().next()
}

/// Runs `cmd`, inheriting the console, and returns its exit code.
pub fn status(cmd: &mut Command) -> Result<i32> {
    let st = cmd.status()?;
    Ok(st.code().unwrap_or(-1))
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub use stub::*;

#[cfg(windows)]
mod imp {
    use super::super::inventory::Origin;
    use super::*;
    use anyhow::{Context, bail};
    use std::os::windows::process::CommandExt;
    use windows::ApplicationModel::PackageSignatureKind;
    use windows::Management::Deployment::{PackageManager, PackageTypes};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, PCWSTR};

    const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
    const UNINSTALL_WOW: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";

    pub fn is_elevated() -> bool {
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION::default();
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut _ as *mut _),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elevation.TokenIsElevated != 0
        }
    }

    /// Everything installed: both Uninstall views of HKLM plus HKCU (what
    /// Settings > Apps lists), the user's AppX packages, Scoop apps. Hidden
    /// components, updates and patches are skipped, as Settings does.
    pub fn inventory() -> Vec<Item> {
        let mut items = vec![];
        let roots = [
            (Origin::Hklm, windows_registry::LOCAL_MACHINE, UNINSTALL),
            (Origin::Hklm32, windows_registry::LOCAL_MACHINE, UNINSTALL_WOW),
            (Origin::Hkcu, windows_registry::CURRENT_USER, UNINSTALL),
        ];
        for (origin, hive, path) in roots {
            let Ok(root) = hive.open(path) else { continue };
            let Ok(keys) = root.keys() else { continue };
            for name in keys {
                let Ok(key) = root.open(&name) else { continue };
                let Ok(display) = key.get_string("DisplayName") else { continue };
                if display.is_empty()
                    || key.get_u32("SystemComponent").is_ok_and(|v| v == 1)
                    || key.get_string("ParentKeyName").is_ok_and(|v| !v.is_empty())
                    || key.get_string("ReleaseType").is_ok_and(|v| !v.is_empty())
                {
                    continue;
                }
                let version = key.get_string("DisplayVersion").unwrap_or_default();
                items.push(Item { origin, key: name, name: display, version });
            }
        }
        match appx() {
            Ok(mut a) => items.append(&mut a),
            Err(e) => crate::ui::warn(&format!("AppX packages not listed: {e:#}")),
        }
        let apps = scoop_root().join("apps");
        if let Ok(dirs) = std::fs::read_dir(&apps) {
            for d in dirs.flatten() {
                if !d.path().is_dir() {
                    continue;
                }
                let name = d.file_name().to_string_lossy().into_owned();
                if name.eq_ignore_ascii_case("scoop") {
                    continue;
                }
                items.push(Item { origin: Origin::Scoop, key: name.clone(), name, version: String::new() });
            }
        }
        items
    }

    /// The current user's main packages, minus frameworks and Windows' own
    /// (system-signed) ones. `Get-AppxPackage` also hides NonRemovable
    /// packages, which WinRT does not expose; those are system-signed anyway.
    fn appx() -> Result<Vec<Item>> {
        let pm = PackageManager::new()?;
        // An empty SID means the current user; needs no elevation.
        let packages = pm.FindPackagesByUserSecurityIdWithPackageTypes(&HSTRING::new(), PackageTypes::Main)?;
        let mut items = vec![];
        for p in packages {
            if p.IsFramework().unwrap_or(false) || p.SignatureKind()? == PackageSignatureKind::System {
                continue;
            }
            let id = p.Id()?;
            let v = id.Version()?;
            items.push(Item {
                origin: Origin::AppX,
                key: id.FamilyName()?.to_string_lossy(),
                name: id.Name()?.to_string_lossy(),
                version: format!("{}.{}.{}.{}", v.Major, v.Minor, v.Build, v.Revision),
            });
        }
        Ok(items)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn expand(s: &str) -> String {
        let src = HSTRING::from(s);
        unsafe {
            let n = ExpandEnvironmentStringsW(&src, None);
            if n == 0 {
                return s.to_string();
            }
            let mut buf = vec![0u16; n as usize];
            let m = ExpandEnvironmentStringsW(&src, Some(&mut buf));
            if m == 0 || m > n {
                return s.to_string();
            }
            String::from_utf16_lossy(&buf[..m as usize - 1])
        }
    }

    /// Re-reads PATH from the registry (machine, then user), so tools that
    /// installers just added are found without a new console.
    pub fn refresh_path() {
        let machine = windows_registry::LOCAL_MACHINE
            .open(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment")
            .and_then(|k| k.get_string("Path"))
            .unwrap_or_default();
        let user =
            windows_registry::CURRENT_USER.open("Environment").and_then(|k| k.get_string("Path")).unwrap_or_default();
        let joined = [machine, user].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(";");
        if !joined.is_empty() {
            // SAFETY: single-threaded at this point; no other thread reads the environment.
            unsafe { std::env::set_var("PATH", expand(&joined)) };
        }
    }

    /// Runs `file` with a raw (already quoted) command line and waits. With
    /// `elevated`, through ShellExecuteEx "runas": one UAC prompt, own window.
    pub fn run_raw(file: &std::path::Path, params: &str, elevated: bool) -> Result<i32> {
        if !elevated {
            let mut cmd = Command::new(file);
            if !params.is_empty() {
                cmd.raw_arg(params);
            }
            return status(&mut cmd).with_context(|| format!("starting {}", file.display()));
        }
        let verb = wide("runas");
        let file_w = wide(&file.to_string_lossy());
        let params_w = wide(params);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe {
            ShellExecuteExW(&mut info).with_context(|| format!("elevating {} (UAC declined?)", file.display()))?;
            if info.hProcess.is_invalid() {
                bail!("{}: no process handle", file.display());
            }
            WaitForSingleObject(info.hProcess, INFINITE);
            let mut code = 0u32;
            let got = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
            got?;
            Ok(code as i32)
        }
    }
}

#[cfg(not(windows))]
mod stub {
    use super::*;
    use anyhow::bail;

    pub fn is_elevated() -> bool {
        false
    }
    pub fn inventory() -> Vec<Item> {
        vec![]
    }
    pub fn refresh_path() {}
    pub fn run_raw(_file: &std::path::Path, _params: &str, _elevated: bool) -> Result<i32> {
        bail!("Windows only")
    }
}
