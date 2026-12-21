// SPDX-License-Identifier: GPL-2.0-only
//! bootcmd - the BC-250 fleet kernel command line, applied to the bootloader.
//!
//! README step 3 ("Arm the fleet kernel command line") used to be a manual
//! `sed` that REPLACED the whole GRUB line - which on Alpine also wipes the
//! `modules=... rootfstype=...` the initramfs needs to find root. This module
//! MERGES the baseline instead: a baseline flag replaces any existing flag with
//! the same key, every other flag is kept. Previews unless --write; --write
//! backs the config file up first, then regenerates the bootloader config.
//!
//! Supported: GRUB (/etc/default/grub), Alpine extlinux
//! (/etc/update-extlinux.conf), Limine (/etc/default/limine, CachyOS).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

/// Fleet baseline (README step 3, minus CachyOS-only `nvme_load=YES splash`).
/// Without it the PSP rejects firmware loads and most patch features read
/// dead; ttm.* gives the GPU ~13.7 GiB of the 16 GiB UMA.
pub const BASELINE: &[&str] = &[
    "nowatchdog",
    "loglevel=3",
    "amdgpu.ppfeaturemask=0xfff77ef7",
    "amdgpu.noretry=0",
    "amdgpu.gpu_recovery=1",
    "amdgpu.sched_hw_submission=2",
    "ttm.pages_limit=3588867",
    "ttm.page_pool_size=3588867",
    "iommu=pt",
    "amd_iommu=on",
    "amdgpu.bc250_flush_by_runlist=1",
    "amdgpu.bc250_sdma_fw=navi12",
];

/// Opt-in only: a throughput choice for dedicated inference boxes, not a
/// liberation requirement.
pub const MITIGATIONS_OFF: &str = "mitigations=off";

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Bootloader {
    Grub,
    Extlinux,
    Limine,
}

impl Bootloader {
    fn config(self) -> &'static str {
        match self {
            Bootloader::Grub => "/etc/default/grub",
            Bootloader::Extlinux => "/etc/update-extlinux.conf",
            Bootloader::Limine => "/etc/default/limine",
        }
    }

    /// The variable holding the default kernel command line.
    fn key(self) -> &'static str {
        match self {
            Bootloader::Grub => "GRUB_CMDLINE_LINUX_DEFAULT",
            Bootloader::Extlinux => "default_kernel_opts",
            Bootloader::Limine => "KERNEL_CMDLINE[default]",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Bootloader::Grub => "GRUB",
            Bootloader::Extlinux => "extlinux",
            Bootloader::Limine => "Limine",
        }
    }

    /// Regenerate the real boot config from the edited defaults file.
    fn regen(self) -> Result<()> {
        let (cmd, args): (&str, Vec<String>) = match self {
            Bootloader::Grub => {
                let cfg = ["/boot/grub/grub.cfg", "/boot/grub2/grub.cfg"]
                    .iter()
                    .find(|p| Path::new(p).exists())
                    .copied()
                    .unwrap_or("/boot/grub/grub.cfg");
                ("grub-mkconfig", vec!["-o".into(), cfg.into()])
            }
            Bootloader::Extlinux => ("update-extlinux", vec![]),
            Bootloader::Limine => ("limine-mkinitcpio", vec![]),
        };
        let st = Command::new(cmd)
            .args(&args)
            .status()
            .with_context(|| format!("run {cmd} (is it installed?)"))?;
        if !st.success() {
            bail!("{cmd} failed ({st})");
        }
        Ok(())
    }
}

/// The key of a kernel parameter: `a.b=c` -> `a.b`, `quiet` -> `quiet`.
fn param_key(tok: &str) -> &str {
    tok.split_once('=').map(|(k, _)| k).unwrap_or(tok)
}

/// The flags to apply: the baseline, plus mitigations=off if asked.
pub fn wanted(mitigations_off: bool) -> Vec<&'static str> {
    let mut w = BASELINE.to_vec();
    if mitigations_off {
        w.push(MITIGATIONS_OFF);
    }
    w
}

/// Merge `wanted` into an existing command line: a wanted flag replaces every
/// existing flag with the same key (in place of the first one); all other
/// flags keep their order; wanted flags not present are appended.
pub fn merge(existing: &str, wanted: &[&str]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut placed: Vec<&str> = Vec::new();
    for tok in existing.split_whitespace() {
        match wanted.iter().find(|w| param_key(w) == param_key(tok)) {
            Some(w) if placed.contains(w) => {} // duplicate key: drop
            Some(w) => {
                out.push(w.to_string());
                placed.push(w);
            }
            None => out.push(tok.to_string()),
        }
    }
    for w in wanted {
        if !placed.contains(w) {
            out.push(w.to_string());
        }
    }
    out.join(" ")
}

