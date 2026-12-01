//! Daemon lifecycle: startup retries, action dispatch, reloads, and final reporting.
//! Reload candidates are validated as a whole before the proxy's idle boundary
//! applies recognition changes. Signal delivery is isolated in the child module.

use std::env;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use edgepad::actions::{ActionDispatcher, ActionDispatcherStats};
use edgepad::config::{DeviceConfig, DeviceResolveError, EdgepadConfig};
use edgepad::core::EdgeWidths;
use edgepad::proxy::{
    run_proxy_with_gesture_handler_and_ready, GestureHandler, ProxyError, ProxyMode,
    ProxyRecognitionConfig, ProxyRunConfig, ProxyRunLimit, ProxyRunSummary, StopToken,
};

use super::cli::DaemonArgs;
use super::presentation::{edge_widths_label, print_action_summary, print_proxy_summary};
use super::profile::{load_daemon_config, validate_daemon_config, DaemonConfigOverrides};

mod gnome_policy;
mod signals;
use gnome_policy::{DesktopPolicy, GnomePolicy};
use signals::install_daemon_signal_handlers;

const DAEMON_IDLE_DRAIN_TIMEOUT: Duration = Duration::from_millis(1000);

const DAEMON_SIGNAL_POLL_INTERVAL: Duration = Duration::from_millis(50);

const DAEMON_STARTUP_RETRY_TIMEOUT: Duration = Duration::from_secs(30);

const DAEMON_STARTUP_RETRY_INTERVAL: Duration = Duration::from_millis(500);

const DAEMON_ACTION_QUEUE_CAPACITY: usize = 32;

const DAEMON_STARTUP_RETRY_ENV: &str = "EDGEPAD_DAEMON_STARTUP_RETRY_MS";

#[derive(Debug)]
enum DaemonStartupError {
    Device(DeviceResolveError),
    Proxy(ProxyError),
    MediaKeyboard(String),
}

impl DaemonStartupError {
    fn should_retry(&self) -> bool {
        match self {
            Self::Device(err) => match err {
                DeviceResolveError::Discovery { .. }
                | DeviceResolveError::NoEventDevices { .. }
                | DeviceResolveError::NoReadableEventDevices { .. }
                | DeviceResolveError::NoTouchpadCandidates { .. } => true,
                DeviceResolveError::AmbiguousTouchpads { .. } => false,
            },
            Self::Proxy(err) => Self::should_retry_proxy(err),
            Self::MediaKeyboard(_) => true,
        }
    }

    fn should_retry_proxy(err: &ProxyError) -> bool {
        match err {
            ProxyError::OpenDevice { .. }
            | ProxyError::CapabilitiesUnavailable { .. }
            | ProxyError::CreateVirtualDevice { .. }
            | ProxyError::GrabDevice { .. } => true,
            ProxyError::InvalidFrameLimit
            | ProxyError::ReadTouchState { .. }
            | ProxyError::TouchpadBusy { .. }
            | ProxyError::ReadSlotState { .. }
            | ProxyError::Readiness(_)
            | ProxyError::Runtime(_)
            | ProxyError::UngrabDevice { .. } => false,
            ProxyError::WithCleanup { primary, .. } => Self::should_retry_proxy(primary),
        }
    }
}

impl From<DeviceResolveError> for DaemonStartupError {
    fn from(err: DeviceResolveError) -> Self {
        Self::Device(err)
    }
}

impl From<ProxyError> for DaemonStartupError {
    fn from(err: ProxyError) -> Self {
        Self::Proxy(err)
    }
}

impl std::fmt::Display for DaemonStartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Device(err) => err.fmt(f),
            Self::Proxy(err) => err.fmt(f),
            Self::MediaKeyboard(err) => write!(f, "media keyboard: {err}"),
        }
    }
}

