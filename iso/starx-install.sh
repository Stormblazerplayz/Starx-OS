#!/bin/bash
# Install Starx onto a disk.
#
# The live system runs from a squashfs with a tmpfs stacked over it: everything
# works, nothing survives a reboot. This copies that running system onto a real
# disk and makes it boot on its own.
#
# The source is the running system rather than the squashfs on the disc. That
# is deliberate — it means anything installed or configured before running this
# comes along, and it avoids needing to find the medium again after the live
# init has already handed over and let it go.
#
# Blunt about what it does: installing erases the disk you name, and there is
# no undo.

set -euo pipefail

MNT=/run/starx-install
ESP=""
ROOTPART=""
DISK=""
ASSUME_YES=0
HOSTNAME_NEW=starx
PASSWORD=""
# "" until one of --password / --no-password / the prompt settles it.
HARDEN=""

say()  { printf '\033[1;36m%s\033[0m\n' "$*"; }
warn() { printf '\033[1;33m%s\033[0m\n' "$*"; }
die()  { printf '\033[1;31m%s\033[0m\n' "$*" >&2; exit 1; }

usage() {
    cat <<'USAGE'
Usage: starx-install [--disk /dev/sda] [--hostname name]
                     [--password PW | --no-password] [--yes]

  --disk      the disk to install onto. Every partition on it is destroyed.
  --hostname  name for the installed system (default: starx).
  --password  password for the starx account on the installed system.
  --no-password
              install with the live image's accounts unchanged: root with no
              password, and a root shell on the console and the serial line
              with no login. That is right for a disc you boot to look at and
              wrong for a disk you keep. Say it out loud rather than get it by
              default.
  --yes       skip the confirmation prompt. Only for scripts that already know.

With no --disk, it lists the disks it can see and asks. With neither
--password nor --no-password it asks for a password, and refuses to guess
when there is nobody to ask.
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --disk)     DISK="${2:-}"; shift 2 ;;
        --hostname) HOSTNAME_NEW="${2:-}"; shift 2 ;;
        --password) PASSWORD="${2:-}"; HARDEN=yes; shift 2 ;;
        --no-password) HARDEN=no; shift ;;
        --yes)      ASSUME_YES=1; shift ;;
        -h|--help)  usage; exit 0 ;;
        *)          usage; die "unknown option: $1" ;;
    esac
done

[ "$(id -u)" = 0 ] || die "starx-install has to run as root."

# Settled before the disk is, so a scripted install cannot get an unprotected
# machine by saying nothing. The prompt itself comes later, once the disk is
# confirmed -- there is no point asking someone for a password and then
# telling them the disk they named does not exist.
if [ -n "$PASSWORD" ] && [ "$HARDEN" = no ]; then
    die "--password and --no-password say opposite things. Pick one."
fi
if [ "$HARDEN" = yes ] && [ -z "$PASSWORD" ]; then
    die "--password needs a password after it."
fi
# Opened, not stat'd. `[ -r /dev/tty ]` asks about permission bits, and the
# node is readable to its owner whether or not the process has a controlling
# terminal to reach through it -- so a detached install sailed past this and
# only found out there was nobody to ask when it tried to ask.
if [ -z "$HARDEN" ] && ! (exec </dev/tty) 2>/dev/null; then
    die "no terminal to ask for a password on. Pass --password or --no-password."
fi

for t in sfdisk mkfs.ext4 mkfs.vfat blkid grub-install rsync; do
    command -v "$t" >/dev/null 2>&1 || die "missing $t -- this image cannot install itself."
done

# --- which disk ------------------------------------------------------------

