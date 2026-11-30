//! End-to-end checks of the real binary: command-line behaviour and the
//! rendered panel. Nothing here creates a tap, so no audio is touched.

use std::process::Command;

fn vw() -> Command {
    Command::new(env!("CARGO_BIN_EXE_volumewizard"))
}

fn tmp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vw-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// (width, height) from a PNG's IHDR chunk.
fn png_size(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
    let be = |i: usize| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
    (be(16), be(20))
}

fn snapshot(name: &str, args: &[&str]) -> Vec<u8> {
    let path = tmp(name);
    let out = vw().arg("snapshot").arg(&path).args(args).output().unwrap();
    assert!(out.status.success(), "snapshot failed: {}", String::from_utf8_lossy(&out.stderr));
    std::fs::read(&path).unwrap()
}

#[test]
fn unknown_command_prints_usage_and_fails() {
    let out = vw().arg("frobnicate").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Usage:"));
    for cmd in ["wizard", "list", "set chrome 30"] {
        assert!(err.contains(cmd), "usage mentions `{cmd}`");
    }
}

#[test]
fn set_without_arguments_is_a_usage_error() {
    assert_eq!(vw().arg("set").output().unwrap().status.code(), Some(1));
    assert_eq!(vw().args(["set", "chrome"]).output().unwrap().status.code(), Some(1));
    assert_eq!(vw().args(["set", "chrome", "loud"]).output().unwrap().status.code(), Some(1));
}

#[test]
fn set_for_an_app_that_is_not_playing_fails_cleanly() {
    let out = vw().args(["set", "no-such-app-zzz", "50"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("No playing app matches"));
}

#[test]
fn list_succeeds_and_never_lists_itself() {
    let out = vw().arg("list").output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.to_lowercase().contains("volumewizard"));
    assert!(text.contains("No apps are currently playing") || text.contains("1) "));
}

#[test]
fn wizard_with_no_input_exits_without_touching_audio() {
    use std::process::Stdio;
    let out = vw().arg("wizard").stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("VolumeWizard"));
    assert!(!text.contains("is now controlled"));
}

#[test]
fn snapshot_without_a_path_is_a_usage_error() {
    assert_eq!(vw().arg("snapshot").output().unwrap().status.code(), Some(1));
}

#[test]
fn snapshot_to_an_unwritable_path_reports_an_error() {
    let out = vw().args(["snapshot", "/nonexistent-dir-zzz/x.png", "demo"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("snapshot error"));
}

#[test]
fn panel_renders_at_the_designed_proportions() {
    // 320 pt wide; 4 rows → 56 header + (4×52 + 20) body + 44 footer = 328 pt.
    let (w, h) = png_size(&snapshot("four.png", &["demo"]));
    assert!(w >= 320 && w % 320 == 0, "width {w} is a whole multiple of 320 pt");
    assert_eq!(h * 320, w * 328, "{w}×{h} is not 320:328");
}

#[test]
fn panel_height_tracks_the_number_of_apps() {
    let mut last = 0;
    for (rows, points) in [(1usize, 172u32), (2, 224), (3, 276), (8, 536), (20, 1160)] {
        let (w, h) = png_size(&snapshot(&format!("rows{rows}.png"), &[&format!("rows={rows}")]));
        assert_eq!(h * 320, w * points, "{rows} rows should be {points} pt tall");
        assert!(h > last);
        last = h;
    }
}

#[test]
fn empty_state_renders() {
    let (w, h) = png_size(&snapshot("empty.png", &["rows=0"]));
    assert_eq!(h * 320, w * 196, "empty panel is 196 pt tall");
}

#[test]
fn dark_and_light_mode_render_differently() {
    let light = snapshot("light.png", &["demo"]);
    let dark = snapshot("dark.png", &["demo", "dark"]);
    assert_eq!(png_size(&light), png_size(&dark));
    assert_ne!(light, dark);
}

#[test]
fn rendering_is_not_blank() {
    // A blank image compresses to almost nothing; real content does not.
    let empty = snapshot("blank-check-0.png", &["rows=0"]);
    let full = snapshot("blank-check-6.png", &["rows=6"]);
    assert!(empty.len() > 3_000, "empty state has text ({} bytes)", empty.len());
    assert!(full.len() > empty.len() * 2, "rows add icons and controls");
}

#[test]
fn snapshot_of_the_live_list_works() {
    let (w, h) = png_size(&snapshot("live.png", &[]));
    assert!(w >= 320 && h * 320 >= w * 172);
}
