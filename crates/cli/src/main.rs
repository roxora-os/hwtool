//! hwtool: device tree overlays, kernel branch and boot storage for Roxora
//! boards. All logic is in the core library; this file parses arguments,
//! prints, and asks for confirmation.
//!
//! Messages and the help follow the locale (see crates/core/src/i18n.rs):
//! the help clap builds from the doc comments below is translated when the
//! program starts ([`command`]), so a doc comment is also a message.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use hwtool_core::bootloader::{self, Target};
use hwtool_core::exec::SystemExecutor;
use hwtool_core::plan::{self, Action, Plan};
use hwtool_core::{
    bootenv, bootinfo, cpu, fan, i18n, interfaces, kernel, leds, migrate, npu, overlays, progress,
    swap, thermal, uefi, wifi, Root,
};
use hwtool_core::{nt, t, tr};

// Output never panics: when the terminal or the pipe to the GTK app is
// gone, writes fail quietly and the change runs to its end or its cleanup.
macro_rules! outln { ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout(), $($t)*); }} }
macro_rules! outp { ($($t:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stdout(), $($t)*); }} }
macro_rules! errln { ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stderr(), $($t)*); }} }
macro_rules! errp { ($($t:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stderr(), $($t)*); }} }

#[derive(Parser)]
#[command(name = "hwtool", version)]
struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,
    /// Work on another root filesystem (for tests). Commands that would run
    /// programs are refused there.
    #[arg(long, global = true, hide = true, default_value = "/")]
    root: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone)]
struct Change {
    /// Show exactly what would be run and written, and change nothing.
    #[arg(long)]
    dry_run: bool,
    /// Do not ask for confirmation.
    #[arg(short, long)]
    yes: bool,
    /// Go ahead only if the plan has this fingerprint (from an earlier
    /// --dry-run --json). The GTK app uses it so that what runs as root is
    /// what the user confirmed.
    #[arg(long, value_name = "FINGERPRINT")]
    expect_plan: Option<String>,
    /// While the change runs, print its progress on standard output as one
    /// JSON object per line (the steps, how far a step is, the output and
    /// the result) instead of text on standard error. For programs such as
    /// the GTK app; see docs/how-it-works.md.
    #[arg(long)]
    progress_json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Show the board, kernel branch and boot storage.
    Info,
    /// Device tree overlays applied by boot.scr.
    #[command(subcommand)]
    Overlays(OverlayCmd),
    /// Kernel branch (for example edge or vendor).
    #[command(subcommand)]
    Kernel(KernelCmd),
    /// Bootloader and system storage.
    #[command(subcommand)]
    Boot(BootCmd),
    /// The NPU and charsiu, the LLM runtime for it.
    #[command(subcommand)]
    Npu(NpuCmd),
    /// Boot options in /boot/armbianEnv.txt.
    #[command(subcommand)]
    Bootenv(BootenvCmd),
    /// CPU frequency per cluster.
    #[command(subcommand)]
    Cpu(CpuCmd),
    /// I2C, SPI, UART, PWM and 1-Wire on the 40-pin header.
    #[command(subcommand)]
    Interfaces(InterfacesCmd),
    /// The board's LEDs and their triggers.
    #[command(subcommand)]
    Leds(LedsCmd),
    /// Temperatures, trip points, cooling devices and fans.
    #[command(subcommand)]
    Fan(FanCmd),
    /// Wi-Fi settings.
    #[command(subcommand)]
    Wifi(WifiCmd),
    /// The swap file (/swap.img, made by cloud-init at the first boot).
    #[command(subcommand)]
    Swap(SwapCmd),
    /// UEFI images: the firmware and where the device tree came from.
    #[command(subcommand)]
    Uefi(UefiCmd),
    /// Apply hwtool's saved CPU and LED settings (run at boot by hwtool-boot.service).
    #[command(hide = true)]
    Apply,
}

