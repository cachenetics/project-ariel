// SPDX-License-Identifier: GPL-2.0-only
//! Make TUI/CLI settings survive reboots via init-system units that re-apply the
//! saved config at boot. aputune already runs as root (SMU/SMN access), so it
//! writes the unit files and drives the init system directly.
//!
//! Each tunable domain persists its own config file and has a boot unit that
//! re-applies it:
//!
//! * CPU OC  -> /var/lib/aputune/cpu.json   (arieltune-cpu-oc.service)
//! * CU route-> /var/lib/aputune/route.json (arieltune-route.service; also used
//!  by the existing hand-installed unit)
//!
//! GPU power (manual pin / governor / autosleep / released) persists via
//! dpm::PowerConfig + ONE always-enabled unit (arieltune-gpu.service) whose
//! `gpu apply-boot` dispatches on power.json — see the GPU section below. Units
//! generated here shell out to `/usr/local/bin/arieltune apu <...>` (the suite
//! binary + the `apu` tab's CLI), not the old standalone `aputune`.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{ensure, Context, Result};

const GPU_UNIT_OPENRC_SCRIPT: &str = include_str!("../alpine-patch-script/arieltune_gpu");

fn gpu_unit_openrc_script() -> &'static str {
    GPU_UNIT_OPENRC_SCRIPT
}

// ---------------------------------------------------------------------------+
// Init-system detection                                                     |
// +-------------------------------------------------------------------------+
//
// Detects systemd (systemctl) or OpenRC (rc-update / rc-service) at first call
// and caches the result.  All subsequent operations dispatch to the correct
// backend.
//
// Detection order:
//  1. /run/systemd/system — presence indicates systemd is running
//  2. /etc/init.d — presence indicates OpenRC
//  3. fall back to systemd (most common default)
//

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitSystem {
    Systemd,
    OpenRc,
}

impl InitSystem {
    /// Detect the running init system.  Caches result via OnceLock.
    pub fn detect() -> Self {
        let _ = DETECTOR.get_or_init(detect_inner);
        DETECTOR.get().copied().unwrap_or(InitSystem::Systemd)
    }
}

static DETECTOR: OnceLock<InitSystem> = OnceLock::new();

/// Strip the '.service' suffix that systemd units use but OpenRC
/// init scripts don't — rc-update add 'foo.service' looks for
/// /etc/init.d/foo.service which doesn't exist. rc-update wants just 'foo'.
#[allow(dead_code)]
fn strip_rc_unit(name: &str) -> &str {
    name.strip_suffix(".service").unwrap_or(name)
}

fn detect_inner() -> InitSystem {
    if Path::new("/run/systemd/system").exists() {
        InitSystem::Systemd
    } else if Path::new("/etc/runlevels").exists() {
        // /etc/runlevels is OpenRC-specific; /etc/init.d alone is not a reliable
        // indicator (systemd hosts sometimes have a legacy init.d directory).
        InitSystem::OpenRc
    } else if Path::new("/etc/init.d").exists() {
        InitSystem::OpenRc
    } else {
        InitSystem::Systemd
    }
}

const UNIT_DIR: &str = "/etc/systemd/system";

fn systemctl(args: &[&str]) -> Result<()> {
    // Silence stdout/stderr: systemctl's "Created symlink"/"Removed"/"Failed to
    // disable" chatter would otherwise splatter onto the ratatui TUI screen.
    let st = Command::new("systemctl")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("run systemctl {args:?}"))?;
    ensure!(st.success(), "systemctl {:?} failed ({st})", args);
    Ok(())
}

fn rc_service(args: &[&str]) -> Result<()> {
    let st = Command::new("rc-service")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("run rc-service {args:?}"))?;
    // rc-service returns 0 for success, 1 if service not found, 2 for others
    ensure!(st.success(), "rc-service {:?} failed ({st})", args);
    Ok(())
}

