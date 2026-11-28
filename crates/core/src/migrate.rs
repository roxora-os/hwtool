//! Moving the running system from SD to eMMC or NVMe.
//!
//! In armbian/build this is `armbian-install`, which is now a shim for
//! `armbian-config --api module_partitioner`. Roxora does not ship
//! armbian-config, so hwtool runs the same steps itself. They follow
//! `install_run_scenario` in configng's
//! tools/modules/functions/module_install_engine.sh (armbian/configng
//! 79e02f1cc26fafdf848b7bdb5cc0a05a865c31d1), for an ext4 root:
//!
//! | configng                      | here                                              |
//! |-------------------------------|---------------------------------------------------|
//! | pre-flight checks             | [`plan`] refuses before anything is written      |
//! | `install_plan_layout`         | one ext4 partition from 16 MiB (eMMC) or 1 MiB    |
//! | `install_apply_partitions`    | wipefs, zero (keeping DVKR/SSKR), parted          |
//! | `install_make_filesystems`    | `mkfs.ext4 -qF`                                   |
//! | `install_transfer_rootfs`     | `rsync -ax --delete --exclude-from`, twice        |
//! | `install_populate_boot`       | `rsync -aq --exclude 'efi/**' /boot/`             |
//! | `install_gen_fstab`           | the `/` line of the copied fstab gets the new UUID|
//! | `install_rewrite_bootenv`     | `rootdev=UUID=...`, `rootfstype=ext4`             |
//! | `install_write_bootloader`    | the U-Boot package's `write_uboot_platform(_mtd)` |
//! | `install_verify_boot_dir/fstab` | [`Action::VerifyTarget`]                        |
//!
//! Differences: only ext4 (the file system of Roxora images); fstab is
//! edited, not regenerated, so the image's own mount options stay; the
//! "split" and UEFI modes are not offered.

use anyhow::{bail, Context, Result};

use crate::bootloader::{self, Target};
use crate::exec::{argv, Executor};
use crate::plan::{Action, Plan};
use crate::root::Root;
use crate::storage::{self, part_dev};
use crate::ENV_FILE;
use crate::{t, tr};

/// Where the new root is mounted while it is filled.
pub const MOUNT: &str = "/mnt/hwtool-target";
/// Copied from packages/bsp/common/usr/lib/armbian-install/exclude.txt.
pub const EXCLUDE_FILE: &str = "/run/hwtool/migrate-exclude.txt";
pub const EXCLUDE: &str = "/boot/*\n/dev/*\n/proc/*\n/sys/*\n/media/*\n/mnt/*\n/run/*\n/tmp/*\n/ddbr/*\n/var/log/journal\n";

const TOOLS: &[(&str, &str)] = &[
    ("parted", "parted"),
    ("wipefs", "util-linux"),
    ("mkfs.ext4", "e2fsprogs"),
    ("rsync", "rsync"),
    ("blkid", "util-linux"),
    ("partprobe", "parted"),
    ("udevadm", "udev"),
];

/// A USB or SATA drive can hold the system only when U-Boot runs from SPI
/// flash (U-Boot on SD or eMMC checks those first and boots them), is built
/// with the drivers for the drive, and scans it. The facts come from the
/// installed U-Boot package: its SPI writer, its build configuration
/// (u-boot-config-target-*) and the boot_targets in its SPI image.
fn external_boot_supported(root: &Root, kind: &str, write_spi: bool) -> Result<()> {
    let u = bootloader::detect(root).context(t!("no U-Boot package is installed"))?;
    if !u.has("write_uboot_platform_mtd") {
        bail!(t!(
            "starting from a {kind} drive needs U-Boot in SPI flash, and this board's U-Boot \
             package has no SPI writer: its U-Boot lives on the SD card or eMMC, which it checks \
             before {kind} and boots instead",
            kind
        ));
    }
    let config: String = u
        .files
        .iter()
        .filter(|f| f.starts_with("u-boot-config-target-"))
        .filter_map(|f| root.read_opt(&format!("{}/{f}", u.dir)))
        .collect();
    let (needed, scan): (&[&str], &str) = if kind == "usb" {
        (&["CONFIG_USB_STORAGE=y"], "usb")
    } else {
        (
            &["CONFIG_AHCI=y", "CONFIG_SATA=y", "CONFIG_DWC_AHCI=y"],
            "scsi",
        )
    };
    if !needed.iter().any(|n| config.lines().any(|l| l == *n)) {
        bail!(t!(
            "this board's U-Boot ({package}) is built without {bus} support ({options} not set), so it cannot \
             start from a {kind} drive",
            package = u
                .package
                .clone()
                .map(crate::i18n::Text::plain)
                .unwrap_or_else(|| t!("the installed package")),
            bus = kind.to_uppercase(),
            options = needed.join(tr!(" or ").as_str()),
            kind
        ));
    }
    let targets = u
        .files
        .iter()
        .filter(|f| f.contains("spi"))
        .filter_map(|f| std::fs::read(root.path(&format!("{}/{f}", u.dir))).ok())
        .find_map(|b| boot_targets(&b));
    match targets {
        Some(t) if t.split_whitespace().any(|x| x == scan) => {}
        Some(targets) => bail!(t!(
            "this board's SPI U-Boot scans {targets}, not {scan}",
            targets,
            scan
        )),
        None => bail!(t!(
            "cannot find boot_targets in this board's SPI U-Boot image"
        )),
    }
    if !write_spi {
        bail!(t!(
            "a {kind} drive starts only from the U-Boot in SPI flash; add --write-spi so it is \
             the installed package's U-Boot, which hwtool has checked",
            kind
        ));
    }
    Ok(())
}

