//! VolumeWizard — per-app volume control for macOS (Rust).
//!
//! Usage:
//!   volumewizard                    menu-bar mixer (GUI)
//!   volumewizard wizard             interactive terminal wizard
//!   volumewizard list               show apps currently playing audio
//!   volumewizard set chrome 30      set an app's volume % and hold (Ctrl-C stops)

mod ffi;
mod node;
mod procs;
mod ring;
mod ui;

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use node::AppVolumeNode;
use procs::AudioApp;

static NODES: Mutex<Vec<Box<AppVolumeNode>>> = Mutex::new(Vec::new());
static IN_WIZARD: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: i32) {
    unsafe {
        // Best-effort cleanup so audio routing is restored on Ctrl-C/TERM.
        shutdown();
        libc::_exit(0);
    }

    fn shutdown() {
        if let Ok(mut nodes) = NODES.try_lock() {
            for n in nodes.iter_mut() {
                n.stop();
            }
            nodes.clear();
        }
        ui::shutdown_ui();
    }
}

unsafe fn shutdown_nodes() {
    if let Ok(mut nodes) = NODES.lock() {
        for n in nodes.iter_mut() {
            n.stop();
        }
        nodes.clear();
    }
}

mod libc {
    use std::ffi::c_int;
    extern "C" {
        pub fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
        pub fn _exit(code: c_int) -> !;
    }
    pub const SIGINT: c_int = 2;
    pub const SIGTERM: c_int = 15;
}

fn clamp_volume(pct: f64) -> f32 {
    (pct.clamp(0.0, 200.0) / 100.0) as f32
}

fn find_matching(query: &str, procs: &[AudioApp]) -> Vec<usize> {
    let q = query.to_lowercase();
    (0..procs.len())
        .filter(|&i| procs[i].name.to_lowercase().contains(&q))
        .collect()
}

fn print_processes(procs: &[AudioApp]) {
    if procs.is_empty() {
        println!("No apps are currently playing audio.");
        return;
    }
    for (i, p) in procs.iter().enumerate() {
        println!("  {}) {}  (pid {})", i + 1, p.name, p.pid);
    }
}

fn start_node(p: &AudioApp, volume: f32) -> Result<Box<AppVolumeNode>, String> {
    let mut node = AppVolumeNode::new(p);
    node.set_initial_volume(volume);
    node.start()?;
    Ok(node)
}

const PERMISSION_HINT: &str = "allow this terminal under System Settings → Privacy & Security → \
     Screen & System Audio Recording, then run again";

fn warn_if_starved() {
    let guard = NODES.lock().unwrap();
    for n in guard.iter() {
        if std::env::var_os("VW_DEBUG").is_some() {
            let (callbacks, peak) = n.stats();
            eprintln!("[debug] {}: {callbacks} capture callbacks, input peak {peak}", n.app_name);
        }
        if n.is_starved(std::time::Duration::from_secs(2)) {
            eprintln!("! No sound is arriving from {}. If it is playing, {PERMISSION_HINT}.", n.app_name);
        }
    }
}

fn list_command() {
    print_processes(&procs::list_audio_apps());
}

fn set_command(name: &str, percent: f64) -> ! {
    let procs = procs::list_audio_apps();
    let matches = find_matching(name, &procs);
    if matches.is_empty() {
        eprintln!("No playing app matches \"{name}\". Playing apps:");
        print_processes(&procs);
        std::process::exit(1);
    }
    let vol = clamp_volume(percent);
    let mut started = 0usize;
    {
        let mut guard = NODES.lock().unwrap();
        for &i in &matches {
            match start_node(&procs[i], vol) {
                Ok(node) => {
                    println!("✓ {} (pid {}) → {}%", node.app_name, node.pid, (vol * 100.0) as i32);
                    guard.push(node);
                    started += 1;
                }
                Err(e) => eprintln!("✗ {}: {e}", procs[i].name),
            }
        }
    }
    if started == 0 {
        std::process::exit(1);
    }
    println!("Holding… press Ctrl-C to restore normal audio and quit.");
    std::thread::sleep(std::time::Duration::from_millis(2500));
    warn_if_starved();
    loop {
        std::thread::park();
    }
}