fn rc_update(args: &[&str]) -> Result<()> {
    let st = Command::new("rc-update")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("run rc-update {args:?}"))?;
    ensure!(st.success(), "rc-update {:?} failed ({st})", args);
    Ok(())
}

/// Run the correct init-system command for a unit operation.
/// Maps both systemd and OpenRC actions transparently.
fn init_op(action: &str, unit: &str) -> Result<()> {
    let isys = InitSystem::detect();
    match isys {
        InitSystem::Systemd => match action {
            "daemon-reload" => systemctl(&["daemon-reload"]),
            "enable" => systemctl(&["enable", unit]),
            "disable" => systemctl(&["disable", unit]),
            "start" => systemctl(&["start", unit]),
            "stop" => systemctl(&["stop", unit]),
            "restart" => systemctl(&["restart", unit]),
            "is-enabled" => {
                // Handled by dedicated `enabled()` below
                Ok(())
            }
            "is-active" => {
                // Handled by dedicated `gpu_unit_active()` below
                Ok(())
            }
            _ => systemctl(&[action, unit]),
        },
        InitSystem::OpenRc => {
            let rc = strip_rc_unit(unit);
            match action {
                "daemon-reload" => {
                    // OpenRC has no daemon-reload concept; it's a no-op
                    Ok(())
                }
                "enable" => rc_update(&["add", rc, "default"]),
                "disable" => rc_update(&["del", rc, "default"]),
                "start" => rc_service(&[rc, "start"]),
                "stop" => rc_service(&[rc, "stop"]),
                "restart" => rc_service(&[rc, "restart"]),
                "is-enabled" => {
                    // OpenRC: check /etc/runlevels/
                    let _ = unit; // Handled by dedicated `enabled()` below
                    Ok(())
                }
                "is-active" => {
                    // OpenRC: rc-service status returns 0 if running
                    let _ = unit; // Handled by dedicated `gpu_unit_active()` below
                    Ok(())
                }
                _ => rc_service(&[rc, action]),
            }
        }
    }
}

/// Append a one-line audit record of a GPU power-mode transition to
/// /var/lib/aputune/transitions.log. aputune silences all init-system chatter (so
/// it doesn't splatter the TUI), which also means its own mode changes leave no
/// trace — this restores one. Best-effort; never fails the caller.
pub fn log_transition(action: &str) {
    use std::io::Write;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/var/lib/aputune/transitions.log")
    {
        let _ = writeln!(f, "{ts} {action}");
    }
}

/// Install (write + daemon-reload + enable) a boot unit. Idempotent.
pub(crate) fn install_enable(unit: &str, body: &str) -> Result<()> {
    let isys = InitSystem::detect();
    match isys {
        InitSystem::OpenRc => {
            let rc = strip_rc_unit(unit);
            let path = format!("/etc/init.d/{rc}");
            // GPU power unit: ship the pre-built OpenRC script (avoids embed issues).
            let script = if unit == GPU_UNIT {
                gpu_unit_openrc_script()
            } else {
                &generate_openrc_script(unit, body)
            };
            std::fs::write(&path, script).with_context(|| format!("write {path} (need root)"))?;
            let perm = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&path, perm)?;
            init_op("enable", rc)?;
        }
        InitSystem::Systemd => {
            let path = format!("{UNIT_DIR}/{unit}");
            std::fs::write(&path, body).with_context(|| format!("write {path} (need root)"))?;
            let perm = std::os::unix::fs::PermissionsExt::from_mode(0o644);
            std::fs::set_permissions(&path, perm)?;
            init_op("daemon-reload", "")?;
            init_op("enable", unit)?;
        }
    }
    Ok(())
}

