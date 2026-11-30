//! Enumerates apps that are currently outputting audio, using the
//! AudioHardwareProcess API (macOS 14.2+).
//!
//! Core Audio reports *processes*, and modern apps play sound from helpers
//! ("Google Chrome Helper (Renderer)", "com.apple.WebKit.GPU"). Those are
//! folded back into the app the user actually sees, one entry per app.

use crate::ffi::*;

pub struct AudioApp {
    /// Stable identity across rescans (bundle path, or name for bare tools).
    pub key: String,
    pub name: String,
    /// A representative pid (first audio process of the app).
    pub pid: i32,
    /// `.app` bundle (or executable) to take the icon from.
    pub icon_path: Option<String>,
    /// Every audio process object belonging to this app.
    pub object_ids: Vec<AudioObjectID>,
}

/// kAudioHardwarePropertyProcessObjectList = 'prs#'
fn process_object_ids() -> Vec<AudioObjectID> {
    let mut addr = AudioObjectPropertyAddress {
        selector: fourcc(b"prs#"),
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    unsafe {
        let status = AudioObjectGetPropertyDataSize(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &mut addr,
            0,
            std::ptr::null(),
            &mut size,
        );
        if status != NO_ERR || size == 0 {
            return Vec::new();
        }
        let count = size as usize / std::mem::size_of::<AudioObjectID>();
        let mut ids = vec![0u32; count];
        if AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &mut addr,
            0,
            std::ptr::null(),
            &mut size,
            ids.as_mut_ptr() as *mut _,
        ) != NO_ERR
        {
            return Vec::new();
        }
        ids.truncate(size as usize / std::mem::size_of::<AudioObjectID>());
        ids
    }
}

/// Apps currently playing audio, one entry per app, sorted by name.
pub fn list_audio_apps() -> Vec<AudioApp> {
    let me = std::process::id() as i32;
    let mut apps: Vec<AudioApp> = Vec::new();
    for object_id in process_object_ids() {
        // kAudioProcessPropertyPID = 'ppid', IsRunningOutput = 'piro'
        let Ok(pid) = get_property::<i32>(object_id, fourcc(b"ppid")) else { continue };
        let Ok(running) = get_property::<u32>(object_id, fourcc(b"piro")) else { continue };
        // Our own playback queue is an audio process too — never list it.
        if running == 0 || pid == me || pid <= 0 {
            continue;
        }
        let (key, name, icon_path) = identify(pid);
        match apps.iter_mut().find(|a| a.key == key) {
            Some(app) => app.object_ids.push(object_id),
            None => apps.push(AudioApp { key, name, pid, icon_path, object_ids: vec![object_id] }),
        }
    }
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

/// (key, display name, icon path) for the app a process belongs to.
fn identify(pid: i32) -> (String, String, Option<String>) {
    let own_path = exe_path_for_pid(pid);

    // 1. Inside an .app bundle (the app itself or one of its helpers).
    if let Some(app) = own_path.as_deref().and_then(outermost_app) {
        return (app.clone(), app_display_name(&app), Some(app));
    }

    // 2. XPC / framework service (WebKit, etc.) → the app responsible for it.
    let is_service = own_path
        .as_deref()
        .map(|p| p.contains(".xpc/") || p.contains(".framework/"))
        .unwrap_or(false);
    if is_service {
        if let Some(app) = responsible_pid(pid)
            .filter(|&r| r != pid)
            .and_then(exe_path_for_pid)
            .as_deref()
            .and_then(outermost_app)
        {
            return (app.clone(), app_display_name(&app), Some(app));
        }
    }

    // 3. Plain command-line tool or daemon.
    let name = unsafe { app_name_for_pid(pid) }
        .map(|n| clean(&n))
        .filter(|n| !n.is_empty())
        .or_else(|| {
            own_path
                .as_deref()
                .and_then(|p| p.rsplit('/').next())
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("Process {pid}"));
    (format!("proc:{name}"), name, own_path)
}

/// "/Applications/Google Chrome.app/Contents/…/Google Chrome Helper.app/…"
/// → "/Applications/Google Chrome.app"
fn outermost_app(path: &str) -> Option<String> {
    let idx = path.find(".app/")?;
    Some(path[..idx + 4].to_string())
}

fn app_display_name(app_path: &str) -> String {
    if let Some(name) = unsafe { bundle_display_name(app_path) }
        .map(|n| clean(&n))
        .filter(|n| !n.is_empty())
    {
        return name;
    }
    let file = app_path.rsplit('/').next().unwrap_or(app_path);
    clean(file.strip_suffix(".app").unwrap_or(file))
}

/// Drops invisible direction marks some apps hide in their names
/// (WhatsApp ships a leading U+200E) and trims whitespace.
fn clean(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'))
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_path_resolves_to_the_outer_app() {
        let p = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/1/Helpers/Google Chrome Helper (Renderer).app/Contents/MacOS/Google Chrome Helper (Renderer)";
        assert_eq!(outermost_app(p).as_deref(), Some("/Applications/Google Chrome.app"));
    }

    #[test]
    fn plain_app_path_resolves_to_itself() {
        let p = "/System/Applications/Music.app/Contents/MacOS/Music";
        assert_eq!(outermost_app(p).as_deref(), Some("/System/Applications/Music.app"));
    }

    #[test]
    fn command_line_tools_have_no_app() {
        assert_eq!(outermost_app("/usr/bin/afplay"), None);
        assert_eq!(
            outermost_app("/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU"),
            None
        );
    }

    #[test]
    fn clean_strips_invisible_marks_and_whitespace() {
        assert_eq!(clean("\u{200E}WhatsApp"), "WhatsApp");
        assert_eq!(clean("  Music \u{FEFF}"), "Music");
        assert_eq!(clean("Google Chrome"), "Google Chrome");
    }

    #[test]
    fn display_name_falls_back_to_the_file_name() {
        // No such bundle on disk → name comes from the path.
        assert_eq!(app_display_name("/nonexistent/My Player.app"), "My Player");
    }

    #[test]
    fn display_name_prefers_the_bundle_own_name() {
        // Safari ships on every Mac; its bundle name is "Safari".
        if std::path::Path::new("/Applications/Safari.app").exists() {
            assert_eq!(app_display_name("/Applications/Safari.app"), "Safari");
        }
    }

    #[test]
    fn listing_never_includes_this_process_and_groups_by_key() {
        let apps = list_audio_apps();
        let me = std::process::id() as i32;
        assert!(apps.iter().all(|a| a.pid != me));
        assert!(apps.iter().all(|a| !a.object_ids.is_empty() && !a.name.is_empty()));
        let mut keys: Vec<_> = apps.iter().map(|a| &a.key).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), apps.len(), "one row per app");
    }
}
