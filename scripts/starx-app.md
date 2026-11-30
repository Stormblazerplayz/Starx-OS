# starx-app: apps on a person's Starx, no root

`scripts/starx-app` and `scripts/xdg-open` are for **a person's own Starx machine**. They are not part of
Starx Lite: Lite is the Orbit bots' image and nothing else (Storm, 2026-10-06: "Starx lite should only be
for the bots"). Nothing in `lite/` installs or ships them.

The images have no curl and no wget; they do have Python (and `dpkg-deb`). `starx-app` puts apps under the
user's home folder: programs in `~/.local/opt`, launchers in `~/.local/bin`, a menu entry in
`~/.local/share/applications` (the start menu already scans there), and a record in
`~/.local/share/starx-app/installed.json`.

    starx-app list [--check]      what it can install, what is installed
    starx-app install claude-desktop | claude-code
    starx-app update NAME | remove NAME
    starx-app                     in a terminal: a numbered chooser (the menu's "Install apps")

Downloads are checked, not trusted: the TLS connection must verify (the tool never turns that off and says
so if something re-signs it) and the file must match the SHA-256 in the publisher's own index or manifest
(Claude Desktop: Anthropic's apt `Packages` index, newest version; Claude Code: the release manifest). A bad
download is deleted. What the tool cannot do is check the publisher's GPG signature (no gpg in the images);
that was done by hand on the host for the versions tested (2026-10-06: manifest 2.1.292 and apt index, key
31DD DE24 DDFA B679 F42D 7BD2 BAA9 29FF 1A7E CACE).

Claude Desktop is an Electron app: it needs libnss3 and friends, which the minimal images lack, so the
install borrows Firefox's copies (`/opt/firefox/libnss3.so`, `libnspr4.so`, `libmozsqlite3.so`, ... without
`libmozsqlite3` Chromium dies with `FATAL nss_util.cc nss_error=-5925`) into
`~/.local/opt/claude-desktop/libs` and runs the app with `--ozone-platform=wayland --disable-gpu`. It
registers `x-scheme-handler/claude` in `~/.config/mimeapps.list` (and writes a `mimeinfo.cache`) so the
browser's sign-in can hand back to the app.

`xdg-open` is a small Python stand-in (apps call it to open a link): a scheme with a registered app goes to
that app, other web links to `starx-browser`, folders to the file manager, html/pdf/text/pictures to the
browser; `XDG_OPEN_DRY=1` prints what it would run. `starx-app` writes the same file to `~/.local/bin` when
the image does not have one (the copy inside `starx-app` and `scripts/xdg-open` must stay identical).

## Where it was checked, and where it was not

Checked 2026-10-06 on `starx-win` and `starx-motion` (orbitvm machines that, at the time, booted the Lite
image: it was the only image orbitvm ran): both Claude apps installed from scratch with this tool in about
4 minutes of downloads, Claude Desktop opened to its welcome screen, `claude --version` printed 2.1.292, and
both show in the start menu's "All apps" (rendered with `starx-shell --snapshot-menu`). On `starx-motion`
"Get started" loaded the real Sign In page from claude.ai.

NOT checked: anything on the full Starx image (it was never run there); the whole sign-in round trip (it
needs a person's login); `xdg-open` actually starting Firefox for a link (dry run only); the Settings > Apps
page, which still says it is not a software store (`crates/starx-shell/src/store.rs`).

NOT wired in: `iso/build-iso.sh` does not install it yet (it installs `starx-claude`, the older Claude Code
helper, today). Nothing has been built or committed.
