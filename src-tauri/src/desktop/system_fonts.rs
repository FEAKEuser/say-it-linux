/// Linux 走 fontconfig 的 `fc-list`（GTK/Qt 都认这套系统字体表）。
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
