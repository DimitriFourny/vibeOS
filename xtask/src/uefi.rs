//! UEFI boot: the bootable disk image and the firmware QEMU runs.
//!
//! `vibeos.img` is a GPT disk:
//!
//! | partition | type | LBA range | contents |
//! |---|---|---|---|
//! | 1 `EFI System` | ESP (`C12A7328-…`) | 1 MiB .. 65 MiB | FAT32: `EFI/BOOT/BOOTAA64.EFI` (the loader), `vibeos/kernel`, `vibeos/system.img`, `vibeos/cmdline.txt` |
//! | 2 `vibeOS data` | [`gpt::VIBE_DATA_TYPE`] | 65 MiB .. end | blank: the kernel formats it as vibe-fs and mounts it at `/data` when no other data disk is found |
//!
//! The file is sparse: only the GPT, the FAT metadata and the files are written.

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::fat;
use crate::gpt::{self, Guid, Partition};

const MIB: u64 = 1 << 20;
/// ESP size: FAT32 with 512-byte clusters (see `fat.rs`), room for a few kernels and images.
pub const ESP_MIB: u64 = 64;
/// Default size of the data partition (like `disk.img`).
pub const DATA_MIB: u64 = 256;

/// What goes on the ESP.
pub struct Contents<'a> {
    pub loader: &'a [u8],
    pub kernel: &'a [u8],
    pub system: &'a [u8],
    pub cmdline: &'a str,
}

/// Writes the disk image at `out` (replacing it). Returns the bytes of ESP data used.
pub fn write_image(out: &Path, c: &Contents<'_>, data_mib: u64) -> Result<u64, String> {
    let esp_first = MIB / gpt::SECTOR;
    let esp_sectors = ESP_MIB * MIB / gpt::SECTOR;
    let data_first = esp_first + esp_sectors;
    let data_sectors = data_mib * MIB / gpt::SECTOR;
    // Backup GPT: entry array + header.
    let total = data_first + data_sectors + gpt::FIRST_USABLE - 1;
    let parts = [
        Partition {
            type_guid: gpt::ESP_TYPE,
            guid: Guid::derived("vibeos esp"),
            first_lba: esp_first,
            last_lba: esp_first + esp_sectors - 1,
            name: "EFI System".into(),
        },
        Partition {
            type_guid: gpt::VIBE_DATA_TYPE,
            guid: Guid::derived("vibeos data"),
            first_lba: data_first,
            last_lba: data_first + data_sectors - 1,
            name: "vibeOS data".into(),
        },
    ];
    let mut b = fat::Builder::new(esp_sectors * gpt::SECTOR, esp_first as u32, "VIBEOS-ESP");
    b.add("/EFI/BOOT/BOOTAA64.EFI", c.loader.to_vec())?;
    b.add("/vibeos/kernel", c.kernel.to_vec())?;
    b.add("/vibeos/system.img", c.system.to_vec())?;
    let mut cmd = String::from(
        "# vibeOS kernel command line (read by the UEFI loader; '#' starts a comment)\n",
    );
    cmd.push_str(c.cmdline);
    cmd.push('\n');
    b.add("/vibeos/cmdline.txt", cmd.into_bytes())?;
    let (esp, used) = b.build()?;

    let _ = std::fs::remove_file(out);
    let mut f = std::fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
    f.set_len(total * gpt::SECTOR).map_err(|e| e.to_string())?;
    let mut put = |off: u64, data: &[u8]| -> Result<(), String> {
        // Sparse: skip all-zero 64 KiB runs.
        for (i, chunk) in data.chunks(64 * 1024).enumerate() {
            if chunk.iter().any(|&b| b != 0) {
                f.seek(SeekFrom::Start(off + (i * 64 * 1024) as u64))
                    .and_then(|_| f.write_all(chunk))
                    .map_err(|e| format!("{}: {e}", out.display()))?;
            }
        }
        Ok(())
    };
    for (lba, data) in gpt::build(total, Guid::derived("vibeos disk"), &parts) {
        put(lba * gpt::SECTOR, &data)?;
    }
    put(esp_first * gpt::SECTOR, &esp)?;
    Ok(used)
}

/// Re-reads an image with the independent readers: GPT, then the ESP's files byte for byte.
pub fn verify_image(path: &Path, c: &Contents<'_>) -> Result<(), String> {
    let disk = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let parts = gpt::read(&disk)?;
    let esp = parts
        .iter()
        .find(|p| p.type_guid == gpt::ESP_TYPE)
        .ok_or("no ESP in the partition table")?;
    if !parts.iter().any(|p| p.type_guid == gpt::VIBE_DATA_TYPE) {
        return Err("no vibeOS data partition".into());
    }
    let vol =
        &disk[(esp.first_lba * gpt::SECTOR) as usize..((esp.last_lba + 1) * gpt::SECTOR) as usize];
    let r = fat::Reader::new(vol)?;
    let files = r.list()?;
    let want = [
        "/EFI/BOOT/BOOTAA64.EFI",
        "/vibeos/cmdline.txt",
        "/vibeos/kernel",
        "/vibeos/system.img",
    ];
    if files != want {
        return Err(format!("ESP holds {files:?}, want {want:?}"));
    }
    for (p, want) in [
        ("/EFI/BOOT/BOOTAA64.EFI", c.loader),
        ("/vibeos/kernel", c.kernel),
        ("/vibeos/system.img", c.system),
    ] {
        if r.read(p)? != want {
            return Err(format!("{p} differs from what was written"));
        }
    }
    let cmd = String::from_utf8(r.read("/vibeos/cmdline.txt")?).map_err(|e| e.to_string())?;
    if !cmd.contains(c.cmdline) {
        return Err("cmdline.txt differs".into());
    }
    Ok(())
}

