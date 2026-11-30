# starx-update -- updates that never interrupt

An update to a running Starx is a signed bundle of files. The machine checks it,
copies it in at the lowest priority it has, and swaps each file in with one
atomic rename. Nothing is stopped, restarted or paused; a program that is
running keeps the version it started with, and the next time it is started it is
the new one. The two parts that cannot be swapped under a running program wait
for the machine's next restart and never ask for one.

```
  this PC                                              the machine
  -------                                              -----------
  scripts/starx-update-pack.sh  --sign with--> bundle
  scripts/starx-publish-update.ps1 --send-->  ~/.local/state/starx-update/incoming/NAME.starxup
                                                       |
                                           starx-update daemon (root, idle priority, started by starx-init)
                                              1. copies the file where only it can write, deletes the original
                                              2. checks the signature against /etc/starx/update.pub
                                              3. checks the version is higher than the last one applied
                                              4. checks every path and mode against the rules below
                                              5. stages every file, checking its SHA-256, at <= 12 MB/s
                                              6. backs up what it will replace, writes an "applying" marker
                                              7. renames each file into place (atomic), removes marker
                                              8. does what can be done without interrupting anyone
```

## What an update may change

Only `usr/`, `opt/`, `etc/starx/`, `etc/xdg/` and `etc/fonts/`. Never
`usr/sbin/`, `usr/lib/modules/`, `etc/starx/update.pub` (the key itself),
anything setuid/setgid/sticky or writable by group or others, and no path with
`..`, a leading `/`, or a symbolic link on the way. Regular files and deletions
only. The rules are in `manifest.rs` and are checked twice: when a bundle is
made (it refuses to sign what a machine would refuse) and when it arrives.

## What happens to each kind of file

| file | what is done, without interrupting anything |
|---|---|
| any program or data file | replaced by rename; running copies keep the old file until they exit |
| `usr/bin/starx-shell` | the taskbar's keeper starts the new shell beside the old, waits until it has drawn the bar, and asks the old one to go. If a menu, panel, notification card or the lock screen is up, it waits. See `crates/starx-shell/src/keeper.rs` |
| `usr/bin/starx-update` | the daemon starts the new version of itself after the bundle is applied |
| `usr/bin/starx-compositor` | takes effect at the next start of the desktop; nothing is closed |
| `usr/bin/starx-init`, the kernel | take effect at the next start of the machine |

## Commands

```
starx-update keygen KEYFILE                  make a signing key (mode 600); prints the public key, never the secret
starx-update pubkey KEYFILE
starx-update pack --key K --name N --version V --from DIR -o OUT [--note T] [--created T] [--delete PATH]...
starx-update inspect BUNDLE [--pubfile F]    verify and list a bundle
starx-update apply BUNDLE [--pubfile F] [--root /] [--state DIR] [--rate BYTES/S]
starx-update rollback [--root /] [--state DIR]   put back the files the last bundle replaced
starx-update recover  [--root /] [--state DIR]   finish or undo an update that was cut short (the daemon does this at start)
starx-update status   [--state DIR]
starx-update daemon [--state DIR] [--incoming DIR] [--runtime-dir DIR] [--pubfile F] [--interval-ms N] [--rate B/S]
```

The machine runs the daemon when its kernel command line has `starx.update=1`
and the image holds `/usr/bin/starx-update` and `/etc/starx/update.pub`
(`starx-init`, `lite.rs`). The bots' Lite machines have neither.

## Why these choices

* **Own crypto.** Ed25519 and SHA-256/512 are written out in `ed25519.rs` and
  `sha2.rs` (no crates were available offline, and the program has to be a
  single static file with nothing to load). Both are checked against OpenSSL and
  Python's `cryptography` in `tests/vectors.txt`: 675 vectors, with the
  signatures byte-identical.
* **Signed manifest, hashed files.** The signature covers the manifest; the
  manifest holds each file's SHA-256 and size; the payload is checked as it is
  staged. Changing any byte of the bundle either breaks the signature or a hash.
* **Version only goes up.** Replaying an old bundle is refused, even after a
  rollback.
* **Private copy.** The incoming folder belongs to the desktop user; the root
  daemon reads a copy only it can write, so a sender holding the file open
  cannot change it after it was checked. Links, pipes and oversize files are
  refused and removed.
* **Interrupted updates are undone.** An "applying" marker names the backup;
  at the next start `recover()` puts the old files back.

## Key custody

The signing key is made by `scripts/starx-update-pack.sh --init` and kept in
WSL's own disk (`~/.starx-update/signing.key`, mode 600). The public half goes
into the image as `/etc/starx/update.pub`. Lose the key and a machine will not
accept anything new until it gets an image with a new public key.

## Tests

`cargo test -p starx-update` (42 tests: crypto vectors, manifest rules, bundle
tampering and truncation, atomic replace while a reader is reading, rollback,
recovery from a cut-short update, refusal of links and replays, the daemon's
copy-and-file-away behaviour).