/// `boot_targets=...` from a U-Boot image's default environment.
pub fn boot_targets(image: &[u8]) -> Option<String> {
    let key = b"boot_targets=";
    let i = image.windows(key.len()).position(|w| w == key)?;
    let rest = &image[i + key.len()..];
    let end = rest
        .iter()
        .position(|b| *b == 0 || *b == b'\n')
        .unwrap_or(rest.len().min(200));
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

/// First partition offset: 16 MiB on eMMC, room for U-Boot
/// (install_plan_layout), 1 MiB elsewhere.
fn start_mib(kind: &str) -> u32 {
    if kind == "emmc" {
        16
    } else {
        1
    }
}

fn df_used(exec: &mut dyn Executor, path: &str) -> Result<u64> {
    let out = exec
        .capture(&argv(&["df", "-B1", "--output=used", path]))
        .with_context(|| t!("cannot tell how much of {path} is used", path))?;
    out.lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .find(|&n| n > 0)
        .with_context(|| {
            t!(
                "cannot tell how much of {path} is used: {out}",
                path,
                out = out.trim()
            )
        })
}

pub fn plan(root: &Root, exec: &mut dyn Executor, target: &str, write_spi: bool) -> Result<Plan> {
    crate::uefi::refuse(root, crate::uefi::NO_MIGRATE)?;
    let disk = storage::find_disk(root, target)
        .with_context(|| t!("{dev} is not a disk on this system", dev = target))?;
    if disk.holds_root {
        bail!(t!(
            "{target} holds the running system; choose another disk to move it to",
            target
        ));
    }
    if !disk.mounted.is_empty() {
        bail!(t!(
            "{target} is in use ({mounted} mounted or used as swap); unmount it first",
            target,
            mounted = disk.mounted.join(", ")
        ));
    }
    let mode = match disk.kind.as_str() {
        "emmc" => "emmc",
        "nvme" => "nvme",
        k @ ("usb" | "sata") => {
            external_boot_supported(root, k, write_spi)?;
            k
        }
        k => bail!(t!(
            "{target} is a {kind} device; hwtool moves the system to eMMC, NVMe or USB only",
            target,
            kind = k
        )),
    };
    let missing: Vec<String> = TOOLS
        .iter()
        .filter(|(prog, _)| !root.has_program(prog))
        .map(|(prog, pkg)| format!("{prog} ({pkg})"))
        .collect();
    if !missing.is_empty() {
        bail!(t!(
            "missing programs: {programs}",
            programs = missing.join(", ")
        ));
    }
    if !root.exists(ENV_FILE) || !root.exists("/boot/boot.scr") {
        bail!(t!(
            "this system does not boot with /boot/boot.scr and {path}; hwtool cannot move it",
            path = ENV_FILE
        ));
    }
    let uboot = bootloader::detect(root);
    if mode == "emmc"
        && !uboot
            .as_ref()
            .is_some_and(|u| u.has("write_uboot_platform"))
    {
        bail!(t!(
            "the U-Boot package's write_uboot_platform is missing ({path}), so the eMMC could not be made \
             bootable; nothing was changed",
            path = bootloader::PLATFORM_INSTALL
        ));
    }
    // Plan the bootloader write now, so an impossible write stops us before the disk is wiped.
    let boot_write = match mode {
        "emmc" => Some(bootloader::write_plan_with(
            root,
            &Target::Disk(disk.path.clone()),
            false,
            Some(16 << 20),
        )),
        _ if write_spi => Some(bootloader::write_plan_with(root, &Target::Spi, false, None)),
        _ => None,
    }
    .transpose()?;

    let sys = storage::system(root)?;
    if sys.root_fstype != "ext4" {
        bail!(t!(
            "/ is {fstype}, not ext4; hwtool copies ext4 systems only",
            fstype = sys.root_fstype
        ));
    }
    let root_part = sys.root_device.clone();
    let root_disk = storage::disks(root)
        .into_iter()
        .find(|d| d.holds_root && storage::disks_under(root, &root_part).contains(&d.name))
        .context(t!("cannot find the disk that holds /"))?;
    // Bytes used on / and, if it is a separate file system, /boot. Fails
    // closed: no number, no migration.
    let mut used = df_used(exec, "/")?;
    if storage::mounts(root)
        .iter()
        .any(|m| m.mountpoint == "/boot")
    {
        used += df_used(exec, "/boot")?;
    }
    let need = used + (u64::from(start_mib(&disk.kind)) << 20) + (256 << 20);
    if disk.size_bytes < need {
        bail!(t!(
            "{target} has {size} bytes; the copy needs {need} ({used} bytes in use, the space \
             before the first partition and 256 MiB to spare)",
            target,
            size = disk.size_bytes,
            need,
            used
        ));
    }
    // Same partition table as the disk the board boots from
    // (install_source_table_type): Rockchip U-Boot reads GPT.
    let table = match exec
        .capture(&argv(&["lsblk", "-ndo", "PTTYPE", &root_disk.path]))
        .unwrap_or_default()
        .trim()
    {
        "dos" => "msdos",
        _ => "gpt",
    };
    let start = start_mib(&disk.kind);
    let part = part_dev(&disk.path, 1);
    let t = disk.path.as_str();

    let mut p = Plan::new(t!(
        "Move the running system from /dev/{root_part} to {t} ({mode}); everything on {t} is erased",
        root_part,
        t,
        mode
    ));
    p.step(
        t!("Write the rsync exclude list"),
        Action::WriteFile {
            path: EXCLUDE_FILE.into(),
            content: EXCLUDE.into(),
        },
    );
    p.run(
        t!("Erase the file system signatures on {t}", t),
        &["wipefs", "-a", t],
    );
    p.step(
        t!(
            "Zero the start of {t}, keeping the Rockchip vendor storage (sectors 7168-16383) if it is there",
            t
        ),
        Action::Shell {
            script: format!(
                "set -e\nd={t}\nkeep=no\n\
                 [ \"$(dd if=$d bs=1 skip=$((7168*512)) count=4 2>/dev/null | tr -d '\\0')\" = DVKR ] && keep=yes\n\
                 [ \"$(dd if=$d bs=1 skip=$((8192*512)) count=4 2>/dev/null | tr -d '\\0')\" = SSKR ] && keep=yes\n\
                 if [ $keep = yes ]; then\n  dd if=/dev/zero of=$d bs=512 count=7168 conv=notrunc\n  \
                 dd if=/dev/zero of=$d bs=512 seek=16384 count=4096 conv=notrunc\nelse\n  \
                 dd if=/dev/zero of=$d bs=1M count=10 conv=notrunc\nfi\n"
            ),
            shows: vec![
                format!("if DVKR at sector 7168 or SSKR at sector 8192: dd if=/dev/zero of={t} bs=512 count=7168 conv=notrunc; dd if=/dev/zero of={t} bs=512 seek=16384 count=4096 conv=notrunc"),
                format!("otherwise: dd if=/dev/zero of={t} bs=1M count=10 conv=notrunc"),
            ],
        },
    );
    p.run(
        t!("Create a {table} partition table", table),
        &["parted", "-s", t, "mklabel", table],
    );
    let start_s = format!("{start}MiB");
    p.run(
        t!(
            "Create one ext4 partition from {start} MiB to the end",
            start
        ),
        &[
            "parted", "-s", "-a", "optimal", t, "mkpart", "primary", "ext4", &start_s, "100%",
        ],
    );
    let flag = if table == "gpt" {
        "legacy_boot"
    } else {
        "boot"
    };
    p.run(
        t!("Mark it bootable"),
        &["parted", "-s", t, "set", "1", flag, "on"],
    );
    p.run(t!("Reread the partition table"), &["partprobe", t]);
    p.run(t!("Wait for the partition device"), &["udevadm", "settle"]);
    p.run(
        t!("Create the ext4 file system on {part}", part),
        &["mkfs.ext4", "-qF", &part],
    );
    p.run(t!("Create the mount point"), &["mkdir", "-p", MOUNT]);
    p.run(
        t!("Mount {part} on {mount}", part, mount = MOUNT),
        &["mount", &part, MOUNT],
    );
    let ex = format!("--exclude-from={EXCLUDE_FILE}");
    p.run(
        t!("Copy the running system"),
        &["rsync", "-ax", "--delete", &ex, "/", MOUNT],
    );
    p.run(
        t!("Copy again to catch files that changed during the first copy"),
        &["rsync", "-ax", "--delete", &ex, "/", MOUNT],
    );
    let mboot = format!("{MOUNT}/boot/");
    p.run(
        t!("Copy /boot"),
        &["rsync", "-aq", "--exclude", "efi/**", "/boot/", &mboot],
    );
    p.step(
        t!("Point the copy's fstab and armbianEnv.txt at {part}", part),
        Action::PointAtNewRoot {
            partition: part.clone(),
            mount: MOUNT.into(),
        },
    );
    let mount_at = p
        .steps
        .iter()
        .position(|s| matches!(&s.action, Action::Run { argv } if argv.first().is_some_and(|a| a == "mount")))
        .unwrap_or(0);
    p.step(
        t!("Check the copy can boot"),
        Action::VerifyTarget {
            mount: MOUNT.into(),
        },
    );
    p.run(t!("Flush the writes"), &["sync"]);
    // The bootloader goes on only after the copy has been checked.
    if let Some(bw) = &boot_write {
        let first = p.steps.len();
        for s in &bw.plan.steps {
            p.steps.push(s.clone());
        }
        let last = p.steps.len() - 1;
        p.warnings.extend(bw.plan.warnings.iter().cloned());
        if mode == "emmc" {
            // A failed write leaves part of a U-Boot on the eMMC; zero what
            // it was writing so the board does not try to start it.
            let zero = bootloader::zero_script(&bw.writes, t);
            p.on_failure(
                first,
                last,
                t!("Zero the U-Boot area of {t}", t),
                Action::Shell {
                    shows: zero.1,
                    script: zero.0,
                },
            );
        }
    }
    p.run(t!("Unmount {mount}", mount = MOUNT), &["umount", MOUNT]);
    let end = p.steps.len() - 1;
    p.on_failure(
        mount_at,
        end,
        t!("Unmount the target"),
        Action::Run {
            argv: argv(&["umount", "-R", MOUNT]),
        },
    );

    p.warnings.push(t!("Everything on {t} is erased.", t));
    if mode == "usb" || mode == "sata" {
        p.notices.push(t!(
            "U-Boot in SPI flash checks the SD card, the eMMC, then SCSI and NVMe drives before \
             USB (boot_targets in its image). Remove the SD card, and make sure the eMMC and any \
             NVMe drive hold no bootable system, or the board starts that instead."
        ));
    }
    match mode {
        "emmc" => p.notices.push(t!(
            "Power off, remove the SD card, then start the board from the eMMC. Keep the SD \
             card until the eMMC copy has booted: it still holds the old system. Leave it out \
             while testing: on boards whose U-Boot looks at the SD card first (the ROCK 4D \
             with U-Boot in SPI flash) it would start the old system again."
        )),
        _ => p.notices.push(if write_spi {
            t!(
                "U-Boot is written to SPI flash. Power off, remove the SD card and start the board: \
                 U-Boot in SPI flash looks for /boot on the new drive."
            )
        } else {
            t!(
                "No bootloader is written. The board needs a U-Boot that looks for /boot on NVMe, \
                 in SPI flash ('hwtool boot write-bootloader --target spi', or add --write-spi) or on \
                 the SD card or eMMC it boots from now. While the SD card is inserted and its U-Boot \
                 boots first, the SD copy may still be the one that starts."
            )
        }),
    }
    p.reboot_required = true;
    Ok(p)
}