impl std::error::Error for DaemonStartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Device(err) => Some(err),
            Self::Proxy(err) => Some(err),
            Self::MediaKeyboard(_) => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ReloadToken {
    requested: Arc<AtomicBool>,
}

impl ReloadToken {
    fn new() -> Self {
        Self::default()
    }

    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    fn take_requested(&self) -> bool {
        self.requested.swap(false, Ordering::SeqCst)
    }
}

// Bridges configuration, actions, and the live loop. The proxy requests a
// reload only at an idle boundary; validate the whole candidate here before
// changing either the action bindings or the recognizer settings.
struct DaemonRuntimeHandler {
    dispatcher: ActionDispatcher,
    config_path: PathBuf,
    overrides: DaemonConfigOverrides,
    active_config: EdgepadConfig,
    reload: ReloadToken,
    gnome_policy: Option<Box<dyn DesktopPolicy>>,
    gestures_suspended: bool,
}

impl DaemonRuntimeHandler {
    fn new(args: &DaemonArgs, reload: ReloadToken) -> Result<Self, String> {
        Ok(Self {
            dispatcher: ActionDispatcher::new_with_sliders(
                args.config.gestures.clone(),
                args.config.sliders.clone(),
                DAEMON_ACTION_QUEUE_CAPACITY,
            )?,
            config_path: args.config_path.clone(),
            overrides: args.overrides.clone(),
            active_config: args.config.clone(),
            reload,
            gnome_policy: None,
            gestures_suspended: false,
        })
    }

    fn active_config(&self) -> &EdgepadConfig {
        &self.active_config
    }

    fn recognition_config(&self) -> ProxyRecognitionConfig {
        ProxyRecognitionConfig {
            edge_widths: if self.gestures_suspended {
                EdgeWidths::all(0.0)
            } else {
                self.active_config.active_edge_widths()
            },
            engine_options: self.active_config.engine_options(),
            slider_specs: if self.gestures_suspended {
                Vec::new()
            } else {
                self.active_config.slider_specs()
            },
        }
    }

    fn set_gestures_suspended(&mut self, suspended: bool) -> bool {
        if self.gestures_suspended == suspended {
            return false;
        }
        self.gestures_suspended = suspended;
        eprintln!(
            "edgepad daemon: GNOME touchpad policy: edge gestures {}",
            if suspended { "suspended" } else { "resumed" }
        );
        true
    }

    fn refresh_gnome_policy(&mut self) -> bool {
        let suspended = self
            .gnome_policy
            .as_ref()
            .is_some_and(|policy| policy.is_suspended());
        self.set_gestures_suspended(suspended)
    }

    fn apply_pending_reload(&mut self) -> Option<ProxyRecognitionConfig> {
        if !self.reload.take_requested() {
            return None;
        }

        let candidate = self.load_reload_candidate();
        let candidate = match candidate {
            Ok(candidate) => candidate,
            Err(err) => {
                eprintln!("edgepad daemon: reload rejected: {err}; keeping previous configuration");
                return None;
            }
        };

        if candidate.device != self.active_config.device {
            eprintln!(
                "edgepad daemon: reload rejected: device changed from {} to {}; restart required; keeping previous configuration",
                device_config_label(&self.active_config.device),
                device_config_label(&candidate.device)
            );
            return None;
        }
        if candidate.palm_rejection != self.active_config.palm_rejection {
            eprintln!("edgepad daemon: reload rejected: palm_rejection changed; restart required; keeping previous configuration");
            return None;
        }
        if candidate.follow_desktop_policy != self.active_config.follow_desktop_policy {
            eprintln!("edgepad daemon: reload rejected: follow_desktop_policy changed; restart required; keeping previous configuration");
            return None;
        }
        if candidate == self.active_config {
            eprintln!("edgepad daemon: reload complete; configuration unchanged");
            return None;
        }

        if let Err(err) = self
            .dispatcher
            .reconfigure(candidate.gestures.clone(), candidate.sliders.clone())
        {
            eprintln!("edgepad daemon: reload rejected: {err}; keeping previous configuration");
            return None;
        }
        self.active_config = candidate;
        let recognition = self.recognition_config();
        eprintln!(
            "edgepad daemon: reload complete; edge_widths={} gesture_bindings={} sliders={}",
            edge_widths_label(recognition.edge_widths),
            self.active_config.gestures.len(),
            self.active_config.sliders.len()
        );
        Some(recognition)
    }

