#!/bin/sh
# bc250-enable-40cu-alpine.sh - Build and install patched amdgpu for 40 CU on Alpine Linux
#
# Usage:
#	 doas ./bc250-enable-40cu-alpine.sh build  # patch + compile + install
#	 doas ./bc250-enable-40cu-alpine.sh enable # set 40 CU mode and reboot
#	 doas ./bc250-enable-40cu-alpine.sh disable # return to stock 24 CU and reboot
#	 doas ./bc250-enable-40cu-alpine.sh status # show current CU state
#	 doas ./bc250-enable-40cu-alpine.sh restore # restore original amdgpu module
#	 doas ./bc250-enable-40cu-alpine.sh fan     # writable fan control (nct6687); build does this too

set -e

VERBOSE=0

# Target kernel. Defaults to the running one; the apk hook sets KVER to a
# freshly installed (not yet booted) kernel so its module is rebuilt before
# the reboot.
KVER="${KVER:-$(uname -r)}"
CLEAN_KVER="${KVER%%-*}"
MODDIR="/lib/modules/${KVER}"
MODPATH="${MODDIR}/kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko"
BUILDDIR="${BUILDDIR:-/var/tmp/bc250-40cu-build}"
CONF40="/etc/modprobe.d/bc250-40cu.conf"
BACKUP_SUFFIX=".bc250-backup-$(date +%Y%m%d)"
BC250_PCI_ID="13fe"
BUILDLOG="${BUILDLOG:-/var/tmp/bc250-40cu-build.log}"

info()  { printf '\033[0;32m[+]\033[0m %s\n' "$*" >&2; }
warn()  { printf '\033[0;33m[!]\033[0m %s\n' "$*" >&2; }
err()	{ printf '\033[0;31m[E]\033[0m %s\n' "$*" >&2; }
die() 	{ err "$@"; exit 1; }

# Alpine names the initramfs after the kernel flavor (/boot/initramfs-lts),
# which is what the bootloader loads; initramfs-<uname -r> is never booted.
regen_initramfs() {
	_flavor="${KVER##*-}"
	mkinitfs -o "/boot/initramfs-${_flavor}" "${KVER}"
}

check_bc250() {
	detected=0
	if vulkaninfo --summary 2>/dev/null | grep -qi "${BC250_PCI_ID}"; then
		detected=1
	elif grep -qr "0x${BC250_PCI_ID}" /sys/class/drm/card*/device/device 2>/dev/null; then
		detected=1
	fi

	if [ "$detected" -eq 0 ]; then
		warn "No BC-250 (PCI ID ${BC250_PCI_ID}) detected."
		printf "Continue anyway? [y/N] " >&2
		read -r ans || ans=""  # EOF (no tty) = take the default
		case "$ans" in y|Y) ;; *) exit 1 ;; esac
	else
		info "BC-250 (PCI ID ${BC250_PCI_ID}) successfully verified."
	fi
}

