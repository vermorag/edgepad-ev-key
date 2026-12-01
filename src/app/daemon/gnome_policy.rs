//! Event-driven GNOME policy monitor. The input loop only reads an atomic flag.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use edgepad::desktop_policy::{
    current_seat, is_gnome_session, observe_suspension, read_send_events, SendEvents, KEY, SCHEMA,
};

const RETRY_MIN: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(30);
const STABLE_INTERVAL: Duration = Duration::from_secs(30);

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
            .process_group(0)
            .env("LC_ALL", "C")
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
        let (stop, wakeup) = UnixStream::pair()?;
        let seat = current_seat();
        // Try to obtain a synchronous initial snapshot before the proxy starts.
        // A failed subscription startup still leaves a supervisor that retries.
        let suspended = Arc::new(AtomicBool::new(false));
        let initial = Subscriptions::connect(&seat, &suspended);
        if let Err(err) = &initial {
            eprintln!("edgepad daemon: initial GNOME policy unavailable: {err}");
        }
        let worker_suspended = Arc::clone(&suspended);
        let worker = thread::Builder::new()
            .name("edgepad-desktop-policy".to_owned())
            .spawn(move || {
                supervise(
                    initial,
                    || Subscriptions::connect(&seat, &worker_suspended),
                    |subscriptions| subscriptions.run(&wakeup, &seat, &worker_suspended),
                    |delay| wait_for_stop(&wakeup, delay),
                );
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
        let _ = self.stop.shutdown(std::net::Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Subscriptions {
    settings: Monitor,
    devices: Monitor,
    mode: SendEvents,
}

impl Subscriptions {
    fn connect(seat: &str, suspended: &AtomicBool) -> io::Result<Self> {
        let settings = Monitor::start("gsettings", &["monitor", SCHEMA, KEY])?;
        let devices = Monitor::start("udevadm", &["monitor", "--udev", "--subsystem-match=input"])?;
        let mode = read_send_events().ok_or_else(|| {
            io::Error::other("cannot read GNOME send-events")
        })?;
        let value = observe_suspension(mode, seat).ok_or_else(|| {
            io::Error::other("cannot determine external mouse presence")
        })?;
        suspended.store(value, Ordering::Release);
        Ok(Self { settings, devices, mode })
    }

    fn run(self, wakeup: &UnixStream, seat: &str, suspended: &AtomicBool) -> io::Result<()> {
        run_monitor(self.settings, self.devices, wakeup, Some(self.mode), seat, suspended)
    }
}

// A clean return from the monitor means shutdown, never a reason to reconnect.
// Failed attempts use bounded backoff, reset after a stable subscription run.
fn supervise<T>(
    initial: io::Result<T>,
    mut connect: impl FnMut() -> io::Result<T>,
    mut run: impl FnMut(T) -> io::Result<()>,
    mut stop: impl FnMut(Duration) -> bool,
) {
    let mut attempt = initial;
    let mut delay = RETRY_MIN;
    loop {
        if stop(Duration::ZERO) {
            return;
        }
        let started = Instant::now();
        let failure = match attempt {
            Ok(subscription) => match run(subscription) {
                Ok(()) => return,
                Err(err) => err,
            },
            Err(err) => err,
        };
        if started.elapsed() >= STABLE_INTERVAL {
            delay = RETRY_MIN;
        }
        // Give a simultaneous shutdown (including systemd's cgroup-wide
        // SIGTERM) a chance to arrive before treating EOF as a failure.
        if stop(delay) {
            return;
        }
        eprintln!(
            "edgepad daemon: GNOME policy monitor interrupted: {failure}; reconnecting"
        );
        attempt = connect();
        if attempt.is_ok() {
            eprintln!("edgepad daemon: GNOME policy subscriptions restored");
        }
        delay = next_retry_delay(delay);
    }
}

fn next_retry_delay(delay: Duration) -> Duration {
    (delay * 2).min(RETRY_MAX)
}

fn wait_for_stop(wakeup: &UnixStream, duration: Duration) -> bool {
    let started = Instant::now();
    loop {
        let mut fd = libc::pollfd {
            fd: wakeup.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = duration.saturating_sub(started.elapsed()).as_millis() as libc::c_int;
        let result = unsafe { libc::poll(&mut fd, 1, timeout) };
        if result >= 0 {
            return result > 0;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return true;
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
    wakeup: &UnixStream,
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
                        mode = Some(read_send_events().ok_or_else(|| {
                            io::Error::other("cannot refresh GNOME send-events")
                        })?);
                    }
                    changed = true;
                }
            }
        }
        if changed {
            let value = mode.and_then(|mode| observe_suspension(mode, seat))
                .ok_or_else(|| io::Error::other("cannot reconcile GNOME policy"))?;
            suspended.store(value, Ordering::Release);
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
    #[test]
    fn retry_backoff_is_bounded() {
        let mut delay = RETRY_MIN;
        for expected in [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000] {
            delay = next_retry_delay(delay);
            assert_eq!(delay, Duration::from_millis(expected));
        }
    }

    #[test]
    fn supervisor_reconnects_after_failures_and_stops_after_clean_exit() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        let waits = RefCell::new(Vec::new());
        let mut connections = 0;
        supervise(
            Ok(1),
            || {
                connections += 1;
                if connections == 1 {
                    Err(io::Error::other("spawn failed"))
                } else {
                    Ok(2)
                }
            },
            |id| {
                calls.borrow_mut().push(id);
                if id == 1 {
                    Err(io::Error::other("monitor exited"))
                } else {
                    Ok(())
                }
            },
            |delay| {
                if !delay.is_zero() {
                    waits.borrow_mut().push(delay);
                }
                false
            },
        );
        assert_eq!(*calls.borrow(), [1, 2]);
        assert_eq!(*waits.borrow(), [RETRY_MIN, next_retry_delay(RETRY_MIN)]);
        assert_eq!(connections, 2);
    }

    #[test]
    fn shutdown_during_backoff_prevents_reconnection() {
        supervise::<()>(
            Err(io::Error::other("missing helper")),
            || panic!("must not reconnect after shutdown"),
            |_| panic!("must not run a failed subscription"),
            |delay| !delay.is_zero(),
        );
    }

    #[test]
    fn shutdown_before_running_subscription_prevents_work() {
        supervise(
            Ok(()),
            || panic!("must not reconnect after shutdown"),
            |_| panic!("must not run after shutdown"),
            |_| true,
        );
    }
}