/// Generate an OpenRC init script from a systemd unit body. Used for the
/// oneshot re-apply units (CPU OC, CU route); the GPU unit ships its own script
/// (`alpine-patch-script/arieltune_gpu`).
///
/// systemd runs these after boot without holding anything up, and their
/// `ExecStartPre=sleep N` is a boot-settle delay. To keep both, the settle +
/// command run as one detached job (`sleep N && cmd`) logged to
/// /var/log/<svc>.log, so the boot is not stalled for the settle time.
/// A long-running (non-oneshot) unit is supervised by start-stop-daemon with
/// a pidfile and a matching stop().
fn generate_openrc_script(unit_name: &str, body: &str) -> String {
    let field = |key: &str| -> Vec<&str> {
        body.lines()
            .filter_map(|l| l.trim().strip_prefix(key))
            .collect()
    };
    let exec_start = field("ExecStart=").first().copied().unwrap_or("true");
    let svc = strip_rc_unit(unit_name);
    let is_oneshot = body.lines().any(|l| l.trim() == "Type=oneshot");
    // Keep only the settle sleeps; anything else in ExecStartPre is chained too.
    let pre: Vec<&str> = field("ExecStartPre=");

    let mut out = "#!/sbin/openrc-run\n\n".to_string();
    out.push_str(&format!(
        "# AUTO-GENERATED by arieltune ({unit_name}, OpenRC port).\n"
    ));
    out.push_str("# `arieltune apu` manages this - do not edit manually.\n\n");
    out.push_str(&format!("description=\"arieltune {svc}\"\n"));
    out.push_str(&format!("logfile=\"/var/log/{svc}.log\"\n"));
    out.push_str(&format!("job_pid=\"/run/{svc}.pid\"\n\n"));
    out.push_str("depend() {\n\tneed localmount\n\tafter sshd\n}\n\n");

    let job = pre
        .iter()
        .copied()
        .chain(std::iter::once(exec_start))
        .collect::<Vec<_>>()
        .join(" && ");

    out.push_str("start() {\n");
    out.push_str(&format!("\tebegin \"Starting {svc}\"\n"));
    if is_oneshot {
        // Detached so the settle sleep doesn't stall the boot; status stays
        // "started" afterwards like RemainAfterExit=yes.
        // env -u RC_SVCNAME: don't register the job with OpenRC, or its
        // intended exit is reported as "crashed".
        out.push_str("\tenv -u RC_SVCNAME start-stop-daemon --start --background --make-pidfile --pidfile \"$job_pid\" \\\n");
        out.push_str("\t\t--stdout \"$logfile\" --stderr \"$logfile\" \\\n");
        out.push_str(&format!("\t\t--exec /bin/sh -- -c '{job}'\n"));
    } else {
        let (bin, args) = exec_start.split_once(' ').unwrap_or((exec_start, ""));
        out.push_str(
            "\tstart-stop-daemon --start --background --make-pidfile --pidfile \"$job_pid\" \\\n",
        );
        out.push_str("\t\t--stdout \"$logfile\" --stderr \"$logfile\" \\\n");
        out.push_str(&format!("\t\t--exec {bin} -- {args}\n"));
    }
    out.push_str("\teend $?\n}\n\n");
    out.push_str("stop() {\n");
    out.push_str(&format!("\tebegin \"Stopping {svc}\"\n"));
    out.push_str("\tif [ -f \"$job_pid\" ] && kill -0 \"$(cat \"$job_pid\")\" 2>/dev/null; then\n");
    out.push_str("\t\tstart-stop-daemon --stop --pidfile \"$job_pid\" --retry TERM/10/KILL/5\n");
    out.push_str("\tfi\n\trm -f \"$job_pid\"\n\teend 0\n}\n");
    out
}

/// Disable + remove a boot unit. Best-effort (never errors on a missing unit).
pub(crate) fn disable_remove(unit: &str) {
    let isys = InitSystem::detect();
    let _ = init_op("disable", unit);
    let path = match isys {
        InitSystem::Systemd => format!("{UNIT_DIR}/{unit}"),
        InitSystem::OpenRc => {
            let rc = strip_rc_unit(unit);
            format!("/etc/init.d/{rc}")
        }
    };
    let _ = std::fs::remove_file(path);
    let _ = init_op("daemon-reload", "");
}