list_disks() {
    # /sys rather than lsblk: it is always there, and it already excludes the
    # loop and ram devices that would otherwise need filtering out.
    for d in /sys/block/*; do
        name=$(basename "$d")
        case "$name" in
            loop*|ram*|sr*|dm-*|md*) continue ;;
        esac
        [ -r "$d/size" ] || continue
        sectors=$(cat "$d/size")
        [ "$sectors" -gt 0 ] || continue
        gb=$(( sectors * 512 / 1000000000 ))
        model=$(cat "$d/device/model" 2>/dev/null || echo "")
        printf '  /dev/%-10s %6s GB  %s\n' "$name" "$gb" "$model"
    done
}

if [ -z "$DISK" ]; then
    say "Disks available:"
    list_disks
    echo
    printf 'Install onto which disk? '
    read -r DISK </dev/tty
fi

[ -b "$DISK" ] || die "$DISK is not a block device."

# The disc it booted from is not a candidate, and neither is anything mounted.
if grep -q "^${DISK}" /proc/mounts; then
    die "$DISK has something mounted from it. Refusing to install onto the running medium."
fi

# A USB stick is mounted by nobody once the initramfs has handed over, so the
# check above does not see it -- and erasing the stick you booted from is not a
# mistake anyone recovers from. The initramfs writes down what it used.
# The persistent layer counts for the same reason: it is mounted under the
# running overlay, and a live session installing over the disk holding its own
# upper layer would be erasing the system it is copying.
for note in /run/starx-medium /run/starx-persist; do
    [ -r "$note" ] || continue
    what=$(cat "$note" 2>/dev/null)
    [ -n "$what" ] || continue
    # A partition on the target counts as the target: /dev/sdb1 booted means
    # /dev/sdb must be left alone.
    case "$what" in
        "$DISK"|"$DISK"[0-9]*|"${DISK}p"[0-9]*) ;;
        *) continue ;;
    esac
    case "$note" in
        */starx-medium)
            die "$DISK is the medium Starx booted from. Install onto a different disk." ;;
        *)
            die "$DISK holds this session's persistent storage. Install onto a different disk." ;;
    esac
done

size_gb=$(( $(cat "/sys/block/$(basename "$DISK")/size") * 512 / 1000000000 ))
[ "$size_gb" -ge 8 ] || die "$DISK is only ${size_gb}GB. Starx needs at least 8GB."

if [ "$ASSUME_YES" != 1 ]; then
    echo
    warn "This erases everything on $DISK (${size_gb}GB)."
    printf 'Type ERASE to continue: '
    read -r reply </dev/tty
    [ "$reply" = "ERASE" ] || die "Nothing was changed."
fi

# --- a password for the installed system -----------------------------------
#
# Asked here rather than at the end: a question at the end of a ten-minute
# copy is a question nobody is sitting there to answer, and the install would
# finish unprotected while the person who started it made a cup of tea.
if [ -z "$HARDEN" ]; then
    echo
    say "A password for the starx account on the installed system."
    echo "  The live disc needs none. A disk you keep does: without one, anyone"
    echo "  who opens a console on this machine is root."
    for attempt in 1 2 3; do
        printf 'Password: '
        read -rs PASSWORD </dev/tty || PASSWORD=""
        echo
        printf 'Again: '
        read -rs again </dev/tty || again=""
        echo
        if [ -z "$PASSWORD" ]; then
            warn "  Empty. Type one, or start again with --no-password."
        elif [ "$PASSWORD" != "$again" ]; then
            warn "  Those did not match."
        elif [ "${#PASSWORD}" -lt 6 ]; then
            warn "  Six characters at least."
        else
            HARDEN=yes
            break
        fi
        if [ "$attempt" = 3 ]; then
            die "Nothing was changed."
        fi
    done
fi

