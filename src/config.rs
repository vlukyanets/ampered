//! Configuration file parsing and validation.
//!
//! Reference: `docs/12-configuration.md`, example: `docs/13-config-example.md`
//! (kept in sync with `examples/ampered.toml`, which a test enforces).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};

/// Upper bound for any idle timeout: a notification timeout is passed to the
/// compositor in milliseconds as a `u32` (`docs/04-idle-wayland.md`).
pub const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// The server cycle must not wake up more often than this (`docs/10-long-sleep-rtc.md`).
pub const MIN_CHECK_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse {path}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid config: {0}")]
    Invalid(String),
}

fn invalid<T>(msg: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError::Invalid(msg.into()))
}

// ---------------------------------------------------------------- durations

/// Parses a `humantime` duration, with `"0"` meaning "disabled".
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let trimmed = s.trim();
    if trimmed == "0" {
        return Ok(Duration::ZERO);
    }
    humantime::parse_duration(trimmed).map_err(|e| format!("invalid duration {s:?}: {e}"))
}

/// Renders a duration the way the config and the IPC protocol spell it.
pub fn format_duration(d: Duration) -> String {
    if d.is_zero() {
        "0".to_string()
    } else {
        humantime::format_duration(d).to_string()
    }
}

fn de_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    let s = String::deserialize(d)?;
    parse_duration(&s).map_err(serde::de::Error::custom)
}

/// `#[serde(with = "crate::config::duration_str")]` for durations that travel
/// over IPC as the same strings the config uses.
pub mod duration_str {
    use super::{format_duration, parse_duration};
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format_duration(*d))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        let s = String::deserialize(d)?;
        parse_duration(&s).map_err(serde::de::Error::custom)
    }
}

// ------------------------------------------------------------------- config

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub general: General,
    pub idle: Idle,
    pub backlight: Backlight,
    pub display: Display,
    /// Mode name → mode. Sorted by name so `amperedctl modes` is stable.
    pub modes: BTreeMap<String, Mode>,
    pub auto_mode: AutoMode,
    pub sleep: Sleep,
    pub server: Server,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct General {
    pub log_level: String,
    pub socket: PathBuf,
    pub socket_group: String,
}