    fn load_reload_candidate(&self) -> Result<EdgepadConfig, String> {
        let mut candidate = load_daemon_config(&self.config_path)?;
        self.overrides.apply(&mut candidate);
        validate_daemon_config(&candidate, &self.config_path)?;
        Ok(candidate)
    }

    fn shutdown(mut self) -> ActionDispatcherStats {
        // Stop policy helpers before draining the action worker.
        drop(self.gnome_policy.take());
        self.dispatcher.shutdown()
    }
}

impl GestureHandler for DaemonRuntimeHandler {
    fn handle_slider_end(&mut self, end: edgepad::core::SliderEnd) {
        self.dispatcher.dispatch_slider_end(end);
    }

    fn handle_gesture(&mut self, gesture: edgepad::core::Gesture) {
        self.dispatcher.dispatch_gesture(gesture);
    }

    fn handle_slider_step(&mut self, step: edgepad::core::SliderStep) {
        self.dispatcher.dispatch_slider_step(step);
    }

    fn take_recognition_config_reload(&mut self) -> Option<ProxyRecognitionConfig> {
        // The proxy only calls this at an idle recognition boundary. Keep
        // active contacts, deferred taps and slider endings intact.
        let policy_changed = self.refresh_gnome_policy();
        let reloaded = self.apply_pending_reload();
        if policy_changed {
            Some(self.recognition_config())
        } else {
            reloaded
        }
    }
}

fn device_config_label(device: &DeviceConfig) -> String {
    match device {
        DeviceConfig::Auto => "auto".to_string(),
        DeviceConfig::Path(path) => path.display().to_string(),
    }
}

pub(super) fn daemon(args: &DaemonArgs) -> Result<(), String> {
    let startup_retry_timeout = daemon_startup_retry_timeout()?;
    let stop = StopToken::new();
    let reload = ReloadToken::new();
    install_daemon_signal_handlers(stop.clone(), reload.clone())?;
    let mut runtime = DaemonRuntimeHandler::new(args, reload)?;
    if args.config.follow_desktop_policy {
        runtime.gnome_policy = GnomePolicy::start();
    }
    runtime.refresh_gnome_policy();
    eprintln!("edgepad daemon: config={}", args.config_path.display());
    eprintln!("edgepad daemon: press Ctrl+C to stop; send SIGHUP to reload");

    let mut run_result = run_daemon_proxy_with_startup_retry(
        &args.input_root,
        stop,
        &mut runtime,
        startup_retry_timeout,
    );
    if let Ok(Some(summary)) = &mut run_result {
        summary.edge_widths = runtime.recognition_config().edge_widths;
    }
    let action_stats = runtime.shutdown();
    if let Some(summary) = run_result? {
        print_proxy_summary(&summary);
    }
    print_action_summary(&action_stats);
    Ok(())
}

fn daemon_startup_retry_timeout() -> Result<Duration, String> {
    match env::var(DAEMON_STARTUP_RETRY_ENV) {
        Ok(raw) => parse_daemon_startup_retry_timeout_ms(&raw),
        Err(env::VarError::NotPresent) => Ok(DAEMON_STARTUP_RETRY_TIMEOUT),
        Err(env::VarError::NotUnicode(_)) => {
            Err(format!("{DAEMON_STARTUP_RETRY_ENV} must be UTF-8"))
        }
    }
}

