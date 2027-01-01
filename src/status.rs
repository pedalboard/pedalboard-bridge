//! Tells the controller the status of the CM5, which it shows as a badge.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex;
use tracing::info;

use crate::mode::{BridgeState, Mode};

/// The controller reports a problem if no status arrives for 5 seconds.
const INTERVAL: Duration = Duration::from_secs(1);
const CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// How long loading the rig may take. Also the limit for a hanging mod-host command.
const RIG_TIMEOUT: Duration = Duration::from_secs(15);
/// Time for the last message to reach the controller.
const SEND_TIME: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Loading the rig or changing the mode.
    Busy = 0,
    Ready = 1,
    /// Ready, and the disk is read-only, so the power can be cut.
    SafeToPowerOff = 2,
    /// The rig isn't loaded.
    Problem = 3,
    /// The CM5 is shutting down and stays off.
    ShuttingDown = 4,
    Restarting = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    mode: Mode,
    health: Health,
}

impl Status {
    fn to_sysex(self) -> [u8; 6] {
        let mode = (self.mode == Mode::Gig) as u8;
        [0xF0, 0x7D, 0x02, mode, self.health as u8, 0xF7]
    }
}

/// Send the status regularly and on every change. When systemd stops the bridge because
/// the CM5 shuts down or restarts, announce that and exit.
pub async fn run(bridge: Arc<Mutex<BridgeState>>) {
    let (jack, switching) = {
        let state = bridge.lock().await;
        (state.jack.clone(), state.switching.clone())
    };
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut mode = Mode::at_start();
    let mut rig_ready = false;
    let mut checked = Instant::now();
    let mut ready_at = Instant::now();
    let mut sent: Option<(Status, Instant)> = None;

    loop {
        let target = *switching.lock().unwrap();
        // The state is locked while the mode changes, or while mod-host is busy.
        if let Ok(state) = bridge.try_lock() {
            mode = state.mode;
            rig_ready = state.rig_ready();
            checked = Instant::now();
        }
        if target.is_some() {
            checked = Instant::now();
        } else if checked.elapsed() > RIG_TIMEOUT {
            rig_ready = false;
        }
        if rig_ready || target.is_some() {
            ready_at = Instant::now();
        }

        let status = match target {
            Some(mode) => Status {
                mode,
                health: Health::Busy,
            },
            None => Status {
                mode,
                health: health(mode, rig_ready, ready_at.elapsed(), disk_is_readonly()),
            },
        };
        if sent.is_none_or(|(last, at)| last != status || at.elapsed() >= INTERVAL) {
            jack.send(&status.to_sysex());
            sent = Some((status, Instant::now()));
        }
        tokio::select! {
            _ = tokio::time::sleep(CHECK_INTERVAL) => {}
            _ = terminate.recv() => break,
        }
    }

    if let Some(health) = reason_to_stop().await {
        info!("Telling the controller: {health:?}");
        jack.send(&Status { mode, health }.to_sysex());
        tokio::time::sleep(SEND_TIME).await;
    }
    std::process::exit(0);
}

/// Why the bridge is stopped. None if only the bridge stops.
async fn reason_to_stop() -> Option<Health> {
    let list = Command::new("systemctl")
        .args(["list-jobs", "--plain", "--no-legend"])
        .output();
    let jobs = tokio::time::timeout(Duration::from_secs(1), list)
        .await
        .ok()?
        .ok()?;
    parse_jobs(&String::from_utf8_lossy(&jobs.stdout))
}

/// Find a shutdown or restart in the output of `systemctl list-jobs`.
fn parse_jobs(jobs: &str) -> Option<Health> {
    jobs.lines().find_map(|job| {
        let fields: Vec<_> = job.split_whitespace().collect();
        match fields[..] {
            [_, "poweroff.target" | "halt.target", "start", ..] => Some(Health::ShuttingDown),
            [_, "reboot.target", "start", ..] => Some(Health::Restarting),
            _ => None,
        }
    })
}

fn health(mode: Mode, rig_ready: bool, not_ready_for: Duration, disk_readonly: bool) -> Health {
    match (rig_ready, mode) {
        (false, _) if not_ready_for < RIG_TIMEOUT => Health::Busy,
        (false, _) => Health::Problem,
        (true, Mode::Gig) if disk_readonly => Health::SafeToPowerOff,
        (true, _) => Health::Ready,
    }
}

fn disk_is_readonly() -> bool {
    std::fs::read_to_string("/proc/mounts").is_ok_and(|mounts| is_readonly(&mounts))
}

/// Whether the system and the boot partition are read-only, from the text of /proc/mounts.
fn is_readonly(mounts: &str) -> bool {
    // The last entry counts if something is mounted twice.
    let readonly = |path: &str| {
        mounts
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .rfind(|fields| fields.get(1) == Some(&path))
            .and_then(|fields| fields.get(3).map(|o| o.split(',').any(|o| o == "ro")))
    };
    readonly("/") == Some(true) && readonly("/boot/firmware") != Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_secs(1);

    #[test]
    fn message() {
        let status = Status {
            mode: Mode::Gig,
            health: Health::SafeToPowerOff,
        };
        assert_eq!(status.to_sysex(), [0xF0, 0x7D, 0x02, 1, 2, 0xF7]);
    }

    #[test]
    fn announces_shutdown_and_restart() {
        let jobs = |target: &str| {
            format!(
                "1201 pedalboard-bridge.service stop running\n\
                 1150 {target} start waiting\n\
                 1188 umount.target start waiting\n"
            )
        };
        assert_eq!(
            parse_jobs(&jobs("poweroff.target")),
            Some(Health::ShuttingDown)
        );
        assert_eq!(parse_jobs(&jobs("reboot.target")), Some(Health::Restarting));
        assert_eq!(parse_jobs(&jobs("pedalboard-gig.target")), None);
        assert_eq!(
            parse_jobs("77 pedalboard-bridge.service restart running\n"),
            None
        );
        assert_eq!(parse_jobs("No jobs running.\n"), None);
    }

    #[test]
    fn rig_not_loaded() {
        for mode in [Mode::Studio, Mode::Gig] {
            assert_eq!(health(mode, false, SHORT, true), Health::Busy);
            assert_eq!(health(mode, false, RIG_TIMEOUT, true), Health::Problem);
        }
    }

    #[test]
    fn safe_only_in_gig_mode_with_readonly_disk() {
        let loaded = |mode, readonly| health(mode, true, SHORT, readonly);
        assert_eq!(loaded(Mode::Gig, true), Health::SafeToPowerOff);
        assert_eq!(loaded(Mode::Gig, false), Health::Ready);
        assert_eq!(loaded(Mode::Studio, true), Health::Ready);
    }

    #[test]
    fn readonly_needs_both_partitions() {
        let mounts = |root: &str, boot: &str| {
            format!(
                "proc /proc proc rw 0 0\n\
                 /dev/mmcblk0p2 / ext4 {root},noatime,errors=remount-ro 0 0\n\
                 /dev/mmcblk0p1 /boot/firmware vfat {boot},relatime,errors=remount-ro 0 0\n"
            )
        };
        assert!(is_readonly(&mounts("ro", "ro")));
        assert!(!is_readonly(&mounts("rw", "ro")));
        assert!(!is_readonly(&mounts("ro", "rw")));
        assert!(
            is_readonly("/dev/sda1 / ext4 ro 0 0\n"),
            "no boot partition"
        );
        assert!(!is_readonly(""));
    }
}
