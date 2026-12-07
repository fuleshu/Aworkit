//! Native presentation bindings shared by the Tauri command boundary.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime, Theme, WebviewWindow, menu::*};
use tauri_plugin_dialog::{DialogExt, FilePath, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

const MAX_TITLE_BYTES: usize = 256;
const MAX_MESSAGE_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NativeAppearanceV1 {
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum NativeWindowActionV1 {
    Show,
    Hide,
    Focus,
    Minimize,
    ToggleMaximize,
    ToggleFullscreen,
    Close,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativePresentationCapabilitiesV1 {
    pub platform: &'static str,
    pub appearance: bool,
    pub application_menu: bool,
    pub file_dialogs: bool,
    pub message_dialogs: bool,
    pub notifications: bool,
    pub window_lifecycle: bool,
    pub accessible_workbench_fallback: bool,
}

#[must_use]
pub const fn capabilities() -> NativePresentationCapabilitiesV1 {
    NativePresentationCapabilitiesV1 {
        platform: std::env::consts::OS,
        appearance: cfg!(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux"
        )),
        application_menu: true,
        file_dialogs: true,
        message_dialogs: true,
        notifications: true,
        window_lifecycle: true,
        accessible_workbench_fallback: true,
    }
}

pub fn install_application_menu<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let file = SubmenuBuilder::new(app, "File")
        .text("aworkit.new-chat", "New Chat")
        .separator()
        .text("aworkit.settings", "Settings…")
        .separator()
        .close_window()
        .item(
            &MenuItemBuilder::with_id("aworkit.quit", "Quit")
                .accelerator("CmdOrCtrl+Q")
                .build(app)?,
        )
        .build()?;
    let edit = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    let view = SubmenuBuilder::new(app, "View")
        .text("aworkit.chat", "Chat")
        .text("aworkit.workflows", "Workflows")
        .text("aworkit.management", "Management")
        .separator()
        .fullscreen()
        .build()?;
    let help = SubmenuBuilder::new(app, "Help")
        .item(
            &MenuItemBuilder::with_id("aworkit.documentation", "Documentation")
                .accelerator("F1")
                .build(app)?,
        )
        .separator()
        .text("aworkit.about", "About")
        .build()?;
    let menu = MenuBuilder::new(app)
        .items(&[&file, &edit, &view, &help])
        .build()?;
    app.set_menu(menu)?;
    Ok(())
}

pub fn forward_menu_event<R: Runtime>(app: &AppHandle<R>, event: MenuEvent) {
    let id = event.id().as_ref();
    // Route Quit through the same awaited layout save as the caption close.
    if id == "aworkit.quit" {
        if let Some(window) = app.get_webview_window("main") {
            if let Err(error) = window.close() {
                eprintln!("aworkit: could not request close: {error}");
            }
        }
        return;
    }
    if id.starts_with("aworkit.") {
        let _ = app.emit("aworkit:native-menu", id);
    }
}

pub fn apply_appearance<R: Runtime>(
    window: &WebviewWindow<R>,
    appearance: NativeAppearanceV1,
) -> Result<(), String> {
    let theme = match appearance {
        NativeAppearanceV1::System => None,
        NativeAppearanceV1::Light => Some(Theme::Light),
        NativeAppearanceV1::Dark => Some(Theme::Dark),
    };
    window.set_theme(theme).map_err(|error| error.to_string())
}

pub fn apply_window_action<R: Runtime>(
    window: &WebviewWindow<R>,
    action: NativeWindowActionV1,
) -> Result<(), String> {
    match action {
        NativeWindowActionV1::Show => window.show(),
        NativeWindowActionV1::Hide => window.hide(),
        NativeWindowActionV1::Focus => window.show().and_then(|()| window.set_focus()),
        NativeWindowActionV1::Minimize => window.minimize(),
        NativeWindowActionV1::ToggleMaximize => window.is_maximized().and_then(|maximized| {
            if maximized {
                window.unmaximize()
            } else {
                window.maximize()
            }
        }),
        NativeWindowActionV1::ToggleFullscreen => window
            .is_fullscreen()
            .and_then(|current| window.set_fullscreen(!current)),
        NativeWindowActionV1::Close => window.close(),
    }
    .map_err(|error| error.to_string())
}

pub fn show_notification<R: Runtime>(
    app: &AppHandle<R>,
    title: String,
    body: String,
) -> Result<(), String> {
    validate_text(&title, &body)?;
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|error| error.to_string())
}

