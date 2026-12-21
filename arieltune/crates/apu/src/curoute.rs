// SPDX-License-Identifier: GPL-2.0-only
//! Live CU/WGP routing via UMR — a faithful port of bc250-cu-live-manager's
//! proven register sequence:
//!
//!   * `CC_GC_SHADER_ARRAY_CONFIG` = 0 (clear the harvest mask → the driver
//!     enumerates all CUs, so RADV issues work to the routed WGPs)
//!   * per shader array: `SPI_PG_ENABLE_STATIC_WGP_MASK` = the WGP dispatch mask
//!     (bit w = WGP w; 5 WGP / 10 CU per array)
//!   * `RLC_PG_ALWAYS_ON_WGP_MASK` = the union (power-gate override)
//!
//! Validated on a BC-250: live, reversible register writes, no wedge. Requires
//! `umr` (same dependency as cu-live-manager) — gated so the rest of aputune
//! works without it.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

const ASIC: &str = "cyan_skillfish.gfx1013";
const REG_CC: &str = "mmCC_GC_SHADER_ARRAY_CONFIG";
const REG_SPI: &str = "mmSPI_PG_ENABLE_STATIC_WGP_MASK";
const REG_RLC: &str = "mmRLC_PG_ALWAYS_ON_WGP_MASK";

/// All 5 WGP routed = 40 CU.
pub const FULL_MASK: u32 = 0x1f;
/// Factory dispatch = WGP 0-2 = 24 CU.
pub const FACTORY_MASK: u32 = 0x07;
/// The four shader arrays, in grid order: (SE, SH).
pub const ARRAYS: [(u32, u32); 4] = [(0, 0), (0, 1), (1, 0), (1, 1)];

pub(crate) fn umr_bin() -> Result<&'static str> {
    for p in [
        "/usr/bin/umr",
        "/usr/local/bin/umr",
        "/opt/umr/build/src/app/umr",
    ] {
        if Path::new(p).exists() {
            return Ok(p);
        }
    }
    bail!(
        "umr not found - it is NOT in the Arch/CachyOS official repos, but IS in the AUR: \
         easiest install is an AUR helper (`pacman -S paru` if you don't have one, then \
         `paru -S umr`). Without an AUR helper, it ships its own PKGBUILD - makepkg by hand \
         (run as a NORMAL user, not root): `git clone \
         https://gitlab.freedesktop.org/tomstdenis/umr ~/umr && cd ~/umr && makepkg -si` \
         (lands in /usr/bin/umr). Or build in place with cmake (NOT meson) into /opt/umr, \
         which arieltune also searches: `git clone \
         https://gitlab.freedesktop.org/tomstdenis/umr /opt/umr && cd /opt/umr && \
         cmake -B build -DCMAKE_BUILD_TYPE=Release && cmake --build build` \
         (binary at /opt/umr/build/src/app/umr). Alpine: not packaged; \
         `doas apk add cmake ncurses-dev libdrm-dev libpciaccess-dev json-c-dev zlib-dev`, \
         configure with `-DUMR_NO_GUI=ON -DUMR_NO_LLVM=ON -DUMR_NO_SERVER=ON`, and on musl \
         wrap src/app/main.c's <execinfo.h> include and print_backtrace() body in \
         `#ifdef __GLIBC__` (glibc-only backtrace)"
    )
}

/// DRI instance number for the amdgpu device (matches the debugfs dir).
fn instance() -> String {
    ariel_hal::amdgpu_dbg_dir()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "0".into())
}

fn reg(name: &str) -> String {
    format!("{ASIC}.{name}")
}