/// macOS's own tools on the image (read-only, nothing mounted): `diskutil image info` (the
/// successor of `hdiutil imageinfo`) for the partition map, `fsck_msdos -n` on the ESP extracted to a scratch file.
pub fn host_check(path: &Path) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    if !cfg!(target_os = "macos") {
        notes.push("not macOS: diskutil/fsck_msdos checks skipped".into());
        return Ok(notes);
    }
    let out = Command::new("diskutil")
        .args(["image", "info"])
        .arg(path)
        .output()
        .map_err(|e| format!("diskutil: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    for want in ["GUID_partition_scheme", "content-hint: EFI", "VIBEOS-ESP"] {
        if !out.status.success() || !text.contains(want) {
            return Err(format!(
                "diskutil image info: no {want:?} in:\n{}{}",
                text,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    notes.push(format!(
        "diskutil image info: GUID partition scheme, EFI partition with volume VIBEOS-ESP, {} partitions",
        text.matches("content-hint:").count() - 1
    ));
    let disk = std::fs::read(path).map_err(|e| e.to_string())?;
    let parts = gpt::read(&disk)?;
    let esp = parts
        .iter()
        .find(|p| p.type_guid == gpt::ESP_TYPE)
        .ok_or("no ESP")?;
    let scratch = path.with_extension("esp-check");
    std::fs::write(
        &scratch,
        &disk[(esp.first_lba * gpt::SECTOR) as usize..((esp.last_lba + 1) * gpt::SECTOR) as usize],
    )
    .map_err(|e| e.to_string())?;
    let out = Command::new("fsck_msdos").arg("-n").arg(&scratch).output();
    let _ = std::fs::remove_file(&scratch);
    let out = out.map_err(|e| format!("fsck_msdos: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        return Err(format!("fsck_msdos -n failed:\n{text}"));
    }
    notes.push(format!(
        "fsck_msdos -n: {}",
        text.lines()
            .last()
            .unwrap_or("ok")
            .trim()
            .trim_start_matches("Warning: ")
    ));
    Ok(notes)
}

/// The aarch64 EDK2 firmware (`edk2-aarch64-code.fd`) and the variable-store template, from
/// QEMU's share directory next to the `qemu-system-aarch64` on PATH (`VIBEOS_EDK2_CODE` /
/// `VIBEOS_EDK2_VARS` override).
pub fn firmware() -> Result<(PathBuf, PathBuf), String> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    if let (Some(c), Some(v)) = (env("VIBEOS_EDK2_CODE"), env("VIBEOS_EDK2_VARS")) {
        return Ok((c, v));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = Vec::new();
    for d in std::env::split_paths(&path) {
        let q = d.join("qemu-system-aarch64");
        if q.exists() {
            dirs.push(d.join("../share/qemu"));
            if let Ok(real) = std::fs::canonicalize(&q) {
                dirs.push(
                    real.parent()
                        .unwrap_or(Path::new("/"))
                        .join("../share/qemu"),
                );
            }
            break;
        }
    }
    for d in &dirs {
        let code = d.join("edk2-aarch64-code.fd");
        let vars = d.join("edk2-arm-vars.fd");
        if code.exists() && vars.exists() {
            return Ok((code, vars));
        }
    }
    Err(format!(
        "no edk2-aarch64-code.fd / edk2-arm-vars.fd next to qemu-system-aarch64 (looked in {dirs:?}); set VIBEOS_EDK2_CODE and VIBEOS_EDK2_VARS"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_round_trip() {
        let dir = crate::root()
            .join("target")
            .join(format!("uefi-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("t.img");
        let loader = vec![0x4du8; 40_000];
        let kernel: Vec<u8> = (0..700_000u32).map(|i| (i * 7) as u8).collect();
        let system: Vec<u8> = (0..5_000_000u32).map(|i| (i >> 3) as u8).collect();
        let c = Contents {
            loader: &loader,
            kernel: &kernel,
            system: &system,
            cmdline: "scale=150 kbd=fr",
        };
        let used = write_image(&img, &c, 16).unwrap();
        assert!(used >= 5_700_000);
        verify_image(&img, &c).unwrap();
        // The file is sparse-friendly and sized as laid out.
        let len = std::fs::metadata(&img).unwrap().len();
        assert_eq!(len, (1 + ESP_MIB + 16) * MIB + 33 * 512);
        let notes = host_check(&img).unwrap();
        assert!(!notes.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
