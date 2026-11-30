#!/usr/bin/env python3
"""gen-icons.py -- writes the Starx file manager's icons: folders, the places it shows, and the file types.

    python3 assets/starx-files/tools/gen-icons.py     -> assets/starx-files/icons/Adwaita/scalable/{places,mimetypes}/*.svg

Why this exists: the file manager's folders and documents were Adwaita's flat blue and grey, which is the first thing seen
after opening Files and does not look like the rest of the desktop. Every icon here is drawn from the shell's own colours
(render.rs: mint #34d399, sky #38bdf8, ink #d2d8e8), and every name Adwaita defines for places and mime types is covered, so
a name this set lacks never falls through to a blue Adwaita icon in the middle of a Starx one.

The set is laid over Adwaita, not installed as a theme of its own: GTK on this desktop ignores gtk-icon-theme-name in
settings.ini (measured: a setting that names Humanity changed nothing), so the theme name is always Adwaita, and the way to
change what it draws is to put a directory called icons/Adwaita EARLIER in XDG_DATA_DIRS. `bin/pcmanfm` does that, for the
file manager only. No index.theme is written on purpose: a second one named like the first would be read as its definition.

The generated SVGs are committed; this script is how they were made and how to change them. Plain SVG, no filters (they cost
a rasterisation per icon and per size); gradients and opacity only.
"""
import os
import sys

OUT = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "icons", "Adwaita")

MINT, SKY, VIOLET, ROSE, AMBER, ORANGE, SLATE = "#34d399", "#38bdf8", "#a78bfa", "#fb7185", "#fbbf24", "#fb923c", "#aab4d0"


def svg(body, defs=""):
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">\n'
        "<defs>\n" + defs + "</defs>\n" + body + "</svg>\n"
    )


FOLDER_DEFS = (
    '<linearGradient id="b" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#1fa987"/><stop offset="1" stop-color="#1a7fb3"/></linearGradient>\n'
    '<linearGradient id="f" x1="0.05" y1="0" x2="0.95" y2="1"><stop offset="0" stop-color="#52e8bb"/><stop offset="1" stop-color="#37aef2"/></linearGradient>\n'
    '<linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fff" stop-opacity=".62"/><stop offset=".55" stop-color="#fff" stop-opacity=".10"/><stop offset="1" stop-color="#fff" stop-opacity="0"/></linearGradient>\n'
    '<radialGradient id="s" cx="0.5" cy="0.5" r="0.5"><stop offset="0" stop-color="#000" stop-opacity=".34"/><stop offset="1" stop-color="#000" stop-opacity="0"/></radialGradient>\n'
)


def folder(glyph=""):
    """The folder: a dark back panel with its tab, a lighter front panel, a glass highlight, a rim, a soft shadow."""
    body = (
        '<ellipse cx="32" cy="55.6" rx="25" ry="4" fill="url(#s)"/>\n'
        '<rect x="6" y="9.5" width="23" height="14" rx="4.5" fill="url(#b)"/>\n'
        '<rect x="6" y="14" width="52" height="38" rx="5" fill="url(#b)"/>\n'
        '<rect x="4" y="19" width="56" height="33" rx="5.5" fill="url(#f)"/>\n'
        '<path d="M4 24.5a5.5 5.5 0 0 1 5.5-5.5h45A5.5 5.5 0 0 1 60 24.5V34H4Z" fill="url(#g)"/>\n'
        '<rect x="4.5" y="19.5" width="55" height="32" rx="5" fill="none" stroke="#fff" stroke-opacity=".38"/>\n'
    )
    return svg(body + glyph, FOLDER_DEFS)


def g(inner):
    """A glyph on the folder's front panel, centred on (32, 36)."""
    return '<g fill="#fff" fill-opacity=".96" stroke="none">\n' + inner + "</g>\n"


def gs(inner, w="3"):
    return '<g fill="none" stroke="#fff" stroke-opacity=".96" stroke-width="%s" stroke-linecap="round" stroke-linejoin="round">\n' % w + inner + "</g>\n"