check_deps() {
	pkgs_to_install=""
	command -v gcc >/dev/null 2>&1 || pkgs_to_install="${pkgs_to_install} gcc"
	command -v make >/dev/null 2>&1 || pkgs_to_install="${pkgs_to_install} make"
	command -v python3 >/dev/null 2>&1 || pkgs_to_install="${pkgs_to_install} python3"
	command -v vulkaninfo >/dev/null 2>&1 || pkgs_to_install="${pkgs_to_install} vulkan-tools"
	for _pkg in linux-firmware-amdgpu mesa mesa-gl mesa-dri-gallium mesa-vulkan-ati vulkan-loader; do
		apk info -e "$_pkg" >/dev/null 2>&1 || pkgs_to_install="${pkgs_to_install} $_pkg"
	done
	command -v curl >/dev/null 2>&1 || pkgs_to_install="${pkgs_to_install} curl"

	if ! diff --version 2>/dev/null | grep -q GNU; then
		pkgs_to_install="${pkgs_to_install} diffutils"
	fi
	if ! awk --version 2>/dev/null | grep -q GNU; then
		pkgs_to_install="${pkgs_to_install} gawk"
	fi

	flavor="lts"
	case "${KVER}" in
	*-virt*) flavor="virt" ;;
	*-hardened*) flavor="hardened" ;;
	*-zen*) flavor="zen" ;;
	*) flavor="lts" ;;
	esac

	# Check each kernel-build dep on its own: gating them all on linux-*-dev
	# skipped openssl-dev etc. whenever the headers package was already there,
	# and modules_prepare then failed (sign-file: openssl/opensslv.h).
	for _pkg in "linux-${flavor}-dev" linux-headers build-base pahole elfutils-dev openssl-dev flex bison bc perl zstd-dev; do
		apk info -e "$_pkg" >/dev/null 2>&1 || pkgs_to_install="${pkgs_to_install} $_pkg"
	done

	# From the apk commit hook apk still holds its database lock, so a nested
	# `apk add` cannot work: report instead.
	if [ -n "$pkgs_to_install" ] && [ -n "${BC250_NO_APK:-}" ]; then
		die "Missing build deps:${pkgs_to_install} - install them (apk add) and re-run."
	fi
	if [ -n "$pkgs_to_install" ]; then
		info "Missing dependencies detected. Installing via apk:${pkgs_to_install}..."
		apk update
		# shellcheck disable-SC2086
		apk add --no-cache ${pkgs_to_install}
	else
		info "All dependencies satisfied."
	fi
}

# .config and Module.symvers must come from the TARGET kernel, not the
# running one (/proc/config.gz) or whichever /lib/modules/* sorts first.
copy_config() {
	for _c in "/boot/config-${KVER}" "${MODDIR}/build/.config"; do
		if [ -s "$_c" ]; then cp "$_c" "${MODSRC}/.config"; info "Found .config ($_c)."; return 0; fi
	done
	if [ "$KVER" = "$(uname -r)" ] && [ -f /proc/config.gz ]; then
		gunzip -c /proc/config.gz > "${MODSRC}/.config"; info "Found .config (/proc/config.gz)."; return 0
	fi
	die "No .config for ${KVER} (install linux-<flavor>-dev for that kernel)."
}

copy_symvers() {
	for _s in "${MODDIR}/build/Module.symvers" "${MODDIR}/Module.symvers"; do
		if [ -s "$_s" ]; then cp "$_s" "${MODSRC}/Module.symvers"; return 0; fi
	done
	die "No Module.symvers for ${KVER} (install linux-<flavor>-dev for that kernel)."
}

find_source() {
	src_tar="/tmp/linux-${CLEAN_KVER}.tar.xz"
	if [ ! -d "${BUILDDIR}/linux-${CLEAN_KVER}" ]; then
		info "Downloading vanilla kernel source for ${CLEAN_KVER}..."
		mkdir -p "$BUILDDIR"
		curl -fL "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-${CLEAN_KVER}.tar.xz" -o "$src_tar" \
			|| die "Kernel source download failed."
		# Integrity check against kernel.org's published sha256sums. (The
		# list itself is PGP-signed; verifying that signature needs the
		# kernel.org keys in a keyring, so this is integrity, not authenticity.)
		want="$(curl -fsL "https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc" \
			| awk -v f="linux-${CLEAN_KVER}.tar.xz" '$2 == f { print $1 }')"
		have="$(sha256sum "$src_tar" | cut -d' ' -f1)"
		[ -n "$want" ] && [ "$want" = "$have" ] \
			|| { rm -f "$src_tar"; die "Kernel source checksum mismatch (want '${want:-none}', got $have)."; }
		info "Kernel source sha256 verified."
		tar -xf "$src_tar" -C "$BUILDDIR"
	fi
	MODSRC="${BUILDDIR}/linux-${CLEAN_KVER}"
	[ -f "${MODSRC}/drivers/gpu/drm/amd/amdgpu/gfx_v10_0.c" ] || die "Kernel source tree invalid."

	copy_config
	copy_symvers
}

