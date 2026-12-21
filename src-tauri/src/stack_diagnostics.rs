

pub(crate) fn prepare_current_thread() {}

pub(crate) fn forget_current_thread() {}

pub(crate) fn install(_app: &tauri::AppHandle) -> Result<(), String> {
    Ok(())
}