# --- wait for the live system to finish configuring itself -----------------
#
# The live image finishes configuring its packages in the background on first
# boot. Copying underneath that gets a half-written dpkg database, and dpkg is
# the one thing an installed system cannot be sloppy about.
#
# Before the disk is touched, not after. This check used to sit between making
# the filesystems and copying, so the one time it refused to continue it did so
# on a disk it had already erased -- which is the worst possible moment to say
# "come back later".
if command -v systemctl >/dev/null 2>&1; then
    state=$(systemctl show -p ActiveState --value starx-firstboot.service 2>/dev/null || echo "")
    if [ "$state" = "activating" ]; then
        # Fifteen minutes, not five. Configuring 567 packages is slow on a
        # machine with nothing else to do and slower on a VM sharing a host
        # with a compiler: five minutes was enough on a quiet machine and not
        # enough on a busy one. Waiting longer costs nothing when the
        # configuration is quick.
        say ">> Waiting for first-boot package configuration to finish"
        for i in $(seq 1 900); do
            state=$(systemctl show -p ActiveState --value starx-firstboot.service 2>/dev/null || echo "")
            [ "$state" = "activating" ] || break
            # Say something every half minute. A silent terminal for a quarter
            # of an hour is indistinguishable from a hung installer, and the
            # reasonable thing to do about a hung installer is exactly the
            # wrong thing to do here.
            [ $((i % 30)) -eq 0 ] && say "   still configuring packages (${i}s)"
            sleep 1
        done
        [ "$state" != "activating" ] \
            || die "package configuration is still running. Wait for it to finish, then run starx-install again."
        [ "$state" != "failed" ] \
            || warn "   first-boot package configuration failed; installing anyway."
    fi
fi

# --- partition -------------------------------------------------------------
#
# GPT with three partitions, which covers both ways a machine can boot:
#
#   1MiB   BIOS boot   where GRUB puts its core image on an MBR machine
#   512MiB EFI system  where GRUB puts its binary on a UEFI machine
#   rest   root        ext4
#
# Making both means one image installs on either without asking the user what
# kind of firmware they have, which they should not have to know.

say ">> Partitioning $DISK"
wipefs -a "$DISK" >/dev/null
sfdisk --quiet --wipe always "$DISK" <<'PARTS'
label: gpt
size=1MiB,   type=21686148-6449-6E6F-744E-656564454649, name="BIOS boot"
size=512MiB, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name="EFI system"
             type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="Starx"
PARTS

# nvme0n1 numbers its partitions nvme0n1p1; sda numbers them sda1.
case "$DISK" in
    *[0-9]) P="${DISK}p" ;;
    *)      P="$DISK" ;;
esac
ESP="${P}2"
ROOTPART="${P}3"

# The kernel learns about the new partitions asynchronously.
for _ in $(seq 1 40); do
    [ -b "$ROOTPART" ] && break
    sleep 0.25
done
[ -b "$ROOTPART" ] || die "the kernel did not present $ROOTPART after partitioning."

say ">> Making filesystems"
mkfs.vfat -F 32 -n STARXEFI "$ESP" >/dev/null
mkfs.ext4 -q -F -L starx "$ROOTPART"

# --- copy ------------------------------------------------------------------

say ">> Copying the system (this takes a few minutes)"
mkdir -p "$MNT"
mount "$ROOTPART" "$MNT"

# From here on the target is mounted, so give up cleanly if anything fails.
# Leaving a half-installed disk mounted means the next attempt cannot even
# partition it, and the message it gives then is about the wrong problem.
cleanup() {
    umount "$MNT/boot/efi" 2>/dev/null || true
    umount "$MNT" 2>/dev/null || true
}
trap cleanup EXIT
mkdir -p "$MNT/boot/efi"

# rsync rather than cp, for one reason: this copies a system while it is
# running, and files do come and go underneath it. A plain cp treats a file
# that vanished mid-copy as a fatal error and takes the whole install down with
# it -- which is exactly what a debconf temporary file did here.
#
# -x keeps to the one filesystem, so /proc, /sys, /dev, /run and the target
# itself are recreated as empty directories rather than copied. The excludes
# below are for what lives on the same filesystem and still should not come
# along: scratch space, and caches that will be rebuilt anyway.
rc=0
rsync -aHAX -x --numeric-ids --info=progress2 \
    --exclude="/tmp/*" \
    --exclude="/var/tmp/*" \
    --exclude="/var/cache/debconf/*-new" \
    --exclude="/var/cache/apt/archives/*.deb" \
    --exclude="/var/log/journal/*" \
    --exclude="$MNT" \
    / "$MNT/" || rc=$?

