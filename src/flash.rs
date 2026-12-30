use std::path::Path;
use std::process::Command;
use std::time::Duration;

use axum::{http::StatusCode, response::IntoResponse};
use axum_extra::extract::Multipart;
use tracing::{info, warn};

/// The RP2040 bootloader drive, addressed by label so that no other USB drive is touched.
const UF2_DEVICE: &str = "/dev/disk/by-label/RPI-RP2";
const MOUNT_POINT: &str = "/mnt/uf2";

/// Must match the sudoers rule in pedalboard-os (`sudoers/pedalboard-os`) exactly.
/// `pedalboard` is the user the bridge service runs as.
const MOUNT_COMMAND: [&str; 7] = [
    "mount",
    "-t",
    "vfat",
    "-o",
    "uid=pedalboard,gid=pedalboard,nosuid,nodev,noexec",
    UF2_DEVICE,
    MOUNT_POINT,
];

/// Handler for GET /flash: can this bridge flash? Lets the CLI find out before it
/// switches the controller to its bootloader, where it stays if flashing fails.
pub async fn handle_check() -> impl IntoResponse {
    match check_ready() {
        Ok(()) => (StatusCode::OK, "ready\n".to_string()),
        Err(e) => {
            warn!("Flash: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e)
        }
    }
}

/// Check everything that flashing needs, except the drive itself.
fn check_ready() -> Result<(), String> {
    if !Path::new(MOUNT_POINT).is_dir() {
        return Err(format!(
            "{MOUNT_POINT} does not exist (is pedalboard-os up to date?)"
        ));
    }
    sudo(&[&["-l"], &MOUNT_COMMAND[..]].concat()).map_err(|e| {
        format!("bridge is not allowed to mount the UF2 drive (is pedalboard-os up to date?): {e}")
    })
}

/// Handler for POST /flash — accepts UF2 firmware upload.
pub async fn handle_flash(mut multipart: Multipart) -> impl IntoResponse {
    // Extract firmware file from multipart form.
    let mut firmware_data: Option<Vec<u8>> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("firmware") {
            match field.bytes().await {
                Ok(data) => firmware_data = Some(data.to_vec()),
                Err(e) => {
                    return (StatusCode::BAD_REQUEST, format!("read error: {e}"));
                }
            }
        }
    }

    let data = match firmware_data {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "missing 'firmware' file field".to_string(),
            );
        }
    };

    info!("Flash: received {} bytes", data.len());

    // Check first, so the error is clear and comes without waiting.
    if let Err(e) = check_ready() {
        warn!("Flash: {e}");
        return (StatusCode::INTERNAL_SERVER_ERROR, e);
    }

    // Wait for UF2 drive to appear.
    if !wait_for_uf2_drive().await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "UF2 drive not found (is device in bootloader mode?)".to_string(),
        );
    }

    if let Err(e) = sudo(&MOUNT_COMMAND) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("mount failed: {e}"),
        );
    }

    let uf2_path = Path::new(MOUNT_POINT).join("firmware.uf2");
    let written = std::fs::write(&uf2_path, &data);
    let _ = Command::new("sync").status();

    // The RP2040 reboots once it has the whole file, so the drive may already be gone.
    if let Err(e) = sudo(&["umount", MOUNT_POINT]) {
        warn!("Flash: unmount failed: {e}");
    }

    if let Err(e) = written {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("write failed: {e}"),
        );
    }

    info!("Flash: written {} bytes to {:?}", data.len(), uf2_path);
    (
        StatusCode::OK,
        format!("OK: flashed {} bytes\n", data.len()),
    )
}

/// Run a command with `sudo -n`, which fails instead of asking for a password.
fn sudo(args: &[&str]) -> Result<(), String> {
    let output = Command::new("sudo")
        .arg("-n")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("{} ({})", stderr.trim(), output.status))
    }
}

/// Wait up to 15 seconds for the RP2040 bootloader drive to appear.
async fn wait_for_uf2_drive() -> bool {
    for _ in 0..30 {
        if Path::new(UF2_DEVICE).exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}
