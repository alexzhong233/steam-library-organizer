use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

pub const BRIDGE_SOURCE: &str = include_str!("../bridge.js");
pub const INDEX_HTML: &str = include_str!("../web/index.html");
pub const APP_CSS: &str = include_str!("../web/app.css");
pub const APP_JS: &str = include_str!("../web/app.js");
pub const REVIEW_HTML: &str = include_str!("../web/review.html");
pub const LOGO_PNG: &[u8] = include_bytes!("../web/logo.png");
pub const LOGO_ICO: &[u8] = include_bytes!("../web/logo.ico");

pub const DEFAULT_CDP_PORT: u16 = 8080;
pub const DESKTOP_FLAG: &str = "<script>window.__desktopShell=true</script>";

pub fn version() -> &'static str {
    option_env!("SCI_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub fn normalize_cdp_port(port: u16) -> u16 {
    if port == 0 {
        DEFAULT_CDP_PORT
    } else {
        port
    }
}

pub fn steam64(account: &str) -> String {
    match account.parse::<u32>() {
        Ok(n) => (76561197960265728u64 + u64::from(n)).to_string(),
        Err(_) => "未知".to_string(),
    }
}

pub fn build_gui_html(desktop_shell: bool) -> String {
    let page = INDEX_HTML.replacen("{{CSS}}", APP_CSS, 1);
    let page = page.replacen("{{JS}}", APP_JS, 1);
    if !desktop_shell {
        return page;
    }
    page.replacen("</head>", &format!("{DESKTOP_FLAG}</head>"), 1)
}

pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    write_bytes_atomic(path, &bytes)
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = Path::new(&format!("{}.tmp", path.display())).to_path_buf();
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}