GLYPH = {
    "documents": g('<rect x="24.5" y="27" width="15" height="19" rx="2.5"/>\n<path d="M28 33.5h8M28 38h8M28 42.5h5" stroke="#2f9fd0" stroke-width="1.9" stroke-linecap="round"/>\n'),
    "download": gs('<path d="M32 28.5v12M26.5 35.5l5.5 5.5 5.5-5.5M25.5 46h13"/>\n'),
    "music": g('<circle cx="29" cy="43" r="3.8"/>\n<rect x="31.8" y="28.5" width="2.8" height="14.6" rx="1.2"/>\n<path d="M34.6 28.5l7.4 2.6v5.4l-7.4-2.6Z"/>\n'),
    "pictures": g('<circle cx="39.5" cy="32.5" r="3.2"/>\n<path d="M22.5 46.5l8.5-11.5 5.5 6.5 3.5-4.2 7.5 9.2Z"/>\n'),
    "videos": g('<path d="M28.5 28.5l15 8.5-15 8.5Z"/>\n'),
    "desktop": g('<rect x="22.5" y="28" width="19" height="13" rx="2.2"/>\n<rect x="28" y="43.5" width="8" height="2.4" rx="1.2"/>\n<rect x="30.8" y="41" width="2.4" height="3" />\n'),
    "home": g('<path d="M32 27.5l11.5 10h-3.4V46H35.4v-6h-6.8v6h-4.7v-8.5h-3.4Z"/>\n'),
    "publicshare": g('<circle cx="26.5" cy="33" r="3.6"/>\n<circle cx="37.5" cy="33" r="3.6"/>\n<path d="M19.5 46c0-5 3-7.6 7-7.6s7 2.6 7 7.6Z"/>\n<path d="M30.5 46c0-5 3-7.6 7-7.6s7 2.6 7 7.6Z" fill-opacity=".8"/>\n'),
    "templates": gs('<path d="M25.5 27.5h9.5l5 5V46h-14.5Z" stroke-dasharray="3 2.4"/>\n<path d="M35 27.5v5h5"/>\n', "2.2"),
    "remote": g('<path d="M25.5 45.5a5.5 5.5 0 0 1-.6-10.9 7.5 7.5 0 0 1 14.4-1.6 6.3 6.3 0 0 1 .3 12.5Z"/>\n'),
    "accept": gs('<path d="M32 28v16M24 36h16"/>\n', "3.4"),
    "bookmarks": g('<path d="M32 27.5l3.4 7 7.7 1.1-5.6 5.4 1.3 7.7L32 45l-6.8 3.7 1.3-7.7-5.6-5.4 7.7-1.1Z"/>\n'),
}


def card(glyph="", accent=None, template=False):
    """A document: dark glass paper, a folded corner, a rim, and a glyph that says what kind of file."""
    defs = (
        '<linearGradient id="p" x1="0" y1="0" x2="0.35" y2="1"><stop offset="0" stop-color="#3a4262"/><stop offset="1" stop-color="#1c2030"/></linearGradient>\n'
        '<linearGradient id="k" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#5a6488"/><stop offset="1" stop-color="#363e5c"/></linearGradient>\n'
        '<radialGradient id="s" cx="0.5" cy="0.5" r="0.5"><stop offset="0" stop-color="#000" stop-opacity=".34"/><stop offset="1" stop-color="#000" stop-opacity="0"/></radialGradient>\n'
        '<linearGradient id="a" x1="0" y1="0" x2="1" y2="0"><stop offset="0" stop-color="%s"/><stop offset="1" stop-color="%s"/></linearGradient>\n' % (accent or MINT, accent or SKY)
    )
    dash = ' stroke-dasharray="4 3"' if template else ""
    body = (
        '<ellipse cx="32" cy="58" rx="19" ry="3" fill="url(#s)"/>\n'
        '<path d="M16 4h24l14 14v36a5 5 0 0 1-5 5H16a5 5 0 0 1-5-5V9a5 5 0 0 1 5-5Z" fill="url(#p)"/>\n'
        '<path d="M16 4.5h23.5l14 14V54a4.5 4.5 0 0 1-4.5 4.5H16A4.5 4.5 0 0 1 11.5 54V9A4.5 4.5 0 0 1 16 4.5Z" fill="none" stroke="#fff" stroke-opacity=".24"%s/>\n'
        '<path d="M40 4l14 14H45a5 5 0 0 1-5-5Z" fill="url(#k)"/>\n'
        '<rect x="11" y="49" width="43" height="4" rx="2" fill="url(#a)" fill-opacity=".9"/>\n' % dash
    )
    return svg(body + glyph, defs)


def cg(inner):
    return '<g fill="none" stroke="#c9d1e8" stroke-opacity=".9" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round">\n' + inner + "</g>\n"