fn run(args: &[String]) -> Result<String> {
    let bin = umr_bin()?;
    let out = Command::new(bin)
        .args(args)
        .output()
        .with_context(|| format!("spawn {bin}"))?;
    if !out.status.success() {
        bail!(
            "umr failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Read a GRBM-banked register's value for shader array (se, sh).
fn read_bank(name: &str, se: u32, sh: u32) -> Result<u32> {
    let inst = instance();
    let out = run(&[
        "-i".into(),
        inst,
        "-b".into(),
        se.to_string(),
        sh.to_string(),
        "x".into(),
        "-r".into(),
        reg(name),
    ])?;
    // line looks like "...mmSPI_PG_ENABLE_STATIC_WGP_MASK => 0x0000001f"
    let hex = out
        .rsplit("=>")
        .next()
        .and_then(|s| s.trim().strip_prefix("0x"))
        .context("no value in umr output")?;
    u32::from_str_radix(hex.trim(), 16).context("parse umr hex")
}

fn write_bank(name: &str, val: u32, se: u32, sh: u32) -> Result<()> {
    let inst = instance();
    run(&[
        "-i".into(),
        inst,
        "-w".into(),
        reg(name),
        format!("0x{val:08x}"),
        "-b".into(),
        se.to_string(),
        sh.to_string(),
        "0xffffffff".into(),
    ])
    .map(|_| ())
}

fn write_global(name: &str, val: u32) -> Result<()> {
    let inst = instance();
    run(&[
        "-i".into(),
        inst,
        "-w".into(),
        reg(name),
        format!("0x{val:08x}"),
    ])
    .map(|_| ())
}

/// Whether live CU routing is available (umr present).
pub fn available() -> bool {
    umr_bin().is_ok()
}

/// Current per-array SPI dispatch masks (the live routing).
pub fn current_masks() -> Result<[u32; 4]> {
    let mut m = [0u32; 4];
    for (i, (se, sh)) in ARRAYS.iter().enumerate() {
        m[i] = read_bank(REG_SPI, *se, *sh)? & FULL_MASK;
    }
    Ok(m)
}

/// True if any of the 4 shader arrays has an all-zero WGP mask. Dispatching
/// compute with a whole array gated off HANGS gfx1013 and wedges the box (the
/// GPU-reset path is broken), so this shape is refused at the actuation
/// chokepoints unless explicitly forced.
pub fn has_empty_array(masks: &[u32; 4]) -> bool {
    masks.iter().any(|m| m & FULL_MASK == 0)
}

/// Refuse an empty-shader-array shape (the gfx1013 compute-hang wedge class).
fn ensure_no_empty_array(masks: &[u32; 4]) -> Result<()> {
    if has_empty_array(masks) {
        let names: Vec<String> = (0..4)
            .filter(|&i| masks[i] & FULL_MASK == 0)
            .map(|i| {
                let (se, sh) = ARRAYS[i];
                format!("SE{se}.SH{sh}")
            })
            .collect();
        bail!(
            "refusing empty-shader-array route ({} empty): dispatching compute with a \
             whole array gated off hangs gfx1013 and wedges the box. Populate every \
             array, or pass the explicit unsafe override.",
            names.join(", ")
        );
    }
    Ok(())
}

/// Apply per-array WGP dispatch masks (cu-live-manager's `apply_target_masks`):
/// clear CC harvest, write each array's SPI mask, set RLC to the union.
///
/// SAFETY: refuses a shape with any empty shader array (compute on it wedges
/// gfx1013). Use [`apply_forced`] to bypass — only for explicit operator override.
pub fn apply(masks: [u32; 4]) -> Result<()> {
    ensure_no_empty_array(&masks)?;
    apply_forced(masks)
}

/// [`apply`] WITHOUT the empty-array safety refusal. Only for an explicit,
/// operator-acknowledged unsafe override (`--force-unsafe`).
pub fn apply_forced(masks: [u32; 4]) -> Result<()> {
    let _ = write_global(REG_CC, 0); // best-effort global clear
    let mut union = 0u32;
    for (i, (se, sh)) in ARRAYS.iter().enumerate() {
        let m = masks[i] & FULL_MASK;
        write_bank(REG_CC, 0, *se, *sh)?;
        write_bank(REG_SPI, m, *se, *sh)?;
        union |= m;
    }
    let _ = write_global(REG_RLC, union);
    Ok(())
}

/// Route all 40 CUs.
pub fn enable_all() -> Result<()> {
    apply([FULL_MASK; 4])
}

/// Restore factory dispatch (24 CU).
pub fn factory() -> Result<()> {
    apply([FACTORY_MASK; 4])
}

/// Toggle one WGP (array index 0..3, wgp 0..4) in the live routing. Refuses a
/// toggle that would empty a shader array unless `force` (the wedge class).
pub fn toggle_wgp(array: usize, wgp: u32, force: bool) -> Result<[u32; 4]> {
    // Guard: 4 shader arrays, <=32-bit mask (WGP 0..31). An out-of-range index
    // would panic (array) or shift-overflow (`1 << wgp`); refuse instead.
    if array >= 4 || wgp >= 32 {
        anyhow::bail!("toggle_wgp: array {array} / wgp {wgp} out of range (array 0..3, wgp 0..31)");
    }
    let mut m = current_masks()?;
    m[array] ^= 1 << wgp;
    m[array] &= FULL_MASK;
    if force {
        apply_forced(m)?;
    } else {
        apply(m)?;
    }
    Ok(m)
}

/// CU count for a WGP mask (2 CU per routed WGP).
pub fn cu_count(masks: &[u32; 4]) -> u32 {
    masks.iter().map(|m| (m & FULL_MASK).count_ones() * 2).sum()
}

/// Diagnostic of a per-array WGP mask set.
///
/// REAL MATH (measured, KAT compute GFLOPS on gfx1013; sweep with any GPU
/// inference server stopped). Compute throughput is gated by the LEAST-populated
/// shader ENGINE, not by individual arrays. SE0 = arrays (0,0)+(0,1), SE1 =
/// arrays (1,0)+(1,1); the two engines dispatch waves in parallel, so throughput
/// tracks the weaker engine:
///     effective_CU = 4 × min(SE0 WGP total, SE1 WGP total)
///                  = 2 × (CU count of the least-populated shader engine)
///     GFLOPS ≈ 44 × effective_CU       at 1500 MHz  (≈ 0.029 × eff_CU × clock)
/// The WGP split WITHIN an engine does not matter (5/1 dispatches like 3/3, both
/// = 6 WGP in that engine); only the per-engine totals do. Verified across the
/// sweep including the discriminating permutations: 5/1/5/1 measures 1058 GFLOPS
/// (eff 24, both engines = 6 WGP) while 5/5/1/1 measures 357 (eff 8, SE1 = 2 WGP)
/// — same four arrays, different engine grouping, 3× apart. For BALANCED engines
/// eff_CU == routed CU; an engine imbalance wastes the stronger engine down to the
/// weaker one. WGPs are homogeneous (2 CU each). This supersedes the earlier
/// "two smallest arrays" and "populated × shallowest depth" models (both were
/// engine-balanced special cases) and is a distinct, compute-only law —
/// memory-bound LLM inference weights array population differently.
///
/// An EMPTY shader array is also a SAFETY concern: dispatching compute with a whole
/// array gated off has hung this silicon; the empty-array compute case is untested,
/// so it stays flagged (and the eff_CU formula is validated only for 4-populated).
#[derive(Debug, Clone, PartialEq)]
pub struct RouteShape {
    /// Routed CU (2 per routed WGP).
    pub cu: u32,
    /// WGP count per shader array (grid order).
    pub per_array_wgp: [u32; 4],
    /// Arrays with >= 1 WGP.
    pub populated: usize,
    /// Shallowest populated array's WGP count (0 if none populated).
    pub min_populated_wgp: u32,
    /// Effective CU = 4 × min(SE0 WGP total, SE1 WGP total) — the MEASURED
    /// throughput driver: GFLOPS ≈ 44 × this at 1500 MHz. Equals `cu` when the two
    /// engines are balanced; less when one engine out-populates the other.
    pub effective_cu: u32,
    /// Indices of fully-gated (empty) arrays.
    pub empty_arrays: Vec<usize>,
    /// Engine imbalance — the two shader engines hold unequal WGP totals, so the
    /// stronger engine is wasted down to the weaker one (see `effective_cu`).
    pub unbalanced: bool,
}

/// Analyse a routing shape (see [`RouteShape`]).
pub fn shape(masks: &[u32; 4]) -> RouteShape {
    let per: [u32; 4] = std::array::from_fn(|i| (masks[i] & FULL_MASK).count_ones());
    let pop: Vec<u32> = per.iter().copied().filter(|&c| c > 0).collect();
    let populated = pop.len();
    let min_populated_wgp = pop.iter().copied().min().unwrap_or(0);
    // Effective CU (MEASURED, compute-bound): throughput is gated by the
    // LEAST-populated shader ENGINE, not by individual arrays. The two engines
    // (SE0 = arrays 0,1; SE1 = arrays 2,3) dispatch waves in parallel, so real
    // throughput tracks the weaker engine:
    //     eff_CU = 4 × min(SE0 WGP total, SE1 WGP total)
    //            = 2 × (CU count of the least-populated shader engine)
    // The split WITHIN an engine does not matter (5/1 dispatches like 3/3);
    // only the per-engine totals do. Balanced engines -> eff == routed; an
    // engine imbalance wastes the stronger engine down to the weaker one.
    let se0_wgp = per[0] + per[1];
    let se1_wgp = per[2] + per[3];
    let effective_cu = 4 * se0_wgp.min(se1_wgp);
    RouteShape {
        cu: cu_count(masks),
        per_array_wgp: per,
        populated,
        min_populated_wgp,
        effective_cu,
        empty_arrays: (0..4).filter(|&i| per[i] == 0).collect(),
        // Engine imbalance (SE0 total != SE1 total) is what leaves CU on the
        // table; an uneven split within a single engine does not.
        unbalanced: se0_wgp != se1_wgp,
    }
}

impl RouteShape {
    /// Human-readable warnings about this shape (safety + a small efficiency
    /// note), or empty if the shape is balanced and fully populated.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.empty_arrays.is_empty() {
            let names: Vec<String> = self
                .empty_arrays
                .iter()
                .map(|&i| {
                    let (se, sh) = ARRAYS[i];
                    format!("SE{se}.SH{sh}")
                })
                .collect();
            out.push(format!(
                "UNSAFE: {} shader array(s) empty ({}) — dispatching compute with a \
                 whole array gated off can hang gfx1013 (untested since the legacy-race fix).",
                self.empty_arrays.len(),
                names.join(", ")
            ));
        }
        if self.unbalanced {
            out.push(format!(
                "shader engines unbalanced ({:?} WGP/array; SE0={}, SE1={} WGP) — throughput \
                 is gated by the weaker engine: only {} effective CU of {} routed. Even the \
                 two engines to recover the rest.",
                self.per_array_wgp,
                self.per_array_wgp[0] + self.per_array_wgp[1],
                self.per_array_wgp[2] + self.per_array_wgp[3],
                self.effective_cu,
                self.cu
            ));
        }
        out
    }
}

/// Where the service-routing profile lives (cu-live-manager's service-table
/// idea: save a chosen routing, re-apply it at boot).
pub const PROFILE_PATH: &str = "/var/lib/aputune/route.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct RouteProfile {
    masks: [u32; 4],
}