# 24 is rsync saying some files vanished while it was reading them. On a
# running system that is normal, and not a reason to stop.
if [ "$rc" != 0 ] && [ "$rc" != 24 ]; then
    die "copying the system failed (rsync exit $rc)."
fi
echo

mount "$ESP" "$MNT/boot/efi"

# Directories that only exist as mount points, and so were never copied.
mkdir -p "$MNT"/{proc,sys,dev,run,tmp,mnt,media}
chmod 1777 "$MNT/tmp"

# The installed system stops offering to install itself.
#
# The whole live image is copied across, this script and its menu entry
# included, so without this the first thing a freshly installed Starx shows in
# its start menu is "Install Starx" -- an entry that, clicked, offers to
# partition a disk on a machine that has already been installed to one. The
# command stays on the system for anyone who wants to install to a second
# disk; it is only the menu entry that is wrong once you are booted from disk.
rm -f "$MNT/usr/share/applications/starx-install.desktop"

# --- tell it where it lives -------------------------------------------------

ROOT_UUID=$(blkid -s UUID -o value "$ROOTPART")
ESP_UUID=$(blkid -s UUID -o value "$ESP")
[ -n "$ROOT_UUID" ] || die "could not read the UUID of $ROOTPART."

say ">> Writing configuration"
cat > "$MNT/etc/fstab" <<FSTAB
# Written by starx-install.
UUID=$ROOT_UUID  /          ext4  defaults,relatime  0 1
UUID=$ESP_UUID   /boot/efi  vfat  umask=0077         0 2
FSTAB

echo "$HOSTNAME_NEW" > "$MNT/etc/hostname"
cat > "$MNT/etc/hosts" <<HOSTS
127.0.0.1   localhost
127.0.1.1   $HOSTNAME_NEW
::1         localhost ip6-localhost ip6-loopback
HOSTS

# --- accounts ---------------------------------------------------------------
#
# The live image logs straight in as root, on the virtual console and on the
# serial line, and root has no password at all. That is deliberate, it is
# written down in build-iso.sh, and for a disc it is right: there is nothing on
# a live image worth protecting, and a password nobody has been told is just a
# wall in front of a room with no door.
#
# None of it survives contact with a disk. The copy above is verbatim --
# /etc/shadow and the autologin overrides included -- so without this an
# installed Starx, a machine with somebody's files on it, hands a root shell to
# anyone who opens a console or plugs a cable into the serial port, and `su`
# accepts an empty password from any account on the system.
#
# Passwordless sudo stays, and that is not an oversight. The compositor's power
# buttons and the clock in Settings both run `sudo -n`, and breaking them to
# add a prompt in front of a machine somebody has already unlocked would be
# security theatre paid for in working features. The account password is the
# thing actually guarding the machine; sudo is behind it.
USER_NAME=$(awk -F: '$3 == 1000 { print $1; exit }' "$MNT/etc/passwd")
[ -n "$USER_NAME" ] || USER_NAME=starx