def cf(inner, color="#c9d1e8", op=".92"):
    return '<g fill="%s" fill-opacity="%s">\n' % (color, op) + inner + "</g>\n"


CARD = {
    "text": (cg('<path d="M19 22h26M19 29h26M19 36h19M19 43h23"/>\n'), SLATE),
    "script": (cg('<path d="M25 24l-8 9.5 8 9.5M39 24l8 9.5-8 9.5M35 22l-6 23"/>\n').replace("#c9d1e8", SKY), SKY),
    "html": (cg('<path d="M25 24l-8 9.5 8 9.5M39 24l8 9.5-8 9.5"/>\n').replace("#c9d1e8", ORANGE), ORANGE),
    "image": (
        '<rect x="17" y="21" width="30" height="24" rx="3.5" fill="#12151f" fill-opacity=".55" stroke="#c9d1e8" stroke-opacity=".5"/>\n'
        '<circle cx="39" cy="28" r="3" fill="%s"/>\n<path d="M18.5 43.5l8.5-10 5.5 6 3.5-4 8 8Z" fill="%s" fill-opacity=".95"/>\n' % (AMBER, MINT),
        MINT,
    ),
    "audio": (
        '<circle cx="27" cy="41" r="4.6" fill="%s"/>\n<rect x="30.4" y="21" width="3.2" height="19.5" rx="1.4" fill="%s"/>\n<path d="M33.6 21l9.5 3.4v6.4l-9.5-3.4Z" fill="%s"/>\n' % (VIOLET, VIOLET, VIOLET),
        VIOLET,
    ),
    "video": (
        '<rect x="17" y="22" width="30" height="22" rx="4" fill="#12151f" fill-opacity=".55" stroke="#c9d1e8" stroke-opacity=".5"/>\n<path d="M28 27.5l11 5.5-11 5.5Z" fill="%s"/>\n' % ROSE,
        ROSE,
    ),
    "archive": (
        '<rect x="19" y="24" width="26" height="21" rx="3" fill="#12151f" fill-opacity=".5" stroke="%s" stroke-opacity=".9" stroke-width="2"/>\n'
        '<path d="M32 24v21" stroke="%s" stroke-width="3.4" stroke-dasharray="2.6 2.6"/>\n' % (AMBER, AMBER),
        AMBER,
    ),
    "exec": (cg('<path d="M21 26l8 7-8 7M32 42h11"/>\n').replace("#c9d1e8", MINT), MINT),
    "lib": (
        '<rect x="19" y="26" width="12" height="12" rx="2.5" fill="%s" fill-opacity=".9"/>\n<rect x="33" y="26" width="12" height="12" rx="2.5" fill="%s" fill-opacity=".6"/>\n<rect x="26" y="38.5" width="12" height="8" rx="2.5" fill="%s" fill-opacity=".75"/>\n' % (SKY, SKY, SKY),
        SKY,
    ),
    "addon": (
        '<path d="M20 28h8v-3a4 4 0 1 1 8 0v3h8v8h-3a4 4 0 1 0 0 8h3v3H20Z" fill="%s" fill-opacity=".92"/>\n' % MINT,
        MINT,
    ),
    "firmware": (
        '<rect x="22" y="25" width="20" height="20" rx="3" fill="#12151f" fill-opacity=".5" stroke="%s" stroke-width="2"/>\n<path d="M27 21v4M32 21v4M37 21v4M27 45v4M32 45v4M37 45v4M18 30h4M18 35h4M18 40h4M42 30h4M42 35h4M42 40h4" stroke="%s" stroke-width="2" stroke-linecap="round"/>\n' % (AMBER, AMBER),
        AMBER,
    ),
    "generic": (cf('<circle cx="22" cy="26" r="2.2"/><circle cx="32" cy="26" r="2.2"/><circle cx="42" cy="26" r="2.2"/><circle cx="22" cy="35" r="2.2"/><circle cx="32" cy="35" r="2.2"/><circle cx="42" cy="35" r="2.2"/><circle cx="22" cy="44" r="2.2"/><circle cx="32" cy="44" r="2.2"/>\n', SLATE, ".8"), SLATE),
    "certificate": (
        '<circle cx="32" cy="32" r="9" fill="none" stroke="%s" stroke-width="2.6"/>\n<path d="M27.5 39.5l-3 8.5 7.5-3.2 7.5 3.2-3-8.5" fill="%s" fill-opacity=".85"/>\n<circle cx="32" cy="32" r="3.4" fill="%s"/>\n' % (AMBER, AMBER, AMBER),
        AMBER,
    ),
    "font": (
        '<path d="M22 44l8.2-21h3.6L42 44M25.4 37.5h13.2" fill="none" stroke="%s" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round"/>\n' % VIOLET,
        VIOLET,
    ),
    "model": (
        '<path d="M32 21l12 6.5v13L32 47 20 40.5v-13Z" fill="none" stroke="%s" stroke-width="2.4" stroke-linejoin="round"/>\n<path d="M20 27.5l12 6.5 12-6.5M32 34v13" fill="none" stroke="%s" stroke-width="2.4" stroke-linejoin="round"/>\n' % (SKY, SKY),
        SKY,
    ),
    "doc": (
        '<path d="M19 22h26M19 29h26M19 36h26M19 43h15" fill="none" stroke="#c9d1e8" stroke-opacity=".85" stroke-width="2.6" stroke-linecap="round"/>\n',
        SKY,
    ),
    "sheet": (
        '<rect x="18" y="22" width="28" height="24" rx="2.5" fill="#12151f" fill-opacity=".5" stroke="%s" stroke-width="2"/>\n<path d="M18 30h28M18 38h28M27.5 22v24M37 22v24" stroke="%s" stroke-width="1.8"/>\n' % (MINT, MINT),
        MINT,
    ),
    "slides": (
        '<rect x="18" y="22" width="28" height="19" rx="2.5" fill="#12151f" fill-opacity=".5" stroke="%s" stroke-width="2"/>\n<path d="M24 37v-6M30 37v-9M36 37v-4M42 37v-8" stroke="%s" stroke-width="3" stroke-linecap="round"/>\n<path d="M32 41v5M26 47h12" stroke="%s" stroke-width="2.2" stroke-linecap="round"/>\n' % (AMBER, AMBER, AMBER),
        AMBER,
    ),
    "drawing": (
        '<path d="M22 44l3-9 14-14a3.2 3.2 0 0 1 4.5 4.5L29.5 39.5Z" fill="%s" fill-opacity=".92"/>\n<path d="M22 44l5.5-1.5-4-4Z" fill="#c9d1e8"/>\n' % VIOLET,
        VIOLET,
    ),
    "addressbook": (
        '<circle cx="32" cy="29" r="5" fill="%s" fill-opacity=".92"/>\n<path d="M21.5 45c0-6.2 4.7-9.4 10.5-9.4s10.5 3.2 10.5 9.4Z" fill="%s" fill-opacity=".8"/>\n' % (SKY, SKY),
        SKY,
    ),
    "repo": (
        '<rect x="19" y="26" width="26" height="19" rx="3" fill="#12151f" fill-opacity=".5" stroke="%s" stroke-width="2"/>\n<path d="M32 30v10M27.5 36l4.5 4.5 4.5-4.5" fill="none" stroke="%s" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"/>\n' % (MINT, MINT),
        MINT,
    ),
    "preview": (cg('<path d="M18 33s5.5-9 14-9 14 9 14 9-5.5 9-14 9-14-9-14-9Z"/>\n<circle cx="32" cy="33" r="4"/>\n'), SLATE),
    "symlink": (cg('<path d="M20 43c0-8 5-12 14-12h6M34 25l7 6-7 6"/>\n').replace("#c9d1e8", MINT), MINT),
}

