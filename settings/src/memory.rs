//! Settings → Memory: zram and disk swap sizes.
//!
//! The sliders only edit pending values. Apply hands both sizes to the
//! `smplos-swap` helper through pkexec in one call; the helper checks every
//! limit before it changes anything. Reading and applying run off the UI
//! thread, and one job runs at a time.

use crate::MainWindow;
use serde::Deserialize;
use slint::ComponentHandle;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Shipped by smplOS (src/shared/bin) and installed by Update OS.
const HELPER: &str = "/usr/local/bin/smplos-swap";

const HELPER_MISSING: &str =
    "Memory settings need a newer smplOS. Run Update OS, then open this tab again.";

/// What `smplos-swap status` reports, in whole GiB.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct Status {
    pub ram_gib: i32,
    pub zram_gib: i32,
    pub zram_max_gib: i32,
    pub disk_gib: i32,
    pub disk_max_gib: i32,
    pub free_gib: i32,
    pub swap_path: String,
    pub hibernate: bool,
}

pub fn parse_status(stdout: &[u8]) -> Result<Status, String> {
    serde_json::from_slice(stdout).map_err(|e| {
        eprintln!("[settings] memory status is not valid JSON: {e}");
        "Couldn't read the memory settings. Run Update OS, then try again.".to_string()
    })
}

/// The same limits the helper enforces, checked first so an impossible
/// request never asks for a password.
pub fn validate(status: &Status, zram_gib: i32, disk_gib: i32) -> Result<(), String> {
    if !(0..=status.zram_max_gib).contains(&zram_gib) {
        return Err(format!("Zram can be 0 to {} GiB.", status.zram_max_gib));
    }
    if !(0..=status.disk_max_gib).contains(&disk_gib) {
        return Err(format!("Disk swap can be 0 to {} GiB here.", status.disk_max_gib));
    }
    if status.hibernate && disk_gib != status.disk_gib {
        return Err("This system resumes from hibernation through its swap file, so its size can't be changed here.".into());
    }
    Ok(())
}

/// Turn a failed helper or pkexec run into one sentence for the user.
pub fn failure(output: &Output) -> String {
    match output.status.code() {
        // pkexec: 126 = dialog dismissed, 127 = not authorized.
        Some(126) => return "Authentication was cancelled. Nothing was changed.".into(),
        Some(127) => return "You aren't allowed to change memory settings. Nothing was changed.".into(),
        _ => {}
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    match stderr.lines().find_map(|l| l.strip_prefix("ERROR: ")) {
        Some(reason) => format!("Couldn't apply: {}.", reason.trim_end_matches('.')),
        None => {
            eprintln!("[settings] smplos-swap failed: {}", stderr.trim());
            "Couldn't apply the memory settings.".into()
        }
    }
}

fn run(command: &mut Command) -> Result<Status, String> {
    let output = command.output().map_err(|e| {
        eprintln!("[settings] could not start {command:?}: {e}");
        "Couldn't start the memory settings helper.".to_string()
    })?;
    if output.status.success() {
        parse_status(&output.stdout)
    } else {
        Err(failure(&output))
    }
}

fn read_status() -> Result<Status, String> {
    if !Path::new(HELPER).exists() {
        return Err(HELPER_MISSING.into());
    }
    run(Command::new(HELPER).arg("status"))
}

fn apply(zram_gib: i32, disk_gib: i32) -> Result<Status, String> {
    let current = read_status()?;
    validate(&current, zram_gib, disk_gib)?;
    run(Command::new("pkexec")
        .arg(HELPER)
        .arg("apply")
        .arg(zram_gib.to_string())
        .arg(disk_gib.to_string()))
}

// ── UI ────────────────────────────────────────────────────────────────────────

/// Show `status` as the current values. Pending values follow only when
/// `reset_pending`: a failed Apply keeps what the user chose so they can retry.
fn show(ui: &MainWindow, status: &Status, reset_pending: bool) {
    ui.set_memory_ram_gib(status.ram_gib);
    ui.set_memory_zram_gib(status.zram_gib);
    ui.set_memory_zram_max_gib(status.zram_max_gib);
    ui.set_memory_disk_gib(status.disk_gib);
    ui.set_memory_disk_max_gib(status.disk_max_gib);
    ui.set_memory_free_gib(status.free_gib);
    ui.set_memory_swap_path(status.swap_path.as_str().into());
    ui.set_memory_hibernate(status.hibernate);
    ui.set_memory_loaded(true);
    if reset_pending {
        ui.set_memory_zram_pending(status.zram_gib);
        ui.set_memory_disk_pending(status.disk_gib);
    }
}

fn message(ui: &MainWindow, text: &str, error: bool) {
    ui.set_memory_status(text.into());
    ui.set_memory_error(error);
}

/// Run `job` on a worker thread and hand its result to `done` on the UI
/// thread. A second job while one runs is ignored; the UI disables its
/// controls while `memory-busy` is set.
fn spawn<T: Send + 'static>(
    ui: &MainWindow,
    busy: &Arc<AtomicBool>,
    job: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&MainWindow, T) + Send + 'static,
) {
    if busy.swap(true, Ordering::AcqRel) {
        return;
    }
    ui.set_memory_busy(true);
    let weak = ui.as_weak();
    let running = busy.clone();
    let spawned = std::thread::Builder::new()
        .name("settings-memory".into())
        .spawn(move || {
            let result = job();
            let _ = slint::invoke_from_event_loop(move || {
                running.store(false, Ordering::Release);
                if let Some(ui) = weak.upgrade() {
                    ui.set_memory_busy(false);
                    done(&ui, result);
                }
            });
        });
    if let Err(e) = spawned {
        eprintln!("[settings] memory worker could not start: {e}");
        busy.store(false, Ordering::Release);
        ui.set_memory_busy(false);
        message(ui, "Couldn't start reading memory settings. Try again.", true);
    }
}