if [ "$HARDEN" = yes ]; then
    say ">> Setting up accounts"

    # Hashed here and handed over already encrypted, which takes two things
    # out of the way at once.
    #
    # chpasswd on its own goes through PAM, and PAM against a --root target
    # authenticates with the running system's stack and then declines:
    # "pam_chauthtok() failed, password not changed". A chroot is not the
    # answer either -- the target's /dev is an empty mount point at this stage,
    # so crypt(3) in there has no /dev/urandom to draw a salt from. -e skips
    # PAM and writes the hash into the target's shadow file directly.
    #
    # On stdin rather than in the argument list: an installer's arguments are
    # readable in ps by everyone on the machine, and a password is exactly the
    # thing that should not be.
    if command -v openssl >/dev/null 2>&1; then
        HASH=$(openssl passwd -6 "$PASSWORD")
    else
        HASH=$(python3 -c 'import crypt,sys; print(crypt.crypt(sys.argv[1], crypt.mksalt(crypt.METHOD_SHA512)))' "$PASSWORD" 2>/dev/null || true)
    fi
    [ -n "$HASH" ] || die "nothing here can hash a password (wanted openssl, or a python3 with crypt)."

    creds="$USER_NAME:$HASH"
    chpasswd --root "$MNT" -e <<< "$creds" 2>/dev/null \
        || usermod --root "$MNT" -p "$HASH" "$USER_NAME" 2>/dev/null \
        || die "could not set a password for $USER_NAME on the installed system."

    # Locked, not deleted. root stays reachable with `sudo -i` from the desktop
    # account; what goes is the empty password, which su and every other
    # authenticator on the system will accept from anybody.
    usermod --root "$MNT" -L root 2>/dev/null \
        || chroot "$MNT" /usr/sbin/usermod -L root 2>/dev/null \
        || sed -i 's|^root:[^:]*:|root:!:|' "$MNT/etc/shadow"

    # Leaving these would make the password above decoration: the console would
    # still hand out a root shell without asking anybody for anything.
    for g in getty@tty1 serial-getty@ttyS0; do
        rm -f "$MNT/etc/systemd/system/$g.service.d/autologin.conf"
        rmdir "$MNT/etc/systemd/system/$g.service.d" 2>/dev/null || true
    done

    # Checked, not assumed. A password that did not take on a disk that reports
    # a successful install is worse than no password at all, because then
    # somebody believes in it.
    bad=""
    grep -q "^root:[!*]" "$MNT/etc/shadow" || bad="root is still unlocked"
    hash=$(awk -F: -v u="$USER_NAME" '$1 == u { print $2 }' "$MNT/etc/shadow")
    case "$hash" in
        ""|"!"*|"*"*) bad="${bad:+$bad; }$USER_NAME has no usable password" ;;
    esac
    if ls "$MNT"/etc/systemd/system/*getty*.service.d/autologin.conf >/dev/null 2>&1; then
        bad="${bad:+$bad; }an autologin override is still in place"
    fi
    [ -z "$bad" ] || die "account setup did not take: $bad"

    echo "  $USER_NAME has a password, root is locked, console autologin is off."
    # Said plainly, because a half-understood protection is worse than a known
    # absent one. The desktop still comes up without asking anybody anything --
    # starx.service opens its own logind session, and sudo is passwordless
    # behind it by design. What the password above actually guards is su, the
    # serial line, and a console login; not a person sitting at the screen.
    echo "  The desktop still starts on its own. This guards su, the serial"
    echo "  line and a console login -- not somebody already at the screen."
else
    warn ">> Accounts left exactly as the live image has them (--no-password)."
    warn "   root has no password, and the console and the serial line both give"
    warn "   a root shell without asking. Before this machine holds anything you"
    warn "   care about: passwd root, passwd $USER_NAME, and remove"
    warn "   /etc/systemd/system/*getty*.service.d/autologin.conf"
fi

# --- bootloader -------------------------------------------------------------

# The newest kernel, by version, and its module directory derived from it.
#
# This said `head -1` twice, once over /boot and once over /usr/lib/modules,
# and both were wrong in the same way build-iso.sh was: `ls` sorts as text, so
# with 6.8.0-138 and 6.8.0-139 both present it takes 138 -- the older one.
# Two independent `head -1`s is the worse half of it, because the two
# directories could disagree and leave a machine whose GRUB entry names one
# kernel and whose modules are another's. So the kernel is chosen once and the
# version read out of its name.
#
# An installed Starx that has taken a kernel upgrade from the archive has two
# of these, which is exactly when somebody installs onto a second disk.
#
# `|| true` so the checks below can report the failure: under `set -o
# pipefail` a failing ls takes the whole pipeline down and the script exits
# here without saying why.
KERNEL=$(ls "$MNT/boot/vmlinuz-"* 2>/dev/null | sort -V | tail -1 || true)
[ -n "$KERNEL" ] || die "no kernel in /boot -- cannot make this bootable."
KVER=$(basename "$KERNEL" | sed 's/^vmlinuz-//')
KERNEL="/boot/$(basename "$KERNEL")"
[ -d "$MNT/usr/lib/modules/$KVER" ] \
    || warn "   no modules for $KVER -- the installed system may boot without drivers"

# The live initramfs is shipped inside the system as well as on the disc, so an
# installed machine has one without needing to build a new one here.
[ -f "$MNT/boot/initrd.img" ] || die "no /boot/initrd.img in the image."

say ">> Installing the bootloader"
# Whether anything ended up bootable. Both halves are allowed to fail -- a
# BIOS-only machine has no use for the EFI one and the other way round -- but
# both failing means an erased disk that boots nothing, and saying "installed"
# then is the worst thing this script could do.
BOOT_OK=0
mkdir -p "$MNT/boot/grub"
cat > "$MNT/boot/grub/grub.cfg" <<GRUBCFG
# Written by starx-install.
set timeout=3
set default=0

menuentry "Starx" {
    linux $KERNEL root=UUID=$ROOT_UUID rw loglevel=4 console=tty0 console=ttyS0,115200
    initrd /boot/initrd.img
}

menuentry "Starx (verbose)" {
    linux $KERNEL root=UUID=$ROOT_UUID rw loglevel=7 systemd.log_level=debug console=tty0 console=ttyS0,115200
    initrd /boot/initrd.img
}

# A way back in. Locking root -- which the account setup above does -- also
# takes away the shell sulogin would otherwise give in rescue mode, so a
# machine that stops reaching a desktop would have nothing left but typing
# init=/bin/bash at the GRUB prompt from memory. SULOGIN_FORCE hands out the
# root shell anyway, which is what Ubuntu's own recovery entry does.
#
# It is not a hole this opens: anyone who can edit a GRUB entry can already
# pass init=/bin/bash, and there is no password on the menu. It is the
# difference between a recovery that is documented and one you have to know.
menuentry "Starx (recovery shell)" {
    linux $KERNEL root=UUID=$ROOT_UUID rw loglevel=7 systemd.unit=rescue.target systemd.setenv=SYSTEMD_SULOGIN_FORCE=1 console=tty0 console=ttyS0,115200
    initrd /boot/initrd.img
}
GRUBCFG

# BIOS. Harmless on a UEFI-only machine: the BIOS boot partition is simply
# never read.
if [ -d /usr/lib/grub/i386-pc ]; then
    if grub-install --target=i386-pc --boot-directory="$MNT/boot" --recheck "$DISK" >/dev/null; then
        BOOT_OK=1
    else
        warn "   BIOS bootloader failed; this disk will only boot on UEFI."
    fi
else
    warn "   no i386-pc GRUB here; skipping the BIOS bootloader."
fi

# UEFI. --removable writes EFI/BOOT/BOOTX64.EFI, the path firmware looks at
# without being told to, which is what makes the disk boot in a fresh VM that
# has no boot entries yet.
if [ -d /usr/lib/grub/x86_64-efi ]; then
    if grub-install --target=x86_64-efi --efi-directory="$MNT/boot/efi" \
        --boot-directory="$MNT/boot" --removable --recheck >/dev/null; then
        BOOT_OK=1
    else
        warn "   UEFI bootloader failed; this disk will only boot on BIOS."
    fi
else
    warn "   no x86_64-efi GRUB here; skipping the UEFI bootloader."
fi

# --- done -------------------------------------------------------------------

[ "$BOOT_OK" = 1 ] || die "no bootloader could be installed; $DISK will not boot."

sync
umount "$MNT/boot/efi" || warn "   could not unmount the EFI partition; it is still written."
umount "$MNT" || warn "   could not unmount the target; it is still written."
trap - EXIT
rmdir "$MNT" 2>/dev/null || true

echo
say ">> Starx is installed on $DISK"
echo
echo "  Remove the disc and reboot. It logs straight into the desktop."
echo "  Kernel $KVER, root UUID $ROOT_UUID."
echo