CARD["disc"] = (
    '<circle cx="32" cy="33" r="13" fill="#12151f" fill-opacity=".5" stroke="%s" stroke-width="2.2"/>\n'
    '<circle cx="32" cy="33" r="4.2" fill="none" stroke="%s" stroke-width="2.2"/>\n'
    '<path d="M38.5 24.5a13 13 0 0 1 5.5 8" fill="none" stroke="#fff" stroke-opacity=".6" stroke-width="2" stroke-linecap="round"/>\n' % (SKY, SKY),
    SKY,
)


def dialog_icon(kind):
    """The icons of message boxes: a glass disc (or, for a warning, a rounded triangle) with one white glyph."""
    palette = {"question": ("#62d6ff", "#2f8fe0"), "information": ("#62d6ff", "#2f8fe0"), "warning": ("#ffd25a", "#f59e0b"), "error": ("#ff8fa0", "#e5334f")}[kind]
    defs = (
        '<linearGradient id="d" x1="0.1" y1="0" x2="0.9" y2="1"><stop offset="0" stop-color="%s"/><stop offset="1" stop-color="%s"/></linearGradient>\n'
        '<linearGradient id="g" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fff" stop-opacity=".55"/><stop offset=".55" stop-color="#fff" stop-opacity=".06"/><stop offset="1" stop-color="#fff" stop-opacity="0"/></linearGradient>\n'
        '<radialGradient id="s" cx="0.5" cy="0.5" r="0.5"><stop offset="0" stop-color="#000" stop-opacity=".34"/><stop offset="1" stop-color="#000" stop-opacity="0"/></radialGradient>\n' % palette
    )
    if kind == "warning":
        shape = (
            '<path d="M32 7.5c1.7 0 3.1.9 4 2.4l21 36.2c1.7 3-.4 6.8-3.9 6.8H10.9c-3.5 0-5.6-3.8-3.9-6.8L28 9.9c.9-1.5 2.3-2.4 4-2.4Z" fill="url(#d)"/>\n'
            '<path d="M32 7.5c1.7 0 3.1.9 4 2.4l8.3 14.3H19.7L28 9.9c.9-1.5 2.3-2.4 4-2.4Z" fill="url(#g)"/>\n'
        )
        glyph = '<rect x="29.6" y="22" width="4.8" height="17" rx="2.4" fill="#4a2a00" fill-opacity=".85"/><circle cx="32" cy="45.5" r="3" fill="#4a2a00" fill-opacity=".85"/>\n'
    else:
        shape = (
            '<circle cx="32" cy="32" r="25" fill="url(#d)"/>\n<path d="M10 28a22 22 0 0 1 44 0Z" fill="url(#g)"/>\n'
            '<circle cx="32" cy="32" r="24.5" fill="none" stroke="#fff" stroke-opacity=".4"/>\n'
        )
        glyph = {
            "question": '<path d="M24.5 25.5a7.5 7.5 0 1 1 11.2 6.5c-2.3 1.4-3.7 2.6-3.7 5.2" fill="none" stroke="#fff" stroke-width="4.4" stroke-linecap="round" stroke-linejoin="round"/><circle cx="32" cy="45.2" r="3" fill="#fff"/>\n',
            "information": '<circle cx="32" cy="21.5" r="3.4" fill="#fff"/><rect x="29.3" y="28" width="5.4" height="17" rx="2.7" fill="#fff"/>\n',
            "error": '<path d="M23 23l18 18M41 23L23 41" stroke="#fff" stroke-width="5" stroke-linecap="round"/>\n',
        }[kind]
    return svg('<ellipse cx="32" cy="58" rx="20" ry="3" fill="url(#s)"/>\n' + shape + glyph, defs)