fn wizard() {
    println!("╔══════════════════════════════════════════╗");
    println!("║        🔊  VolumeWizard for macOS        ║");
    println!("║   Per-app volume control, live mixing    ║");
    println!("╚══════════════════════════════════════════╝");

    let mut procs = procs::list_audio_apps();
    println!("Apps currently playing audio:");
    print_processes(&procs);
    if procs.is_empty() {
        println!("\nStart playing audio in an app, then run again.");
        return;
    }

    print!("\nPick apps to control (numbers or names, e.g. \"1,3\" or \"chrome\"): ");
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() || line.trim().is_empty() {
        println!("Nothing selected. Bye.");
        return;
    }

    let mut chosen: Vec<usize> = Vec::new();
    for token in line.trim().split(',').map(str::trim) {
        if let Ok(n) = token.parse::<usize>() {
            if (1..=procs.len()).contains(&n) && !chosen.contains(&(n - 1)) {
                chosen.push(n - 1);
            }
        } else {
            for i in find_matching(token, &procs) {
                if !chosen.contains(&i) {
                    chosen.push(i);
                }
            }
        }
    }
    if chosen.is_empty() {
        println!("No apps matched. Bye.");
        return;
    }

    println!("\nStarting per-app taps… (macOS may ask for audio permission once)");
    {
        let mut guard = NODES.lock().unwrap();
        for &i in &chosen {
            match start_node(&procs[i], 1.0) {
                Ok(node) => {
                    println!("✓ {} (pid {}) is now controlled at 100%", node.app_name, node.pid);
                    guard.push(node);
                }
                Err(e) => eprintln!("✗ {}: {e}", procs[i].name),
            }
        }
        if guard.is_empty() {
            return;
        }
    }

    println!();
    println!("── Console ── type a command and press Return ──────────────");
    println!("  <app> <0-200>   set that app's volume %   (e.g. \"chrome 30\")");
    println!("  list            show current volumes");
    println!("  quit            restore normal audio and exit");
    println!("─────────────────────────────────────────────────────────────");

    let stdin = std::io::stdin();
    loop {
        print!("> ");
        std::io::stdout().flush().unwrap();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => break,
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "quit" | "q" | "exit" => break,
            "list" => {
                let guard = NODES.lock().unwrap();
                for n in guard.iter() {
                    println!("  {}: {}%", n.app_name, (n.volume() * 100.0) as i32);
                }
            }
            _ => {
                let parts: Vec<&str> = line.split_whitespace().collect();
                let Some(pct) = parts.last().and_then(|s| s.parse::<f64>().ok()) else {
                    println!("  ? Usage: <app> <0-200> | list | quit");
                    continue;
                };
                if parts.len() < 2 {
                    println!("  ? Usage: <app> <0-200> | list | quit");
                    continue;
                }
                let name = parts[..parts.len() - 1].join(" ").to_lowercase();
                let vol = clamp_volume(pct);
                let mut guard = NODES.lock().unwrap();
                let mut hit = false;
                for n in guard.iter_mut() {
                    if n.app_name.to_lowercase().contains(&name) {
                        n.set_volume(vol);
                        println!("  {} → {}%", n.app_name, (vol * 100.0) as i32);
                        hit = true;
                    }
                }
                if !hit {
                    let names: Vec<String> = guard.iter().map(|n| n.app_name.clone()).collect();
                    drop(guard);
                    println!("  ? \"{name}\" is not under control. Controlled: {}", names.join(", "));
                    // Offer to add newly started matches.
                    let fresh = procs::list_audio_apps();
                    let matches = find_matching(&name, &fresh);
                    if !matches.is_empty() {
                        println!("  (found playing but not controlled — restart and pick it to control)");
                    }
                }
            }
        }
    }

    println!("Restoring normal audio…");
    unsafe { shutdown_nodes() };
    println!("Done. Bye! 👋");

    // silence unused warning on release layouts
    let _ = IN_WIZARD.swap(false, Ordering::SeqCst);
    let _ = &mut procs;
}