impl Default for General {
    fn default() -> Self {
        Self {
            log_level: "info".into(),
            socket: "/run/ampered/ampered.sock".into(),
            socket_group: "users".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Idle {
    pub fallback: IdleFallback,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IdleFallback {
    #[default]
    None,
    Logind,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Backlight {
    /// Device name under `/sys/class/backlight`, or `"auto"`.
    pub device: String,
    pub dim_percent: u8,
    #[serde(deserialize_with = "de_duration")]
    pub transition: Duration,
    pub min_percent: u8,
}

impl Default for Backlight {
    fn default() -> Self {
        Self {
            device: "auto".into(),
            dim_percent: 10,
            transition: Duration::from_millis(400),
            min_percent: 1,
        }
    }
}

/// Travels to the agent as-is (`docs/03-privileges.md`), hence `Serialize`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Display {
    pub backend: DisplayBackend,
    pub off_command: Option<String>,
    pub on_command: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DisplayBackend {
    #[default]
    Wlr,
    Command,
    None,
}

/// A named bundle of hardware knobs and idle timeouts (`docs/08-power-modes.md`).
///
/// A missing hardware key means "don't touch it"; a timeout of `"0"` (or a
/// missing timeout) means the stage is disabled.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Mode {
    pub platform_profile: Option<String>,
    pub cpu_governor: Option<String>,
    pub epp: Option<String>,
    #[serde(deserialize_with = "de_duration")]
    pub dim_after: Duration,
    #[serde(deserialize_with = "de_duration")]
    pub screen_off_after: Duration,
    #[serde(deserialize_with = "de_duration")]
    pub sleep_after: Duration,
    /// Arbitrary `path = value` writes, applied in declaration order — hence
    /// `toml::Table` (the `preserve_order` feature) rather than a `BTreeMap`.
    pub sysfs: toml::Table,
}

impl Mode {
    /// The `sysfs` table as plain string pairs, in declaration order.
    pub fn sysfs_writes(&self) -> Vec<(&str, String)> {
        self.sysfs
            .iter()
            .filter_map(|(k, v)| scalar_to_string(v).map(|s| (k.as_str(), s)))
            .collect()
    }
}

fn scalar_to_string(v: &toml::Value) -> Option<String> {
    match v {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct AutoMode {
    pub enabled: bool,
    pub on_ac: String,
    pub on_battery: String,
    pub low_battery_percent: u8,
    pub on_low_battery: String,
}

impl Default for AutoMode {
    fn default() -> Self {
        Self {
            enabled: true,
            on_ac: "balanced".into(),
            on_battery: "powersave".into(),
            low_battery_percent: 20,
            on_low_battery: "powersave".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Sleep {
    pub method: SleepMethod,
    pub respect_inhibitors: bool,
    #[serde(deserialize_with = "de_duration")]
    pub sleep_retry: Duration,
}

impl Default for Sleep {
    fn default() -> Self {
        Self {
            method: SleepMethod::Suspend,
            respect_inhibitors: true,
            sleep_retry: Duration::from_secs(120),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SleepMethod {
    #[default]
    Suspend,
    Hibernate,
    SuspendThenHibernate,
}

impl SleepMethod {
    /// The `org.freedesktop.login1.Manager` method that performs it.
    pub fn logind_method(self) -> &'static str {
        match self {
            SleepMethod::Suspend => "Suspend",
            SleepMethod::Hibernate => "Hibernate",
            SleepMethod::SuspendThenHibernate => "SuspendThenHibernate",
        }
    }

    pub fn needs_hibernate(self) -> bool {
        matches!(
            self,
            SleepMethod::Hibernate | SleepMethod::SuspendThenHibernate
        )
    }
}

impl fmt::Display for SleepMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            SleepMethod::Suspend => "suspend",
            SleepMethod::Hibernate => "hibernate",
            SleepMethod::SuspendThenHibernate => "suspend-then-hibernate",
        };
        f.write_str(s)
    }
}

/// The long-sleep server cycle (`docs/10-long-sleep-rtc.md`). Parsed and
/// validated here, driven by `core` and `sleep`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Server {
    pub enabled: bool,
    pub trigger: ServerTrigger,
    #[serde(deserialize_with = "de_duration")]
    pub grace_period: Duration,
    #[serde(deserialize_with = "de_duration")]
    pub check_interval: Duration,
    #[serde(deserialize_with = "de_duration")]
    pub awake_window: Duration,
    #[serde(deserialize_with = "de_duration")]
    pub alarm_slack: Duration,
    pub battery_critical_percent: u8,
    pub critical_action: CriticalAction,
    /// A bare device name: `/dev/<rtc_device>` is the RTC to arm.
    pub rtc_device: String,
    pub resume_hook: Option<String>,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            enabled: false,
            trigger: ServerTrigger::AcLost,
            grace_period: Duration::from_secs(180),
            check_interval: Duration::from_secs(20 * 60),
            awake_window: Duration::from_secs(45),
            alarm_slack: Duration::from_secs(90),
            battery_critical_percent: 10,
            critical_action: CriticalAction::Hibernate,
            rtc_device: "rtc0".into(),
            resume_hook: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServerTrigger {
    #[default]
    AcLost,
    Manual,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CriticalAction {
    #[default]
    Hibernate,
    Poweroff,
}

// --------------------------------------------------------------- validation

impl Config {
    /// Reads and validates a config file.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let config = Config::parse(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn parse(text: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(text)
    }

    /// Everything that cannot be expressed in the type system.
    ///
    /// An invalid config is the only thing the daemon refuses to start on
    /// (`CLAUDE.md`, rule 3), so this is deliberately strict.
    pub fn validate(&self) -> Result<(), ConfigError> {
        const LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];
        if !LEVELS.contains(&self.general.log_level.as_str()) {
            return invalid(format!(
                "[general] log_level = {:?}: must be one of {}",
                self.general.log_level,
                LEVELS.join(", ")
            ));
        }

        for (name, mode) in &self.modes {
            mode.validate(name)?;
        }

        if self.auto_mode.enabled {
            for (key, name) in [
                ("on_ac", &self.auto_mode.on_ac),
                ("on_battery", &self.auto_mode.on_battery),
                ("on_low_battery", &self.auto_mode.on_low_battery),
            ] {
                if !self.modes.contains_key(name) {
                    return invalid(format!(
                        "[auto_mode] {key} = {name:?}: no such mode in [modes]"
                    ));
                }
            }
        }
        if self.auto_mode.low_battery_percent > 100 {
            return invalid("[auto_mode] low_battery_percent must be 0..=100");
        }

        if self.backlight.dim_percent > 100 {
            return invalid("[backlight] dim_percent must be 0..=100");
        }
        if self.backlight.min_percent > 100 {
            return invalid("[backlight] min_percent must be 0..=100");
        }

        let commands = (
            self.display.off_command.is_some(),
            self.display.on_command.is_some(),
        );
        match self.display.backend {
            DisplayBackend::Command if commands != (true, true) => {
                return invalid(
                    "[display] backend = \"command\" requires both off_command and on_command",
                );
            }
            // As a fallback the pair is optional, but it is a pair.
            DisplayBackend::Wlr if commands.0 != commands.1 => {
                return invalid(
                    "[display] off_command and on_command go together (the fallback for \"wlr\")",
                );
            }
            _ => {}
        }

        if self.server.check_interval < MIN_CHECK_INTERVAL {
            return invalid(format!(
                "[server] check_interval must be at least {}",
                format_duration(MIN_CHECK_INTERVAL)
            ));
        }
        if self.server.battery_critical_percent > 100 {
            return invalid("[server] battery_critical_percent must be 0..=100");
        }
        // Otherwise a wake by the user right after a suspend still falls
        // within the slack of the alarm and reads as the alarm.
        if self.server.alarm_slack >= self.server.check_interval {
            return invalid("[server] alarm_slack must be shorter than check_interval");
        }
        // Joined onto `/dev` and `/sys/class/rtc`: a path here would point
        // the root daemon's ioctls at whatever it names.
        let device = &self.server.rtc_device;
        if device.is_empty() || device.contains('/') || device == "." || device == ".." {
            return invalid("[server] rtc_device must be a device name such as \"rtc0\"");
        }

        Ok(())
    }
}

impl Mode {
    fn validate(&self, name: &str) -> Result<(), ConfigError> {
        for (key, value) in [
            ("dim_after", self.dim_after),
            ("screen_off_after", self.screen_off_after),
            ("sleep_after", self.sleep_after),
        ] {
            if value > MAX_TIMEOUT {
                return invalid(format!(
                    "[modes.{name}] {key} must not exceed {}",
                    format_duration(MAX_TIMEOUT)
                ));
            }
        }

        // Only enabled ("0" means disabled) timeouts take part in the ordering.
        let enabled = [
            ("dim_after", self.dim_after),
            ("screen_off_after", self.screen_off_after),
            ("sleep_after", self.sleep_after),
        ];
        let enabled: Vec<_> = enabled.iter().filter(|(_, v)| !v.is_zero()).collect();
        for pair in enabled.windows(2) {
            let ((a_key, a), (b_key, b)) = (pair[0], pair[1]);
            if a > b {
                return invalid(format!(
                    "[modes.{name}] {a_key} ({}) must not be later than {b_key} ({})",
                    format_duration(*a),
                    format_duration(*b)
                ));
            }
        }

        for (path, value) in self.sysfs.iter() {
            if scalar_to_string(value).is_none() {
                return invalid(format!(
                    "[modes.{name}.sysfs] {path:?}: value must be a string or an integer"
                ));
            }
            if !Path::new(path).is_absolute() {
                return invalid(format!(
                    "[modes.{name}.sysfs] {path:?}: path must be absolute"
                ));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../examples/ampered.toml");
    const DOC: &str = include_str!("../docs/13-config-example.md");

    fn toml_block(doc: &str, index: usize) -> String {
        doc.split("```toml")
            .nth(index + 1)
            .and_then(|rest| rest.split("```").next())
            .expect("fenced toml block")
            .trim_start_matches('\n')
            .to_string()
    }

    /// `examples/ampered.toml` is generated from the docs; they must not drift.
    #[test]
    fn example_matches_the_documented_one() {
        assert_eq!(EXAMPLE, toml_block(DOC, 0));
    }

    #[test]
    fn example_parses_and_validates() {
        let config = Config::parse(EXAMPLE).expect("parse");
        config.validate().expect("validate");

        assert_eq!(config.general.socket_group, "users");
        assert_eq!(config.backlight.dim_percent, 10);
        assert_eq!(config.backlight.transition, Duration::from_millis(400));
        assert_eq!(config.modes.len(), 4);
        assert_eq!(config.modes["balanced"].dim_after, Duration::from_secs(300));
        assert_eq!(config.modes["server"].sleep_after, Duration::ZERO);
        assert_eq!(
            config.modes["server"].sysfs_writes(),
            vec![(
                "/sys/class/leds/platform::kbd_backlight/brightness",
                "0".to_string()
            )]
        );
        assert_eq!(config.sleep.method, SleepMethod::Suspend);
        assert!(!config.server.enabled);
        assert_eq!(config.server.resume_hook, None);
    }

    /// The second block in the doc is a fragment of the server variant.
    #[test]
    fn server_variant_fragment_parses() {
        let fragment = toml_block(DOC, 1);
        let config = Config::parse(&fragment).expect("parse");
        assert!(config.server.enabled);
        assert_eq!(config.server.check_interval, Duration::from_secs(30 * 60));
        assert_eq!(
            config.server.resume_hook.as_deref(),
            Some("systemctl start docker.service")
        );
    }

    #[test]
    fn defaults_match_the_reference() {
        let config = Config::default();
        assert_eq!(config.general.log_level, "info");
        assert_eq!(
            config.general.socket,
            PathBuf::from("/run/ampered/ampered.sock")
        );
        assert_eq!(config.idle.fallback, IdleFallback::None);
        assert_eq!(config.backlight.device, "auto");
        assert_eq!(config.backlight.min_percent, 1);
        assert_eq!(config.display.backend, DisplayBackend::Wlr);
        assert_eq!(config.auto_mode.low_battery_percent, 20);
        assert_eq!(config.sleep.sleep_retry, Duration::from_secs(120));
        assert_eq!(config.server.grace_period, Duration::from_secs(180));
        assert_eq!(config.server.rtc_device, "rtc0");
    }

    #[test]
    fn zero_means_disabled() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration(" 0 ").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("soon").is_err());
        assert_eq!(format_duration(Duration::ZERO), "0");
        assert_eq!(format_duration(Duration::from_secs(300)), "5m");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::parse("[general]\nlog_levle = \"info\"\n").unwrap_err();
        assert!(err.to_string().contains("log_levle"), "{err}");
    }

    #[test]
    fn display_commands_go_together() {
        let display = |lines: &str| format!("[auto_mode]\nenabled = false\n[display]\n{lines}");
        let only_off = display("backend = \"wlr\"\noff_command = \"x\"\n");
        let err = Config::parse(&only_off).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("go together"), "{err}");

        let both = display("backend = \"wlr\"\noff_command = \"x\"\non_command = \"y\"\n");
        Config::parse(&both)
            .unwrap()
            .validate()
            .expect("a fallback pair");

        let command = display("backend = \"command\"\noff_command = \"x\"\n");
        let err = Config::parse(&command).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("requires both"), "{err}");
    }

    /// A slack as wide as the interval would read every wake as the alarm.
    #[test]
    fn alarm_slack_must_be_shorter_than_check_interval() {
        let text = EXAMPLE.replace("alarm_slack = \"90s\"", "alarm_slack = \"20m\"");
        let err = Config::parse(&text).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("alarm_slack"), "{err}");
    }

    #[test]
    fn rtc_device_is_a_bare_name() {
        for bad in ["", "/dev/rtc0", "../sda", ".."] {
            let text = EXAMPLE.replace("rtc_device = \"rtc0\"", &format!("rtc_device = \"{bad}\""));
            let err = Config::parse(&text).unwrap().validate().unwrap_err();
            assert!(err.to_string().contains("rtc_device"), "{bad}: {err}");
        }
    }

    /// ADR-21: there is one way to arm the alarm, so the key is gone.
    #[test]
    fn rtc_backend_is_an_unknown_key() {
        let err = Config::parse("[server]\nrtc_backend = \"rtcwake\"\n").unwrap_err();
        assert!(err.to_string().contains("rtc_backend"), "{err}");
    }

    #[test]
    fn log_level_accepts_the_five_levels() {
        for level in ["error", "warn", "info", "debug", "trace"] {
            let text = EXAMPLE.replace("log_level = \"info\"", &format!("log_level = \"{level}\""));
            assert!(Config::parse(&text).unwrap().validate().is_ok(), "{level}");
        }
    }

    #[test]
    fn log_level_rejects_a_directive() {
        let text = EXAMPLE.replace("log_level = \"info\"", "log_level = \"ampered=debug\"");
        let err = Config::parse(&text).unwrap().validate().unwrap_err();
        let err = err.to_string();
        assert!(err.contains("log_level"), "{err}");
        assert!(err.contains("error, warn, info, debug, trace"), "{err}");
    }

    #[test]
    fn timeouts_must_not_decrease() {
        let text = r#"
            [modes.x]
            dim_after = "10m"
            screen_off_after = "5m"
        "#;
        let err = Config::parse(text).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("dim_after"), "{err}");
    }

    #[test]
    fn disabled_stages_are_skipped_by_the_ordering_check() {
        let text = r#"
            [auto_mode]
            enabled = false
            [modes.x]
            dim_after = "0"
            screen_off_after = "5m"
            sleep_after = "0"
        "#;
        Config::parse(text).unwrap().validate().expect("valid");
    }

    #[test]
    fn timeouts_are_capped_at_24h() {
        let text = "[auto_mode]\nenabled = false\n[modes.x]\nsleep_after = \"25h\"\n";
        let err = Config::parse(text).unwrap().validate().unwrap_err();
        assert!(
            err.to_string().contains("sleep_after must not exceed"),
            "{err}"
        );
    }

    #[test]
    fn auto_mode_must_reference_existing_modes() {
        let text = r#"
            [modes.balanced]
            [auto_mode]
            on_ac = "balanced"
            on_battery = "nope"
            on_low_battery = "balanced"
        "#;
        let err = Config::parse(text).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("no such mode"), "{err}");
    }

    #[test]
    fn disabled_auto_mode_needs_no_modes() {
        Config::parse("[auto_mode]\nenabled = false\n")
            .unwrap()
            .validate()
            .expect("valid");
    }

    #[test]
    fn command_backend_needs_both_commands() {
        let text = "[auto_mode]\nenabled = false\n[display]\nbackend = \"command\"\noff_command = \"true\"\n";
        let err = Config::parse(text).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("on_command"), "{err}");
    }

    #[test]
    fn check_interval_has_a_floor() {
        let text = "[auto_mode]\nenabled = false\n[server]\ncheck_interval = \"1m\"\n";
        let err = Config::parse(text).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("check_interval"), "{err}");
    }

    #[test]
    fn sysfs_paths_must_be_absolute() {
        let text = "[auto_mode]\nenabled = false\n[modes.x.sysfs]\n\"relative/path\" = \"1\"\n";
        let err = Config::parse(text).unwrap().validate().unwrap_err();
        assert!(err.to_string().contains("absolute"), "{err}");
    }

    #[test]
    fn sysfs_keeps_declaration_order() {
        let text = r#"
            [modes.x.sysfs]
            "/b" = "2"
            "/a" = 1
            "/c" = "3"
        "#;
        let config = Config::parse(text).unwrap();
        let writes = config.modes["x"].sysfs_writes();
        assert_eq!(
            writes,
            vec![
                ("/b", "2".to_string()),
                ("/a", "1".to_string()),
                ("/c", "3".to_string())
            ]
        );
    }

    #[test]
    fn percentages_are_range_checked() {
        for (text, key) in [
            (
                "[auto_mode]\nenabled = false\n[backlight]\ndim_percent = 120\n",
                "dim_percent",
            ),
            (
                "[auto_mode]\nenabled = false\n[backlight]\nmin_percent = 101\n",
                "min_percent",
            ),
            (
                "[auto_mode]\nenabled = false\nlow_battery_percent = 200\n",
                "low_battery_percent",
            ),
            (
                "[auto_mode]\nenabled = false\n[server]\nbattery_critical_percent = 150\n",
                "battery_critical_percent",
            ),
        ] {
            let config = Config::parse(text).expect("parse");
            let err = config.validate().unwrap_err();
            assert!(err.to_string().contains(key), "{key}: {err}");
        }
    }

    /// A percentage of exactly 100 is a legal value, not an off-by-one victim.
    #[test]
    fn a_hundred_percent_is_allowed() {
        Config::parse(
            "[auto_mode]\nenabled = false\n[backlight]\ndim_percent = 100\nmin_percent = 100\n",
        )
        .unwrap()
        .validate()
        .expect("valid");
    }
}