/// Is `unit` installed (unit file or OpenRC script present)?
pub(crate) fn unit_installed(unit: &str) -> bool {
    match InitSystem::detect() {
        InitSystem::Systemd => Path::new(&format!("{UNIT_DIR}/{unit}")).exists(),
        InitSystem::OpenRc => Path::new(&format!("/etc/init.d/{}", strip_rc_unit(unit))).exists(),
    }
}

/// Reboot via the init system (systemctl reboot / OpenRC's reboot).
pub(crate) fn reboot_cmd() -> Command {
    match InitSystem::detect() {
        InitSystem::Systemd => {
            let mut c = Command::new("systemctl");
            c.arg("reboot");
            c
        }
        InitSystem::OpenRc => Command::new("/sbin/reboot"),
    }
}

pub(crate) fn enabled(unit: &str) -> bool {
    let isys = InitSystem::detect();
    match isys {
        InitSystem::Systemd => Command::new("systemctl")
            .args(["is-enabled", "--quiet", unit])
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
        InitSystem::OpenRc => {
            let rc = strip_rc_unit(unit);
            Path::new(&format!("/etc/runlevels/default/{rc}")).exists()
        }
    }
}

fn bin_path() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/usr/local/bin/arieltune".into())
}

// ---- CPU OC ----

pub const CPU_OC_UNIT: &str = "arieltune-cpu-oc.service";

fn cpu_oc_unit_text() -> String {
    let bin = bin_path();
    format!(
        "# AUTO-GENERATED by arieltune. Re-applies the persisted CPU OC (cpu.json) at\n\
		# boot via the SMU queue-3 mailbox. `arieltune apu cpu restore` removes it.\n\
		[Unit]\n\
		Description=arieltune CPU OC re-apply (SMU queue 3)\n\
		After=multi-user.target\n\
		\n\
		[Service]\n\
		Type=oneshot\n\
		RemainAfterExit=yes\n\
		# Boot-settle delay (see governor unit) before actuating the SMU.\n\
		ExecStartPre=/usr/bin/sleep 60\n\
		ExecStart={bin} apu cpu apply-saved\n\
		\n\
		[Install]\n\
		WantedBy=multi-user.target\n"
    )
}

/// Install + enable the CPU-OC re-apply service so the saved OC survives reboots.
pub fn enable_cpu_oc() -> Result<()> {
    install_enable(CPU_OC_UNIT, &cpu_oc_unit_text())
}

/// Remove the CPU-OC re-apply service.
pub fn disable_cpu_oc() {
    disable_remove(CPU_OC_UNIT)
}

pub fn cpu_oc_enabled() -> bool {
    enabled(CPU_OC_UNIT)
}

// ---- CU routing ----

pub const ROUTE_UNIT: &str = "arieltune-route.service";

fn route_unit_text() -> String {
    let bin = bin_path();
    format!(
        "# AUTO-GENERATED by arieltune. Re-applies the saved CU routing (route.json) at\n\
		# boot. `arieltune apu cu route-all` + removing the unit reverts.\n\
		[Unit]\n\
		Description=arieltune CU routing re-apply (umr)\n\
		After=multi-user.target\n\
		\n\
		[Service]\n\
		Type=oneshot\n\
		RemainAfterExit=yes\n\
		# The settle + verify-retry budget (sleep 30 + up to 8 tries x 8s + umr spawns)\n\
		# can exceed systemd's default 90s start timeout, which would kill the unit mid-\n\
		# retry and mark it failed before the budget is spent. Give it generous headroom.\n\
		TimeoutStartSec=300\n\
		# Short boot-settle before the first try; `route-load --boot` then verifies the\n\
		# route actually took and retries (the GPU may not be ready in the first seconds\n\
		# after boot, and the kernel default routing must be overridden). A failure here\n\
		# is real (the route did not stick) and shows in `journalctl -u arieltune-route`.\n\
		ExecStartPre=/usr/bin/sleep 30\n\
		ExecStart={bin} apu cu route-load --boot\n\
		\n\
		[Install]\n\
		WantedBy=multi-user.target\n"
    )
}