TRASH = (
    '<linearGradient id="t" x1="0" y1="0" x2="1" y2="0"><stop offset="0" stop-color="#9aa6c4"/><stop offset=".5" stop-color="#d2d8e8"/><stop offset="1" stop-color="#8e9abb"/></linearGradient>\n'
    '<linearGradient id="l" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#e8edf8"/><stop offset="1" stop-color="#b4bfd9"/></linearGradient>\n'
    '<radialGradient id="s" cx="0.5" cy="0.5" r="0.5"><stop offset="0" stop-color="#000" stop-opacity=".34"/><stop offset="1" stop-color="#000" stop-opacity="0"/></radialGradient>\n'
)


def trash(full=False):
    papers = ""
    if full:
        papers = (
            '<path d="M21 17l5-6 6 5 5-7 6 9Z" fill="#fff" fill-opacity=".92"/>\n<path d="M24 18l4-4 5 4 4-5 5 6Z" fill="%s" fill-opacity=".9"/>\n' % SKY
        )
    body = (
        '<ellipse cx="32" cy="57" rx="19" ry="3.4" fill="url(#s)"/>\n'
        + papers
        + '<path d="M17 22h30l-2.4 31.5a4 4 0 0 1-4 3.5H23.4a4 4 0 0 1-4-3.5Z" fill="url(#t)"/>\n'
        '<path d="M17.4 22.5h29.2l-2.3 31a3.5 3.5 0 0 1-3.5 3H23.2a3.5 3.5 0 0 1-3.5-3Z" fill="none" stroke="#fff" stroke-opacity=".4"/>\n'
        '<path d="M25.5 29v22M32 29v22M38.5 29v22" stroke="#6f7ca0" stroke-opacity=".55" stroke-width="2.4" stroke-linecap="round"/>\n'
        '<rect x="13" y="16" width="38" height="6.5" rx="3.2" fill="url(#l)"/>\n'
        '<rect x="13.5" y="16.5" width="37" height="5.5" rx="2.7" fill="none" stroke="#fff" stroke-opacity=".5"/>\n'
    )
    return svg(body, TRASH)


