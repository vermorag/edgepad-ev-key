use std::path::PathBuf;

use crate::config::DeviceConfig;

mod access;
mod commands;
mod configuration;
mod devices;
mod labels;
mod report;
mod service;
#[cfg(test)]
mod test_support;

pub use report::{CheckStatus, DoctorCheck, DoctorCounts, DoctorReport, DoctorSection};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorConfig {
    pub config_only: bool,
    pub config_path: Option<PathBuf>,
    pub device_override: Option<DeviceConfig>,
    pub input_root: PathBuf,
    pub uinput_path: PathBuf,
    pub service_name: String,
}

impl Default for DoctorConfig {
    fn default() -> Self {
        Self {
            config_only: false,
            config_path: None,
            device_override: None,
            input_root: PathBuf::from("/dev/input"),
            uinput_path: PathBuf::from("/dev/uinput"),
            service_name: "edgepad.service".to_string(),
        }
    }
}

pub fn run_doctor(config: &DoctorConfig) -> DoctorReport {
    let configuration = configuration::check(
        config.config_path.as_deref(),
        config.device_override.as_ref(),
    );
    let mut checks = configuration.checks;
    if let Some(loaded) = configuration.loaded.as_ref() {
        checks.extend(commands::check(loaded));
    }

    if config.config_only {
        return DoctorReport { checks };
    }

    if let Some(loaded) = configuration.loaded.as_ref() {
        use crate::desktop_policy::{monitor_helpers_available, observe, Observation};
        let policy = observe(loaded.follow_desktop_policy);
        let available = !matches!(policy, Observation::Unavailable)
            && (!matches!(policy, Observation::Observed { .. }) || monitor_helpers_available());
        checks.push(DoctorCheck::new(
            if available {
                CheckStatus::Ok
            } else {
                CheckStatus::Warn
            },
            DoctorSection::Session,
            "desktop policy",
            if available {
                policy.detail()
            } else {
                format!("{}; check gsettings and udevadm", policy.detail())
            },
        ));
    }

    // Device access can still be diagnosed when the config is missing or invalid.
    let devices = devices::check(
        &configuration.device,
        &config.input_root,
        &config.uinput_path,
    );
    checks.extend(devices.checks);
    checks.extend(access::check(&devices.access));
    checks.extend(service::check(&config.service_name));
    DoctorReport { checks }
}