pub fn install(ui: &MainWindow) {
    let busy = Arc::new(AtomicBool::new(false));

    let (weak, jobs) = (ui.as_weak(), busy.clone());
    ui.on_memory_refresh(move || {
        let Some(ui) = weak.upgrade() else { return };
        spawn(&ui, &jobs, read_status, |ui, result| match result {
            Ok(status) => {
                show(ui, &status, true);
                message(ui, "", false);
            }
            Err(e) => {
                ui.set_memory_loaded(false);
                message(ui, &e, true);
            }
        });
    });

    let (weak, jobs) = (ui.as_weak(), busy.clone());
    ui.on_memory_apply(move |zram_gib, disk_gib| {
        let Some(ui) = weak.upgrade() else { return };
        message(&ui, "Applying… pages move between RAM and swap, which can take a minute.", false);
        spawn(
            &ui,
            &jobs,
            move || apply(zram_gib, disk_gib).map_err(|e| (e, read_status().ok())),
            |ui, result| match result {
                Ok(status) => {
                    show(ui, &status, true);
                    message(
                        ui,
                        &format!(
                            "Applied: zram {} GiB, disk swap {} GiB.",
                            status.zram_gib, status.disk_gib
                        ),
                        false,
                    );
                }
                Err((e, now)) => {
                    if let Some(status) = now {
                        show(ui, &status, false);
                    }
                    message(ui, &e, true);
                }
            },
        );
    });

    let weak = ui.as_weak();
    ui.on_memory_revert(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_memory_zram_pending(ui.get_memory_zram_gib());
        ui.set_memory_disk_pending(ui.get_memory_disk_gib());
        message(&ui, "", false);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn status() -> Status {
        parse_status(
            br#"{"ram_gib":63,"zram_gib":31,"zram_max_gib":63,"disk_gib":128,"disk_max_gib":128,"free_gib":262,"swap_path":"/swapfile","hibernate":false}"#,
        )
        .unwrap()
    }

    fn output(code: i32, stderr: &str) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn reads_the_helpers_status() {
        let s = status();
        assert_eq!((s.ram_gib, s.zram_gib, s.disk_gib, s.free_gib), (63, 31, 128, 262));
        assert_eq!((s.zram_max_gib, s.disk_max_gib), (63, 128));
        assert_eq!(s.swap_path, "/swapfile");
        assert!(!s.hibernate);
        assert!(parse_status(b"not json").is_err());
    }

    #[test]
    fn limits_are_checked_before_asking_for_a_password() {
        let s = status();
        assert!(validate(&s, 0, 0).is_ok());
        assert!(validate(&s, 63, 128).is_ok());
        assert!(validate(&s, 64, 128).unwrap_err().contains("0 to 63"));
        assert!(validate(&s, 8, 129).unwrap_err().contains("0 to 128"));
        assert!(validate(&s, -1, 0).is_err());
    }

    #[test]
    fn hibernation_locks_the_disk_size_but_not_zram() {
        let s = Status { hibernate: true, ..status() };
        assert!(validate(&s, 16, 128).is_ok());
        assert!(validate(&s, 16, 64).unwrap_err().contains("hibernation"));
    }

    #[test]
    fn failures_read_as_one_sentence() {
        assert_eq!(
            failure(&output(126, "")),
            "Authentication was cancelled. Nothing was changed."
        );
        assert!(failure(&output(127, "")).contains("aren't allowed"));
        assert_eq!(
            failure(&output(1, "ERROR: another memory change is still running\n")),
            "Couldn't apply: another memory change is still running."
        );
        assert_eq!(failure(&output(1, "segfault")), "Couldn't apply the memory settings.");
    }

    #[test]
    fn the_helper_is_called_by_absolute_path() {
        assert!(Path::new(HELPER).is_absolute());
    }
}
