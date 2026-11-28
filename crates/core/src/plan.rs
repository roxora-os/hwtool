//! A plan is the list of changes an operation will make. It is built without
//! changing anything, so it can be printed for `--dry-run` and shown in the
//! confirmation prompt, and then executed step by step.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use crate::env::BootEnv;
use crate::exec::Executor;
use crate::i18n::{english, Lazy, Text};
use crate::out::say;
use crate::progress::{self, Event, State};
use crate::root::Root;
use crate::{t, tr};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// Copy a file to the backup directory before it is changed.
    Backup { path: String },
    /// Replace a file with new content.
    WriteFile { path: String, content: String },
    /// Run a program.
    Run { argv: Vec<String> },
    /// Run a bash script. `shows` lists the commands it runs, for display.
    Shell { script: String, shows: Vec<String> },
    /// Read the UUID of `partition` and point `<mount>/etc/fstab` and
    /// `<mount>/boot/armbianEnv.txt` at it.
    PointAtNewRoot { partition: String, mount: String },
    /// Check that `<mount>/boot` can boot and `<mount>/etc/fstab` resolves.
    VerifyTarget { mount: String },
    /// Check that /boot/Image now points at a kernel whose version ends in
    /// `suffix` and that the device tree U-Boot loads exists.
    VerifyKernel { suffix: String },
    /// Save an installed package as a .deb file in `dir` (see repack.rs).
    SavePackage {
        name: String,
        version: String,
        dir: String,
        file: String,
        from_cache: Option<String>,
        installed_kib: u64,
    },
    /// Remove saved package sets in /var/lib/hwtool/packages except `keep`.
    PruneSaved { keep: String },
    /// Put back the copy a Backup step made of `path` during this run.
    RestoreBackup { path: String },
    /// Print where /boot/Image, /boot/dtb and /boot/uInitrd point. Never fails.
    ReportBoot,
    /// Print the NPU and charsiu status. Never fails.
    NpuStatus,
    /// Write a value to a sysfs file (no temporary file: sysfs takes writes
    /// in place).
    SysfsWrite { path: String, value: String },
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Step {
    pub description: Text,
    #[serde(flatten)]
    pub action: Action,
    /// Extra lines shown under the step, for example what apt resolved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

impl Step {
    pub fn new(description: impl Into<Text>, action: Action) -> Self {
        Step {
            description: description.into(),
            action,
            details: Vec::new(),
        }
    }
}

/// A step run when the plan fails, but only if the step that failed (or the
/// last one that ran before a signal) has an index in `from..=to`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Cleanup {
    pub from: usize,
    pub to: usize,
    #[serde(flatten)]
    pub step: Step,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Plan {
    pub title: Text,
    pub steps: Vec<Step>,
    /// Steps run after a failure (for example unmounting), in order. Each
    /// runs even if an earlier one failed; their results are reported.
    pub cleanup: Vec<Cleanup>,
    pub warnings: Vec<Text>,
    pub notices: Vec<Text>,
    pub reboot_required: bool,
}

impl Plan {
    pub fn new(title: impl Into<Text>) -> Self {
        Plan {
            title: title.into(),
            ..Default::default()
        }
    }

    pub fn step(&mut self, description: impl Into<String>, action: Action) {
        self.steps.push(Step::new(description, action));
    }

    /// Add a cleanup step for failures at step indices `from..=to`.
    pub fn on_failure(
        &mut self,
        from: usize,
        to: usize,
        description: impl Into<Text>,
        action: Action,
    ) {
        self.cleanup.push(Cleanup {
            from,
            to,
            step: Step::new(description, action),
        });
    }

    pub fn run(&mut self, description: impl Into<Text>, argv: &[&str]) {
        self.step(
            description,
            Action::Run {
                argv: argv.iter().map(|s| s.to_string()).collect(),
            },
        );
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// The plan as text: exactly what is run and what is written where.
    /// In the locale's language; inside [`english`] in English.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "{}", self.title);
        if self.steps.is_empty() {
            let _ = writeln!(out, "{}", t!("Nothing to change."));
        }
        for (i, step) in self.steps.iter().enumerate() {
            let _ = writeln!(out, "\n{:>2}. {}", i + 1, step.description);
            render_action(&mut out, &step.action);
            for d in &step.details {
                let _ = writeln!(out, "      {d}");
            }
        }
        if !self.cleanup.is_empty() {
            let _ = writeln!(out, "\n{}", t!("If a step fails or hwtool is interrupted:"));
            for c in &self.cleanup {
                let range = if c.from == c.to {
                    t!("after step {n}", n = c.from + 1)
                } else if c.to >= self.steps.len().saturating_sub(1) {
                    t!("after steps {n} and later", n = c.from + 1)
                } else {
                    t!(
                        "after steps {from} to {to}",
                        from = c.from + 1,
                        to = c.to + 1
                    )
                };
                let _ = writeln!(out, "  {range}: {}", c.step.description);
                render_action(&mut out, &c.step.action);
            }
        }
        for w in &self.warnings {
            let _ = writeln!(out, "\n{}", t!("Warning: {w}", w));
        }
        for n in &self.notices {
            let _ = writeln!(out, "\n{}", t!("Note: {n}", n));
        }
        if self.reboot_required {
            let _ = writeln!(
                out,
                "\n{}",
                t!("A reboot is needed for the change to take effect.")
            );
        }
        out
    }

    /// A short fingerprint of what the plan does, with time stamps left
    /// out. The GTK app shows a dry run as the user and passes its
    /// fingerprint to the root run, which refuses if its own plan differs.
    /// It is taken of the English plan, so the language does not change it.
    pub fn fingerprint(&self) -> String {
        let text = mask_stamps(&english(|| self.render()));
        // FNV-1a, 64 bit: stable across builds and enough to tell plans apart.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in text.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("{h:016x}")
    }

    /// Execute every step in order. Stops at the first failure or signal,
    /// runs the cleanup steps that apply, and reports their results.
    pub fn execute(&self, root: &Root, exec: &mut dyn Executor, stamp: &str) -> Result<()> {
        // Never reuse a backup directory: two changes within one second
        // would otherwise overwrite the first backup.
        let mut stamp = stamp.to_string();
        let base = stamp.clone();
        let mut n = 1;
        while root.exists(&format!("{}/{stamp}", crate::BACKUP_DIR))
            || root.exists(&format!("{}/{stamp}.log", crate::out::LOG_DIR))
        {
            stamp = format!("{base}-{n}");
            n += 1;
        }
        let stamp = stamp.as_str();
        crate::signals::install();
        progress::emit(&Event::Plan {
            title: self.title.to_string(),
            steps: self
                .steps
                .iter()
                .map(|s| s.description.to_string())
                .collect(),
            reboot: self.reboot_required,
        });
        let log = crate::out::open_log(root, stamp)?;
        say(t!("Log: {log}", log));
        let mut failed_step = None;
        let result = self.run_steps(root, exec, stamp, &mut failed_step);
        if let Err(e) = &result {
            say(t!("Failed: {e:#}", e));
        }
        say(t!("Log: {log}", log));
        crate::out::close_log();
        progress::emit(&Event::Done {
            ok: result.is_ok(),
            log: Some(log),
            reboot: result.is_ok() && self.reboot_required,
            failed_step,
            error: result.as_ref().err().map(|e| format!("{e:#}")),
        });
        result
    }

    /// `failed_step` is set to the step that failed, counting from 1.
    fn run_steps(
        &self,
        root: &Root,
        exec: &mut dyn Executor,
        stamp: &str,
        failed_step: &mut Option<usize>,
    ) -> Result<()> {
        let of = self.steps.len();
        let mut last_started: Option<usize> = None;
        let mut failure: Option<anyhow::Error> = None;
        for (i, step) in self.steps.iter().enumerate() {
            if crate::signals::interrupted() {
                failure = Some(anyhow!(t!(
                    "interrupted by a signal before step {n}",
                    n = i + 1
                )));
                break;
            }
            let event = |state: State, error: Option<String>| {
                progress::emit(&Event::Step {
                    step: i + 1,
                    of,
                    title: step.description.to_string(),
                    state,
                    error,
                });
            };
            progress::set_step(i + 1);
            event(State::Running, None);
            say(Lazy(|| format!("[{}/{}] {}", i + 1, of, step.description)));
            last_started = Some(i);
            let result = apply(root, exec, stamp, &step.action);
            crate::out::end_line();
            progress::set_step(0);
            if let Err(e) = result {
                event(State::Failed, Some(format!("{e:#}")));
                *failed_step = Some(i + 1);
                failure = Some(e.context(t!(
                    "step {n} failed: {step}",
                    n = i + 1,
                    step = step.description
                )));
                break;
            }
            event(State::Done, None);
        }
        let Some(err) = failure else {
            return Ok(());
        };
        let mut report = Vec::new();
        if let Some(at) = last_started {
            for c in self.cleanup.iter().filter(|c| c.from <= at && at <= c.to) {
                let event = |state: State, error: Option<String>| {
                    progress::emit(&Event::Cleanup {
                        title: c.step.description.to_string(),
                        state,
                        error,
                    });
                };
                event(State::Running, None);
                say(t!("Cleanup: {step}", step = c.step.description));
                let result = apply(root, exec, stamp, &c.step.action);
                crate::out::end_line();
                match result {
                    Ok(()) => {
                        event(State::Done, None);
                        report.push(t!("done: {step}", step = c.step.description));
                    }
                    Err(e) => {
                        say(t!("Cleanup failed: {e:#}", e));
                        event(State::Failed, Some(format!("{e:#}")));
                        report.push(t!("FAILED: {step}: {e:#}", step = c.step.description, e));
                    }
                }
            }
        }
        if report.is_empty() {
            Err(err)
        } else {
            let lines = Lazy(move || {
                report
                    .iter()
                    .map(|r| r.to_string())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            });
            Err(err.context(t!("cleanup:\n  {lines}", lines)))
        }
    }
}

/// "yes" or "no", translated.
pub fn yes_no(b: bool) -> Text {
    if b {
        t!("yes")
    } else {
        t!("no")
    }
}

/// Replace time stamps (YYYYMMDDTHHMMSSZ, optionally -N) with <time>.
pub fn mask_stamps(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        let is_stamp = i + 16 <= b.len()
            && b[i..i + 8].iter().all(u8::is_ascii_digit)
            && b[i + 8] == b'T'
            && b[i + 9..i + 15].iter().all(u8::is_ascii_digit)
            && b[i + 15] == b'Z';
        if is_stamp {
            out.push_str("<time>");
            i += 16;
            if i < b.len() && b[i] == b'-' && i + 1 < b.len() && b[i + 1].is_ascii_digit() {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
        } else {
            let ch = text[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn render_action(out: &mut String, action: &Action) {
    match action {
        Action::Backup { path } => {
            let copy = format!("{}/<time>{path}", crate::BACKUP_DIR);
            let _ = writeln!(out, "    {}", t!("copy {path} to {copy}", path, copy));
        }
        Action::WriteFile { path, content } => {
            let _ = writeln!(out, "    {}", t!("write {path}:", path));
            for line in content.lines() {
                let _ = writeln!(out, "    | {line}");
            }
        }
        Action::Run { argv } => {
            let _ = writeln!(out, "    $ {}", shell_join(argv));
        }
        Action::Shell { shows, .. } => {
            for s in shows {
                let _ = writeln!(out, "    $ {s}");
            }
        }
        Action::PointAtNewRoot { partition, mount } => {
            let _ = writeln!(
                out,
                "    {}",
                t!(
                    "read the UUID of {partition}; set it as the / entry of {mount}/etc/fstab \
                     and as rootdev=UUID=... in {mount}/boot/armbianEnv.txt",
                    partition,
                    mount
                )
            );
        }
        Action::VerifyTarget { mount } => {
            let _ = writeln!(
                out,
                "    {}",
                t!(
                    "check {mount}/boot holds a kernel and boot.scr, and every UUID in \
                     {mount}/etc/fstab exists",
                    mount
                )
            );
        }
        Action::SavePackage {
            file,
            from_cache,
            installed_kib,
            ..
        } => match from_cache {
            Some(c) => {
                let _ = writeln!(
                    out,
                    "    {}",
                    t!("copy {path} to {copy}", path = c, copy = file)
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "    {}",
                    t!(
                        "rebuild the package from the dpkg database and its installed files \
                         ({mib} MiB installed) into {file}",
                        mib = installed_kib.div_ceil(1024),
                        file
                    )
                );
            }
        },
        Action::PruneSaved { keep } => {
            let _ = writeln!(
                out,
                "    {}",
                t!(
                    "remove the other package sets in {dir}, keep {keep}",
                    dir = crate::repack::PACKAGES_DIR,
                    keep
                )
            );
        }
        Action::VerifyKernel { suffix } => {
            let _ = writeln!(
                out,
                "    {}",
                t!(
                    "check /boot/Image points at a kernel ending in {suffix} and /boot/dtb/<fdtfile> exists",
                    suffix
                )
            );
        }
        Action::RestoreBackup { path } => {
            let copy = format!("{}/<time>{path}", crate::BACKUP_DIR);
            let _ = writeln!(out, "    {}", t!("copy {copy} back to {path}", copy, path));
        }
        Action::ReportBoot => {
            let _ = writeln!(
                out,
                "    {}",
                t!("show where /boot/Image, /boot/dtb and /boot/uInitrd point")
            );
        }
        Action::NpuStatus => {
            let _ = writeln!(
                out,
                "    {}",
                t!("show the rocket driver, /dev/accel and charsiu")
            );
        }
        Action::SysfsWrite { path, value } => {
            let _ = writeln!(out, "    {}", t!("write {value} to {path}", value, path));
        }
    }
}

/// Quote arguments the way a shell user would type them.
pub fn shell_join(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c))
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn apply(root: &Root, exec: &mut dyn Executor, stamp: &str, action: &Action) -> Result<()> {
    match action {
        Action::Backup { path } => backup(root, stamp, path),
        Action::WriteFile { path, content } => write_file(root, path, content),
        Action::Run { argv } => exec.run(argv),
        Action::Shell { script, .. } => {
            exec.run(&["bash".to_string(), "-c".to_string(), script.clone()])
        }
        Action::PointAtNewRoot { partition, mount } => {
            let out = exec.capture(&[
                "blkid".into(),
                "-s".into(),
                "UUID".into(),
                "-o".into(),
                "value".into(),
                partition.clone(),
            ])?;
            let uuid = out.trim();
            if uuid.is_empty() {
                bail!(t!("{partition} has no filesystem UUID", partition));
            }
            let fstab_path = format!("{mount}/etc/fstab");
            let fstab = root.read(&fstab_path)?;
            write_file(root, &fstab_path, &set_fstab_root(&fstab, uuid))?;
            let env_path = format!("{mount}/boot/armbianEnv.txt");
            let mut env = BootEnv::parse(&root.read(&env_path)?);
            env.set("rootdev", &format!("UUID={uuid}"));
            env.set("rootfstype", "ext4");
            write_file(root, &env_path, &env.render())
        }
        Action::VerifyTarget { mount } => verify_target(root, exec, mount),
        Action::VerifyKernel { suffix } => crate::kernel::verify_installed(root, suffix),
        Action::SavePackage {
            name, version, dir, ..
        } => {
            let f = crate::repack::save(root, exec, name, version, dir)?;
            say(t!("    saved: {f}", f));
            Ok(())
        }
        Action::PruneSaved { keep } => crate::repack::prune(root, keep),
        Action::RestoreBackup { path } => {
            let copy = format!("{}/{stamp}{path}", crate::BACKUP_DIR);
            let content = root
                .read(&copy)
                .with_context(|| t!("no backup of {path} from this run", path))?;
            write_file(root, path, &content)?;
            say(t!("    restored {path} from {copy}", path, copy));
            Ok(())
        }
        Action::NpuStatus => {
            crate::npu::report(root, exec);
            Ok(())
        }
        Action::SysfsWrite { path, value } => fs::write(root.path(path), value)
            .with_context(|| t!("cannot write {value} to {path}", value, path)),
        Action::ReportBoot => {
            for l in ["/boot/Image", "/boot/dtb", "/boot/uInitrd"] {
                let t = root
                    .read_link(l)
                    .unwrap_or_else(|| tr!("(missing or not a link)"));
                say(&format!("    {l} -> {t}"));
            }
            Ok(())
        }
    }
}

fn backup(root: &Root, stamp: &str, path: &str) -> Result<()> {
    let src = root.path(path);
    if !src.exists() {
        return Ok(());
    }
    let copy = format!("{}/{stamp}{path}", crate::BACKUP_DIR);
    let dst = root.path(&copy);
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!(t!("{path} has no parent directory", path = copy)))?;
    fs::create_dir_all(parent)
        .with_context(|| t!("cannot create {path}", path = parent.display()))?;
    let content = fs::read(&src).with_context(|| t!("cannot read {path}", path))?;
    let mut f = new_file(&dst, 0o600).with_context(|| t!("cannot create {path}", path = copy))?;
    f.write_all(&content)
        .and_then(|_| f.sync_all())
        .with_context(|| t!("cannot write {path}", path = copy))?;
    sync_dir(parent);
    say(t!("    backup: {copy}", copy));
    Ok(())
}

/// Create a file that does not exist yet. Never opens an existing file and
/// never follows a symbolic link.
fn new_file(path: &Path, mode: u32) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Replace a file durably: write a new temporary file in the same
/// directory, flush it to disk, rename it over the file, flush the
/// directory. A crash leaves either the old or the new file. Keeps the mode
/// of an existing file.
pub fn write_file(root: &Root, path: &str, content: &str) -> Result<()> {
    let dst = root.path(path);
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!(t!("{path} has no parent directory", path)))?;
    fs::create_dir_all(parent)
        .with_context(|| t!("cannot create {path}", path = parent.display()))?;
    let tmp = parent.join(format!(
        ".{}.hwtool-new",
        dst.file_name().unwrap_or_default().to_string_lossy()
    ));
    // A leftover from an interrupted run (removing a link removes the link).
    let _ = fs::remove_file(&tmp);
    let mode = fs::symlink_metadata(&dst)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    let mut f =
        new_file(&tmp, mode).with_context(|| t!("cannot create {path}", path = tmp.display()))?;
    f.write_all(content.as_bytes())
        .and_then(|_| f.sync_all())
        .with_context(|| t!("cannot write {path}", path = tmp.display()))?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    drop(f);
    fs::rename(&tmp, &dst).with_context(|| t!("cannot replace {path}", path))?;
    sync_dir(parent);
    Ok(())
}

fn sync_dir(dir: &Path) {
    if let Ok(f) = fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Replace the device of the `/` entry in an fstab with `UUID=<uuid>`.
/// Other lines are kept as they are.
pub fn set_fstab_root(fstab: &str, uuid: &str) -> String {
    let mut out = String::new();
    let mut found = false;
    for line in fstab.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if !line.trim_start().starts_with('#') && fields.len() >= 2 && fields[1] == "/" && !found {
            found = true;
            let rest = &fields[1..];
            let _ = writeln!(out, "UUID={uuid} {}", rest.join(" "));
        } else {
            let _ = writeln!(out, "{line}");
        }
    }
    if !found {
        let _ = writeln!(out, "UUID={uuid} / ext4 defaults,errors=remount-ro 0 1");
    }
    out
}

fn verify_target(root: &Root, exec: &mut dyn Executor, mount: &str) -> Result<()> {
    let boot = format!("{mount}/boot");
    let names = root.list_dir(&boot);
    let kernel = names
        .iter()
        .any(|n| n == "Image" || n.starts_with("vmlinuz-") || n.starts_with("Image-"));
    let script = names.iter().any(|n| n == "boot.scr");
    if !kernel || !script {
        bail!(t!(
            "{boot} cannot boot: kernel image found: {kernel}, boot.scr found: {script}",
            boot,
            kernel = yes_no(kernel),
            script = yes_no(script)
        ));
    }
    let fstab = root.read(&format!("{mount}/etc/fstab"))?;
    for line in fstab.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(uuid) = line
            .split_whitespace()
            .next()
            .and_then(|f| f.strip_prefix("UUID="))
        {
            exec.capture(&["blkid".into(), "-U".into(), uuid.to_string()])
                .with_context(|| t!("fstab names UUID={uuid}, which no device has", uuid))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fstab_root_is_replaced() {
        let fstab = "UUID=old / ext4 defaults,errors=remount-ro 0 1\ntmpfs /tmp tmpfs defaults,nosuid 0 0\n";
        let out = set_fstab_root(fstab, "new");
        assert_eq!(
            out,
            "UUID=new / ext4 defaults,errors=remount-ro 0 1\ntmpfs /tmp tmpfs defaults,nosuid 0 0\n"
        );
    }

    #[test]
    fn stamps_are_masked() {
        assert_eq!(
            mask_stamps("a /x/20261111T041751Z-2/y 20261111T041751Z. 2026"),
            "a /x/<time>/y <time>. 2026"
        );
    }

    #[test]
    fn shell_join_quotes() {
        let argv: Vec<String> = ["dd", "if=a b", "of=/dev/x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(shell_join(&argv), "dd 'if=a b' of=/dev/x");
    }
}

/// UTC time as `YYYYMMDDTHHMMSSZ`, for backup directory names and history.
pub fn utc_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    stamp_from_unix(secs)
}

pub fn stamp_from_unix(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

#[cfg(test)]
mod stamp_tests {
    #[test]
    fn stamp() {
        assert_eq!(super::stamp_from_unix(0), "19700101T000000Z");
        assert_eq!(super::stamp_from_unix(1_794_408_000), "20261111T144000Z");
    }
}
