//! Core of hwtool: every read of the board's configuration and every
//! privileged change goes through this library.
//!
//! All paths are resolved against a [`Root`], so the same code runs against
//! the live system (`/`) and against a fake root filesystem in tests.
//! Changes are never made directly: each operation builds a [`plan::Plan`],
//! which can be printed (`--dry-run`) or executed.
//!
//! The library wraps the mechanisms Armbian's packages ship on the board:
//! `/boot/armbianEnv.txt` read by `boot.scr`, the `linux-image-*`,
//! `linux-dtb-*` and `linux-u-boot-*` packages, and the U-Boot package's
//! `/usr/lib/u-boot/platform_install.sh`. See `docs/how-it-works.md`.

pub mod board;
pub mod bootenv;
pub mod bootinfo;
pub mod bootloader;
pub mod cpu;
pub mod dpkg;
pub mod env;
pub mod exec;
pub mod fan;
pub mod i18n;
pub mod interfaces;
pub mod kernel;
pub mod leds;
pub mod migrate;
pub mod npu;
pub mod out;
pub mod overlays;
pub mod plan;
pub mod progress;
pub mod repack;
pub mod root;
pub mod signals;
pub mod storage;
pub mod swap;
pub mod thermal;
pub mod uefi;
pub mod wifi;

pub use root::Root;

/// Where hwtool keeps its own state on the target system.
pub const STATE_DIR: &str = "/var/lib/hwtool";
/// Where boot configuration files are copied before they are changed.
pub const BACKUP_DIR: &str = "/var/backups/hwtool";
/// The boot environment file read by `boot.scr`.
pub const ENV_FILE: &str = "/boot/armbianEnv.txt";
