//! Starting, stopping and talking to animad.

use crate::config::home;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn bin(name: &str) -> PathBuf {
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(name)));
    beside.filter(|p| p.exists()).unwrap_or_else(|| PathBuf::from(name))
}

fn quiet(cmd: &mut Command) -> bool {
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn has_service() -> bool {
    quiet(Command::new("systemctl").args(["--user", "is-enabled", "animad"]))
}

/// Spawn a short-lived child process and reap it on a background thread so
/// finished child commands do not accumulate as zombies.
pub fn spawn_reaped(mut cmd: Command) {
    if let Ok(mut child) = cmd.spawn() {
        let _ = std::thread::Builder::new()
            .name("anima-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

/// Asked every couple of seconds while the window is open: a look at /proc
/// is cheaper than starting pgrep, ignoring zombie ('Z') or dead ('X') entries.
pub fn running() -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else { return false };
    procs.flatten().any(|p| {
        if !p.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if !std::fs::read_to_string(p.path().join("comm"))
            .is_ok_and(|c| c.trim_end() == "animad")
        {
            return false;
        }
        std::fs::read_to_string(p.path().join("stat")).is_ok_and(|stat| {
            let state = stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.as_bytes().first().copied());
            !matches!(state, Some(b'Z' | b'X'))
        })
    })
}

pub fn start() {
    if has_service() {
        quiet(Command::new("systemctl").args(["--user", "start", "animad"]));
        return;
    }
    let data = home().join(".local/share/anima");
    let _ = std::fs::create_dir_all(&data);
    let log = std::fs::File::create(data.join("animad.log"));
    let mut cmd = Command::new(bin("animad"));
    if let Ok(log) = log {
        if let Ok(err) = log.try_clone() {
            cmd.stdout(log).stderr(err);
        }
    }
    spawn_reaped(cmd);
}

pub fn stop() {
    if has_service() {
        quiet(Command::new("systemctl").args(["--user", "stop", "animad"]));
    } else {
        let _ = anima::ipc::request(&anima::util::socket_path(), &anima::ipc::Request::Quit);
        for _ in 0..20 {
            if !running() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    quiet(Command::new("pkill").args(["-x", "animad"]));
}

pub fn restart() {
    if has_service() {
        quiet(Command::new("pkill").args(["-x", "animad"]));
        quiet(Command::new("systemctl").args(["--user", "restart", "animad"]));
        return;
    }
    if running() {
        stop();
        for _ in 0..20 {
            if !running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    start();
}

/// Apply the config without restarting: team and behaviour numbers change in
/// place.
pub fn reload() {
    quiet(Command::new(bin("anima")).arg("reload"));
}

pub fn game(name: &str) {
    let mut cmd = Command::new(bin("anima"));
    cmd.args(["game", name]).stdout(Stdio::null()).stderr(Stdio::null());
    spawn_reaped(cmd);
}

pub fn weather(name: &str) {
    let mut cmd = Command::new(bin("anima"));
    cmd.args(["weather", name]).stdout(Stdio::null()).stderr(Stdio::null());
    spawn_reaped(cmd);
}

pub fn race() {
    let mut cmd = Command::new(bin("anima"));
    cmd.arg("race").stdout(Stdio::null()).stderr(Stdio::null());
    spawn_reaped(cmd);
}
