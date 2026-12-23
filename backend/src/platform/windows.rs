//! Windows specifics: Mica on Windows 11, nothing on Windows 10 (see ui-spec §0.3).

use tauri::window::{Effect, EffectsBuilder};
use tauri::{Runtime, WebviewWindow};

use crate::error::AppError;

/// First Windows 11 build (Mica needs it).
const WIN11_BUILD: u32 = 22000;

/// Windows build number (0 when it cannot be read).
pub fn build_number() -> u32 {
    windows_version::OsVersion::current().build
}

/// True on Windows 11 (build >= 22000).
pub fn mica_supported() -> bool {
    build_number() >= WIN11_BUILD
}

/// Mica on Windows 11; nothing on Windows 10 (the frontend paints the solid fallback ring).
pub fn apply_effects<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), AppError> {
    if !mica_supported() {
        log::info!(
            "window effects: Windows build {} has no Mica, using the solid fallback",
            build_number()
        );
        return Ok(());
    }
    window.set_effects(EffectsBuilder::new().effect(Effect::Mica).build())?;
    log::info!("window effects: Mica applied");
    Ok(())
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(key: i32) -> i16;
}

/// True while the left or right mouse button is down (either may be the primary one).
pub fn mouse_pressed() -> bool {
    const VK_LBUTTON: i32 = 1;
    const VK_RBUTTON: i32 = 2;
    // SAFETY: no pointers involved; the sign bit is "down right now".
    [VK_LBUTTON, VK_RBUTTON]
        .iter()
        .any(|&k| unsafe { GetAsyncKeyState(k) } < 0)
}
