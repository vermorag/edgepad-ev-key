//! Event-driven GNOME policy monitor. The input loop only reads an atomic flag.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};

use edgepad::desktop_policy::{
    current_seat, is_gnome_session, observe_suspension, read_send_events, SendEvents, KEY, SCHEMA,
};

pub(super) trait DesktopPolicy {
    fn is_suspended(&self) -> bool;
}

pub(super) struct GnomePolicy {
    suspended: Arc<AtomicBool>,
    stop: UnixStream,
    worker: Option<JoinHandle<()>>,
}

// Own the helper processes and reap them even on partial startup failure.
struct Monitor {
    child: Child,
    stdout: ChildStdout,
    pending: Vec<u8>,
}

impl Monitor {
    fn start(program: &str, args: &[&str]) -> io::Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().expect("monitor stdout is piped");
        Ok(Self {
            child,
            stdout,
            pending: Vec::new(),
        })
    }

    fn fd(&self) -> RawFd {
        self.stdout.as_raw_fd()
    }

    fn read_lines(&mut self) -> io::Result<Vec<String>> {
        let mut buffer = [0; 8192];
        let count = self.stdout.read(&mut buffer)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "monitor exited",
            ));
        }
        self.pending.extend_from_slice(&buffer[..count]);
        let mut lines = Vec::new();
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let bytes: Vec<_> = self.pending.drain(..=end).collect();
            lines.push(String::from_utf8_lossy(&bytes).trim().to_owned());
        }
        if self.pending.len() > 65536 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "monitor line too long",
            ));
        }
        Ok(lines)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl GnomePolicy {
    pub(super) fn start() -> Option<Box<dyn DesktopPolicy>> {
        if !is_gnome_session() {
            return None;
        }
        match Self::start_monitor() {
            Ok(policy) => Some(Box::new(policy)),
            Err(err) => {
                eprintln!("edgepad daemon: GNOME policy monitor unavailable: {err}; keeping gestures enabled");
                None
            }
        }
    }

    fn start_monitor() -> io::Result<Self> {
        let settings = Monitor::start("gsettings", &["monitor", SCHEMA, KEY])?;
        let devices = Monitor::start("udevadm", &["monitor", "--udev", "--subsystem-match=input"])?;
        let (stop, wakeup) = UnixStream::pair()?;
        let seat = current_seat();
        // Start subscriptions before reading the initial state. Their startup
        // notifications are also used to reconcile the initial snapshot.
        let mode = read_send_events();
        let initial = mode.and_then(|mode| observe_suspension(mode, &seat));
        if initial.is_none() {
            eprintln!("edgepad daemon: initial GNOME policy unavailable; keeping gestures enabled");
        }
        let suspended = Arc::new(AtomicBool::new(initial.unwrap_or(false)));
        let worker_suspended = Arc::clone(&suspended);
        let worker = thread::Builder::new()
            .name("edgepad-desktop-policy".to_owned())
            .spawn(move || {
                if let Err(err) = run_monitor(settings, devices, wakeup, mode, &seat, &worker_suspended) {
                    eprintln!("edgepad daemon: GNOME policy monitor stopped: {err}; retaining last observed policy");
                }
            })?;
        Ok(Self {
            suspended,
            stop,
            worker: Some(worker),
        })
    }
}

impl DesktopPolicy for GnomePolicy {
    fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::Acquire)
    }
}

impl Drop for GnomePolicy {
    fn drop(&mut self) {
        let _ = self.stop.write_all(&[1]);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn settings_event(line: &str) -> Option<SendEvents> {
    SendEvents::parse(line.strip_prefix("send-events:")?)
}

fn device_event(line: &str) -> bool {
    // udevadm prints one header per initialized event, plus a startup banner.
    // Re-enumeration on these events naturally handles multiple mice.
    line.starts_with("UDEV") && line.ends_with("(input)") || line.starts_with("UDEV -")
}

fn run_monitor(
    mut settings: Monitor,
    mut devices: Monitor,
    wakeup: UnixStream,
    mut mode: Option<SendEvents>,
    seat: &str,
    suspended: &AtomicBool,
) -> io::Result<()> {
    // No periodic timer: block until input, settings, shutdown, or EOF.
    let mut fds = [
        libc::pollfd {
            fd: wakeup.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: settings.fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: devices.fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if result < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if fds[0].revents != 0 {
            return Ok(());
        }
        let mut changed = false;
        if fds[1].revents != 0 {
            for line in settings.read_lines()? {
                if let Some(updated) = settings_event(&line) {
                    mode = Some(updated);
                    changed = true;
                }
            }
        }
        if fds[2].revents != 0 {
            for line in devices.read_lines()? {
                if device_event(&line) {
                    // Reconcile settings after the initial udev subscription banner.
                    if line.starts_with("UDEV -") {
                        mode = read_send_events().or(mode);
                    }
                    changed = true;
                }
            }
        }
        if changed {
            if let Some(value) = mode.and_then(|mode| observe_suspension(mode, seat)) {
                suspended.store(value, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_monitor_notifications() {
        assert_eq!(
            settings_event("send-events: 'disabled-on-external-mouse'"),
            Some(SendEvents::DisabledOnExternalMouse)
        );
        assert_eq!(settings_event("other: 'disabled'"), None);
        assert!(device_event(
            "UDEV  [123.456] add /devices/foo/input/event12 (input)"
        ));
        assert!(device_event(
            "UDEV  [123.456] remove /devices/foo/input/event12 (input)"
        ));
        assert!(device_event(
            "UDEV - the event which udev sends out after rule processing"
        ));
        assert!(!device_event("monitor will print the received events for:"));
    }
}