def network(kind):
    glyph = {
        "server": g('<rect x="23" y="27" width="18" height="6" rx="1.8"/><rect x="23" y="35" width="18" height="6" rx="1.8"/><circle cx="37" cy="30" r="1" fill="#2f9fd0"/><circle cx="37" cy="38" r="1" fill="#2f9fd0"/>\n'),
        "workgroup": g('<rect x="20" y="29" width="12" height="9" rx="1.6"/><rect x="33" y="33" width="12" height="9" rx="1.6" fill-opacity=".8"/><rect x="24" y="40" width="4" height="2"/><rect x="37" y="44" width="4" height="2"/>\n'),
    }[kind]
    return folder(glyph)


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)




def main():
    places = {
        "folder": folder(),
        "folder-documents": folder(GLYPH["documents"]),
        "folder-download": folder(GLYPH["download"]),
        "folder-music": folder(GLYPH["music"]),
        "folder-pictures": folder(GLYPH["pictures"]),
        "folder-videos": folder(GLYPH["videos"]),
        "folder-publicshare": folder(GLYPH["publicshare"]),
        "folder-templates": folder(GLYPH["templates"]),
        "folder-remote": folder(GLYPH["remote"]),
        "folder-drag-accept": folder(GLYPH["accept"]),
        "user-bookmarks": folder(GLYPH["bookmarks"]),
        "user-desktop": folder(GLYPH["desktop"]),
        "user-home": folder(GLYPH["home"]),
        "user-trash": trash(False),
        "user-trash-full": trash(True),
        "network-server": network("server"),
        "network-workgroup": network("workgroup"),
    }
    # the names the file manager asks for that Adwaita does not draw at all
    places["inode-directory"] = places["folder"]
    places["folder-open"] = places["folder"]

    mime = {}
    spec = {
        "text-x-generic": "text", "text-x-preview": "preview", "text-x-script": "script", "text-html": "html",
        "image-x-generic": "image", "audio-x-generic": "audio", "video-x-generic": "video",
        "package-x-generic": "archive", "application-x-archive": "archive", "application-x-compressed-tar": "archive", "application-zip": "archive",
        "application-x-executable": "exec", "application-x-sharedlib": "lib", "application-x-addon": "addon", "application-x-firmware": "firmware",
        "application-x-generic": "generic", "application-certificate": "certificate", "font-x-generic": "font", "model": "model",
        "x-office-document": "doc", "x-office-document-template": "doc", "x-office-spreadsheet": "sheet", "x-office-spreadsheet-template": "sheet",
        "x-office-presentation": "slides", "x-office-presentation-template": "slides", "x-office-drawing": "drawing", "x-office-addressbook": "addressbook",
        "x-package-repository": "repo", "inode-symlink": "symlink", "application-pdf": "doc", "text-markdown": "text",
        "application-octet-stream": "generic", "unknown": "generic",
        "application-x-cd-image": "disc", "application-x-iso9660-image": "disc", "media-optical": "disc",
    }
    for name, kind in spec.items():
        glyph, accent = CARD[kind]
        mime[name] = card(glyph, accent, template=name.endswith("-template"))
    mime["inode-directory"] = places["folder"]

    status = {"dialog-question": dialog_icon("question"), "dialog-information": dialog_icon("information"), "dialog-warning": dialog_icon("warning"), "dialog-error": dialog_icon("error")}
    for name, text in status.items():
        write(os.path.join(OUT, "scalable", "status", name + ".svg"), text)

    for name, text in places.items():
        write(os.path.join(OUT, "scalable", "places", name + ".svg"), text)
    for name, text in mime.items():
        write(os.path.join(OUT, "scalable", "mimetypes", name + ".svg"), text)
    print("wrote %d place icons, %d mime icons and %d dialog icons to %s" % (len(places), len(mime), len(status), OUT))


if __name__ == "__main__":
    sys.exit(main())
