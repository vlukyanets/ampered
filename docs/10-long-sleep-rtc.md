# 10 — Long sleep: server cycle and RTC

## The problem

The laptop runs as a server. Power is lost; there's no UPS — the laptop's
battery *is* the UPS. We must not drain to zero, and must not miss power
coming back.

## The approach

Sleep with an RTC alarm, wake up periodically, check AC.

When AC is lost, the FSM enters `LongSleep(Grace)` and starts a
`grace_period` timer. If AC returns before it expires, nothing else
happens and the machine goes back to `Active`. If the grace period
expires with AC still gone, the cycle begins:

- **`LongSleep(Armed)`**: schedule a wake at `now + check_interval`
  (`Command::ScheduleWake(check_interval)` — the FSM has no clock, the
  daemon adds `now`), and suspend once the daemon answers
  `Event::WakeScheduled(true)`. A machine must never go to sleep in the
  cycle without an armed alarm, so `WakeScheduled(false)` (no RTC, a
  write error) counts as a failed attempt instead.
- **`LongSleep(Sleeping)`**: wait for `PrepareForSleep(false)`.
- **`LongSleep(Checking)`**: if AC is online, run `resume_hook` and go
  to `Active`. If the wake was the `User` (lid opened, input), go to
  `Active` — before any critical action. If battery is at or below
  `critical_action`'s threshold, perform the critical action (hibernate or
  poweroff). Otherwise, start an `AwakeWindow` timer.
- **`Timer(AwakeWindow)`**: re-read the power snapshot; if AC is present,
  go to `Active`, otherwise go back to `Armed` and repeat the cycle.

While in `LongSleep`, idle stages are not created
(`ReplaceIdleStages(None)`) — the screen is already closed, and
`Idle(Sleep)` would only cause confusion.

## Transition table

| State | Event | Condition | New | Commands |
|---|---|---|---|---|
| Active* | AcChanged(false) | server.enabled, trigger=ac_lost | Grace | CancelTimer(SleepRetry) if pending, StartTimer(Grace) |
| Active* | Ipc(LongSleep) | server.enabled | Grace | CancelTimer(SleepRetry) if pending, StartTimer(Grace, 0) |
| Grace | AcChanged(true) | | Active | CancelTimer(Grace) |
| Grace | Timer(Grace) | | Armed | ReplaceIdleStages(None), ScheduleWake |
| Grace | Idle(*) / Activity | | Grace | — (the screen is not dimmed during the grace period) |
| Grace | Suspending | someone else suspends (lid, `systemctl suspend`) | Sleeping | — |
| Armed | WakeScheduled(true) | ac | Active | RunHook, ApplyMode, ReplaceIdleStages |
| Armed | WakeScheduled(true) | no inhibitors | Armed | Suspend |
| Armed | WakeScheduled(false) / SleepBlocked / SleepFailed / Activity | the alarm or the suspend didn't happen | Armed | sleep_failures += 1; < 3 → StartTimer(AwakeWindow), ≥ 3 → Active |
| Armed | Suspending | | Sleeping | sleep_failures = 0 |
| Armed | Timer(AwakeWindow) | ac | Active | RunHook, ApplyMode, ReplaceIdleStages |
| Armed | Timer(AwakeWindow) | retry | Armed | ScheduleWake |
| Sleeping | Resumed | ac | Active | RunHook, ApplyMode, ReplaceIdleStages |
| Sleeping | Resumed | battery ≤ critical | Checking | Broadcast(critical), Suspend{Hibernate, force} or PowerOff, StartTimer(AwakeWindow) |
| Sleeping | Resumed | otherwise | Checking | StartTimer(AwakeWindow) |
| Sleeping | ResumedByUser | ac | Active | RunHook, ApplyMode, ReplaceIdleStages |
| Sleeping | ResumedByUser | otherwise | Active | CancelWake, ApplyMode, ReplaceIdleStages, Undim, Screen(true); the phase reads `interrupted` |
| Checking | Activity | classify = User, lid, input | Active | CancelTimer(AwakeWindow), Broadcast(interrupted) |
| Checking | SleepFailed | the critical hibernate was refused | Checking | — (the window is already running) |
| Checking | AcChanged(true) | | Active | CancelTimer(AwakeWindow), RunHook, ApplyMode, ReplaceIdleStages |
| Checking | Timer(AwakeWindow) | ac | Active | RunHook, ApplyMode, ReplaceIdleStages |
| Checking | Timer(AwakeWindow) | battery ≤ critical | Checking | Broadcast(critical), the critical action, StartTimer(AwakeWindow) |
| Checking | Timer(AwakeWindow) | otherwise | Armed | ScheduleWake |
| Any LongSleep | Ipc(LongSleep{cancel}) | | Active | CancelTimer(*), CancelWake |
| Any LongSleep | ShutdownRequested | | Active | CancelWake, Undim, Screen(true), Shutdown — many laptops power on from an armed alarm, even from poweroff |