/// Save the current live routing as the service profile. Returns the masks.
pub fn save_profile() -> Result<[u32; 4]> {
    let masks = current_masks()?;
    if let Some(dir) = Path::new(PROFILE_PATH).parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("mkdir {}", dir.display()))?;
    }
    let json = serde_json::to_string_pretty(&RouteProfile { masks })?;
    std::fs::write(PROFILE_PATH, json).with_context(|| format!("write {PROFILE_PATH}"))?;
    Ok(masks)
}

/// Load the saved service-profile masks.
pub fn load_profile() -> Result<[u32; 4]> {
    let s = std::fs::read_to_string(PROFILE_PATH)
        .with_context(|| format!("no service profile at {PROFILE_PATH} (run `cu route-save`)"))?;
    let p: RouteProfile = serde_json::from_str(&s).context("parse service profile")?;
    Ok(p.masks)
}

/// Resolve the saved profile to a safe target: the saved masks, or factory-24 if
/// the saved profile is an unsafe empty-array shape. BOOT SAFETY: a saved profile
/// with an empty shader array is REFUSED (compute on it wedges gfx1013); the boot
/// path falls back to the factory-24 route and logs the substitution instead of
/// enacting the unsafe shape.
fn resolve_saved_target() -> Result<[u32; 4]> {
    let mut masks = load_profile()?;
    // Normalize to the WGP mask width so the target matches what apply() writes and
    // current_masks() reads back; a legacy/hand-edited route.json with stray high bits
    // would otherwise never verify (false FAILED) even when the route applied fine.
    for m in &mut masks {
        *m &= FULL_MASK;
    }
    if has_empty_array(&masks) {
        eprintln!(
            "arieltune apu: saved route {masks:02x?} has an empty shader array (compute-wedge \
             class), refusing it; falling back to factory-24"
        );
        crate::persist::log_transition(&format!(
            "route-load: unsafe empty-array profile {masks:02x?} refused -> factory-24"
        ));
        return Ok([FACTORY_MASK; 4]);
    }
    Ok(masks)
}

