//! Observe GNOME's send-events policy outside the input processing loop.
//! No device grabs, configuration writes, or additional privileges are needed.

use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SCHEMA: &str = "org.gnome.desktop.peripherals.touchpad";
const KEY: &str = "send-events";
const MOUSE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SETTINGS_POLL_INTERVAL: Duration = Duration::from_secs(2);
const SETTINGS_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendEvents {
    Enabled,
    Disabled,
    DisabledOnExternalMouse,
}

impl SendEvents {
    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "'enabled'" => Some(Self::Enabled),
            "'disabled'" => Some(Self::Disabled),
            "'disabled-on-external-mouse'" => Some(Self::DisabledOnExternalMouse),
            _ => None,
        }
    }

    fn suspended(self, external_mouse: bool) -> bool {
        match self {
            Self::Enabled => false,
            Self::Disabled => true,
            Self::DisabledOnExternalMouse => external_mouse,
        }
    }
}

pub(super) struct GnomePolicy {
    suspended: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl GnomePolicy {
    pub(super) fn start() -> Option<Self> {
        if !is_gnome(&env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()) {
            return None;
        }
        let seat = env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".to_owned());
        let mut mode = read_send_events();
        if mode.is_none() {
            eprintln!(
                "edgepad daemon: GNOME touchpad policy unavailable; keeping gestures enabled"
            );
        }
        let initial = mode.and_then(|mode| observe_suspension(mode, &seat));
        let suspended = Arc::new(AtomicBool::new(initial.unwrap_or(false)));
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_suspended = Arc::clone(&suspended);
        let worker_stopped = Arc::clone(&stopped);
        let worker = thread::Builder::new()
            .name("edgepad-gnome-policy".to_owned())
            .spawn(move || {
                let mut last_settings_read = Instant::now();
                while !worker_stopped.load(Ordering::Acquire) {
                    thread::park_timeout(MOUSE_POLL_INTERVAL);
                    if worker_stopped.load(Ordering::Acquire) {
                        break;
                    }
                    if last_settings_read.elapsed() >= SETTINGS_POLL_INTERVAL {
                        // A temporary settings error must not undo a known policy.
                        if let Some(updated) = read_send_events() {
                            mode = Some(updated);
                        }
                        last_settings_read = Instant::now();
                    }
                    if let Some(value) = mode.and_then(|mode| observe_suspension(mode, &seat)) {
                        worker_suspended.store(value, Ordering::Release);
                    }
                }
            });
        match worker {
            Ok(worker) => Some(Self {
                suspended,
                stopped,
                worker: Some(worker),
            }),
            Err(err) => {
                eprintln!("edgepad daemon: cannot start GNOME policy monitor: {err}");
                None
            }
        }
    }

    pub(super) fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }
}

impl Drop for GnomePolicy {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn is_gnome(desktop: &str) -> bool {
    desktop.split(':').any(|name| name.eq_ignore_ascii_case("GNOME"))
}

fn read_send_events() -> Option<SendEvents> {
    // The helper is bounded and never runs on the live input thread after
    // startup. Missing gsettings or schemas leave the previous policy intact.
    let mut child = Command::new("gsettings")
        .args(["get", SCHEMA, KEY])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = child.wait_with_output().ok()?;
                return SendEvents::parse(std::str::from_utf8(&output.stdout).ok()?);
            }
            Ok(None) if started.elapsed() < SETTINGS_TIMEOUT => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn observe_suspension(mode: SendEvents, seat: &str) -> Option<bool> {
    let mouse = if mode == SendEvents::DisabledOnExternalMouse {
        external_mouse_present(Path::new("/sys/class/input"), Path::new("/run/udev/data"), seat)?
    } else {
        false
    };
    Some(mode.suspended(mouse))
}

fn external_mouse_present(sys_input: &Path, udev_data: &Path, seat: &str) -> Option<bool> {
    let mut incomplete = false;
    for entry in fs::read_dir(sys_input).ok()? {
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.strip_prefix("event").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            continue;
        }
        let path = entry.path();
        let Ok(bus) = fs::read_to_string(path.join("device/id/bustype")) else {
            continue;
        };
        // Linux BUS_USB = 0x03 and BUS_BLUETOOTH = 0x05.
        // This also excludes Edgepad's own virtual input devices unless their
        // original bus is USB; the udev device type check excludes touchpads.
        if !matches!(bus.trim(), "0003" | "0005") {
            continue;
        }
        let Ok(dev) = fs::read_to_string(path.join("dev")) else {
            incomplete = true;
            continue;
        };
        let Ok(properties) = fs::read_to_string(udev_data.join(format!("c{}", dev.trim()))) else {
            incomplete = true;
            continue;
        };
        if is_external_mouse(&properties, seat) {
            return Some(true);
        }
    }
    if incomplete {
        None
    } else {
        Some(false)
    }
}