fn usage() -> ! {
    eprintln!("Usage:");
    eprintln!("  volumewizard                 menu-bar mixer (sliders per app)");
    eprintln!("  volumewizard wizard          terminal wizard");
    eprintln!("  volumewizard list            show apps currently playing audio");
    eprintln!("  volumewizard set chrome 30   set an app's volume % and hold");
    std::process::exit(1);
}

fn main() {
    unsafe {
        let pool = ffi::autorelease_pool();
        libc::signal(libc::SIGINT, handle_signal);
        libc::signal(libc::SIGTERM, handle_signal);

        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            None | Some("ui") => {
                if let Err(e) = ui::run() {
                    eprintln!("UI error: {e}");
                }
            }
            Some("snapshot") => {
                let Some(path) = args.get(2) else { usage() };
                let has = |flag: &str| args.iter().skip(3).any(|a| a == flag);
                // `demo` → 4 sample apps, `rows=N` → exactly N sample apps.
                let rows = args
                    .iter()
                    .skip(3)
                    .find_map(|a| a.strip_prefix("rows=").and_then(|n| n.parse::<usize>().ok()));
                let demo = rows.or(has("demo").then_some(4));
                if let Err(e) = ui::snapshot(path, has("dark"), demo) {
                    eprintln!("snapshot error: {e}");
                    std::process::exit(1);
                }
            }
            Some("wizard") | Some("cli") => wizard(),
            Some("list") => list_command(),
            Some("set") => {
                let (Some(name), Some(pct)) = (args.get(2), args.get(3).and_then(|s| s.parse::<f64>().ok()))
                else {
                    usage();
                };
                set_command(name, pct);
            }
            _ => usage(),
        }

        ffi::drain_pool(pool);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> AudioApp {
        AudioApp { key: name.into(), name: name.into(), pid: 1, icon_path: None, object_ids: vec![1] }
    }

    #[test]
    fn clamp_volume_maps_percent_to_gain() {
        assert_eq!(clamp_volume(0.0), 0.0);
        assert_eq!(clamp_volume(30.0), 0.3);
        assert_eq!(clamp_volume(100.0), 1.0);
        assert_eq!(clamp_volume(200.0), 2.0);
        assert_eq!(clamp_volume(-5.0), 0.0);
        assert_eq!(clamp_volume(1000.0), 2.0);
    }

    #[test]
    fn matching_is_case_insensitive_substring() {
        let apps = [app("Google Chrome"), app("WhatsApp"), app("Music")];
        assert_eq!(find_matching("chrome", &apps), vec![0]);
        assert_eq!(find_matching("WHATS", &apps), vec![1]);
        assert_eq!(find_matching("zoom", &apps), Vec::<usize>::new());
    }

    #[test]
    fn matching_can_return_several_apps() {
        let apps = [app("Music"), app("YouTube Music"), app("Safari")];
        assert_eq!(find_matching("music", &apps), vec![0, 1]);
    }

    #[test]
    fn matching_handles_empty_lists_and_empty_queries() {
        assert!(find_matching("chrome", &[]).is_empty());
        let apps = [app("Music"), app("Safari")];
        assert_eq!(find_matching("", &apps), vec![0, 1]);
    }

    #[test]
    fn clamp_volume_is_monotonic_across_the_range() {
        let mut last = -1.0;
        for pct in 0..=200 {
            let g = clamp_volume(pct as f64);
            assert!(g > last);
            last = g;
        }
    }
}