/// Install + enable the CU-routing re-apply service (used after a route-save).
pub fn enable_route() -> Result<()> {
    install_enable(ROUTE_UNIT, &route_unit_text())
}

pub fn disable_route() {
    disable_remove(ROUTE_UNIT)
}

pub fn route_enabled() -> bool {
    enabled(ROUTE_UNIT)
}

// ---- GPU power (ONE always-enabled unit, dispatched on power.json) ----
//
// Historically GPU power was three competing boot units (aputune-gpu-clock /
// aputune-gpu-governor / aputune-autosleep) that enabled/disabled each other on
// every mode change. That "unit A deleted / unit B enabled" drift class is how
// a heat-pin died. Now there is exactly ONE unit, always installed + enabled;
// `gpu apply-boot` reads power.json and enacts the persisted mode. Mode changes
// only edit power.json and restart this unit.

pub const GPU_UNIT: &str = "arieltune-gpu.service";

/// Competing GPU-power units the double-writer guard must detect -- ANY of these
/// being enabled means a second SMU clock writer could exist, so `apply-boot`
/// refuses to (re-)force the clock (`any_legacy_gpu_unit_enabled`). This list
/// spans BOTH eras so a half-migrated box is safe:
///  * the aputune pre-single-unit per-mode units (the original drift class);
///  * the OLD aputune single unit `aputune-gpu.service` -- the M5 rename
///   supersedes it, but if aputune is still installed alongside arieltune its
///   unit is a live second writer, so it MUST be caught here;
///  * the arieltune-era per-mode names -- never generated now, but kept in the
///   guard too so a future revision that splits the unit again can't sneak a
///   second writer past this check.
///
/// It deliberately does NOT include the current `GPU_UNIT` (`arieltune-gpu`),
/// which is always enabled -- listing it would make the guard always fire.
const LEGACY_GPU_UNITS: [&str; 7] = [
    // aputune pre-single-unit per-mode units
    "aputune-gpu-clock.service",
    "aputune-gpu-governor.service",
    "aputune-autosleep.service",
    // OLD aputune single unit (superseded by arieltune-gpu.service)
    "aputune-gpu.service",
    // arieltune-era per-mode names (never generated now; future-proofing)
    "arieltune-gpu-clock.service",
    "arieltune-gpu-governor.service",
    "arieltune-autosleep.service",
];

fn gpu_unit_text() -> String {
    let bin = bin_path();
    format!(
        "# AUTO-GENERATED by arieltune. THE one GPU power unit: `gpu apply-boot` reads\n\
		# power.json and enacts the persisted mode (manual pin / governor /\n\
		# autosleep / released). Mode changes edit power.json + restart this unit —\n\
		# it is never disabled.\n\
		[Unit]\n\
		Description=arieltune GPU power (manual pin or auto governor, per power.json)\n\
		After=multi-user.target\n\
		\n\
		[Service]\n\
		Type=simple\n\
		# The manual/released branches exit 0 once applied; RemainAfterExit keeps\n\
		# the unit active (exited) and Restart=on-failure won't restart an exit-0.\n\
		RemainAfterExit=yes\n\
		Restart=on-failure\n\
		RestartSec=5\n\
		# With Type=simple the start job completes immediately, so no start\n\
		# timeout gates the boot-settle wait inside apply-boot. TimeoutStartSec is\n\
		# kept as belt-and-braces for any future Type change (a finite timeout\n\
		# flapped the old Type=oneshot units without reaching steady state).\n\
		TimeoutStartSec=infinity\n\
		ExecStart={bin} apu gpu apply-boot\n\
		\n\
		[Install]\n\
		WantedBy=multi-user.target\n"
    )
}