fn parse_daemon_startup_retry_timeout_ms(raw: &str) -> Result<Duration, String> {
    let millis = raw
        .parse::<u64>()
        .map_err(|_| format!("{DAEMON_STARTUP_RETRY_ENV} must be a non-negative integer"))?;
    Ok(Duration::from_millis(millis))
}

fn run_daemon_proxy_with_startup_retry(
    input_root: &Path,
    stop: StopToken,
    runtime: &mut DaemonRuntimeHandler,
    startup_retry_timeout: Duration,
) -> Result<Option<ProxyRunSummary>, String> {
    let started_at = Instant::now();
    let mut last_announced_device: Option<PathBuf> = None;
    let mut retry_announced = false;

    loop {
        if stop.is_stopped() {
            eprintln!("edgepad daemon: stopped before startup completed");
            return Ok(None);
        }

        let _ = runtime.take_recognition_config_reload();
        let config = runtime.active_config().clone();

        let run_result: Result<_, DaemonStartupError> = (|| {
            let device_path = config.device.resolve(input_root)?;
            runtime
                .dispatcher
                .prepare_media_keyboard()
                .map_err(DaemonStartupError::MediaKeyboard)?;
            let recognition = runtime.recognition_config();
            let edge_widths = recognition.edge_widths;
            if last_announced_device.as_ref() != Some(&device_path) {
                eprintln!(
                    "edgepad daemon: device={} edge_widths={} gesture_bindings={} sliders={}",
                    device_path.display(),
                    edge_widths_label(edge_widths),
                    config.gestures.len(),
                    config.sliders.len()
                );
                last_announced_device = Some(device_path.clone());
            }

            Ok(run_proxy_with_gesture_handler_and_ready(
                &ProxyRunConfig {
                    device_path,
                    limit: ProxyRunLimit::UntilStopped {
                        stop: stop.clone(),
                        idle_drain_timeout: DAEMON_IDLE_DRAIN_TIMEOUT,
                    },
                    edge_widths,
                    engine_options: recognition.engine_options,
                    slider_specs: recognition.slider_specs,
                    mode: ProxyMode::UinputGrab,
                },
                runtime,
                &mut |ready_device| {
                    if edgepad::notify::notify_ready(ready_device)? {
                        eprintln!(
                            "edgepad daemon: systemd ready notification sent for {}",
                            ready_device.display()
                        );
                    }
                    Ok(())
                },
            )?)
        })();

        match run_result {
            Ok(summary) => return Ok(Some(summary)),
            Err(err) if err.should_retry() => {
                let elapsed = started_at.elapsed();
                if startup_retry_timeout == Duration::ZERO || elapsed >= startup_retry_timeout {
                    return Err(format!(
                        "edgepad daemon startup timed out after {:.1}s waiting for device/uinput access; last error: {err}",
                        startup_retry_timeout.as_secs_f32()
                    ));
                }

                if !retry_announced {
                    eprintln!(
                        "edgepad daemon: startup not ready; retrying for up to {:.1}s: {err}",
                        startup_retry_timeout.as_secs_f32()
                    );
                    retry_announced = true;
                }

                let remaining = startup_retry_timeout.saturating_sub(elapsed);
                let retry_delay = DAEMON_STARTUP_RETRY_INTERVAL.min(remaining);
                if !wait_for_daemon_startup_retry(&stop, retry_delay) {
                    eprintln!("edgepad daemon: stopped before startup completed");
                    return Ok(None);
                }
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn wait_for_daemon_startup_retry(stop: &StopToken, delay: Duration) -> bool {
    let started_at = Instant::now();
    while started_at.elapsed() < delay {
        if stop.is_stopped() {
            return false;
        }
        let remaining = delay.saturating_sub(started_at.elapsed());
        thread::sleep(DAEMON_SIGNAL_POLL_INTERVAL.min(remaining));
    }
    !stop.is_stopped()
}

#[cfg(test)]
mod tests;
