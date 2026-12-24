//! The RTC wake alarm: what util-linux `rtcwake -m no` does, in-process.
//!
//! Reference: `docs/10-long-sleep-rtc.md`, ADR-21. Only the alarm is set
//! here; the suspend itself always goes through logind (ADR-4).
//!
//! The alarm is counted from the RTC's own reading, never written as a
//! system-clock epoch: an RTC kept in local time, or one that has drifted,
//! still fires `at − now` from now.

use std::ffi::c_int;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tracing::{debug, info, warn};

use crate::config::Server;

pub const DEV_ROOT: &str = "/dev";
pub const SYSFS_ROOT: &str = "/sys/class/rtc";

/// The kernel rejects an alarm in the past or a couple of seconds away;
/// a full minute keeps us clear of that with time to suspend.
pub const MIN_HORIZON: Duration = Duration::from_secs(60);

pub trait RtcAlarm: Send + Sync {
    /// Arms a wake at `at`, replacing whatever alarm was set. Fails before
    /// touching the RTC when `at` is closer than [`MIN_HORIZON`].
    fn set(&self, at: SystemTime) -> io::Result<()>;
    fn clear(&self) -> io::Result<()>;
    /// The armed alarm, if any. The kernel disables it once it has fired.
    fn pending(&self) -> io::Result<Option<SystemTime>>;
}

/// The RTC `[server]` names, or `None` when it cannot wake the machine —
/// the caller marks `rtc` as degraded.
pub fn from_config(server: &Server) -> Option<Box<dyn RtcAlarm>> {
    Rtc::discover(
        Path::new(DEV_ROOT),
        Path::new(SYSFS_ROOT),
        &server.rtc_device,
    )
    .map(|rtc| Box::new(rtc) as Box<dyn RtcAlarm>)
}

// ------------------------------------------------------------ <linux/rtc.h>

/// `struct rtc_time`: broken-down time in whatever scale the RTC keeps.
/// `tm_mon` counts from 0, `tm_year` from 1900, as in `struct tm`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RtcTime {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
}

/// `struct rtc_wkalrm`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RtcWkalrm {
    enabled: u8,
    pending: u8,
    time: RtcTime,
}

mod ioctl {
    use super::{RtcTime, RtcWkalrm};

    nix::ioctl_read!(rtc_rd_time, b'p', 0x09, RtcTime);
    nix::ioctl_write_ptr!(rtc_wkalm_set, b'p', 0x0f, RtcWkalrm);
    nix::ioctl_read!(rtc_wkalm_rd, b'p', 0x10, RtcWkalrm);
}

/// The three ioctls `rtcwake` needs, behind a trait so the arithmetic is
/// tested against an RTC whose clock the test sets.
trait RtcDevice: Send + Sync {
    fn read_time(&self) -> io::Result<RtcTime>;
    fn read_alarm(&self) -> io::Result<RtcWkalrm>;
    fn set_alarm(&self, alarm: &RtcWkalrm) -> io::Result<()>;
}

/// `/dev/rtcN`. The kernel lets one process hold it open, so it is opened
/// for each call and closed straight after; `hwclock` and a user's
/// `rtcwake` keep working between our calls.
struct DevRtc(PathBuf);

impl DevRtc {
    fn open(&self) -> io::Result<File> {
        File::open(&self.0)
    }
}

impl RtcDevice for DevRtc {
    fn read_time(&self) -> io::Result<RtcTime> {
        let file = self.open()?;
        let mut time = RtcTime::default();
        // SAFETY: the descriptor is open for the whole call, and `time` is
        // a live `#[repr(C)] struct rtc_time` the kernel fills in; the
        // request code is checked against <linux/rtc.h> in the tests.
        unsafe { ioctl::rtc_rd_time(file.as_raw_fd(), &mut time) }?;
        Ok(time)
    }

    fn read_alarm(&self) -> io::Result<RtcWkalrm> {
        let file = self.open()?;
        let mut alarm = RtcWkalrm::default();
        // SAFETY: as in `read_time`, for `struct rtc_wkalrm`.
        unsafe { ioctl::rtc_wkalm_rd(file.as_raw_fd(), &mut alarm) }?;
        Ok(alarm)
    }

