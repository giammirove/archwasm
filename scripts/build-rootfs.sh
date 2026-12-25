#!/bin/bash
# Convert the official Arch bootstrap tarball into a bootable ext4 image, unprivileged.
# The packages are untouched; only the answers to first-boot questions are filled in.
set -euo pipefail
P=$(cd "$(dirname "$0")/.." && pwd)
SRC=$P/build/arch-dl/archlinux-bootstrap-x86_64.tar.zst OUT=$P/build/arch.ext4
CONF=$(mktemp -d) NEW=$OUT.new BASE=$(mktemp -d -p "$P/build")
trap 'chmod -R u+rwX "$BASE"; rm -rf "$CONF" "$BASE" "$NEW"' EXIT

mkdir -p "$CONF"/etc/{pacman.d,systemd/network,systemd/system/{multi-user,sysinit}.target.wants,systemd/timesyncd.conf.d,profile.d} "$CONF/var"
echo archwasm > "$CONF/etc/hostname"
echo LANG=C.UTF-8 > "$CONF/etc/locale.conf"
echo KEYMAP=us > "$CONF/etc/vconsole.conf"
ln -s ../usr/share/zoneinfo/UTC "$CONF/etc/localtime"
echo '/dev/vda / ext4 rw,relatime 0 1' > "$CONF/etc/fstab"
# Empty, not missing: every boot gets its own ID without counting as a first boot.
: > "$CONF/etc/machine-id"
# The image locks root. Let root log in with an empty password.
bsdtar -xOf "$SRC" root.x86_64/etc/shadow | sed 's/^root:\*:/root::/' > "$CONF/etc/shadow"
grep -q '^root::' "$CONF/etc/shadow"
chmod 600 "$CONF/etc/shadow"
# Pacman's hooks already did the one-time work (users, linker cache) in this image.
touch "$CONF/etc/.updated" "$CONF/var/.updated"

# The emulator plays the router at 10.0.2.2 (vm/src/net.rs) and passes HTTP on to the browser.
cat > "$CONF/etc/systemd/network/20-wired.network" <<'EOF'
[Match]
Type=ether

[Network]
Address=10.0.2.15/24
Gateway=10.0.2.2
LinkLocalAddressing=no
IPv6AcceptRA=no
EOF
ln -s /usr/lib/systemd/system/systemd-networkd.service "$CONF/etc/systemd/system/multi-user.target.wants/"
# The machine sleeps while its page is closed; the emulator answers NTP with the browser's time.
printf '[Time]\nNTP=10.0.2.2\nFallbackNTP=\n' > "$CONF/etc/systemd/timesyncd.conf.d/router.conf"
ln -s /usr/lib/systemd/system/systemd-timesyncd.service "$CONF/etc/systemd/system/sysinit.target.wants/"
cat > "$CONF/etc/profile.d/terminal-size.sh" <<'EOF'
# A serial line does not say how large the terminal at its other end is, so ask the terminal.
if [ -n "${BASH_VERSION:-}" ] && [[ $- == *i* && $(tty) == /dev/ttyS* ]]; then
    if IFS='[;' read -rs -t 15 -d R -p $'\e7\e[999;999H\e[6n\e8' _ _rows _cols; then
        stty rows "$_rows" cols "$_cols"
    fi
    unset _rows _cols
fi
EOF
echo nameserver 10.0.2.3 > "$CONF/etc/resolv.conf"
cp "$P/scripts/mirrorlist" "$CONF/etc/pacman.d/mirrorlist"

# Import the packagers' keys now; it takes minutes in the emulator. The keyring's own secret
# key only serves to sign them. Everyone would share it, so it must not end up in the image.
bsdtar -xf "$SRC" -C "$BASE" --no-same-owner --exclude 'root.x86_64/dev/*'
bwrap --unshare-all --uid 0 --gid 0 --bind "$BASE/root.x86_64" / --dev /dev --proc /proc --tmpfs /tmp --tmpfs /run \
    --clearenv --setenv PATH /usr/bin --setenv LC_ALL C --setenv HOME /root bash -euc '
        pacman-key --init
        pacman-key --populate archlinux
        G=/etc/pacman.d/gnupg
        gpgconf --homedir $G --kill all
        rm -rf $G/private-keys-v1.d $G/openpgp-revocs.d $G/S.* $G/*~ $G/secring.gpg
        gpg --homedir $G --batch --no-permission-warning --list-keys --with-colons | grep -c ^pub:
    ' > "$CONF/keys.log" 2>&1 || { cat "$CONF/keys.log"; exit 1; }
tail -1 "$CONF/keys.log"
cp -a "$BASE/root.x86_64/etc/pacman.d/gnupg" "$CONF/etc/pacman.d/gnupg"
[ -z "$(find "$CONF/etc/pacman.d/gnupg" -name '*.key')" ]

bsdtar -cf "$CONF/conf.tar" --format=pax --uid 0 --gid 0 --uname root --gname root -C "$CONF" \
    etc/hostname etc/locale.conf etc/vconsole.conf etc/localtime etc/fstab etc/machine-id \
    etc/shadow etc/.updated etc/systemd/network etc/systemd/system/multi-user.target.wants/systemd-networkd.service \
    etc/systemd/system/sysinit.target.wants etc/systemd/timesyncd.conf.d etc/profile.d/terminal-size.sh \
    etc/resolv.conf etc/pacman.d var/.updated

rm -f "$NEW"
# mke2fs reads the tar stream directly, keeping ownership and modes from the archive.
bsdtar -cf - --format=pax -s '|^root\.x86_64/|./|' -s '|^etc/|./etc/|' -s '|^var/|./var/|' \
    --exclude 'root.x86_64/usr/share/man/*' --exclude 'root.x86_64/usr/share/locale/*' \
    --exclude 'root.x86_64/usr/share/doc/*' --exclude root.x86_64/etc/fstab \
    --exclude root.x86_64/etc/machine-id --exclude root.x86_64/etc/hostname \
    --exclude root.x86_64/etc/locale.conf --exclude root.x86_64/etc/vconsole.conf \
    --exclude root.x86_64/etc/localtime --exclude root.x86_64/etc/shadow \
    --exclude root.x86_64/etc/resolv.conf --exclude 'root.x86_64/etc/pacman.d/*' "@$SRC" "@$CONF/conf.tar" |
    mke2fs -q -t ext4 -m 0 -L archroot -d - "$NEW" "${SIZE:-4G}"
mv -f "$NEW" "$OUT"
debugfs -R 'cat /etc/hostname' "$OUT" 2>/dev/null
ls -las "$OUT"
