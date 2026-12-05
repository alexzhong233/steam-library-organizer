//! Platform integration ported from `platform_windows.go` / `platform_other.go`.
//!
//! All paths are discovered (registry, home directory, XDG data dir); nothing
//! about the author's machine is baked in.

use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(not(windows))]
use crate::accounts::account_from_login_users;

#[cfg(windows)]
mod win {
    use super::*;
    use winreg::enums::{HKEY_CURRENT_USER, REG_DWORD, REG_SZ};
    use winreg::RegKey;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_NO_MORE_FILES, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{SetConsoleCP, SetConsoleOutputCP};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    // CreateMutexW lives behind windows-sys' `Win32_Security` feature, which is
    // not enabled for this crate. Declare just that one entry point ourselves
    // so Cargo.toml stays untouched.
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            lp_mutex_attributes: *const std::ffi::c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> HANDLE;
    }

    fn reg_value(path: &str, name: &str) -> Result<winreg::RegValue, String> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(path)
            .map_err(|e| e.to_string())?;
        key.get_raw_value(name).map_err(|e| e.to_string())
    }

    pub fn current_account() -> Result<String, String> {
        let value = reg_value(r"Software\Valve\Steam\ActiveProcess", "ActiveUser")
            .map_err(|e| format!("请先登录 Steam：{e}"))?;
        if value.vtype != REG_DWORD || value.bytes.len() != 4 {
            return Err("Steam ActiveUser 格式不支持".to_string());
        }
        let bytes: [u8; 4] = value.bytes[..4]
            .try_into()
            .map_err(|_| "Steam ActiveUser 格式不支持".to_string())?;
        let n = u32::from_le_bytes(bytes);
        if n == 0 {
            return Err("Steam 尚未登录".to_string());
        }
        Ok(n.to_string())
    }

    pub fn steam_root() -> Result<PathBuf, String> {
        let value = reg_value(r"Software\Valve\Steam", "SteamPath")?;
        if value.vtype != REG_SZ || value.bytes.len() % 2 != 0 {
            return Err("SteamPath 格式不支持".to_string());
        }
        let units: Vec<u16> = value
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .collect();
        let text = String::from_utf16_lossy(&units);
        let text = text.split('\0').next().unwrap_or("");
        Ok(PathBuf::from(text.replace('/', "\\")))
    }

    pub fn init_console() {
        unsafe {
            SetConsoleOutputCP(65001);
            SetConsoleCP(65001);
        }
    }

    pub fn acquire_lock() -> Result<Box<dyn FnOnce() + Send>, String> {
        let name: Vec<u16> = "Local\\SteamCollectionImporter-5952-v1"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(format!(
                "无法创建运行锁：{}",
                std::io::Error::last_os_error()
            ));
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return Err("另一个整理工具正在运行，请先关闭它".to_string());
        }
        let raw = handle as usize;
        Ok(Box::new(move || {
            unsafe {
                CloseHandle(raw as HANDLE);
            }
        }))
    }

    pub fn steam_running() -> Result<bool, String> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(format!(
                "无法读取进程列表：{}",
                std::io::Error::last_os_error()
            ));
        }
        let found = (|| -> Result<bool, String> {
            let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
            while ok != 0 {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case("steam.exe") {
                    return Ok(true);
                }
                ok = unsafe { Process32NextW(snapshot, &mut entry) };
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_NO_MORE_FILES {
                Ok(false)
            } else {
                Err(format!("读取进程列表失败：{err}"))
            }
        })();
        unsafe {
            CloseHandle(snapshot);
        }
        found
    }

    pub fn launch_steam(root: &Path, debug: bool, port: u16) -> Result<(), String> {
        let mut args: Vec<String> = Vec::new();
        if debug {
            args.push("-cef-enable-debugging".to_string());
            args.push(format!("-devtools-port={port}"));
        }
        Command::new(root.join("steam.exe"))
            .args(&args)
            .current_dir(root)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn request_shutdown(root: &Path) -> Result<(), String> {
        Command::new(root.join("steam.exe"))
            .arg("-shutdown")
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn open_folder(path: &Path) -> Result<(), String> {
        Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn open_gui(url: &str) -> Result<(), String> {
        Command::new("rundll32.exe")
            .arg("url.dll,FileProtocolHandler")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;

    pub fn steam_root() -> Result<PathBuf, String> {
        let home = dirs::home_dir().ok_or_else(|| "无法获取用户目录".to_string())?;
        let path = home.join("Library").join("Application Support").join("Steam");
        if !path.is_dir() {
            return Err(format!("找不到 Steam 安装目录：{}", path.display()));
        }
        Ok(path)
    }

    pub fn steam_running() -> Result<bool, String> {
        Ok(Command::new("pgrep")
            .args(["-x", "steam_osx"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false))
    }

    pub fn launch_steam(_root: &Path, debug: bool, port: u16) -> Result<(), String> {
        let mut args = vec!["-a".to_string(), "Steam".to_string(), "--args".to_string()];
        if debug {
            args.push("-cef-enable-debugging".to_string());
            args.push(format!("-devtools-port={port}"));
        }
        let output = Command::new("open")
            .args(&args)
            .output()
            .map_err(|e| format!("启动 Steam 失败：{e}"))?;
        if !output.status.success() {
            let mut detail = String::new();
            detail.push_str(&String::from_utf8_lossy(&output.stdout));
            detail.push_str(&String::from_utf8_lossy(&output.stderr));
            return Err(format!(
                "启动 Steam 失败：{}；{}",
                output.status,
                detail.trim()
            ));
        }
        Ok(())
    }

    pub fn request_shutdown(root: &Path) -> Result<(), String> {
        let path = root
            .join("Steam.AppBundle")
            .join("Steam")
            .join("Contents")
            .join("MacOS")
            .join("steam_osx");
        Command::new(path)
            .arg("-shutdown")
            .spawn()
            .map_err(|e| format!("请求 Steam 退出失败：{e}"))?;
        Ok(())
    }

    pub fn open_folder(path: &Path) -> Result<(), String> {
        Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn open_gui(url: &str) -> Result<(), String> {
        Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    pub fn steam_root() -> Result<PathBuf, String> {
        let mut candidates = Vec::new();
        if let Some(data) = dirs::data_dir() {
            candidates.push(data.join("Steam"));
        }
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join(".steam").join("steam"));
            candidates.push(home.join("Steam"));
        }
        for path in candidates {
            if path.is_dir() {
                return Ok(path);
            }
        }
        Err("未找到 Steam 安装目录".to_string())
    }

    pub fn steam_running() -> Result<bool, String> {
        Ok(Command::new("pgrep")
            .args(["-x", "steam"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false))
    }

    fn launcher(root: &Path) -> Command {
        let script = root.join("steam.sh");
        if script.is_file() {
            Command::new(script)
        } else {
            Command::new("steam")
        }
    }

    pub fn launch_steam(root: &Path, debug: bool, port: u16) -> Result<(), String> {
        let mut cmd = launcher(root);
        if debug {
            cmd.args([
                "-cef-enable-debugging".to_string(),
                format!("-devtools-port={port}"),
            ]);
        }
        cmd.spawn().map_err(|e| format!("启动 Steam 失败：{e}"))?;
        Ok(())
    }

    pub fn request_shutdown(root: &Path) -> Result<(), String> {
        launcher(root)
            .arg("-shutdown")
            .spawn()
            .map_err(|e| format!("请求 Steam 退出失败：{e}"))?;
        Ok(())
    }

    pub fn open_folder(path: &Path) -> Result<(), String> {
        Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn open_gui(url: &str) -> Result<(), String> {
        Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Windows registry `ActiveUser` (DWORD); elsewhere loginusers.vdf.
pub fn current_account() -> Result<String, String> {
    #[cfg(windows)]
    {
        win::current_account()
    }
    #[cfg(target_os = "macos")]
    {
        read_loginusers_account()
    }
    #[cfg(target_os = "linux")]
    {
        read_loginusers_account()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err("当前平台未实现 Steam 账号检测".to_string())
    }
}

#[cfg(not(windows))]
fn read_loginusers_account() -> Result<String, String> {
    let path = steam_root()?.join("config").join("loginusers.vdf");
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("无法读取 Steam 最近登录账号：{e}"))?;
    account_from_login_users(&String::from_utf8_lossy(&bytes))
}

/// Steam installation directory.
pub fn steam_root() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        win::steam_root()
    }
    #[cfg(target_os = "macos")]
    {
        mac::steam_root()
    }
    #[cfg(target_os = "linux")]
    {
        linux::steam_root()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err("当前平台未实现 Steam 路径检测".to_string())
    }
}

/// Force UTF-8 console output on Windows; no-op elsewhere.
pub fn init_console() {
    #[cfg(windows)]
    win::init_console();
    #[cfg(not(windows))]
    {}
}

/// Single-instance guard. The returned closure releases the lock and is `Send`.
#[cfg(windows)]
pub fn acquire_lock() -> Result<Box<dyn FnOnce() + Send>, String> {
    win::acquire_lock()
}

#[cfg(not(windows))]
pub fn acquire_lock() -> Result<Box<dyn FnOnce() + Send>, String> {
    Ok(Box::new(|| {}))
}

/// Whether the Steam client process is running.
pub fn steam_running() -> Result<bool, String> {
    #[cfg(windows)]
    {
        win::steam_running()
    }
    #[cfg(target_os = "macos")]
    {
        mac::steam_running()
    }
    #[cfg(target_os = "linux")]
    {
        linux::steam_running()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err("当前平台未实现 Steam 进程检测".to_string())
    }
}

/// Start Steam, optionally in CDP-debug mode.
pub fn launch_steam(root: &Path, debug: bool, port: u16) -> Result<(), String> {
    #[cfg(windows)]
    {
        win::launch_steam(root, debug, port)
    }
    #[cfg(target_os = "macos")]
    {
        mac::launch_steam(root, debug, port)
    }
    #[cfg(target_os = "linux")]
    {
        linux::launch_steam(root, debug, port)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = (root, debug, port);
        Err("当前平台未实现 Steam 启动".to_string())
    }
}

/// Ask Steam to shut down normally (never kill it).
pub fn request_shutdown(root: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        win::request_shutdown(root)
    }
    #[cfg(target_os = "macos")]
    {
        mac::request_shutdown(root)
    }
    #[cfg(target_os = "linux")]
    {
        linux::request_shutdown(root)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = root;
        Err("当前平台未实现 Steam 退出".to_string())
    }
}

pub fn open_folder(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        win::open_folder(path)
    }
    #[cfg(target_os = "macos")]
    {
        mac::open_folder(path)
    }
    #[cfg(target_os = "linux")]
    {
        linux::open_folder(path)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Err("当前平台未实现打开目录".to_string())
    }
}

pub fn open_gui(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        win::open_gui(url)
    }
    #[cfg(target_os = "macos")]
    {
        mac::open_gui(url)
    }
    #[cfg(target_os = "linux")]
    {
        linux::open_gui(url)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = url;
        Err("当前平台未实现打开浏览器".to_string())
    }
}

/// Portable data lives next to the executable, except inside a macOS .app
/// bundle where it must sit *outside* the bundle so upgrades keep the reports.
pub fn tool_directory(executable: &Path) -> PathBuf {
    let parent = executable.parent().unwrap_or_else(|| Path::new("."));
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    if dir.file_name() == Some(std::ffi::OsStr::new("MacOS")) {
        if let Some(contents) = dir.parent() {
            if contents.file_name() == Some(std::ffi::OsStr::new("Contents")) {
                if let Some(bundle) = contents.parent() {
                    let is_app = bundle
                        .file_name()
                        .map(|n| n.to_string_lossy().to_lowercase().ends_with(".app"))
                        .unwrap_or(false);
                    if is_app {
                        if let Some(outside) = bundle.parent() {
                            return outside.to_path_buf();
                        }
                    }
                }
            }
        }
    }
    dir.to_path_buf()
}

pub fn platform_check() -> Result<(), String> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err("当前平台未实现".to_string())
    }
}
