# Changelog

## Unreleased

- Simplified Chinese. hwtool (its output, plans, errors and `--help`) and
  the GTK app follow the locale with gettext: with `LANG=zh_CN.UTF-8` they
  are in Chinese, otherwise in English. The translations are installed as
  `/usr/share/locale/zh_CN/LC_MESSAGES/hwtool.mo` (roxora-hwtool) and
  `hwtool-gtk.mo` (roxora-hwtool-gtk); the desktop file, the AppStream
  metainfo and the polkit action have Chinese entries. The log in
  /var/log/hwtool, the plan's fingerprint, the JSON of `--json` and
  `--progress-json`, command and option names stay in English. See
  "Languages" in docs/how-it-works.md.
- CI checks that every message is translated and that the `.po` files
  compile, that both packages ship their `.mo` file, that hwtool prints
  Chinese with `LANG=zh_CN.UTF-8` and English with `LANG=C.UTF-8`, and
  saves the app's screenshots in Chinese too.

## 0.4.0

From this version on the tag decides: vX.Y.Z publishes a normal release,
a tag with a suffix (v0.5.0-beta.1) a beta.

- The GTK app shows how a change is going. After the confirmation a dialog
  lists the plan's steps (waiting, running, done, failed), a progress bar
  for the whole change, the last line of output and, behind Output, all of
  it. Package installs and removals (apt), copying the system to another
  device (rsync) and writing U-Boot to SPI flash (flashcp) move the bar
  within their step. At the end it says Done and whether to reboot, or
  which step failed and why, and names the log file.
- `--progress-json` on every command that changes something: the progress
  of the run as one JSON object per line on standard output (plan, step,
  progress, cleanup, log, done), for programs such as the GTK app. Without
  it the output is unchanged. See "Progress events" in
  docs/how-it-works.md.
- Fix: `interfaces enable` for SPI made no `/dev/spidev*` on the edge
  kernel. The overlays named the spidev nodes `rockchip,spidev`, which the
  edge kernel's spidev driver does not match; they now name
  `armbian,spi-dev` first. Found on a ROCK 4D in the hardware test (D16).

## 0.3.0

A pre-release: not yet tested on hardware.

- PWM fan control: `hwtool fan enable` adds a fan on the board's fan
  connector (ROCK 4D, CM5-IO) or a header PWM pin, driven by the kernel from
  a temperature curve; `fan disable` removes it; `fan set` and `fan auto`
  test it. The GTK app's Devices page has a Fan Control section.

## 0.2.0

A pre-release: not yet tested on hardware.

- UEFI images (`generic-rk3576-uefi`): hwtool recognises them. `hwtool info`
  and the new `hwtool uefi status` show the UEFI firmware, the SoC and
  whether the device tree is the firmware's own or one of the DTB overrides
  on the EFI system partition. Overlays, pin header interfaces, boot
  options, the U-Boot commands, the kernel branch switch and moving the
  system say why they are not available there. The GTK app shows the
  firmware on the Board and Boot pages.
- `hwtool swap off` also stops cloud-init from making the swap file again
  (`/etc/cloud/cloud.cfg.d/99-zz-hwtool-swap.cfg`); `hwtool swap set`
  removes that file.
- The About dialog credits the icon's designers.
- The GTK app's Memory page has its own icon.

## 0.1.0

First version, a pre-release: not yet tested on hardware.

- Device tree overlays: list, enable and disable the board's overlays, and
  add or remove your own from a `.dts` or `.dtso` file.
- Pin header: I2C, SPI (with spidev), UART, PWM and 1-Wire on the 40-pin
  header of the Radxa ROCK 4D and the ArmSoM CM5-IO, checked against the
  boards' device trees; functions that share pins are refused together.
- Kernel branch: switch between `edge` and `vendor` and go back, with the
  replaced packages saved for the way back; install or remove the kernel
  headers; hold the kernel packages.
- Boot: the boot options `boot.scr` reads; write U-Boot to SPI flash, SD or
  eMMC; the U-Boot version on each boot device compared with the package,
  and an update; U-Boot's boot order on the ROCK 4D; move the running
  system to eMMC, NVMe or a USB drive.
- CPU frequency per cluster, LED triggers, temperatures and fans, the Wi-Fi
  country, the swap file and `vm.swappiness`.
- NPU: whether it can run charsiu, and installing or removing charsiu
  (RK3576 only).
- Every change shows its plan first, works with `--dry-run`, asks before it
  runs, backs up the files it changes and writes a log.
- Two Debian packages for arm64: `roxora-hwtool` (command line) and
  `roxora-hwtool-gtk` (GTK app, which asks for the administrator password
  through polkit).