`*` — Active, Dimmed, ScreenOff.

The daemon classifies a wake in the cycle before the engine sees it, and
sends `ResumedByUser` instead of `Resumed` for a wake that was not the
alarm (ADR-19): the engine never queues the critical action for a machine
the user has just opened. The lid opening later, during `Checking`, is
`Activity` from the compositor. Every exit from
the cycle to `Active` after a sleep also sends `Undim` and `Screen(true)`,
for the same reason a regular `Resumed` does.

The critical action leaves the FSM in `Checking` with the window running:
if the hibernate does not happen (refused, unavailable), the next window
re-evaluates the battery and tries again, instead of sitting in a dead
state at 10%. A refusal arrives as `SleepFailed`, not `Activity`, so it is
never mistaken for the user opening the lid (ADR-17).

A pending `SleepRetry` from before the cycle is cancelled on the way into
`Grace`: it would otherwise fire inside the cycle and send a plain
`Suspend` with no alarm armed.

`amperedctl undim` and `amperedctl screen on` go through `Activity`: in
`Armed` they count as an attempt that did not sleep, in `Checking` they end
the cycle as interrupted. `Ipc(LongSleep)` is refused while the machine is
going to sleep (`Suspending`, `Sleeping`) and inside the cycle.

The daemon restarted in the middle of the cycle (`state.json` says
`LongSleep`, no AC at startup) starts in `Checking` with the window running.

A config reload or a mode switch (by the battery level, or `amperedctl
mode`) past `Grace` keeps the idle stages off; the mode's stages come back
with the exit from the cycle.

## Why `awake_window`

Right after resume, `power_supply/*/online` can be stale (the EC hasn't
been polled yet), `capacity` can reflect the past. 30–60s is enough. It's
also a window during which an admin can SSH in, if the network came up.

## Classifying the wake-up

Did we wake up on the alarm, or did someone open the lid? If it's the
latter, we must not go back to sleep.

The classifier compares `now` (taken **after** resume) against
`scheduled` (the alarm the daemon armed for `Command::ScheduleWake`, also
written to `state.json` before sleep). If the absolute difference is
within `alarm_slack`, the wake-up is classified as `Scheduled`; otherwise
as `User`. With no alarm armed, every wake is `User`.

Extra hints (logged only, never used as the criterion — they're
platform-dependent): a disabled alarm in `RTC_WKALM_RD` (the kernel
disables a fired alarm), `/sys/power/pm_wakeup_irq`, `/proc/acpi/wakeup`.

A clock jump (NTP after resume) larger than `alarm_slack`: if the alarm
is disabled we call it `Scheduled`, otherwise `User`. An extremely rare case;
documented and not special-cased further.

An interrupted cycle shows up as `server.phase = "interrupted"`; to
resume it, use `amperedctl long-sleep`.

## RTC alarm

The daemon arms the alarm itself, over the RTC's character device, with
the same ioctls and the same arithmetic as util-linux `rtcwake -m no`
(ADR-21). There is no backend to choose and no `rtcwake` to install.

```
open /dev/rtc0                                  # opened per operation, see below
ioctl RTC_RD_TIME   → the RTC's own reading     # broken-down time, in the RTC's scale
ioctl RTC_WKALM_SET ← reading + (at − now), enabled = 1
logind.Suspend()
```