    fn set_alarm(&self, alarm: &RtcWkalrm) -> io::Result<()> {
        let file = self.open()?;
        // SAFETY: the kernel only reads `struct rtc_wkalrm` from the
        // pointer, which outlives the call.
        unsafe { ioctl::rtc_wkalm_set(file.as_raw_fd(), alarm) }?;
        Ok(())
    }
}

// --------------------------------------------------------------- the alarm

pub struct Rtc {
    device: Box<dyn RtcDevice>,
}

impl Rtc {
    /// Opens nothing: the kernel exposes `wakealarm` only for an RTC that
    /// has an alarm and is a wakeup source, and the device node has to be
    /// there for the ioctls.
    pub fn discover(dev_root: &Path, sysfs_root: &Path, device: &str) -> Option<Rtc> {
        if !sysfs_root.join(device).join("wakealarm").is_file() {
            warn!(
                device,
                "no wakealarm attribute; the RTC cannot wake the machine"
            );
            return None;
        }
        let node = dev_root.join(device);
        if !node.exists() {
            warn!(device, node = %node.display(), "no RTC device node");
            return None;
        }
        check_wakeup_enabled(sysfs_root, device);
        info!(device, "rtc alarm via {}", node.display());
        Some(Rtc {
            device: Box::new(DevRtc(node)),
        })
    }
}

impl RtcAlarm for Rtc {
    /// `rtcwake -m no -t <at>`: the RTC's reading plus the distance to `at`.
    fn set(&self, at: SystemTime) -> io::Result<()> {
        let now = SystemTime::now();
        let ahead = lead(at, now)?;
        let reading = rtc_seconds(&self.device.read_time()?)?;
        let alarm = RtcWkalrm {
            enabled: 1,
            pending: 0,
            time: rtc_time(reading + secs(ahead))?,
        };
        self.device.set_alarm(&alarm)?;
        debug!(in_secs = ahead.as_secs(), rtc = ?alarm.time, "rtc alarm armed");
        Ok(())
    }

    /// `rtcwake -m disable`: a disabled alarm is left as it is.
    fn clear(&self) -> io::Result<()> {
        let mut alarm = self.device.read_alarm()?;
        if alarm.enabled == 0 {
            return Ok(());
        }
        alarm.enabled = 0;
        self.device.set_alarm(&alarm)
    }

    fn pending(&self) -> io::Result<Option<SystemTime>> {
        let alarm = self.device.read_alarm()?;
        if alarm.enabled == 0 {
            return Ok(None);
        }
        let now = SystemTime::now();
        let reading = rtc_seconds(&self.device.read_time()?)?;
        let ahead = rtc_seconds(&alarm.time)? - reading;
        let distance = Duration::from_secs(ahead.unsigned_abs());
        Ok(Some(if ahead >= 0 {
            now + distance
        } else {
            now - distance
        }))
    }
}

/// How far `at` is from `now`, or the error to return before the RTC is
/// touched.
fn lead(at: SystemTime, now: SystemTime) -> io::Result<Duration> {
    match at.duration_since(now) {
        Ok(ahead) if ahead >= MIN_HORIZON => Ok(ahead),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("alarm must be at least {}s away", MIN_HORIZON.as_secs()),
        )),
    }
}

/// Whole seconds: the RTC has no finer unit, so the alarm may fire up to
/// a second early, well within `alarm_slack`.
fn secs(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

/// Says so once at startup when the RTC cannot wake the machine at all
/// (`docs/16-deployment.md`, checklist).
fn check_wakeup_enabled(root: &Path, device: &str) {
    let path = root.join(device).join("device/power/wakeup");
    match std::fs::read_to_string(&path) {
        Ok(text) if text.trim() == "enabled" => {}
        Ok(text) => warn!(
            device,
            wakeup = text.trim(),
            "the RTC is not a wakeup source; the alarm will not wake the machine"
        ),
        Err(err) => debug!(device, %err, "cannot read the RTC wakeup attribute"),
    }
}

// ---------------------------------------------------------------- calendar

/// An RTC reading as seconds on the RTC's own scale. The scale is the
/// RTC's (UTC or local); only differences between two of these mean
/// anything, which is all the alarm needs.
fn rtc_seconds(time: &RtcTime) -> io::Result<i64> {
    let valid = (0..60).contains(&time.tm_sec)
        && (0..60).contains(&time.tm_min)
        && (0..24).contains(&time.tm_hour)
        && (0..12).contains(&time.tm_mon)
        && time.tm_year >= 70
        && time.tm_mday >= 1
        && time.tm_mday <= days_in_month(1900 + i64::from(time.tm_year), time.tm_mon + 1);
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("RTC reading out of range: {time:?}"),
        ));
    }
    let days = days_from_civil(
        1900 + i64::from(time.tm_year),
        i64::from(time.tm_mon) + 1,
        i64::from(time.tm_mday),
    );
    Ok(days * 86_400
        + i64::from(time.tm_hour) * 3600
        + i64::from(time.tm_min) * 60
        + i64::from(time.tm_sec))
}

