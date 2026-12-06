use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const LANG_EN_US: u16 = 0x0409;

fn push_res_record(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(data);
    let rem = out.len() & 3;
    if rem != 0 {
        out.resize(out.len() + (4 - rem), 0);
    }
}

fn build_win32_icon_res(ico_path: &Path) -> Result<Vec<u8>, String> {
    let ico = fs::read(ico_path).map_err(|e| format!("failed to read {}: {e}", ico_path.display()))?;
    if ico.len() < 6 {
        return Err("logo.ico is too short".to_string());
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let res_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || res_type != 1 || count == 0 {
        return Err("logo.ico has invalid ICONDIR header".to_string());
    }
    let table_end = 6 + count * 16;
    if ico.len() < table_end {
        return Err("logo.ico directory truncated".to_string());
    }

    let mut out = Vec::with_capacity(ico.len() + 512);
    // Standard Win32 .res file begins with a 32-byte null resource header.
    push_res_record(&mut out, 0, 0, 0, 0, &[]);

    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&ico[..6]);

    for index in 0..count {
        let off = 6 + index * 16;
        let entry = &ico[off..off + 16];
        let byte_len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_off = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let img_end = img_off
            .checked_add(byte_len)
            .ok_or_else(|| "icon image offset overflow".to_string())?;
        if img_end > ico.len() {
            return Err("logo.ico image payload out of bounds".to_string());
        }
        let icon_id = u16::try_from(index + 1).map_err(|_| "too many icons".to_string())?;
        push_res_record(
            &mut out,
            RT_ICON,
            icon_id,
            0x1010,
            LANG_EN_US,
            &ico[img_off..img_end],
        );
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_record(&mut out, RT_GROUP_ICON, 1, 0x1030, LANG_EN_US, &group);
    Ok(out)
}

fn main() {
    println!("cargo:rerun-if-changed=web/logo.ico");
    println!("cargo:rerun-if-env-changed=SCI_VERSION");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        let manifest_dir = PathBuf::from(
            env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
        );
        let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
        let res_bytes = build_win32_icon_res(&manifest_dir.join("web/logo.ico"))
            .expect("failed to generate Win32 icon resource");
        let res_path = out_dir.join("app_icon.res");
        fs::write(&res_path, res_bytes).expect("failed to write app_icon.res");
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}