- **The alarm is relative to the RTC's own clock.** The RTC is read, the
  distance `at − now` (system clock) is added to that reading, and the
  sum goes back as the alarm. Whatever scale the RTC keeps — UTC, local
  time for a Windows dual-boot (`hwclock --localtime`), or a clock that
  has drifted — the alarm fires `at − now` later, as `rtcwake` does with
  its `sys_time − rtc_time` correction. No `/etc/adjtime` is read: the
  difference between the two clocks already carries the zone offset.
  A DST change during the sleep does not move the alarm; the RTC does not
  step for DST on its own.
- The RTC counts whole seconds; the distance is truncated, so the alarm
  can fire up to a second early. `alarm_slack` absorbs it.
- `RTC_WKALM_SET` replaces an armed alarm in one call; nothing has to be
  cleared first.
- An alarm in the past, or too close to now, is refused by the kernel
  (`ETIME`/`EINVAL`). The minimum horizon is `now + 60s`, checked before
  the device is opened; `check_interval` is validated as `≥ 2m`.
- `clear` mirrors `rtcwake -m disable`: `RTC_WKALM_RD`, and if the alarm is
  enabled, `RTC_WKALM_SET` with `enabled = 0`.
- `pending` (`next_wake` in status, when the daemon has not armed one
  itself) reads `RTC_WKALM_RD` and maps the alarm back to the system clock
  with the same difference.
- **`/dev/rtcN` is exclusive:** the kernel lets one process hold it open
  (`EBUSY` for the next). The daemon opens it for each operation and
  closes it at once, so `hwclock` and `rtcwake` keep working. If someone
  else holds it at that moment, arming fails like any other error: the
  engine hears `WakeScheduled(false)`, does not sleep, and tries again
  after `awake_window` (the `sleep_failures` rule above).
- **Discovery** at startup and on reload, with nothing opened: the RTC can
  wake the machine only when the kernel exposes
  `/sys/class/rtc/<dev>/wakealarm` (it does so for an RTC with an alarm
  that is a wakeup source) and `/dev/<dev>` exists. Without either, long
  sleep is disabled, with `error!` at startup and `degraded: ["rtc"]`.
  `device/power/wakeup` other than `enabled` is a `warn!`.
- **Known limitation:** arming or clearing replaces someone else's alarm
  (cron, a user's `rtcwake`). We don't attempt to merge.
- Never `rtcwake -m mem` or anything else that suspends: sleep goes
  through logind (ADR-4).

## Critical action

- `hibernate` requires configured swap and `resume=`; checks are in
  `09-sleep-logind.md`. If unavailable, it degrades to `poweroff` with a
  `warn!` at startup (better to find out at startup than at 10% battery).
  The daemon tells the FSM with `Event::HibernateAvailable(false)`, and the
  critical action becomes `PowerOff` — never the plain suspend that
  `[sleep] method` falls back to, which would keep draining the battery.
- `poweroff` — `logind.PowerOff(false)`.

Before the critical action, `RunHook(resume_hook)` is not called, but
`Broadcast(critical)` is.

## `resume_hook`

Runs once power has returned and the cycle has ended. Root, `sh -c`, 5min
timeout, stdout/stderr go to the log. Typically:
`systemctl start my-services.target`.

## Edge cases

| Situation | Behavior |
|---|---|
| AC lost and back within 10s | `grace_period` hasn't expired — nothing happens |
| AC returned during sleep | Wakes on the alarm, sees AC, exits. Delay ≤ `check_interval` |
| Battery drained faster than expected | The next alarm sees `critical` — or the machine has already shut down. Hence a conservative `check_interval` |
| `Suspend` refused by an inhibitor in the cycle | `sleep_failures++`, wait for `awake_window`, retry; after 3 attempts in a row → `Active` |
| Lid opened during `Checking` | Input → compositor `resumed` → `Activity` → treated as `User` in `Checking` → `Active` |
| Daemon restarted during `LongSleep` | `state.json` holds `phase`; if started with no AC, resume from `Checking` |
| `rtc_device` isn't `rtc0` (USB RTC, ARM) | Configure `rtc_device`; check `/sys/class/rtc/<dev>/device/power/wakeup == enabled` |
| RTC kept in local time (Windows dual-boot) | Nothing to configure: the alarm is relative to the RTC's own reading |
| `/dev/rtcN` held open by another process when arming | `EBUSY`, `WakeScheduled(false)`, retried after `awake_window` |
