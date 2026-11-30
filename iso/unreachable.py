"""What is installed on the rootfs that nothing asked for.

Roots are the packages build-rootfs.sh names, plus everything dpkg marks
required, important or essential -- the base system, which is installed
because it is the base system and not because anything depends on it. From
those, follow Depends and Pre-Depends and mark what is reachable. This build
installs no Recommends, so Recommends are deliberately not followed: doing so
would keep alive exactly the packages a removed browser suggested.

What is left over is on the image because something that has since been taken
out of the package list once pulled it in. The tree is reused between builds,
so nothing removes it on its own.

This reports. It does not delete, and it should not be made to: run against a
shipping tree it called the running kernel unreachable, because
linux-image-virtual depends on a versioned name it could not resolve. A prune
driven by this would have produced an image with no kernel. Read the list,
then name what you want gone in prune-rootfs.sh.

    python3 unreachable.py <tree> <file listing wanted package names>
"""

import re
import sys


# The third word of a Status line, for a package whose files are on disk.
#
# Not just "installed". Every package on this tree is unpacked by
# `dpkg --root` with no chroot to configure it in, so the usual state here is
# `install ok triggers-pending` -- glib and hicolor-icon-theme both sit in it.
# Testing for "installed" alone reads those as absent, which makes eighty
# packages look like they have unmet dependencies and hides whatever is really
# unreachable underneath the noise. `config-files` and `not-installed` are the
# two that genuinely mean the files are gone.
PRESENT = (
    "installed",
    "unpacked",
    "half-configured",
    "half-installed",
    "triggers-pending",
    "triggers-awaited",
)


def read_status(tree):
    """Installed packages from a dpkg status file, and what they provide."""
    path = tree + "/var/lib/dpkg/status"
    text = open(path, encoding="utf-8", errors="replace").read()
    packages, provides = {}, {}
    for block in text.split("\n\n"):
        fields = {}
        for line in block.split("\n"):
            m = re.match(r"^([A-Za-z-]+): ?(.*)$", line)
            if m:
                fields[m.group(1)] = m.group(2)
        name = fields.get("Package")
        # A purged package is still a block in this file, so the state has to
        # be read rather than assumed from the block existing.
        state = fields.get("Status", "").split()
        if not name or not state or state[-1] not in PRESENT:
            continue
        packages[name] = fields
        for virtual in re.split(r",\s*", fields.get("Provides", "")):
            virtual = virtual.split()[0] if virtual.strip() else ""
            if virtual:
                provides.setdefault(virtual, []).append(name)
    return packages, provides


def main(tree, wanted_file):
    packages, provides = read_status(tree)
    wanted = set(open(wanted_file).read().split())

    def resolve(name):
        """Real installed packages that satisfy a dependency name."""
        name = name.split(":")[0]
        if name in packages:
            return [name]
        return provides.get(name, [])

    roots = set()
    for name, fields in packages.items():
        if name in wanted or name.split(":")[0] in wanted:
            roots.add(name)
        elif fields.get("Priority") in ("required", "important"):
            roots.add(name)
        elif fields.get("Essential") == "yes":
            roots.add(name)

    seen, queue = set(roots), list(roots)
    while queue:
        name = queue.pop()
        for key in ("Depends", "Pre-Depends"):
            for group in re.split(r",\s*", packages[name].get(key, "")):
                # "a | b" is satisfied by either, and both may be installed.
                for alternative in group.split("|"):
                    dep = alternative.strip().split()
                    if not dep:
                        continue
                    for real in resolve(dep[0]):
                        if real not in seen:
                            seen.add(real)
                            queue.append(real)

    dead = sorted(
        (int(packages[n].get("Installed-Size", "0") or 0), n)
        for n in packages
        if n not in seen
    )
    dead.reverse()
    total = sum(size for size, _ in dead) // 1024
    # `Installed-Size` is what the package *declares*, not what is on this
    # tree. The two come apart here: packages are unpacked rootless with
    # --force-depends, translations and documentation are often not present,
    # and iso-codes declares 19 MB while occupying 1.5 MB of actual files. So
    # this is an ordering, not a measurement -- `du` the path before deciding
    # something is worth removing.
    print("  %d installed, %d reachable, %d not (%d MB as declared)"
          % (len(packages), len(seen), len(dead), total))
    # Only the ones big enough to be worth a person's time. The tail is a long
    # list of 44 KB shared libraries and printing it trains people to skip the
    # whole report.
    for size, name in dead:
        if size >= 1024:
            print("      %5d MB  %s" % (size // 1024, name))


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
