/// 注册表字体值名形如 "Microsoft YaHei & Microsoft YaHei UI (TrueType)"，
/// 需要去掉尾部的格式标注、按 "&" 拆开同一条目里捆绑的多个字重/字体族名。
#[cfg(windows)]
fn parse_font_family_names(value_name: &str) -> Vec<String> {
    let without_suffix = value_name
        .rsplit_once(" (")
        .map(|(name, _)| name)
        .unwrap_or(value_name);
    without_suffix
        .split('&')
        .map(|part| part.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

#[cfg(windows)]
fn read_fonts_key(hive: winreg::RegKey) -> Vec<String> {
    let Ok(fonts_key) = hive.open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Fonts")
    else {
        return Vec::new();
    };
    fonts_key
        .enum_values()
        .filter_map(|entry| entry.ok())
        .flat_map(|(name, _)| parse_font_family_names(&name))
        .collect()
}

#[cfg(windows)]
#[tauri::command]
pub(crate) fn list_system_fonts() -> Result<Vec<String>, String> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;

    let mut names: Vec<String> = Vec::new();
    names.extend(read_fonts_key(RegKey::predef(HKEY_LOCAL_MACHINE)));
    names.extend(read_fonts_key(RegKey::predef(HKEY_CURRENT_USER)));

    names.sort();
    names.dedup();
    Ok(names)
}

#[cfg(target_os = "macos")]
#[tauri::command]
pub(crate) fn list_system_fonts() -> Result<Vec<String>, String> {
    crate::macos_native::system_font_families()
}

/// Linux 走 fontconfig 的 `fc-list`（GTK/Qt 都认这套系统字体表）。
#[cfg(target_os = "linux")]
#[tauri::command]
pub(crate) fn list_system_fonts() -> Result<Vec<String>, String> {
    let output = std::process::Command::new("fc-list")
        .args([":", "family"])
        .output()
        .map_err(|error| format!("枚举系统字体失败：{error}"))?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
#[tauri::command]
pub(crate) fn list_system_fonts() -> Result<Vec<String>, String> {
    Ok(Vec::new())
}