/// Disable + delete the legacy per-mode GPU units (migration). Best-effort.
fn remove_legacy_units() {
    let isys = InitSystem::detect();
    for u in LEGACY_GPU_UNITS {
        let _ = init_op("disable", u);
        let path = match isys {
            InitSystem::Systemd => format!("{UNIT_DIR}/{u}"),
            InitSystem::OpenRc => {
                let rc = strip_rc_unit(u);
                format!("/etc/init.d/{rc}")
            }
        };
        let _ = std::fs::remove_file(path);
    }
    let _ = init_op("daemon-reload", "");
}

/// Install + enable the single GPU power unit, then migrate off the legacy
/// per-mode units. Idempotent; always rewrites the unit text so fixes propagate.
pub fn ensure_gpu_unit() -> Result<()> {
    install_enable(GPU_UNIT, &gpu_unit_text())?;
    remove_legacy_units();
    Ok(())
}

/// Make the persisted power.json mode authoritative: ensure the single unit is
/// installed + enabled, then restart it (the restart stops any running
/// governor/autosleep daemon and re-enacts the saved mode). Callers do the live
/// SMU action first for instant effect; this makes it stick.
pub fn apply_mode() -> Result<()> {
    ensure_gpu_unit()?;
    restart_gpu_unit();
    Ok(())
}

/// Restart the GPU power unit (re-enacts power.json). Best-effort.
pub fn restart_gpu_unit() {
    let _ = init_op("restart", GPU_UNIT);
}

/// Transiently stop GPU power management (e.g. to hard-pin the clock for a
/// benchmark) WITHOUT touching enablement or power.json — `start_gpu_unit`
/// resumes the persisted mode. Also stops any legacy unit still running on an
/// un-migrated host, so a bench never races a second SMU writer (wedge class).
pub fn stop_gpu_unit() {
    let _ = init_op("stop", GPU_UNIT);
    for u in LEGACY_GPU_UNITS {
        let _ = init_op("stop", u);
    }
}

/// Resume GPU power management after `stop_gpu_unit`: start the single unit
/// (apply-boot re-enacts the persisted mode — a manual pin comes back pinned).
/// On an un-migrated host, restart whichever legacy units are still enabled.
pub fn start_gpu_unit() {
    let _ = init_op("start", GPU_UNIT);
    for u in LEGACY_GPU_UNITS {
        if enabled(u) {
            let _ = init_op("start", u);
        }
    }
}

/// Restart the GPU unit only in AUTO mode (no manual pin) — used after a
/// governor tier/config edit so the running daemon rereads it. A manual pin is
/// left completely undisturbed (heat-safety: never churn a pinned clock).
pub fn reload_if_auto() {
    if crate::dpm::PowerConfig::load_or_default()
        .force_mhz
        .is_none()
    {
        restart_gpu_unit();
    }
}

/// Is the single GPU power unit installed (its file present)? Used by the
/// voltage paths to report honestly whether a saved Vid will re-apply at boot.
pub fn gpu_unit_installed() -> bool {
    let isys = InitSystem::detect();
    let path = match isys {
        InitSystem::Systemd => format!("{UNIT_DIR}/{GPU_UNIT}"),
        InitSystem::OpenRc => {
            let rc = strip_rc_unit(GPU_UNIT);
            format!("/etc/init.d/{rc}")
        }
    };
    Path::new(&path).exists()
}

/// Is ANY legacy GPU unit still enabled (un-migrated host)? This is the guard
/// apply-boot uses for BOTH the manual and auto branches — a legacy governor OR
/// autosleep unit is a competing SMU writer either way.
pub fn any_legacy_gpu_unit_enabled() -> bool {
    LEGACY_GPU_UNITS.iter().any(|u| enabled(u))
}

/// Pidfile the OpenRC GPU script writes for `gpu apply-boot`.
const GPU_DAEMON_PIDFILE: &str = "/run/arieltune-gpu.pid";