#[derive(Subcommand)]
enum InterfacesCmd {
    /// List the header interfaces, their pins, state and conflicts.
    List,
    /// Enable interfaces (takes effect after a reboot).
    Enable {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        change: Change,
    },
    /// Disable interfaces (takes effect after a reboot).
    Disable {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum LedsCmd {
    /// List the LEDs, their trigger and the triggers they offer.
    List,
    /// Set an LED's trigger, now and at every boot.
    Set {
        name: String,
        trigger: String,
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum FanCmd {
    /// Show thermal zones, trip points, cooling devices and the fan.
    Show,
    /// Let the kernel drive a PWM fan from the SoC temperature (after a reboot).
    Enable {
        /// `fan` for the board's fan connector (the default), or a header
        /// PWM function from `hwtool interfaces list`.
        #[arg(long)]
        pwm: Option<String>,
        /// TEMPERATURE:PERCENT points, temperatures going up.
        #[arg(long, default_value = fan::DEFAULT_CURVE)]
        curve: String,
        #[command(flatten)]
        change: Change,
    },
    /// Remove the fan set up by `fan enable` (after a reboot).
    Disable {
        #[command(flatten)]
        change: Change,
    },
    /// Run the fan at a fixed speed (0 to 100 %) until reboot or `fan auto`.
    Set {
        percent: String,
        #[command(flatten)]
        change: Change,
    },
    /// Give the fan back to the thermal governor.
    Auto {
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum WifiCmd {
    /// Show the regulatory country, or set it (ISO 3166 code such as DE or US).
    Country {
        country: Option<String>,
        /// Also make the aic8800 driver (ROCK 4D) follow the country instead
        /// of its own permissive rules (custregd=0; not tried on hardware).
        /// Give it every time: without it the driver's own rules return.
        #[arg(long)]
        aic8800_follow_country: bool,
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum UefiCmd {
    /// Show the UEFI firmware and whether the device tree is the firmware's or an ESP override.
    Status,
}

#[derive(Subcommand)]
enum SwapCmd {
    /// Show active swap, the swap file, its fstab line, memory and zram.
    Show,
    /// Make or resize the swap file, for example 2G or 512M.
    Set {
        size: String,
        /// Allow more than twice the memory, or leaving less than a quarter
        /// of the root file system free.
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        change: Change,
    },
    /// Stop swapping to the file, delete it and its fstab line.
    Off {
        #[command(flatten)]
        change: Change,
    },
    /// Set vm.swappiness (0 to 200), now and at every boot.
    Swappiness {
        value: u32,
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum OrderCmd {
    /// Show the boot order in U-Boot's environment.
    Show,
    /// Save a new boot order, for example: nvme mmc1 mmc0 usb.
    Set {
        #[arg(required = true)]
        targets: Vec<String>,
        #[command(flatten)]
        change: Change,
    },
    /// Erase the saved environment, so U-Boot uses its built-in order.
    Reset {
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum NpuCmd {
    /// Show the NPU driver, device tree nodes, /dev/accel and charsiu.
    Status,
    /// Install charsiu from the Armbian repository (edge kernel only).
    InstallCharsiu {
        #[command(flatten)]
        change: Change,
    },
    /// Remove charsiu (downloaded models stay).
    RemoveCharsiu {
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum OverlayCmd {
    /// List the overlays available for this board and which are enabled.
    List,
    /// Enable overlays (takes effect after a reboot).
    Enable {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        change: Change,
    },
    /// Disable overlays (takes effect after a reboot).
    Disable {
        #[arg(required = true)]
        names: Vec<String>,
        #[command(flatten)]
        change: Change,
    },
    /// Compile a .dts or .dtso overlay, install it in /boot/overlay-user and enable it.
    Add {
        file: std::path::PathBuf,
        #[command(flatten)]
        change: Change,
    },
    /// Disable a user overlay and delete it from /boot/overlay-user.
    Remove {
        name: String,
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum KernelCmd {
    /// Show the installed kernel branch and the branches this board supports.
    Status,
    /// Install another branch's kernel, device tree and U-Boot packages and remove the old ones.
    Switch {
        branch: String,
        /// Keep the old kernel and device tree packages installed.
        #[arg(long)]
        keep_old: bool,
        #[command(flatten)]
        change: Change,
    },
    /// Go back to the branch used before the last switch.
    Revert {
        #[arg(long)]
        keep_old: bool,
        #[command(flatten)]
        change: Change,
    },
    /// Install or remove the kernel headers of the branch in use (DKMS needs them).
    Headers {
        #[arg(value_parser = ["install", "remove"])]
        action: String,
        #[command(flatten)]
        change: Change,
    },
    /// Hold the kernel, device tree, U-Boot and firmware packages (apt-mark hold).
    Hold {
        #[command(flatten)]
        change: Change,
    },
    /// Release the held packages.
    Unhold {
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum BootenvCmd {
    /// Show the boot options boot.scr reads and the kernel command line it builds.
    Show,
    /// Set an option, for example verbosity=7 or console=serial.
    Set {
        assignment: String,
        #[command(flatten)]
        change: Change,
    },
    /// Remove an option, so boot.scr uses its default.
    Unset {
        key: String,
        #[command(flatten)]
        change: Change,
    },
}

#[derive(Subcommand)]
enum CpuCmd {
    /// Show each CPU cluster's governor and frequency range.
    Show,
    /// Set a cluster's governor or frequency range, now and at every boot.
    Set {
        /// The cpufreq policy, for example policy0 (see `hwtool cpu show`).
        #[arg(long)]
        policy: String,
        #[arg(long)]
        governor: Option<String>,
        /// Lowest frequency in kHz.
        #[arg(long)]
        min: Option<u64>,
        /// Highest frequency in kHz.
        #[arg(long)]
        max: Option<u64>,
        #[command(flatten)]
        change: Change,
    },
    /// Remove hwtool's CPU settings (the kernel defaults return at the next boot).
    Reset {
        #[command(flatten)]
        change: Change,
    },
    /// The same as `hwtool apply` (kept for older hwtool-cpufreq.service units).
    #[command(hide = true)]
    Apply,
}

#[derive(Subcommand)]
enum BootCmd {
    /// Show the U-Boot package, disks and SPI flash.
    Status,
    /// Show the U-Boot version on SPI flash and SD/eMMC, compared with the package (needs root).
    Version,
    /// Write the package's U-Boot to the device the board starts from, if it differs.
    UpdateBootloader {
        #[command(flatten)]
        change: Change,
    },
    /// The boot order in U-Boot's environment (where it has a writable one).
    #[command(subcommand)]
    Order(OrderCmd),
    /// Write U-Boot from the installed U-Boot package to SPI flash or an SD/eMMC device.
    WriteBootloader {
        /// `spi`, or a whole SD/eMMC device such as /dev/mmcblk0.
        #[arg(long)]
        target: String,
        /// Allow writing to the device the running system booted from.
        #[arg(long)]
        allow_booted_device: bool,
        #[command(flatten)]
        change: Change,
    },
    /// Copy the running system to an eMMC or NVMe device and make it bootable.
    Migrate {
        /// The eMMC or NVMe device to erase and copy to, such as /dev/nvme0n1.
        #[arg(long)]
        target: String,
        /// Also write U-Boot to SPI flash (for NVMe).
        #[arg(long)]
        write_spi: bool,
        #[command(flatten)]
        change: Change,
    },
}

/// The help clap adds itself, translated like the doc comments.
const CLAP_TEXTS: [&str; 4] = [
    nt!("Print help"),
    nt!("Print version"),
    nt!("Print this message or the help of the given subcommand(s)"),
    nt!("Print help for the subcommand(s)"),
];

/// The command line, with its help in the locale's language.
fn command() -> clap::Command {
    let _ = CLAP_TEXTS;
    let mut cmd = Cli::command()
        .about(tr!(
            "Device tree overlays, kernel branch and boot storage for Roxora boards"
        ))
        .after_help(tr!(
            "Every command that changes the system shows what it will do and asks first.\n\
             Add --dry-run to only show it."
        ));
    // Built first, so the arguments and subcommands clap adds (help,
    // version, the help subcommand) are there to translate too.
    cmd.build();
    localize(cmd)
}

/// Translate the help of `cmd`, its arguments and its subcommands. The
/// English help is the message; clap's own words around it (headings,
/// default and possible values) are messages here.
fn localize(mut cmd: clap::Command) -> clap::Command {
    if let Some(a) = cmd.get_about().map(|a| a.to_string()) {
        cmd = cmd.about(i18n::gettext(&a));
    }
    if let Some(a) = cmd.get_long_about().map(|a| a.to_string()) {
        cmd = cmd.long_about(i18n::gettext(&a));
    }
    let ids: Vec<String> = cmd
        .get_arguments()
        .map(|a| a.get_id().to_string())
        .collect();
    for id in ids {
        cmd = cmd.mut_arg(id, |mut a| {
            let mut help = a
                .get_help()
                .map(|h| i18n::gettext(&h.to_string()))
                .unwrap_or_default();
            let takes_values = a.get_action().takes_values();
            if takes_values && !a.is_hide_default_value_set() && !a.get_default_values().is_empty()
            {
                let value = a
                    .get_default_values()
                    .iter()
                    .map(|v| v.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(" ");
                help.push_str(&tr!(" [default: {value}]", value));
                a = a.hide_default_value(true);
            }
            let values: Vec<String> = a
                .get_possible_values()
                .iter()
                .filter(|v| !v.is_hide_set())
                .map(|v| v.get_name().to_string())
                .collect();
            if takes_values && !a.is_hide_possible_values_set() && !values.is_empty() {
                help.push_str(&tr!(
                    " [possible values: {values}]",
                    values = values.join(", ")
                ));
                a = a.hide_possible_values(true);
            }
            if let Some(l) = a.get_long_help().map(|h| i18n::gettext(&h.to_string())) {
                a = a.long_help(l);
            }
            let heading = if a.is_positional() {
                tr!("Arguments")
            } else {
                tr!("Options")
            };
            a.help(help).help_heading(heading)
        });
    }
    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    for name in names {
        cmd = cmd.mut_subcommand(name, localize);
    }
    // clap writes "Usage:" itself in its template and adds a colon to
    // each heading, so "Usage:" is a message with its colon.
    let template = format!(
        "{{before-help}}{{about-with-newline}}\n{} {{usage}}\n\n{{all-args}}{{after-help}}",
        tr!("Usage:")
    );
    cmd.subcommand_help_heading(tr!("Commands"))
        .help_template(template)
}

fn main() -> ExitCode {
    i18n::init();
    let cli = match Cli::from_arg_matches(&command().get_matches()) {
        Ok(c) => c,
        Err(e) => e.exit(),
    };
    match run(&cli) {
        Ok(code) => code,
        Err(e) => {
            // A run that was refused before its plan started still ends
            // the progress stream with a result.
            if progress::enabled() && !progress::done_sent() {
                progress::emit(&progress::Event::Done {
                    ok: false,
                    log: None,
                    reboot: false,
                    failed_step: None,
                    error: Some(format!("{e:#}")),
                });
            }
            errln!("hwtool: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn print_json<T: serde::Serialize>(v: &T) -> Result<()> {
    outln!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn run(cli: &Cli) -> Result<ExitCode> {
    let root = Root::new(&cli.root);
    // --root is for tests. With root rights (sudo, pkexec) it could make
    // hwtool read a boot configuration or a U-Boot writer from a directory
    // the caller controls, so it is refused there.
    if !root.is_system()
        && (is_root_user()
            || std::env::var_os("PKEXEC_UID").is_some()
            || std::env::var_os("SUDO_UID").is_some())
    {
        bail!(t!(
            "--root is for tests and is not accepted when hwtool runs with root rights"
        ));
    }
    let mut exec = SystemExecutor;
    match &cli.command {
        Command::Info => {
            let k = kernel::status(&root);
            let b = bootloader::status(&root);
            let v = bootinfo::versions(&root).ok();
            let u = uefi::is_uefi(&root).then(|| uefi::status(&root));
            if cli.json {
                print_json(&serde_json::json!({
                    "kernel": k.as_ref().ok(),
                    "kernel_error": k.as_ref().err().map(|e| format!("{e:#}")),
                    "boot": b,
                    "bootloader_versions": v,
                    "uefi": u,
                }))?;
            } else {
                match &k {
                    Ok(k) => print_kernel(k),
                    Err(e) => outln!("{}", t!("Kernel: {e:#}", e)),
                }
                outln!();
                if let Some(u) = &u {
                    print_uefi(u);
                    outln!();
                }
                print_boot(&b);
                if let Some(v) = &v {
                    outln!();
                    print_versions(v);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Overlays(OverlayCmd::List) => {
            let st = overlays::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                print_overlays(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Overlays(OverlayCmd::Enable { names, change }) => {
            let p = overlays::enable(&root, names)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Overlays(OverlayCmd::Disable { names, change }) => {
            let p = overlays::disable(&root, names)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Kernel(KernelCmd::Status) => {
            let st = kernel::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                print_kernel(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Kernel(KernelCmd::Switch {
            branch,
            keep_old,
            change,
        }) => {
            let p = kernel::switch_plan(&root, &mut exec, branch, *keep_old, None)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Kernel(KernelCmd::Revert { keep_old, change }) => {
            let p = kernel::revert_plan(&root, &mut exec, *keep_old)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Kernel(KernelCmd::Headers { action, change }) => {
            let p = kernel::headers_plan(&root, &mut exec, action == "install")?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Kernel(KernelCmd::Hold { change }) => {
            let p = kernel::hold_plan(&root, true)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Kernel(KernelCmd::Unhold { change }) => {
            let p = kernel::hold_plan(&root, false)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Overlays(OverlayCmd::Add { file, change }) => {
            let file = std::fs::canonicalize(file)
                .map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
            let p = overlays::add_plan(&root, &mut exec, &file.display().to_string())?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Overlays(OverlayCmd::Remove { name, change }) => {
            let p = overlays::remove_plan(&root, name)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Bootenv(BootenvCmd::Show) => {
            let st = bootenv::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                for o in &st.options {
                    outln!(
                        "{:<22} {:<10} {}",
                        o.key,
                        o.value
                            .clone()
                            .or_else(|| o.default.clone().map(|d| format!("({d})")))
                            .unwrap_or_else(|| "-".into()),
                        o.help
                    );
                }
                outln!("{}", t!("(values in parentheses are boot.scr's defaults)"));
                match &st.cmdline {
                    Some(c) => outln!("{}", t!("Kernel command line: {c}", c)),
                    None => outln!(
                        "{}",
                        t!("Kernel command line: hwtool cannot follow this boot.cmd")
                    ),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Bootenv(BootenvCmd::Set { assignment, change }) => {
            let p = bootenv::set_plan(&root, assignment)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Bootenv(BootenvCmd::Unset { key, change }) => {
            let p = bootenv::unset_plan(&root, key)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Cpu(CpuCmd::Show) => {
            let st = cpu::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                for p in &st.policies {
                    let cpus = p
                        .cpus
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let (name, governor) = (&p.name, &p.governor);
                    let (min, max) = (p.min_khz / 1000, p.max_khz / 1000);
                    if p.core.is_empty() {
                        outln!(
                            "{}",
                            t!(
                                "{name} (CPUs {cpus}): {governor}, {min} to {max} MHz",
                                name,
                                cpus,
                                governor,
                                min,
                                max
                            )
                        );
                    } else {
                        outln!(
                            "{}",
                            t!(
                                "{name} (CPUs {cpus}, {core}): {governor}, {min} to {max} MHz",
                                name,
                                cpus,
                                core = p.core,
                                governor,
                                min,
                                max
                            )
                        );
                    }
                    outln!(
                        "  {}",
                        t!("governors: {list}", list = p.governors.join(" "))
                    );
                    let list = p
                        .frequencies_khz
                        .iter()
                        .map(|f| (f / 1000).to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    outln!("  {}", t!("frequencies (MHz): {list}", list));
                }
                if st.persistent {
                    outln!("{}", t!("Applied at boot: {file}", file = cpu::CONF));
                } else {
                    outln!("{}", t!("Applied at boot: no (kernel defaults)"));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Cpu(CpuCmd::Set {
            policy,
            governor,
            min,
            max,
            change,
        }) => {
            let p = cpu::set_plan(&root, policy, governor.as_deref(), *min, *max)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Cpu(CpuCmd::Reset { change }) => {
            let p = cpu::reset_plan(&root)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Apply | Command::Cpu(CpuCmd::Apply) => {
            // Run by hwtool-boot.service: applies what the user set before.
            let p = cpu::apply_plan(&root)?;
            let change = Change {
                dry_run: false,
                yes: true,
                expect_plan: None,
                progress_json: false,
            };
            apply(cli, &root, &mut exec, p, change)
        }
        Command::Npu(NpuCmd::Status) => {
            let st = npu::status(&root, &mut exec)?;
            if cli.json {
                print_json(&st)?;
            } else {
                print_npu(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Npu(NpuCmd::InstallCharsiu { change }) => {
            let p = npu::install_plan(&root, &mut exec)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Npu(NpuCmd::RemoveCharsiu { change }) => {
            let p = npu::remove_plan(&root, &mut exec)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Boot(BootCmd::Status) => {
            let st = bootloader::status(&root);
            if cli.json {
                print_json(&st)?;
            } else {
                print_boot(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Boot(BootCmd::WriteBootloader {
            target,
            allow_booted_device,
            change,
        }) => {
            let p = bootloader::write_plan(&root, &Target::parse(target)?, *allow_booted_device)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Boot(BootCmd::Version) => {
            let v = bootinfo::versions(&root)?;
            if cli.json {
                print_json(&v)?;
            } else {
                print_versions(&v);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Boot(BootCmd::UpdateBootloader { change }) => {
            let p = bootinfo::update_plan(&root)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Boot(BootCmd::Order(OrderCmd::Show)) => {
            let o = bootinfo::order(&root, &mut exec)?;
            if cli.json {
                print_json(&o)?;
            } else {
                outln!(
                    "{}",
                    t!("Built-in boot order: {order}", order = o.default.join(" "))
                );
                match (&o.writable, &o.reason) {
                    (Some(w), _) => {
                        outln!("{}", t!("Environment: {w}", w));
                        match &o.saved {
                            Some(s) => {
                                outln!("{}", t!("Saved boot order: {order}", order = s.join(" ")))
                            }
                            None => outln!(
                                "{}",
                                t!("Saved boot order: none (U-Boot uses the built-in one)")
                            ),
                        }
                    }
                    (None, Some(r)) => {
                        outln!("{}", t!("The boot order cannot be changed: {r}", r))
                    }
                    _ => {}
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Boot(BootCmd::Order(OrderCmd::Set { targets, change })) => {
            let p = bootinfo::order_plan(&root, &mut exec, targets)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Boot(BootCmd::Order(OrderCmd::Reset { change })) => {
            let p = bootinfo::order_reset_plan(&root)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Interfaces(InterfacesCmd::List) => {
            let st = interfaces::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                print_interfaces(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Interfaces(InterfacesCmd::Enable { names, change }) => {
            let p = interfaces::enable_plan(&root, names)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Interfaces(InterfacesCmd::Disable { names, change }) => {
            let p = interfaces::disable_plan(&root, names)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Leds(LedsCmd::List) => {
            let st = leds::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                for l in &st.leds {
                    outln!(
                        "{:<24} {:<12} {}",
                        l.name,
                        l.trigger,
                        t!("(offers: {list})", list = l.triggers.join(" "))
                    );
                }
                outln!(
                    "{}",
                    t!(
                        "Kept across reboots by: {what}",
                        what = if st.armbian_led_state {
                            "armbian-led-state.service (/etc/armbian-leds.conf)"
                        } else {
                            "hwtool-boot.service (/etc/hwtool/leds.conf)"
                        }
                    )
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Leds(LedsCmd::Set {
            name,
            trigger,
            change,
        }) => {
            let p = leds::set_plan(&root, name, trigger)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Fan(FanCmd::Show) => {
            let st = thermal::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                print_thermal(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Fan(FanCmd::Enable { pwm, curve, change }) => {
            let p = fan::enable_plan(&root, &mut exec, pwm.as_deref(), curve)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Fan(FanCmd::Disable { change }) => {
            let p = fan::disable_plan(&root)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Fan(FanCmd::Set { percent, change }) => {
            let n: u32 = percent.trim_end_matches('%').parse().map_err(|_| {
                anyhow::anyhow!(t!("{percent}: give a percentage, 0 to 100", percent))
            })?;
            let p = fan::set_plan(&root, n)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Fan(FanCmd::Auto { change }) => {
            let p = fan::auto_plan(&root)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Wifi(WifiCmd::Country {
            country: None,
            aic8800_follow_country,
            ..
        }) => {
            if *aic8800_follow_country {
                bail!(t!("--aic8800-follow-country needs a country to set"));
            }
            let st = wifi::status(&root, &mut exec)?;
            if cli.json {
                print_json(&st)?;
            } else {
                match st.country.as_deref() {
                    Some(c) => outln!("{}", t!("Country in use: {c}", c)),
                    None => outln!("{}", t!("Country in use: unknown (iw is not installed)")),
                }
                for (phy, c) in &st.self_managed {
                    outln!(
                        "  {}",
                        t!("{phy} manages its own rules: country {c}", phy, c)
                    );
                }
                match st.configured.as_deref() {
                    Some(c) => outln!(
                        "{}",
                        t!("Set at boot: {c} ({file})", c, file = wifi::MODPROBE)
                    ),
                    None => outln!("{}", t!("Set at boot: no")),
                }
                if st.aic8800 {
                    if st.aic8800_follows_country {
                        outln!("{}", t!("aic8800 driver: follows the country (custregd=0)"));
                    } else {
                        outln!(
                            "{}",
                            t!("aic8800 driver: its own permissive rules (custregd on, the driver's default)")
                        );
                    }
                }
                for n in &st.notes {
                    outln!("{n}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Wifi(WifiCmd::Country {
            country: Some(c),
            aic8800_follow_country,
            change,
        }) => {
            let p = wifi::set_plan(&root, &mut exec, c, *aic8800_follow_country)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Uefi(UefiCmd::Status) => {
            let u = uefi::status(&root);
            if cli.json {
                print_json(&u)?;
            } else {
                print_uefi(&u);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Swap(SwapCmd::Show) => {
            let st = swap::status(&root)?;
            if cli.json {
                print_json(&st)?;
            } else {
                print_swap(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Swap(SwapCmd::Set {
            size,
            force,
            change,
        }) => {
            let p = swap::set_plan(&root, size, *force)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Swap(SwapCmd::Off { change }) => {
            let p = swap::off_plan(&root)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Swap(SwapCmd::Swappiness { value, change }) => {
            let p = swap::swappiness_plan(&root, *value)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
        Command::Boot(BootCmd::Migrate {
            target,
            write_spi,
            change,
        }) => {
            let p = migrate::plan(&root, &mut exec, target, *write_spi)?;
            apply(cli, &root, &mut exec, p, change.clone())
        }
    }
}

fn is_root_user() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|e| e == "0"))
        })
        .unwrap_or(false)
}

/// Show the plan, ask, then execute it.
fn apply(
    cli: &Cli,
    root: &Root,
    exec: &mut SystemExecutor,
    plan: Plan,
    change: Change,
) -> Result<ExitCode> {
    if change.dry_run {
        if cli.json {
            print_json(&serde_json::json!({
                "dry_run": true,
                "plan": plan,
                "text": plan.render(),
                "fingerprint": plan.fingerprint(),
            }))?;
        } else {
            outp!("{}", plan.render());
            outln!(
                "\n{}",
                t!(
                    "Dry run: nothing was changed. Plan fingerprint: {fingerprint}",
                    fingerprint = plan.fingerprint()
                )
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    // From here on standard output carries the progress events only.
    let events = change.progress_json;
    if events {
        progress::enable();
    }
    if plan.is_empty() {
        if events {
            progress::emit(&progress::Event::Plan {
                title: plan.title.to_string(),
                steps: Vec::new(),
                reboot: false,
            });
            for line in plan.render().lines().filter(|l| !l.is_empty()) {
                progress::emit(&progress::Event::Log {
                    line: line.to_string(),
                });
            }
            progress::emit(&progress::Event::Done {
                ok: true,
                log: None,
                reboot: false,
                failed_step: None,
                error: None,
            });
            return Ok(ExitCode::SUCCESS);
        }
        outp!("{}", plan.render());
        for n in &plan.notices {
            outln!("{n}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let runs_programs = plan.steps.iter().any(|s| {
        matches!(
            s.action,
            Action::Run { .. }
                | Action::Shell { .. }
                | Action::PointAtNewRoot { .. }
                | Action::VerifyTarget { .. }
        )
    });
    if !root.is_system() && runs_programs {
        bail!(t!(
            "this change runs programs, which hwtool does not do with --root; use --dry-run"
        ));
    }
    if root.is_system() && !is_root_user() {
        bail!(t!(
            "this change needs root; run it with sudo (or add --dry-run to only see it)"
        ));
    }
    if let Some(fp) = &change.expect_plan {
        if *fp != plan.fingerprint() {
            bail!(t!(
                "the plan changed since it was confirmed (fingerprint {now} instead of {fp}); \
                 nothing was changed. Look at the new plan and confirm again",
                now = plan.fingerprint(),
                fp
            ));
        }
    }
    if !events {
        errp!("{}", plan.render());
    }
    if !change.yes {
        if !io::stdin().is_terminal() {
            bail!(t!(
                "not asking for confirmation without a terminal; add --yes to go ahead"
            ));
        }
        // The answer is the English word: it is what the user is told to type.
        errp!("\n{}", t!("Type yes to go ahead: "));
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().lock().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            errln!("{}", t!("Nothing was changed."));
            return Ok(ExitCode::from(3));
        }
    }
    if events {
        // The done event says how it went and whether to reboot.
        plan.execute(root, exec, &plan::utc_stamp())?;
        return Ok(ExitCode::SUCCESS);
    }
    errln!();
    plan.execute(root, exec, &plan::utc_stamp())?;
    errln!("\n{}", t!("Done."));
    if plan.reboot_required {
        errln!("{}", t!("Reboot for the change to take effect."));
    }
    Ok(ExitCode::SUCCESS)
}

fn print_overlays(st: &overlays::Status) {
    outln!(
        "{}",
        t!(
            "Overlay prefixes (overlay_prefix in {file}): {prefixes}",
            file = st.env_file,
            prefixes = st.overlay_prefix.join(" ")
        )
    );
    if st.overlays.is_empty() {
        outln!(
            "{}",
            t!("The installed device tree package has no overlays for this board.")
        );
    }
    for o in &st.overlays {
        outln!(
            "  [{}] {:<28} {} {}",
            if o.enabled { "x" } else { " " },
            o.name,
            o.file,
            if o.kind == "user" {
                tr!("(user)")
            } else {
                String::new()
            }
        );
    }
    for m in &st.missing {
        outln!(
            "  {}",
            t!(
                "{m} is enabled but no file exists for it; boot.scr skips it.",
                m
            )
        );
    }
}

fn print_kernel(st: &kernel::Status) {
    outln!(
        "{}",
        t!(
            "Board: {name} ({board}, {soc})",
            name = st.board.board_name,
            board = st.board.board,
            soc = st.board.soc
        )
    );
    match (&st.current, &st.kernel) {
        (Some(b), Some(k)) => outln!("{}", t!("Kernel for the next boot: {k} (branch {b})", k, b)),
        (None, Some(k)) => outln!(
            "{}",
            t!(
                "Kernel for the next boot: {k} (not a branch hwtool knows)",
                k
            )
        ),
        _ => outln!(
            "{}",
            t!("Kernel for the next boot: unknown (/boot/Image is missing)")
        ),
    }
    outln!("{}", t!("Branches this board supports:"));
    for b in &st.branches {
        let mark = if st.current.as_deref() == Some(b.branch.as_str()) {
            "*"
        } else {
            " "
        };
        if b.installed.is_empty() {
            outln!(
                "  {mark} {:<8} {}",
                b.branch,
                t!(
                    "not installed ({packages})",
                    packages = b.packages.join(", ")
                )
            );
        } else {
            let v: Vec<String> = b
                .installed
                .iter()
                .map(|p| format!("{} {}", p.name, p.version))
                .collect();
            outln!("  {mark} {:<8} {}", b.branch, v.join(", "));
        }
    }
    if st.held.is_empty() {
        outln!("{}", t!("Held packages: none (apt upgrades the kernel)"));
    } else {
        outln!(
            "{}",
            t!(
                "Held packages: {list} (hwtool kernel unhold releases them)",
                list = st.held.join(", ")
            )
        );
    }
    if !st.dkms.is_empty() {
        outln!("{}", t!("DKMS modules: {list}", list = st.dkms.join(", ")));
    }
    if let Some(h) = st.history.last() {
        let from = h.from_branch.clone().unwrap_or_else(|| tr!("unknown"));
        outln!(
            "{}",
            t!(
                "Last switch: {time} from {from} to {to} ('hwtool kernel revert' goes back)",
                time = h.time,
                from,
                to = h.to_branch
            )
        );
        if h.state == "pending" {
            outln!(
                "  {}",
                t!(
                    "That switch did not finish. hwtool rolled it back as far as it could; \
                     the log is in /var/log/hwtool."
                )
            );
        }
        for p in &h.saved {
            outln!("  {}", t!("saved for the revert: {file}", file = p.file));
        }
    }
}

fn human(bytes: u64) -> String {
    let gib = bytes as f64 / (1u64 << 30) as f64;
    if gib >= 1.0 {
        format!("{gib:.1} GiB")
    } else {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    }
}

fn print_boot(st: &bootloader::Status) {
    match &st.uboot {
        Some(u) => {
            outln!(
                "{}",
                t!(
                    "U-Boot package: {package} {version}",
                    package = u.package.clone().unwrap_or_else(|| tr!("(unknown)")),
                    version = u.version.as_deref().unwrap_or("")
                )
                .trim_end()
            );
            outln!(
                "  {}",
                t!(
                    "files in {dir}: {files}",
                    dir = u.dir,
                    files = u.files.join(" ")
                )
            );
            outln!("  {}", t!("writers: {list}", list = u.functions.join(" ")));
        }
        None => outln!("{}", t!("U-Boot package: none")),
    }
    outln!("{}", t!("Disks:"));
    for d in &st.disks {
        outln!(
            "  {:<14} {:<5} {:>10}{}",
            d.path,
            d.kind,
            human(d.size_bytes),
            if d.holds_root {
                format!("  {}", t!("running system"))
            } else {
                String::new()
            }
        );
    }
    for m in &st.spi {
        outln!(
            "  {:<14} spi   {:>10}  {}",
            m.path,
            human(m.size_bytes),
            m.label
        );
    }
    for m in &st.missing {
        outln!("{}", t!("Not available: {m}", m));
    }
}

/// A U-Boot state of `hwtool boot version` ("up to date", "older", ...),
/// for people.
fn state_name(state: &str) -> String {
    match state {
        "up to date" => tr!("up to date"),
        "older" => tr!("older"),
        "newer" => tr!("newer"),
        "different" => tr!("different"),
        "none" => tr!("none"),
        s if s.starts_with("unreadable") => tr!("unreadable (needs root)"),
        other => other.to_string(),
    }
}

fn print_versions(v: &bootinfo::Versions) {
    match v.package.as_deref() {
        Some(p) => outln!("{}", t!("U-Boot in the package: {version}", version = p)),
        None => outln!("{}", t!("U-Boot in the package: no version string found")),
    }
    if let Some(s) = &v.package_spi {
        if Some(s) != v.package.as_ref() {
            outln!("  {}", t!("SPI image: {version}", version = s));
        }
    }
    for m in &v.media {
        let starts = if v.starts_from.as_deref() == Some(m.device.as_str()) {
            format!("  {}", t!("(the board starts from here)"))
        } else {
            String::new()
        };
        outln!(
            "  {:<14} {:<4} {}{}{}",
            m.device,
            m.kind,
            state_name(&m.state),
            m.version
                .as_deref()
                .map(|x| format!(": {x}"))
                .unwrap_or_default(),
            starts
        );
    }
}

fn print_interfaces(st: &interfaces::Status) {
    outln!(
        "{}",
        t!("40-pin header interfaces for {board}:", board = st.board)
    );
    for e in &st.interfaces {
        let i = &e.interface;
        let pins: Vec<String> = i
            .pins
            .iter()
            .map(|p| format!("{} {}", p.pin, p.signal))
            .collect();
        outln!(
            "  [{}] {:<14} {}",
            if e.enabled { "x" } else { " " },
            i.name,
            i.title
        );
        outln!("      {}", t!("pins {list}", list = pins.join(", ")));
        if !e.blocked_by.is_empty() {
            outln!(
                "      {}",
                t!(
                    "cannot be enabled with {list} (enabled)",
                    list = e.blocked_by.join(", ")
                )
            );
        } else if !e.conflicts.is_empty() {
            outln!(
                "      {}",
                t!("not together with {list}", list = e.conflicts.join(", "))
            );
        }
    }
    if !st.busy.is_empty() {
        outln!("{}", t!("Pins the board uses itself:"));
        for (pin, what) in &st.busy {
            outln!("  {pin:>2}  {what}");
        }
    }
}

fn print_uefi(u: &uefi::Status) {
    if !u.uefi {
        outln!(
            "{}",
            t!("Not a UEFI image: this system boots with U-Boot and boot.scr.")
        );
        return;
    }
    match (u.device_tree.as_str(), &u.override_file) {
        ("override", Some(f)) => outln!(
            "{}",
            t!(
                "UEFI image (GRUB), device tree from the firmware's DTB override ({f})",
                f
            )
        ),
        ("firmware", _) => outln!("{}", t!("UEFI image (GRUB), device tree from the firmware")),
        _ => outln!(
            "{}",
            t!("UEFI image (GRUB), device tree from the firmware (hwtool cannot tell)")
        ),
    }
    if !u.booted_with_uefi {
        outln!(
            "  {}",
            t!("/sys/firmware/efi is missing: this boot did not come from UEFI")
        );
    }
    let fw: Vec<&str> = [&u.firmware_vendor, &u.firmware_version, &u.firmware_date]
        .iter()
        .filter_map(|x| x.as_deref())
        .collect();
    if fw.is_empty() {
        outln!("{}", t!("Firmware: unknown (no DMI/SMBIOS information)"));
    } else {
        outln!("{}", t!("Firmware: {firmware}", firmware = fw.join(", ")));
    }
    if let Some(m) = &u.model {
        outln!("{}", t!("Device tree model: {m}", m));
    }
    outln!(
        "{}",
        t!(
            "SoC: {soc} ({compatible})",
            soc = u.soc.clone().unwrap_or_else(|| tr!("unknown")),
            compatible = u.compatible.join(" ")
        )
    );
    if let Some(s) = u.similarity {
        outln!(
            "{}",
            t!(
                "Closest DTB on the EFI system partition: {percent}% of properties equal",
                percent = format!("{:.1}", s * 100.0)
            )
        );
    }
    if u.esp_dtbs.is_empty() {
        outln!("{}", t!("DTBs for the firmware's override option: none"));
    } else {
        outln!(
            "{}",
            t!(
                "DTBs for the firmware's override option: {n}",
                n = u.esp_dtbs.len()
            )
        );
    }
    for n in &u.notes {
        outln!("{n}");
    }
}

fn print_swap(st: &swap::Status) {
    outln!(
        "{}",
        t!(
            "Memory: {total} ({available} available)",
            total = human(st.mem_total_bytes),
            available = human(st.mem_available_bytes)
        )
    );
    if st.active.is_empty() {
        outln!("{}", t!("Active swap: none"));
    }
    for a in &st.active {
        outln!(
            "{}",
            t!(
                "Active swap: {name} ({kind}) {size}, {used} used, priority {priority}",
                name = a.name,
                kind = a.kind,
                size = human(a.size_bytes),
                used = human(a.used_bytes),
                priority = a.priority
            )
        );
    }
    match st.file_bytes {
        Some(b) => outln!(
            "{}",
            t!("Swap file: {file} {size}", file = st.file, size = human(b))
        ),
        None => outln!(
            "{}",
            t!("Swap file: {file} (does not exist)", file = st.file)
        ),
    }
    match st.fstab_line.as_deref() {
        Some(l) => outln!("fstab: {l}"),
        None => outln!("{}", t!("fstab: no line for it")),
    }
    outln!(
        "{}",
        match (st.zram, st.zram_service) {
            (true, _) => t!("zram: in use (armbian-zram-config)"),
            (false, true) => t!("zram: not in use (armbian-zram-config is installed)"),
            _ => t!("zram: not in use"),
        }
    );
    if let Some(s) = st.swappiness {
        match st.swappiness_saved {
            Some(v) => outln!("{}", t!("vm.swappiness: {s} ({v} set by hwtool)", s, v)),
            None => outln!("vm.swappiness: {s}"),
        }
    }
}

fn print_thermal(st: &thermal::Status) {
    for z in &st.zones {
        let temp = z
            .temp_mc
            .map(|t| format!("{:.1} C", t as f64 / 1000.0))
            .unwrap_or_else(|| tr!("unknown"));
        outln!("{} ({}): {temp}", z.kind, z.name);
        for t in &z.trips {
            let temp = format!("{:.1} C", t.temp_mc as f64 / 1000.0);
            outln!(
                "  {}",
                if t.writable {
                    t!(
                        "trip {n} {kind} {temp} (writable)",
                        n = t.index,
                        kind = format!("{:<9}", t.kind),
                        temp
                    )
                } else {
                    t!(
                        "trip {n} {kind} {temp}",
                        n = t.index,
                        kind = format!("{:<9}", t.kind),
                        temp
                    )
                }
            );
        }
    }
    for c in &st.cooling {
        outln!(
            "{}",
            t!(
                "Cooling {kind} ({name}): state {state} of {max}",
                kind = c.kind,
                name = c.name,
                state = c.cur_state,
                max = c.max_state
            )
        );
    }
    match (st.fan, st.fan_pwm) {
        (_, Some(p)) => outln!(
            "{}",
            if st.fan {
                t!(
                    "Fan: yes, speed {percent}% (pwm1 {p} of 255)",
                    percent = (p * 100 + 127) / 255,
                    p
                )
            } else {
                t!(
                    "Fan: none, speed {percent}% (pwm1 {p} of 255)",
                    percent = (p * 100 + 127) / 255,
                    p
                )
            }
        ),
        (true, None) => outln!("{}", t!("Fan: yes")),
        (false, None) => outln!("{}", t!("Fan: none")),
    }
    if let Some(c) = &st.configured {
        let curve = c
            .curve
            .iter()
            .map(|(temp, duty)| tr!("{duty}% at {temp} C", duty, temp))
            .collect::<Vec<_>>()
            .join(", ");
        outln!(
            "{}",
            t!(
                "Set up by hwtool fan enable: {pwm} ({curve})",
                pwm = c.pwm,
                curve
            )
        );
    }
    if let Some(p) = &st.policy {
        outln!("{}", t!("Governor of {zone}: {p}", zone = fan::ZONE, p));
    }
    for n in &st.notes {
        outln!("{n}");
    }
}

fn print_npu(st: &npu::Status) {
    outln!("{}", t!("NPU: {verdict}", verdict = st.verdict));
    outln!(
        "{}",
        t!(
            "Kernel: {kernel} (branch {branch})",
            kernel = st.kernel.clone().unwrap_or_else(|| tr!("unknown")),
            branch = st.branch.clone().unwrap_or_else(|| tr!("unknown"))
        )
    );
    if let Some(r) = &st.running_kernel {
        outln!("  {}", t!("running now: {r}", r));
    }
    for d in [&st.rocket, &st.rknpu] {
        if d.available() || d.loaded {
            let module = match (&d.module_file, d.builtin) {
                (Some(f), true) => tr!("{f}, built in", f),
                (Some(f), false) => f.clone(),
                (None, true) => tr!("built in"),
                (None, false) => tr!("no module"),
            };
            outln!(
                "{}",
                if d.loaded {
                    t!("Driver {name}: {module}, loaded", name = d.name, module)
                } else {
                    t!("Driver {name}: {module}, not loaded", name = d.name, module)
                }
            );
        }
    }
    if !st.rocket.available() {
        outln!("{}", t!("Driver rocket: not in this kernel"));
    }
    if st.nodes.is_empty() {
        outln!("{}", t!("Device tree: no NPU node"));
    }
    for n in &st.nodes {
        outln!(
            "{}",
            t!(
                "Device tree: {path} {compatible} ({status})",
                path = n.path,
                compatible = n.compatible.join(" "),
                status = n.status
            )
        );
    }
    if st.accel.is_empty() {
        outln!("{}", t!("Device: no /dev/accel device"));
    }
    for a in &st.accel {
        outln!(
            "{}",
            t!(
                "Device: {path} {mode} {owner}:{group}",
                path = a.path,
                mode = a.mode,
                owner = a.owner,
                group = a.group
            )
        );
    }
    let installed = match st.charsiu.installed.as_deref() {
        Some(v) => tr!("{v} installed", v),
        None => tr!("not installed"),
    };
    outln!(
        "{}",
        match (&st.charsiu.candidate, &st.charsiu.origin) {
            (Some(c), Some(o)) => t!(
                "charsiu: {installed}, {c} available from {o}",
                installed,
                c,
                o
            ),
            (Some(c), None) => t!("charsiu: {installed}, {c} available", installed, c),
            _ => t!("charsiu: {installed}, no package available", installed),
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The msgids of po/hwtool/hwtool.pot.
    fn pot_ids() -> Vec<String> {
        let pot = include_str!("../../../po/hwtool/hwtool.pot");
        let mut ids = Vec::new();
        let mut cur: Option<String> = None;
        let unquote = |l: &str| {
            let l = l.trim();
            l[1..l.len() - 1]
                .replace("\\n", "\n")
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
        };
        for line in pot.lines() {
            if let Some(rest) = line.strip_prefix("msgid ") {
                cur = Some(unquote(rest));
            } else if line.starts_with('"') {
                if let Some(c) = cur.as_mut() {
                    c.push_str(&unquote(line));
                }
            } else if let Some(c) = cur.take() {
                ids.push(c);
            }
        }
        ids
    }

    fn texts(cmd: &clap::Command, out: &mut Vec<(String, String)>) {
        let name = cmd.get_name().to_string();
        for t in [cmd.get_about(), cmd.get_long_about()]
            .into_iter()
            .flatten()
        {
            out.push((name.clone(), t.to_string()));
        }
        for a in cmd.get_arguments() {
            for t in [a.get_help(), a.get_long_help()].into_iter().flatten() {
                out.push((format!("{name} {}", a.get_id()), t.to_string()));
            }
        }
        for c in cmd.get_subcommands() {
            texts(c, out);
        }
    }

    /// Every help text clap shows is a message of the .pot file, so the
    /// help is translated: tools/i18n.py reads the doc comments the way
    /// clap's derive does, and this checks it got them right.
    #[test]
    fn clap_help_is_in_the_pot() {
        let ids = pot_ids();
        let mut cmd = Cli::command();
        cmd.build();
        let mut all = Vec::new();
        texts(&cmd, &mut all);
        assert!(all.len() > 50, "{all:?}");
        let missing: Vec<_> = all.iter().filter(|(_, t)| !ids.contains(t)).collect();
        assert!(
            missing.is_empty(),
            "not in po/hwtool/hwtool.pot: {missing:#?}"
        );
    }

    /// Without a translation the localized command shows clap's usual
    /// English help.
    #[test]
    fn localized_help_without_translation_is_english() {
        let help = command()
            .find_subcommand_mut("overlays")
            .expect("overlays")
            .render_help()
            .to_string();
        for want in [
            "Usage:",
            "Commands:",
            "Options:",
            "List the overlays",
            "Print help",
        ] {
            assert!(help.contains(want), "{want}: {help}");
        }
    }
}
