#!/bin/bash
# Run test binaries, with their ignored tests, in a VM on a kernel with vivid and vimc.
#
#   run.sh VMLINUZ MODULES_DIR TEST_BINARY...
#
# MODULES_DIR is a /lib/modules/VERSION directory. `cargo test --no-run` prints the
# test binaries. Include parfocal-v4l2's virtual_drivers, parfocal-pipeline's generic and
# parfocal-discovery's unit tests, plus the parfocal-ctl and parfocald unit test binaries.
# Needs qemu-system-x86_64, a static busybox, cpio, xz and zstd. Not root.
set -euo pipefail
kernel=$1 modules=$2
shift 2
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir -p "$root"/{bin,dev,proc,sys,tmp,modules}
cp "$(command -v busybox)" "$root/bin/busybox"
mkdir "$root/tests"
cp "$@" "$root/tests/"
ldd "$@" | grep -o '^\s.*' | grep -o '/[^ ]*' | sort -u | while read -r lib; do install -D "$lib" "$root$lib"; done

# Print a module's dependencies, then the module itself, in load order.
load_order() {
	local line
	line=$(grep "/$1\.ko" "$modules/modules.dep")
	tr ' ' '\n' <<<"${line#*:}" | sed '/^$/d' | tac
	echo "${line%%:*}"
}
{ load_order vivid; load_order vimc; } | awk '!seen[$0]++' | while read -r path; do
	name=$(basename "$path")
	case $name in
	*.zst) zstd -dcq "$modules/$path" >"$root/modules/${name%.zst}" ;;
	*.xz) xz -dc "$modules/$path" >"$root/modules/${name%.xz}" ;;
	*) cp "$modules/$path" "$root/modules/" ;;
	esac
	echo "/modules/$(sed 's/\.\(zst\|xz\)$//' <<<"$name")" >>"$root/modules/order"
done

cat >"$root/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t devtmpfs dev /dev
mount -t proc proc /proc
mount -t sysfs sys /sys
uname -r
while read -r module; do
	case $module in
	*/vivid.ko) insmod "$module" supports_requests=1 ;;
	*) insmod "$module" ;;
	esac || echo "insmod $module failed"
done </modules/order
failed=0
for test in /tests/*; do $test --include-ignored --test-threads=1 || failed=1; done
[ $failed = 0 ] && echo VM-TESTS-PASSED
dmesg | grep -E 'BUG|WARNING|Oops' && echo VM-KERNEL-COMPLAINED
poweroff -f
EOF
chmod +x "$root/init"
(cd "$root" && find . | cpio -o -H newc --quiet | gzip -1) >"$root.img"
trap 'rm -rf "$root" "$root.img"' EXIT
log=$(timeout 240 qemu-system-x86_64 -m 768 -smp 2 -accel kvm -accel tcg -nic none -nographic -no-reboot \
	-kernel "$kernel" -initrd "$root.img" -append 'console=ttyS0 quiet panic=-1' </dev/null | tr -d '\r')
echo "$log"
grep -q '^VM-TESTS-PASSED' <<<"$log" && ! grep -q '^VM-KERNEL-COMPLAINED' <<<"$log"
