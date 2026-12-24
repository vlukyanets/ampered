# 15 — Testing

> **Status:** suites exist for `config`, `core`, `backlight`, `display`,
> `power::supply`, `sleep::rtc`, `sleep::planner`, `timers`, `ipc`,
> `agent`, `logind` (the `IdleHint` fallback only), `logind_conf` and
> `notify`, and `power::modes` (the conflict scan only). Not covered:
> `idle`, applying a mode in `power::modes`, the logind executor and
> listener, `main.rs`, and the `amperedctl` and `ampered-agent` binaries.
> The suites touch nothing outside the process except: the `ipc` tests use
> a real socket in a tempdir, the one subprocess is a `resume_hook` test
> running `echo`, and
> `reconfigure_keeps_the_dim_unless_the_device_changes` looks a device up
> under the real `/sys/class/backlight` (read-only). What follows
> describes the full intended suite.

## Levels

| Level | What | How | When |
|---|---|---|---|
| Unit | config parsing/validation, brightness conversion, `classify_wake`, hysteresis | plain `#[test]` | always |
| FSM | the transition table from `02-state-machine.md` and `10-long-sleep-rtc.md` | a `transitions()` table of `(State, Event, State, Vec<Command>)` rows + scenario tests | always |
| Module tests with fakes | `backlight` with an in-memory `FakeBacklightSink` (device selection on a tempdir with `brightness`/`max_brightness`), `supply` on a tempdir copy of `/sys/class/power_supply` | `tempfile` | always |
| Integration | real Wayland, D-Bus | no automated suite: the manual checks below | on a dev machine |

## FSM: required scenarios

1. `Active → Dimmed → ScreenOff → Suspending → Sleeping → Resumed → Active`,
   check the commands at each step.
2. Activity from every intermediate state → `Active` with `Undim`/`Screen(true)`.
3. `Idle(Sleep)` with an inhibitor → `StartTimer(SleepRetry)`, then `Timer(SleepRetry)` with no inhibitor → `Suspend`.
4. `AcChanged(false)` in auto → `ApplyMode(on_battery)`; in manual → no `ApplyMode`.
5. Hysteresis: `Battery(20)` → low, `Battery(23)` → still low, `Battery(25)` → not low.
6. The full server cycle: `Grace → Armed → Sleeping → Checking → Armed`, exits by AC, by User, by critical.
7. `sleep_failures ≥ 3` in a row → exit to `Active`; a successful sleep resets it.
8. `ShutdownRequested` from `Dimmed`/`ScreenOff` → `Undim`, `Screen(true)`, `Shutdown`.
9. `Reload` with an invalid config → state and mode don't change.
10. Idle stages with `dim` disabled: `Idle(ScreenOff)` from `Active` → `ScreenOff`.

## Backlight

- `dim_to` → `restore` with an unchanged value → brightness is restored.
- `dim_to` → an external write → `restore` → brightness is **not** touched.
- `min_percent` prevents going to 0.
- `restore` while `Active` is a no-op.

## Sleep/RTC

- `Rtc::set` arms `RTC reading + (at − now)`, enabled, against a fake RTC
  kept in UTC and one kept in local time: the same distance either way.
- `set` with `at < now + 60s` → an error before the device is touched.
- `clear` disables an armed alarm and leaves a disabled one alone;
  `pending` maps the alarm back to the system clock.
- Calendar arithmetic round-trips (leap years, end of month, 2038+);
  an RTC reading out of range is an error, not a wrong alarm.
- The ioctl request codes match `<linux/rtc.h>` (`RTC_RD_TIME`,
  `RTC_WKALM_SET`, `RTC_WKALM_RD`), so the struct layout is checked too.
- Live, ignored by default: `live_rtc` reads the real `/dev/rtc0` (time
  and alarm) without arming anything. Build as yourself, run as root:
  `cargo test --lib --no-run`, then `sudo <the Executable it prints>
  --ignored live_rtc --nocapture`.
- `classify_wake`: within `±slack` → Scheduled, beyond it → User.

## Manual verification on a live machine

```sh
# 1. Idle without sysfs permissions (dim will warn!, but the FSM is visible in watch)
RUST_LOG=ampered=debug cargo run -- --config examples/ampered.toml --socket /tmp/a.sock &
cargo run --bin ampered-agent -- --socket /tmp/a.sock &
cargo run --bin amperedctl -- --socket /tmp/a.sock watch

# 2. A fake power source to check auto-switching
cargo run -- --socket /tmp/a.sock --fake-power bat:15
#    (the spec is ac | ac:NN | bat | bat:NN, NN in 0..=100; bare bat is 50%)

# 3. Long sleep on a short interval (careful: this will really put the machine to sleep)
#    check_interval = "2m", awake_window = "20s"; keep `watch` running in another terminal
```

**Warning:** do not run a dev `ampered-agent` alongside the system one on
the same compositor — both will dim. A dev daemon on its own socket needs
its own agent (`--socket /tmp/a.sock`) to see the compositor at all.