/// The inverse of [`rtc_seconds`]. Weekday, day of the year and DST are
/// left at -1, as `rtcwake` leaves them: the kernel ignores them.
fn rtc_time(seconds: i64) -> io::Result<RtcTime> {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let field = |value: i64| {
        c_int::try_from(value)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "alarm out of range"))
    };
    if year < 1970 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "alarm before 1970",
        ));
    }
    Ok(RtcTime {
        tm_sec: field(rest % 60)?,
        tm_min: field(rest / 60 % 60)?,
        tm_hour: field(rest / 3600)?,
        tm_mday: field(day)?,
        tm_mon: field(month - 1)?,
        tm_year: field(year - 1900)?,
        tm_wday: -1,
        tm_yday: -1,
        tm_isdst: -1,
    })
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// `month` counts from 1.
fn days_in_month(year: i64, month: c_int) -> c_int {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 (proleptic Gregorian), after Howard Hinnant's
/// `days_from_civil`. `month` counts from 1.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The inverse of [`days_from_civil`]: `(year, month from 1, day)`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    //! `docs/15-testing.md`, "Sleep/RTC". The RTC is emulated in memory;
    //! nothing here arms a real alarm.

    use std::sync::{Arc, Mutex};
    use std::time::UNIX_EPOCH;

    use super::*;

    /// An RTC whose clock runs `offset` seconds apart from the system's:
    /// 0 for an RTC in UTC, +7200 for one kept in local time at UTC+2.
    struct FakeRtc {
        offset: i64,
        alarm: Mutex<RtcWkalrm>,
        sets: Mutex<Vec<RtcWkalrm>>,
        busy: Mutex<bool>,
    }

    impl FakeRtc {
        fn new(offset: i64) -> Arc<FakeRtc> {
            Arc::new(FakeRtc {
                offset,
                alarm: Mutex::new(RtcWkalrm::default()),
                sets: Mutex::new(Vec::new()),
                busy: Mutex::new(false),
            })
        }

        fn check_busy(&self) -> io::Result<()> {
            if *crate::locked(&self.busy) {
                return Err(io::Error::from_raw_os_error(nix::libc::EBUSY));
            }
            Ok(())
        }
    }

    impl RtcDevice for Arc<FakeRtc> {
        fn read_time(&self) -> io::Result<RtcTime> {
            self.check_busy()?;
            rtc_time(unix(SystemTime::now()) + self.offset)
        }

        fn read_alarm(&self) -> io::Result<RtcWkalrm> {
            self.check_busy()?;
            Ok(*crate::locked(&self.alarm))
        }

        fn set_alarm(&self, alarm: &RtcWkalrm) -> io::Result<()> {
            self.check_busy()?;
            // The kernel's own check: an alarm must be valid broken-down time.
            rtc_seconds(&alarm.time)?;
            crate::locked(&self.sets).push(*alarm);
            *crate::locked(&self.alarm) = *alarm;
            Ok(())
        }
    }

    fn rtc(offset: i64) -> (Rtc, Arc<FakeRtc>) {
        let fake = FakeRtc::new(offset);
        let rtc = Rtc {
            device: Box::new(fake.clone()),
        };
        (rtc, fake)
    }

    fn unix(at: SystemTime) -> i64 {
        i64::try_from(at.duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap()
    }

    /// Where the armed alarm sits on the system clock, given the RTC's offset.
    fn armed_at(fake: &FakeRtc) -> i64 {
        rtc_seconds(&crate::locked(&fake.alarm).time).unwrap() - fake.offset
    }

    /// The same distance on an RTC in UTC and on one in local time: the
    /// mistake the old `wakealarm` backend made on the second.
    #[test]
    fn set_counts_from_the_rtc_reading() {
        for offset in [0, 7200, -5 * 3600, 37] {
            let (rtc, fake) = rtc(offset);
            let at = SystemTime::now() + Duration::from_secs(20 * 60);
            rtc.set(at).unwrap();
            let alarm = *crate::locked(&fake.alarm);
            assert_eq!(alarm.enabled, 1);
            // Truncated to whole seconds, and the test's own clock moved.
            let error = unix(at) - armed_at(&fake);
            assert!((0..=2).contains(&error), "offset {offset}: off by {error}s");
            let pending = unix(rtc.pending().unwrap().expect("armed"));
            assert!(
                (pending - unix(at)).abs() <= 2,
                "offset {offset}: pending {pending}"
            );
        }
    }

    #[test]
    fn set_replaces_an_armed_alarm_in_one_call() {
        let (rtc, fake) = rtc(0);
        let first = SystemTime::now() + Duration::from_secs(600);
        let second = SystemTime::now() + Duration::from_secs(1200);
        rtc.set(first).unwrap();
        rtc.set(second).unwrap();
        assert_eq!(crate::locked(&fake.sets).len(), 2);
        assert!((unix(second) - armed_at(&fake)).abs() <= 2);
    }

    #[test]
    fn too_close_fails_before_the_device() {
        let (rtc, fake) = rtc(0);
        *crate::locked(&fake.busy) = true;
        for at in [
            SystemTime::now() + Duration::from_secs(30),
            SystemTime::now() - Duration::from_secs(30),
        ] {
            let err = rtc.set(at).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(crate::locked(&fake.sets).is_empty());
    }

    #[test]
    fn a_busy_device_fails_the_arm() {
        let (rtc, fake) = rtc(0);
        *crate::locked(&fake.busy) = true;
        let err = rtc
            .set(SystemTime::now() + Duration::from_secs(600))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(nix::libc::EBUSY));
    }

    #[test]
    fn clear_disables_an_armed_alarm_only() {
        let (rtc, fake) = rtc(0);
        rtc.clear().unwrap();
        assert!(crate::locked(&fake.sets).is_empty(), "nothing to disable");

        rtc.set(SystemTime::now() + Duration::from_secs(600))
            .unwrap();
        let armed = *crate::locked(&fake.alarm);
        rtc.clear().unwrap();
        let cleared = *crate::locked(&fake.alarm);
        assert_eq!(cleared.enabled, 0);
        assert_eq!(cleared.time, armed.time, "as rtcwake -m disable leaves it");
        assert_eq!(rtc.pending().unwrap(), None);
    }

    #[test]
    fn pending_is_none_without_an_alarm() {
        let (rtc, _) = rtc(0);
        assert_eq!(rtc.pending().unwrap(), None);
    }

    #[test]
    fn horizon_is_exactly_a_minute() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(lead(now + Duration::from_secs(59), now).is_err());
        assert_eq!(
            lead(now + Duration::from_secs(60), now).unwrap(),
            Duration::from_secs(60)
        );
        assert!(lead(now - Duration::from_secs(1), now).is_err());
    }

    // ------------------------------------------------------------- calendar

    fn time(year: c_int, month: c_int, day: c_int, h: c_int, m: c_int, s: c_int) -> RtcTime {
        RtcTime {
            tm_sec: s,
            tm_min: m,
            tm_hour: h,
            tm_mday: day,
            tm_mon: month - 1,
            tm_year: year - 1900,
            tm_wday: -1,
            tm_yday: -1,
            tm_isdst: -1,
        }
    }

    #[test]
    fn calendar_matches_known_epochs() {
        for (rtc, epoch) in [
            (time(1970, 1, 1, 0, 0, 0), 0),
            (time(2000, 2, 29, 12, 0, 0), 951_825_600),
            (time(2026, 12, 9, 11, 19, 25), 1_796_815_165),
            (time(2038, 1, 19, 3, 14, 8), 2_147_483_648),
            (time(2100, 3, 1, 0, 0, 0), 4_107_542_400),
        ] {
            assert_eq!(rtc_seconds(&rtc).unwrap(), epoch, "{rtc:?}");
            assert_eq!(rtc_time(epoch).unwrap(), rtc);
        }
    }

    #[test]
    fn calendar_round_trips_across_month_and_year_ends() {
        // Every hour-and-a-bit from 1970 to past 2100.
        let mut seconds = 0;
        while seconds < 4_200_000_000 {
            assert_eq!(rtc_seconds(&rtc_time(seconds).unwrap()).unwrap(), seconds);
            seconds += 3_607;
        }
    }

    #[test]
    fn out_of_range_readings_are_errors() {
        for bad in [
            time(2026, 2, 29, 0, 0, 0),
            time(2026, 13, 1, 0, 0, 0),
            time(2026, 4, 31, 0, 0, 0),
            time(2026, 1, 0, 0, 0, 0),
            time(2026, 1, 1, 24, 0, 0),
            time(1969, 12, 31, 23, 59, 59),
        ] {
            assert!(rtc_seconds(&bad).is_err(), "{bad:?}");
        }
        assert!(rtc_seconds(&time(2024, 2, 29, 0, 0, 0)).is_ok());
        assert!(rtc_time(-1).is_err());
    }

    /// The codes from <linux/rtc.h>: a wrong struct size changes them.
    #[test]
    fn ioctl_codes_match_the_kernel_header() {
        use std::mem::size_of;
        assert_eq!(size_of::<RtcTime>(), 36);
        assert_eq!(size_of::<RtcWkalrm>(), 40);
        assert_eq!(
            nix::request_code_read!(b'p', 0x09, size_of::<RtcTime>()) as u64,
            0x8024_7009
        );
        assert_eq!(
            nix::request_code_write!(b'p', 0x0f, size_of::<RtcWkalrm>()) as u64,
            0x4028_700f
        );
        assert_eq!(
            nix::request_code_read!(b'p', 0x10, size_of::<RtcWkalrm>()) as u64,
            0x8028_7010
        );
    }

    // ------------------------------------------------------------ discovery

    fn sysfs_rtc(root: &Path, device: &str, wakeup: Option<&str>) {
        let dir = root.join(device);
        std::fs::create_dir_all(dir.join("device/power")).unwrap();
        std::fs::write(dir.join("wakealarm"), "").unwrap();
        if let Some(wakeup) = wakeup {
            std::fs::write(dir.join("device/power/wakeup"), wakeup).unwrap();
        }
    }

    #[test]
    fn discover_needs_wakealarm_and_the_node() {
        let dev = tempfile::tempdir().unwrap();
        let sys = tempfile::tempdir().unwrap();
        assert!(Rtc::discover(dev.path(), sys.path(), "rtc0").is_none());

        // An RTC without an alarm has the directory but not the attribute.
        std::fs::create_dir_all(sys.path().join("rtc0")).unwrap();
        std::fs::write(dev.path().join("rtc0"), "").unwrap();
        assert!(Rtc::discover(dev.path(), sys.path(), "rtc0").is_none());

        sysfs_rtc(sys.path(), "rtc0", Some("enabled"));
        assert!(Rtc::discover(dev.path(), sys.path(), "rtc0").is_some());

        // Not a wakeup source is only a warning; no node is the end of it.
        sysfs_rtc(sys.path(), "rtc1", Some("disabled"));
        assert!(Rtc::discover(dev.path(), sys.path(), "rtc1").is_none());
        std::fs::write(dev.path().join("rtc1"), "").unwrap();
        assert!(Rtc::discover(dev.path(), sys.path(), "rtc1").is_some());
    }

    /// The real device, read only; how to run it is in `docs/15-testing.md`.
    #[test]
    #[ignore = "needs read access to /dev/rtc0"]
    fn live_rtc_reads_time_and_alarm() {
        let device = DevRtc(PathBuf::from("/dev/rtc0"));
        let reading = rtc_seconds(&device.read_time().unwrap()).unwrap();
        let system = unix(SystemTime::now());
        println!("rtc - system = {}s", reading - system);
        let alarm = device.read_alarm().unwrap();
        println!("alarm: {alarm:?}");
    }
}