patch_source() {
	gfx="${MODSRC}/drivers/gpu/drm/amd/amdgpu/gfx_v10_0.c"
	if grep -q 'bc250_cc_write_mode' "$gfx"; then
		info "Source already patched."
		return 0
	fi

	patchbase="${PATCHBASE:-$(dirname "$(realpath "$0")")/../patches}"
	patchdir=""
	if [ -f /etc/os-release ]; then
		re_id="$(grep '^ID=' /etc/os-release | cut -d= -f2 | tr -d '\042')"
		case "$re_id" in
		alpine*)    patchdir="$patchbase/alpine-6.18.53" ;;
		cachy*)     patchdir="$patchbase/bc250-cachyos-7.0.9" ;;
		*)          ;; # falls through below
		esac
		[ -z "$patchdir" ] && warn "Unknown OS '$re_id', checking uname -s" || true
	elif uname -s | grep -qi cygwin; then
		patchdir="$patchbase/bc250-cachyos-7.0.9"
	fi
	# Last resort: if script name hints at alpine, default there
	[ -z "$patchdir" ] && [ -n "$(basename "$0" | grep -i alpine)" ] && patchdir="$patchbase/alpine-6.18.53" || true

	[ -d "$patchdir" ] || die "No patch directory found - try $patchbase/alpine-6.18.53 or $patchbase/bc250-cachyos-7.0.9"

	# Patch descriptions from SERIES.md
	
	patch_nums=""

	# Build list of patch numbers from the patch directory
	for patchfile in "$patchdir"/*.patch; do
		pnum="$(basename "$patchfile" .patch | cut -d'-' -f1)"
		patch_nums="${patch_nums} ${pnum}"
	done

	# Sort patch numbers numerically
	sorted_nums="$(printf '%s\n' $patch_nums | sort -n)"

	# Patches that default to NO (opt-in)
	skip_default="12 17 19 21 28 29 30"

	# Collect selected patches
	selected_patches=""

	info "Selecting patches for BC-250 40 CU unlock..."
	printf '\n' >&2

	for pnum in $sorted_nums; do
		# Extract description from SERIES.md
		case "$pnum" in
		01) desc="01-declare-20-smu-message-enums: Declare the new SMU_MSG enum values the msg map needs" ;;
		02) desc="02-map-23-pmfw-messages-raise-sclk-max: Map 23 msgids; raise CYAN_SKILLFISH_SCLK_MAX 2000->2500" ;;
		03) desc="03-gfx-clock-force-and-dpm-levels: set_performance_level + ForceGfxFreq/UnForceGfxFreq" ;;
		04) desc="04-start-pmfw-telemetry-reporting: StartTelemetryReporting so SmuMetrics_t populates" ;;
		05) desc="05-raceless-direct-gfxclk-query: GFXCLK sensor reads direct QueryGfxclk (metrics path races)" ;;
		06) desc="06-read-cac-weight-baselines: CAC weight read helper (dep of the read-only CAC nodes)" ;;
		07) desc="07-cac-weight-and-sendraw-debugfs: Read-only *_cac_weight debugfs + smu_send_raw foundation" ;;
		08) desc="08-smu-cmn-send-raw-debugfs-definitions: smu_cmn_send_raw definitions + amdgpu_smu_send_raw node" ;;
		09) desc="09-cpu-cclk-soft-limits-debugfs: cclk_soft_min/max debugfs (CPU clock control)" ;;
		10) desc="10-print-full-32bit-cac-value: CAC print widened to 32-bit" ;;
		11) desc="11-full-telemetry-dump-debugfs: cyan_skillfish_telemetry node (clocks/pstates/voltages)" ;;
		12) desc="12-unlock-all-40-compute-units: Studebaker CU unlock CC+SPI+RLC → all 40 CUs ⚠ Vulkan-only, hangs ROCm/HSA" ;;
		13) desc="13-gfxoff-disable-gfx1013: GFXOFF disabled for gfx1013 - prevents GPU power-state hangs" ;;
		14) desc="14-gmc-kiq-bypass-dead-gpu: KIQ bypass + dead-GPU detection in gmc_v10_0 TLB flush" ;;
		15) desc="15-amdgpu-gmc-kiq-bypass: KIQ bypass + dead-GPU detection in centralized GMC code" ;;
		16) desc="16-cu-unlock-cc-spi-safe-no-rlc: BC-250 40 CU unlock - CC+SPI only, NO RLC_PG (safe for ROCm+HSA)" ;;
		17) desc="17-bc250-gfx1013-fault-probe: gfx1013 instruction-fetch fault probe - diagnostic-only, fails to compile on 6.18.53 (missing GMC9 constants), not needed for CU unlock" ;;
		18) desc="18-ttm-guard-null-pages-on-unpopulate: Guard NULL ttm->pages[] on unpopulate - survive compute faults" ;;
		19) desc="19-bc250-kfd-skip-sdma0: BC-250 SDMA0 skip - restrict user queues to SDMA1" ;;
		20) desc="20-amdgpu-ttm-populate-null-guard: READ_ONCE + return -ENOMEM NULL guard on TTM populate path" ;;
		21) desc="21-amdgpu-gmc-flush-pasid-kiq: KIQ PASID-flush disable - superseded by patch 14(e)" ;;
		22) desc="22-amdgpu-ttm-fno-lto: CFLAGS_amdgpu_ttm.o += -fno-lto - prevents ThinLTO eliding NULL guards" ;;
		23) desc="23-gb-addr-config-num-se: GB_ADDR_CONFIG 0x00000044→0x00100044 in gc_10_1_2 golden table" ;;
		24) desc="24-gmc-v10-flush-all-vmids: TLB flush all mapped VMIDs on BC-250 - fixes GPU aliasing bug" ;;
		25) desc="25-bc250-flush-tlb-by-runlist: Rebuild the runlist on unmap - firmware invalidates compute TLB" ;;
		26) desc="26-bc250-sdma-firmware-override: SDMA firmware override - navi10/navi12 blobs work" ;;
		27) desc="27-bc250-early-sdma-trap: Write SDMA TRAP_ENABLE in gfx_resume - removes boot stalls" ;;
		28) desc="28-bc250-8core-telemetry: 8-core hybrid SMU metrics layout - reinterprets firmware table" ;;
		29) desc="29-bc250-tmr-discovery-offset-fix: Honor IFWI-reported discovery TMR location" ;;
		30) desc="30-cyan-skillfish2-hardcoded-fallback: Fallback to hardcoded cyan skillfish IP table" ;;
		*) continue ;;
		esac

		# Non-interactive or interactive?
		if [ -n "$OPT_PATCHES" ]; then
			# Non-interactive: pick patches from comma-separated --patches arg
			if ! echo "$skip_default" | grep -qw "$pnum"; then
				# Default patch: always include
				selected_patches="${selected_patches} ${pnum}"
			else
				# Opt-in patch: check if it's in the --patches list
				patch_csv=" $(echo "$OPT_PATCHES" | tr ',' ' ')"
				if echo "$patch_csv" | grep -qw "$pnum"; then
					selected_patches="${selected_patches} ${pnum}"
				fi
			fi
		else
			# Interactive mode
			if echo "$skip_default" | grep -qw "$pnum"; then
				default="n"
				prompt_suffix="(y/N)"
			else
				default="Y"
				prompt_suffix="(Y/n)"
			fi

			# Prompt - clean and concise
			printf 'Apply patch %s: %s %s: ' \
				"$pnum" "$desc" "$prompt_suffix" >&2
			read -r ans || ans=""  # EOF (no tty) = take the default
			ans="$(echo "$ans" | tr '[:upper:]' '[:lower:]')"

			# Parse response
			case "$ans" in
				y|yes)
					selected_patches="${selected_patches} ${pnum}"
					;;
				n|no)
					;;
				*)
					if ! echo "$skip_default" | grep -qw "$pnum"; then
						selected_patches="${selected_patches} ${pnum}"
					fi
					;;
			esac
		fi
	done

	# Apply selected patches
	if [ -z "$selected_patches" ]; then
		warn "No patches selected. Skipping build."
		return 1
	fi

	info "Applying $(echo "$selected_patches" | wc -w) selected patches..."
	cd "$MODSRC"
	: > "$BUILDLOG"

	# Sort patch numbers numerically and apply in order
	for pnum in $(echo "$selected_patches" | tr -s ' ' '\n' | sort -n); do
		patchfile="$patchdir/${pnum}-"*".patch"
		# Find the matching file (the glob may match multiple files; use first)
		patchfile="$(find "$patchdir" -maxdepth 1 -name "${pnum}-"*".patch" | head -1)"
		[ -n "$patchfile" ] || die "Patch file for $pnum not found"

		if ! patch -p1 < "$patchfile" >> "$BUILDLOG" 2>&1; then
			err "Patch $pnum failed to apply. See build log: $BUILDLOG"
			exit 1
		fi

		if [ "$VERBOSE" -eq 1 ]; then
			printf '[PATCH %s] selected and applied\n' "$pnum" >&2
		fi
	done

	info "$(echo "$selected_patches" | wc -w) patches applied successfully."
}

build_module() {
	amdgpu_dir="${MODSRC}/drivers/gpu/drm/amd/amdgpu"
	info "Configuring kernel configuration..."
	[ -s "${MODSRC}/.config" ] || copy_config
	[ -s "${MODSRC}/Module.symvers" ] || copy_symvers

	make -C "${MODSRC}" olddefconfig >> "$BUILDLOG" 2>&1 || true
	make -C "${MODSRC}" modules_prepare >> "$BUILDLOG" 2>&1 \
		|| die "modules_prepare failed (missing build deps?). See build log: $BUILDLOG"

	[ -s "${MODSRC}/Module.symvers" ] || copy_symvers

	info "Compiling amdgpu module directly (olddefconfig + modules_prepare + make modules)..."
	make -C "${MODSRC}" M="$amdgpu_dir" clean >> "$BUILDLOG" 2>&1 || true

	[ -s "${MODSRC}/Module.symvers" ] || copy_symvers
	if ! make -C "${MODSRC}" M="$amdgpu_dir" -j"$(nproc)" modules >> "$BUILDLOG" 2>&1; then
		err "Compilation failed. Check build log at: $BUILDLOG"
		exit 1
	fi

	ko_path="${amdgpu_dir}/amdgpu.ko"
	[ -f "$ko_path" ] || die "Compilation failed: amdgpu.ko not generated."

	# Strictly output ONLY the file path to stdout for command substitution
	printf '%s\n' "$ko_path"
}

install_module() {
	built="$1"
	target="${MODPATH}.gz"
	[ -f "${MODPATH}" ] && target="${MODPATH}"

	if [ ! -f "${target}${BACKUP_SUFFIX}" ]; then
		info "Backing up original module..."
		cp "$target" "${target}${BACKUP_SUFFIX}"
	fi

	info "Compressing and installing module..."
	cd "${MODSRC}/drivers/gpu/drm/amd/amdgpu"
	# Unstripped, amdgpu.ko.gz is ~30x the stock size (debug info).
	strip --strip-debug amdgpu.ko
	gzip -9 -c amdgpu.ko > "$target"
	depmod -a "${KVER}"
	regen_initramfs
}

# Is the amdgpu module installed for $KVER the patched one?
# The real module file only: a `find -name 'amdgpu.ko*'` also matches the
# amdgpu.ko.gz.bc250-backup-* stock copy and may return it first.
amdgpu_ko() {
	for _ko in "${MODPATH}" "${MODPATH}.gz" "${MODPATH}.xz" "${MODPATH}.zst"; do
		[ -f "$_ko" ] && { echo "$_ko"; return 0; }
	done
	return 1
}

module_is_patched() {
	_ko="$(amdgpu_ko)" && modinfo -F parm "$_ko" 2>/dev/null | grep -q '^bc250_cc_write_mode:'
}

# ---- nct6687 (BC-250 writable fan control, out-of-tree) ----
# Rebuilt alongside amdgpu when the box uses it: a kernel upgrade drops
# /lib/modules/<old>/updates/nct6687.ko and the fans fall back to the EC curve.
NCT_CONF="/etc/modprobe.d/bc250-nct6687.conf"
NCT_UPSTREAM="https://github.com/Fred78290/nct6687d.git"
NCT_COMMIT="cd735225a95e04dda3e2befd94ba77e1f7609dcc"   # same pin as kmod/nct6687-bc250
nct_wanted() { [ -f "$NCT_CONF" ]; }
nct_installed() { [ -f "${MODDIR}/updates/nct6687.ko" ]; }

build_nct6687() {
	kmod="${KMODBASE:-$(dirname "$(realpath "$0")")/../kmod/nct6687-bc250}"
	[ -d "$kmod" ] || die "nct6687 patches not found at $kmod"
	src="${BUILDDIR}/nct6687d-${KVER}"
	rm -rf "$src"
	info "Building nct6687 (fan control) for ${KVER}..."
	git clone -q "$NCT_UPSTREAM" "$src" >> "$BUILDLOG" 2>&1 || die "nct6687: clone failed"
	git -C "$src" checkout -q "$NCT_COMMIT" >> "$BUILDLOG" 2>&1 || die "nct6687: checkout failed"
	for _p in "$kmod"/0*.patch; do
		git -C "$src" apply "$_p" >> "$BUILDLOG" 2>&1 || die "nct6687: $(basename "$_p") failed"
	done
	make -C "${MODDIR}/build" M="$src" modules >> "$BUILDLOG" 2>&1 \
		|| die "nct6687: build failed. See build log: $BUILDLOG"
	strip --strip-debug "$src/nct6687.ko"
	install -Dm644 "$src/nct6687.ko" "${MODDIR}/updates/nct6687.ko"
	depmod -a "${KVER}"
	info "nct6687 installed for ${KVER}."
}

# First build on a box: bring up writable fan control the way arieltune does on
# CachyOS. Build nct6687, hand it the EC (unload the read-only nct6683), and
# only once it has bound persist the policy - which is also what makes the
# kernel-upgrade hook keep rebuilding it. If it cannot bind, put nct6683 back
# so the board keeps its read-only sensors. Running kernel only (a live load).
# The EC registers as hwmon "nct6686" under either driver; writable = the
# nct6687 module owns it (the same test arieltune uses).
nct6687_bound() {
	for _h in /sys/class/hwmon/*; do
		[ "$(cat "$_h/name" 2>/dev/null)" = nct6686 ] || continue
		[ "$(basename "$(readlink -f "$_h/device/driver/module" 2>/dev/null)")" = nct6687 ] && return 0
	done
	return 1
}

setup_fan_control() {
	[ "$KVER" = "$(uname -r)" ] || return 0
	nct_wanted && return 0
	nct_installed || ( build_nct6687 ) || { warn "nct6687 build failed - fans stay on the EC curve."; return 0; }
	depmod -a "$KVER" 2>/dev/null || true
	modprobe -r nct6683 2>/dev/null || true
	if modprobe nct6687 force=true 2>/dev/null && nct6687_bound; then
		printf 'blacklist nct6683\noptions nct6687 force=true\n' > "$NCT_CONF"
		mkdir -p /etc/modules-load.d
		printf 'nct6687\n' > /etc/modules-load.d/bc250-nct6687.conf
		info "Fan control: nct6687 bound (writable PWM), loaded at boot."
	else
		modprobe -r nct6687 2>/dev/null || true
		modprobe nct6683 force=true 2>/dev/null || true
		warn "nct6687 did not bind - kept the read-only nct6683 sensors (fans on the EC curve)."
	fi
}

do_check() {
	rc=0
	if module_is_patched; then info "${KVER}: patched amdgpu installed."
	else warn "${KVER}: STOCK amdgpu (24 CU, no BC-250 features)."; rc=1; fi
	if nct_wanted; then
		if nct_installed; then info "${KVER}: nct6687 installed."
		else warn "${KVER}: nct6687 missing (fans on the EC curve, no PWM control)."; rc=1; fi
	fi
	return $rc
}

# Hook entry: bring KVER back to the full BC-250 module set, building only
# what is missing.
do_ensure() {
	if ! module_is_patched; then do_build; fi
	if nct_wanted && ! nct_installed; then build_nct6687; fi
	do_check
}

# Install this script + its patch set to a fixed place and register the apk
# commit hook that rebuilds the module after a kernel upgrade.
SHARE="/usr/local/share/bc250-40cu"
HOOK="/etc/apk/commit_hooks.d/bc250-amdgpu.post-commit"
do_install_hook() {
	src="$(dirname "$(realpath "$0")")"
	pdir="${PATCHBASE:-${src}/../patches}"
	mkdir -p "${SHARE}/alpine-patch-script" "${SHARE}/patches"
	cp "${src}/bc250-enable-40cu-alpine.sh" "${src}/bc250-amdgpu-hook" "${SHARE}/alpine-patch-script/"
	rm -rf "${SHARE}/patches/alpine-6.18.53"
	cp -r "${pdir}/alpine-6.18.53" "${SHARE}/patches/"
	rm -rf "${SHARE}/kmod"; mkdir -p "${SHARE}/kmod"
	cp -r "${KMODBASE:-${src}/../kmod/nct6687-bc250}" "${SHARE}/kmod/nct6687-bc250"
	mkdir -p "$(dirname "$HOOK")"
	install -m 755 "${src}/bc250-amdgpu-hook" "$HOOK"
	info "Installed ${HOOK} (script + patches in ${SHARE})."
	info "After a kernel upgrade it rebuilds amdgpu; log: /var/log/bc250-amdgpu-rebuild.log"
}

do_build() {
	check_deps
	check_bc250
	find_source
	patch_source
	built="$(build_module)"
	install_module "$built"
	setup_fan_control
	info "Build complete! Run: doas $0 enable"
}

do_enable() {
	printf 'options amdgpu bc250_cc_write_mode=3\n' > "$CONF40"
	regen_initramfs
	info "40 CU mode enabled. Rebooting..."
	sleep 2
	reboot
}

do_disable() {
	rm -f "$CONF40"
	regen_initramfs
	info "40 CU mode disabled. Rebooting..."
	sleep 2
	reboot
}

do_restore() {
	target="${MODPATH}.gz"
	[ -f "${MODPATH}" ] && target="${MODPATH}"
	backup="$(ls -1 "${target}".bc250-backup-* 2>/dev/null | head -1)"
	[ -n "$backup" ] || die "No backup found"
	cp "$backup" "$target"
	rm -f "$CONF40"
	depmod -a "${KVER}"
	regen_initramfs
	info "Original module restored. Rebooting..."
	sleep 2
	reboot
}

do_status() {
	printf '\033[1m=== BC-250 Alpine CU Status ===\033[0m\n\n'
	if vulkaninfo --summary 2>/dev/null | grep -qi "${BC250_PCI_ID}"; then
		printf '  Vulkan device:  \033[0;32mBC-250 (ID 13fe) detected\033[0m\n'
	else
		printf '  Vulkan device:  \033[0;33mNot responding via vulkaninfo (headless)\033[0m\n'
	fi
	printf '  active CUs:  5  %s\n' "$(dmesg | grep 'active_cu_number' | tail -1 | grep -o 'active_cu_number [0-9]*' | awk '{print $2}')"
	printf '  write_mode:  5  %s\n' "$(cat /sys/module/amdgpu/parameters/bc250_cc_write_mode 2>/dev/null || echo 'N/A')"
}

# Parse --verbose / -v and --patches from args
OPT_PATCHES=""
action=""
while [ $# -gt 0 ]; do
	case "$1" in
		--verbose|-v) VERBOSE=1 ;;
		--patches) [ $# -ge 2 ] || die "--patches needs a comma-separated list"; OPT_PATCHES="$2"; shift ;;
		--patches=*) OPT_PATCHES="${1#--patches=}" ;;
		-*) die "Unknown option: $1" ;;
		*) [ -z "$action" ] && action="$1" ;;
	esac
	shift
done

if [ -n "$action" ] && [ "$action" != "status" ] && [ "$(id -u)" -ne 0 ]; then
	die "This script must be run as root. Please run with: doas $0 $action"
fi

case "$action" in
	build)  do_build ;;
	check)  do_check ;;
	ensure) do_ensure ;;
	install-hook) do_install_hook ;;
	fan) check_deps; setup_fan_control ;;
	enable) do_enable ;;
	disable) do_disable ;;
	restore) do_restore ;;
	status) do_status ;;
	*)
		echo "Usage: doas $0 {build|enable|disable|restore|status|check|ensure|install-hook|fan}  (KVER=<ver> to target another installed kernel)"
		;;
esac