/// Per wanted flag: is it present (exact) in `cmdline`? Returns the misses,
/// each with what is there instead (if a different value is set).
pub fn missing(cmdline: &str, wanted: &[&str]) -> Vec<(String, Option<String>)> {
    let toks: Vec<&str> = cmdline.split_whitespace().collect();
    wanted
        .iter()
        .filter(|w| !toks.contains(w))
        .map(|w| {
            let other = toks
                .iter()
                .find(|t| param_key(t) == param_key(w))
                .map(|t| t.to_string());
            (w.to_string(), other)
        })
        .collect()
}

/// Find `KEY=value` (value optionally quoted) on a non-comment line.
/// Returns (line index, unquoted value).
fn find_assignment(text: &str, key: &str) -> Option<(usize, String)> {
    text.lines().enumerate().find_map(|(i, l)| {
        let t = l.trim_start();
        if t.starts_with('#') {
            return None;
        }
        let rest = t.strip_prefix(key)?.trim_start().strip_prefix('=')?;
        let v = rest.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
            .unwrap_or(v);
        Some((i, v.to_string()))
    })
}

/// Rewrite the config text so `key` holds `value` (double-quoted). Replaces
/// the existing assignment line, or appends one.
pub fn set_assignment(text: &str, key: &str, value: &str) -> String {
    let line = format!("{key}=\"{value}\"");
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    match find_assignment(text, key) {
        Some((i, _)) => lines[i] = line,
        None => lines.push(line),
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Bootloaders whose defaults file exists here.
fn present() -> Vec<Bootloader> {
    [Bootloader::Grub, Bootloader::Extlinux, Bootloader::Limine]
        .into_iter()
        .filter(|b| Path::new(b.config()).is_file())
        .collect()
}

/// Pick the bootloader to edit. Pure, for tests: `found` = present configs,
/// `efi` = booted via UEFI.
pub fn choose(found: &[Bootloader], efi: bool, forced: Option<Bootloader>) -> Result<Bootloader> {
    if let Some(b) = forced {
        if found.contains(&b) {
            return Ok(b);
        }
        bail!("--bootloader {}: {} not found", b.name(), b.config());
    }
    match found {
        [] => bail!(
            "no supported bootloader config found (GRUB /etc/default/grub, extlinux \
			 /etc/update-extlinux.conf, Limine /etc/default/limine)"
        ),
        [one] => Ok(*one),
        many => {
            // A UEFI box with GRUB installed boots GRUB; a leftover syslinux
            // update-extlinux.conf (Alpine pulls syslinux in) is not in use.
            if efi && many.contains(&Bootloader::Grub) && !many.contains(&Bootloader::Limine) {
                return Ok(Bootloader::Grub);
            }
            let names: Vec<&str> = many.iter().map(|b| b.name()).collect();
            bail!(
                "several bootloader configs found ({}) - pick one with --bootloader",
                names.join(", ")
            )
        }
    }
}

fn detect(forced: Option<Bootloader>) -> Result<Bootloader> {
    choose(&present(), Path::new("/sys/firmware/efi").exists(), forced)
}

fn proc_cmdline() -> String {
    fs::read_to_string("/proc/cmdline").unwrap_or_default()
}

fn print_missing(label: &str, line: &str, want: &[&str]) -> bool {
    let miss = missing(line, want);
    if miss.is_empty() {
        println!("  {label}: all {} baseline flags present", want.len());
        return true;
    }
    println!(
        "  {label}: {} of {} baseline flags missing:",
        miss.len(),
        want.len()
    );
    for (w, other) in &miss {
        match other {
            Some(o) => println!("      {w:<36} (has {o})"),
            None => println!("      {w}"),
        }
    }
    false
}

/// `apu cmdline status` - read-only.
pub fn status(mitigations_off: bool, forced: Option<Bootloader>) -> Result<()> {
    let want = wanted(mitigations_off);
    println!(
        "BC-250 kernel command line baseline{}:",
        if mitigations_off {
            " (+ mitigations=off)"
        } else {
            ""
        }
    );
    let live_ok = print_missing("running kernel (/proc/cmdline)", &proc_cmdline(), &want);
    match detect(forced) {
        Ok(b) => {
            let text = fs::read_to_string(b.config()).unwrap_or_default();
            let cur = find_assignment(&text, b.key())
                .map(|(_, v)| v)
                .unwrap_or_default();
            let cfg_ok = print_missing(
                &format!("{} config ({})", b.name(), b.config()),
                &cur,
                &want,
            );
            if cfg_ok && !live_ok {
                println!("  -> configured; takes effect on the next reboot");
            } else if !cfg_ok {
                println!("  -> run `arieltune apu cmdline apply` to preview the merge (--write to apply)");
            }
        }
        Err(e) => println!("  bootloader: {e}"),
    }
    Ok(())
}

/// `apu cmdline apply` - preview, or with `write` back up + edit + regenerate.
pub fn apply(write: bool, mitigations_off: bool, forced: Option<Bootloader>) -> Result<()> {
    let b = detect(forced)?;
    let path = Path::new(b.config());
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let cur = find_assignment(&text, b.key())
        .map(|(_, v)| v)
        .unwrap_or_default();
    let new = merge(&cur, &wanted(mitigations_off));
    println!("bootloader: {} ({})", b.name(), b.config());
    println!("  current: {}=\"{cur}\"", b.key());
    println!("  merged:  {}=\"{new}\"", b.key());
    if new == cur {
        println!("already up to date - nothing to do");
        return Ok(());
    }
    if !write {
        println!("(preview only - re-run with --write to back up, apply and regenerate)");
        return Ok(());
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = PathBuf::from(format!("{}.bak-arieltune-{ts}", path.display()));
    fs::copy(path, &backup).with_context(|| format!("back up {} (need root)", path.display()))?;
    fs::write(path, set_assignment(&text, b.key(), &new))
        .with_context(|| format!("write {}", path.display()))?;
    println!("backed up to {}", backup.display());
    println!("regenerating {} config...", b.name());
    b.regen()?;
    println!("done - reboot to apply, then `arieltune apu cmdline status`");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_keeps_foreign_flags_and_replaces_same_key() {
        let alpine = "modules=sd-mod,usb-storage,ext4 quiet rootfstype=ext4 loglevel=7 amdgpu.ppfeaturemask=0x1";
        let m = merge(alpine, &wanted(false));
        // Alpine's initramfs flags survive, in place.
        assert!(
            m.starts_with("modules=sd-mod,usb-storage,ext4 quiet rootfstype=ext4 "),
            "{m}"
        );
        // Same key -> replaced in place, not duplicated.
        assert!(m.contains("loglevel=3") && !m.contains("loglevel=7"), "{m}");
        assert_eq!(m.matches("amdgpu.ppfeaturemask=").count(), 1, "{m}");
        assert!(m.contains("amdgpu.ppfeaturemask=0xfff77ef7"));
        assert!(!m.contains("mitigations=off"));
        // Idempotent.
        assert_eq!(merge(&m, &wanted(false)), m);
    }

    #[test]
    fn mitigations_off_is_opt_in() {
        assert!(merge("", &wanted(true)).ends_with(" mitigations=off"));
        assert!(missing("", &wanted(false))
            .iter()
            .all(|(w, _)| w != "mitigations=off"));
    }

    #[test]
    fn missing_reports_wrong_values() {
        let m = missing(
            "loglevel=7 nowatchdog",
            &["loglevel=3", "nowatchdog", "iommu=pt"],
        );
        assert_eq!(
            m,
            vec![
                ("loglevel=3".into(), Some("loglevel=7".into())),
                ("iommu=pt".into(), None)
            ]
        );
    }

    #[test]
    fn assignment_rewrite_grub_and_limine() {
        let grub = "# comment GRUB_CMDLINE_LINUX_DEFAULT=\"no\"\nGRUB_TIMEOUT=2\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n";
        assert_eq!(
            find_assignment(grub, "GRUB_CMDLINE_LINUX_DEFAULT").unwrap(),
            (2, "quiet splash".into())
        );
        let out = set_assignment(grub, "GRUB_CMDLINE_LINUX_DEFAULT", "quiet x=1");
        assert!(out.contains("\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet x=1\"\n"));
        assert!(out.starts_with("# comment GRUB_CMDLINE_LINUX_DEFAULT=\"no\"\nGRUB_TIMEOUT=2\n"));

        let limine = "KERNEL_CMDLINE[default]+=\"quiet\"\nKERNEL_CMDLINE[default]='a b'\n";
        // `+=` is not a plain assignment of this key; the '=' form is.
        assert_eq!(
            find_assignment(limine, "KERNEL_CMDLINE[default]").unwrap(),
            (1, "a b".into())
        );

        let ext = "overwrite=1\ndefault_kernel_opts=\"quiet\"\n";
        assert_eq!(
            find_assignment(ext, "default_kernel_opts").unwrap().1,
            "quiet"
        );
        // Missing key -> appended.
        assert!(set_assignment("x=1\n", "default_kernel_opts", "q")
            .ends_with("default_kernel_opts=\"q\"\n"));
    }

    #[test]
    fn bootloader_choice() {
        use Bootloader::*;
        assert_eq!(choose(&[Grub], false, None).unwrap(), Grub);
        // belicose: UEFI GRUB + leftover syslinux config -> GRUB.
        assert_eq!(choose(&[Grub, Extlinux], true, None).unwrap(), Grub);
        assert!(choose(&[Grub, Extlinux], false, None).is_err());
        assert_eq!(
            choose(&[Grub, Extlinux], false, Some(Extlinux)).unwrap(),
            Extlinux
        );
        assert!(choose(&[Grub], true, Some(Limine)).is_err());
        assert!(choose(&[], true, None).is_err());
    }
}