/// Does this power mode keep a resident daemon (governor / autosleep)? A manual
/// pin or the released mode applies once and exits.
fn wants_gpu_daemon(cfg: &crate::dpm::PowerConfig) -> bool {
    cfg.force_mhz.is_none()
        && matches!(
            cfg.auto_mode,
            crate::dpm::AutoMode::Governor | crate::dpm::AutoMode::Autosleep
        )
}

fn pid_alive(pidfile: &str) -> bool {
    std::fs::read_to_string(pidfile)
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok())
        .is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
}

/// Is the GPU power unit currently active (running or exited-held)? Used by the
/// TUI mode row to flag a power.json that CLAIMS governor while nothing runs.
pub fn gpu_unit_active() -> bool {
    let isys = InitSystem::detect();
    match isys {
        InitSystem::Systemd => Command::new("systemctl")
            .args(["is-active", "--quiet", GPU_UNIT])
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
        InitSystem::OpenRc => {
            let rc = strip_rc_unit(GPU_UNIT);
            let started = Command::new("rc-service")
                .args([rc, "status", "-q"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            // The OpenRC script stays "started" after a pin/released run exits
            // (RemainAfterExit), so a governor/autosleep daemon's liveness must
            // be checked from its pidfile.
            let cfg = crate::dpm::PowerConfig::load_or_default();
            started && (!wants_gpu_daemon(&cfg) || pid_alive(GPU_DAEMON_PIDFILE))
        }
    }
}

#[cfg(test)]
mod openrc_tests {
    use super::*;

    #[test]
    fn oneshot_keeps_settle_sleep_and_detaches() {
        let t = generate_openrc_script(CPU_OC_UNIT, &cpu_oc_unit_text());
        assert!(t.contains("-- -c '/usr/bin/sleep 60 && "), "{t}");
        assert!(t.contains("apu cpu apply-saved'"), "{t}");
        assert!(t.contains("--make-pidfile --pidfile \"$job_pid\""), "{t}");
        assert!(t.contains("stop() {"), "{t}");
        assert!(
            t.contains("env -u RC_SVCNAME start-stop-daemon --start"),
            "{t}"
        );
        // OpenRC's crash check keys off these globals: a detached oneshot that
        // exits 0 must not read as "crashed".
        assert!(
            !t.lines()
                .any(|l| l.starts_with("pidfile=") || l.starts_with("command=")),
            "{t}"
        );
    }

    #[test]
    fn route_unit_gets_its_own_service_name() {
        let t = generate_openrc_script(ROUTE_UNIT, &route_unit_text());
        assert!(
            t.contains("logfile=\"/var/log/arieltune-route.log\""),
            "{t}"
        );
        assert!(t.contains("sleep 30 && "), "{t}");
    }

    #[test]
    fn shipped_gpu_script_has_no_openrc_crash_globals() {
        let t = gpu_unit_openrc_script();
        assert!(!t
            .lines()
            .any(|l| l.starts_with("pidfile=") || l.starts_with("command=")));
        assert!(!t.contains("userstat"));
        assert!(t.contains("env -u RC_SVCNAME start-stop-daemon --start"));
        assert!(t.contains(GPU_DAEMON_PIDFILE));
    }

    #[test]
    fn daemon_expected_only_for_unpinned_auto_modes() {
        let mut c = crate::dpm::PowerConfig::load_or_default();
        c.force_mhz = None;
        c.auto_mode = crate::dpm::AutoMode::Governor;
        assert!(wants_gpu_daemon(&c));
        c.auto_mode = crate::dpm::AutoMode::Autosleep;
        assert!(wants_gpu_daemon(&c));
        c.auto_mode = crate::dpm::AutoMode::Released;
        assert!(!wants_gpu_daemon(&c));
        c.auto_mode = crate::dpm::AutoMode::Governor;
        c.force_mhz = Some(1500);
        assert!(!wants_gpu_daemon(&c));
    }
}