pub fn confirm_message<R: Runtime>(
    app: &AppHandle<R>,
    title: String,
    body: String,
) -> Result<bool, String> {
    validate_text(&title, &body)?;
    Ok(app
        .dialog()
        .message(body)
        .title(title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Confirm".to_owned(),
            "Cancel".to_owned(),
        ))
        .blocking_show())
}

pub fn show_message<R: Runtime>(
    app: &AppHandle<R>,
    title: String,
    body: String,
) -> Result<(), String> {
    validate_text(&title, &body)?;
    app.dialog()
        .message(body)
        .title(title)
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::Ok)
        .blocking_show();
    Ok(())
}

/// Bound on the extension filter a question may request.
pub const MAXIMUM_PICK_EXTENSIONS: usize = 16;

/// Opens the operating system's file chooser. `extensions` narrows the visible
/// files when the caller knows what it needs; an empty list offers everything.
///
/// The chooser opens in the folder this session last browsed to, so a dialog
/// does not restart at the application's own directory.
pub fn pick_file<R: Runtime>(app: &AppHandle<R>, extensions: &[String]) -> Option<FilePath> {
    let mut dialog =
        crate::dialog_session::seed(app.dialog().file().set_title("Open Aworkit file"));
    if !extensions.is_empty() {
        let filters = extensions.iter().map(String::as_str).collect::<Vec<_>>();
        dialog = dialog.add_filter("Requested files", &filters);
    }
    let chosen = dialog.blocking_pick_file();
    if let Some(path) = chosen.as_ref() {
        crate::dialog_session::remember_chosen_file(path);
    }
    chosen
}

pub fn pick_folder<R: Runtime>(app: &AppHandle<R>) -> Option<FilePath> {
    let chosen =
        crate::dialog_session::seed(app.dialog().file().set_title("Choose workspace folder"))
            .blocking_pick_folder();
    if let Some(path) = chosen.as_ref() {
        crate::dialog_session::remember_chosen_folder(path);
    }
    chosen
}

/// Shows the operating system's image chooser for the Chat composer.
///
/// Multi-select, filtered to the formats the image store accepts, and seeded
/// from the same session folder as every other chooser. Returns the chosen
/// paths in the order the user sees them, or an empty list when cancelled.
pub fn pick_images<R: Runtime>(
    app: &AppHandle<R>,
    extensions: &[String],
) -> Result<Vec<FilePath>, String> {
    let mut dialog = crate::dialog_session::seed(app.dialog().file().set_title("Add images"));
    if !extensions.is_empty() {
        let filters = extensions.iter().map(String::as_str).collect::<Vec<_>>();
        dialog = dialog.add_filter("Images", &filters);
    }
    let Some(chosen) = dialog.blocking_pick_files() else {
        return Ok(Vec::new());
    };
    if let Some(first) = chosen.first() {
        crate::dialog_session::remember_chosen_file(first);
    }
    Ok(chosen)
}

fn validate_text(title: &str, body: &str) -> Result<(), String> {
    if title.trim().is_empty()
        || title.len() > MAX_TITLE_BYTES
        || body.trim().is_empty()
        || body.len() > MAX_MESSAGE_BYTES
    {
        return Err("native presentation text is empty or exceeds its bound".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_report_includes_accessible_fallback_and_current_platform() {
        let report = capabilities();
        assert!(!report.platform.is_empty());
        assert!(report.accessible_workbench_fallback);
        assert!(report.window_lifecycle && report.file_dialogs && report.message_dialogs);
    }

    #[test]
    fn native_message_bounds_are_fail_closed() {
        assert!(validate_text("", "body").is_err());
        assert!(validate_text("title", "").is_err());
        assert!(validate_text("title", &"x".repeat(MAX_MESSAGE_BYTES + 1)).is_err());
    }
}