/// Apply the saved service-profile routing once. Returns the masks applied.
pub fn apply_saved() -> Result<[u32; 4]> {
    let target = resolve_saved_target()?;
    apply(target)?;
    Ok(target)
}

/// Apply the saved routing and VERIFY it actually took, retrying up to `attempts`
/// times (`delay` between tries). The boot re-apply service uses this: a fire-once
/// route-load is unreliable because the umr write can silently no-op if the GPU is
/// not ready yet just after boot. Each try applies then reads the live masks back;
/// success = live == target. If it never verifies, this returns an error so the
/// boot unit reports FAILED in the journal instead of silently leaving the box on
/// the kernel-default routing.
pub fn apply_saved_verified(attempts: u32, delay: std::time::Duration) -> Result<[u32; 4]> {
    let target = resolve_saved_target()?;
    let attempts = attempts.max(1);
    let mut detail = String::from("no attempt ran");
    for attempt in 1..=attempts {
        if let Err(e) = apply(target) {
            detail = format!("apply error: {e}");
            crate::persist::log_transition(&format!(
                "route-load: attempt {attempt}/{attempts} apply failed: {e}"
            ));
        } else {
            // Verification is SPI-mask based: current_masks() reads the per-array SPI
            // dispatch masks, which is arieltune's definition of "the route". The CC
            // harvest clear and RLC union are applied best-effort and not re-verified here.
            match current_masks() {
                Ok(live) if live == target => {
                    crate::persist::log_transition(&format!(
                        "route-load: verified {target:02x?} on attempt {attempt}/{attempts}"
                    ));
                    return Ok(target);
                }
                Ok(live) => {
                    detail = format!("live reads {live:02x?}, wanted {target:02x?}");
                    crate::persist::log_transition(&format!(
                        "route-load: attempt {attempt}/{attempts} applied but {detail}, retrying"
                    ));
                }
                Err(e) => detail = format!("readback error: {e}"),
            }
        }
        if attempt < attempts {
            std::thread::sleep(delay);
        }
    }
    bail!(
        "route {target:02x?} did not verify after {attempts} attempts ({detail}): the umr route \
         write is not sticking (GPU not ready at boot, or a reset reverted it). Re-run \
         `apu cu route-load` once the GPU is up, or check `journalctl -u arieltune-route.service`."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_full_is_optimal() {
        let s = shape(&[FULL_MASK; 4]);
        assert_eq!(s.cu, 40);
        assert_eq!(s.populated, 4);
        assert_eq!(s.effective_cu, 40);
        assert!(s.empty_arrays.is_empty());
        assert!(!s.unbalanced);
        assert!(s.warnings().is_empty());
    }

    #[test]
    fn shape_skewed_is_flagged_unbalanced() {
        // 4/2/1/1 -> 16 routed CU, but eff = 4 × min(SE0=6, SE1=2) = 8 CU
        // (measured: 357 GFLOPS ≈ 44 × 8). The stronger engine is wasted down to
        // the weaker one; the warning flags it.
        let s = shape(&[0x0f, 0x03, 0x01, 0x01]);
        assert_eq!(s.cu, 16);
        assert_eq!(s.effective_cu, 8);
        assert!(s.unbalanced);
        assert!(s.empty_arrays.is_empty());
        assert!(s.warnings().iter().any(|w| w.contains("unbalanced")));
    }

    #[test]
    fn shape_engine_model_matches_sweep() {
        // Measured (eff = GFLOPS/44): eff = 4 × min(SE0 WGP total, SE1 WGP total).
        assert_eq!(shape(&[0x1f, 0x1f, 0x1f, 0x01]).effective_cu, 24); // 5/5/5/1
        assert_eq!(shape(&[0x1f, 0x0f, 0x03, 0x01]).effective_cu, 12); // 5/4/2/1
        assert_eq!(shape(&[0x1f, 0x1f, 0x01, 0x01]).effective_cu, 8); // 5/5/1/1
        assert_eq!(shape(&[0x0f, 0x0f, 0x0f, 0x0f]).effective_cu, 32); // 4/4/4/4
                                                                       // Discriminators: same four arrays {5,5,1,1}, engine grouping decides.
                                                                       // 5/1/5/1 splits the small arrays across engines (both SE = 6 WGP) -> 24;
                                                                       // 5/5/1/1 stacks them in SE1 (SE1 = 2 WGP) -> 8. Measured 1058 vs 357.
        assert_eq!(shape(&[0x1f, 0x01, 0x1f, 0x01]).effective_cu, 24); // 5/1/5/1
        assert!(!shape(&[0x1f, 0x01, 0x1f, 0x01]).unbalanced); // engines even
        assert!(shape(&[0x1f, 0x1f, 0x01, 0x01]).unbalanced); // engines skewed
        assert_eq!(shape(&[0x07, 0x07, 0x07, 0x07]).effective_cu, 24); // 3/3/3/3
    }

    #[test]
    fn shape_two_full_arrays_flags_empty() {
        // 5/0/5/0: one full array per engine, so both engines hold 5 WGP and the
        // engine model gives eff = 4 × min(5,5) = 20. But the empty-ARRAY compute
        // case is untested on our box and apply() refuses it, so we still flag it.
        let s = shape(&[FULL_MASK, 0, FULL_MASK, 0]);
        assert_eq!(s.cu, 20);
        assert_eq!(s.populated, 2);
        assert_eq!(s.effective_cu, 20);
        assert!(!s.unbalanced); // both engines hold 5 WGP
        assert_eq!(s.empty_arrays, vec![1, 3]);
        assert!(s.warnings().iter().any(|w| w.contains("empty")));
    }

    #[test]
    fn shape_all_empty() {
        let s = shape(&[0; 4]);
        assert_eq!(s.cu, 0);
        assert_eq!(s.populated, 0);
        assert_eq!(s.effective_cu, 0);
        assert_eq!(s.empty_arrays, vec![0, 1, 2, 3]);
    }

    /// WEDGE-SAFETY REGRESSION: apply() must refuse an empty-shader-array shape
    /// BEFORE touching any hardware (the refusal precedes the umr calls, so this
    /// is testable off-box). Compute on an empty array hangs + wedges gfx1013.
    #[test]
    fn apply_rejects_empty_array_shape() {
        for masks in [
            [FULL_MASK, 0, FULL_MASK, FULL_MASK],
            [0, 0, 0, 0],
            [FULL_MASK, FULL_MASK, FULL_MASK, 0],
        ] {
            let err = apply(masks).unwrap_err().to_string();
            assert!(err.contains("empty"), "masks {masks:02x?}: {err}");
        }
    }

    #[test]
    fn empty_array_detection() {
        assert!(has_empty_array(&[FULL_MASK, 0, FULL_MASK, FULL_MASK]));
        assert!(!has_empty_array(&[FACTORY_MASK; 4]));
        assert!(!has_empty_array(&[FULL_MASK; 4]));
        // Only the 5 WGP bits count: 0x20 (bit 5) is not a routed WGP.
        assert!(has_empty_array(&[0x20, FULL_MASK, FULL_MASK, FULL_MASK]));
    }
}