fn is_external_mouse(properties: &str, seat: &str) -> bool {
    let property = |key: &str| {
        properties.lines().find_map(|line| {
            let (name, value) = line.strip_prefix("E:")?.split_once('=')?;
            (name == key).then_some(value)
        })
    };
    let flag = |key: &str| property(key) == Some("1");
    property("ID_SEAT").unwrap_or("seat0") == seat
        && flag("ID_INPUT")
        && (flag("ID_INPUT_MOUSE") || flag("ID_INPUT_POINTINGSTICK"))
        && !flag("ID_INPUT_TOUCHPAD")
        && !flag("ID_INPUT_TOUCHSCREEN")
        && !flag("ID_INPUT_TABLET")
        && !flag("ID_INPUT_JOYSTICK")
        && !flag("LIBINPUT_IGNORE_DEVICE")
        && property("ID_INTEGRATION") != Some("internal")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_desktop_detection_supports_colon_separated_names() {
        assert!(is_gnome("GNOME"));
        assert!(is_gnome("ubuntu:GNOME"));
        assert!(!is_gnome("KDE"));
        assert!(!is_gnome(""));
    }

    #[test]
    fn send_events_policy_depends_on_mouse_only_in_conditional_mode() {
        for mouse in [false, true] {
            assert!(!SendEvents::Enabled.suspended(mouse));
            assert!(SendEvents::Disabled.suspended(mouse));
            assert_eq!(SendEvents::DisabledOnExternalMouse.suspended(mouse), mouse);
        }
        assert_eq!(
            SendEvents::parse("'disabled-on-external-mouse'\n"),
            Some(SendEvents::DisabledOnExternalMouse)
        );
        assert_eq!(SendEvents::parse("'enabled'"), Some(SendEvents::Enabled));
        assert_eq!(SendEvents::parse("'disabled'"), Some(SendEvents::Disabled));
        assert_eq!(SendEvents::parse("invalid"), None);
    }

    #[test]
    fn external_mouse_classification_excludes_touchpads_and_other_seats() {
        let mouse = "E:ID_INPUT=1\nE:ID_INPUT_MOUSE=1\n";
        assert!(is_external_mouse(mouse, "seat0"));
        assert!(!is_external_mouse(mouse, "seat1"));
        for property in [
            "ID_INPUT_TOUCHPAD=1",
            "ID_INPUT_TOUCHSCREEN=1",
            "ID_INPUT_TABLET=1",
            "ID_INPUT_JOYSTICK=1",
            "LIBINPUT_IGNORE_DEVICE=1",
            "ID_INTEGRATION=internal",
            "ID_SEAT=seat1",
        ] {
            assert!(!is_external_mouse(&format!("{mouse}E:{property}\n"), "seat0"));
        }
        assert!(!is_external_mouse("E:ID_INPUT=1\nE:ID_INPUT_KEYBOARD=1\n", "seat0"));
        assert!(is_external_mouse(
            "E:ID_INPUT=1\nE:ID_INPUT_POINTINGSTICK=1\nE:ID_SEAT=seat1\n",
            "seat1"
        ));
    }
}
