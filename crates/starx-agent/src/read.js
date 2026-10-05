// browser.read, run inside the page through Marionette (WebDriver:ExecuteScript,
// in a private sandbox so the page's own scripts cannot see or disturb it).
//
// Walks the rendered DOM once, in document order, and returns:
//   text   -- the visible text, lightly marked up: "# " headings, "- " list
//             items, " | " between table cells, and a marker where each
//             interactive element sits: [n] before a link or button's text,
//             [n:kind label] for a form field
//   items  -- every visible link, field and button, numbered in that same
//             order, each with its element (the agent keeps the references
//             so browser.click / browser.type can act on "n")
// Hidden things (display:none, visibility:hidden, opacity:0, closed
// <details>, screen-reader-only 1px boxes), scripts, styles and media are
// skipped. Open shadow roots are entered (slots followed); iframes are not.
const opt = arguments[0] || {};
const MAX_ITEMS = opt.max_items || 1500;
const MAX_TEXT = opt.max_text || 400000;
const SCOPE = opt.scope || "auto";
const doc = document;
const win = window;

const SKIP = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "HEAD", "META", "LINK", "SVG", "CANVAS",
  "IFRAME", "FRAME", "OBJECT", "EMBED", "VIDEO", "AUDIO", "MAP", "DATALIST", "OPTION", "OPTGROUP", "PICTURE",
  "SOURCE", "TRACK", "PARAM", "BASE", "TITLE", "math"]);
const BLOCK = new Set(["block", "flex", "grid", "list-item", "table", "table-row", "table-caption", "flow-root",
  "table-row-group", "table-header-group", "table-footer-group", "-webkit-box", "-moz-box"]);
// Blocks that get a blank line around them; other blocks (list items, table
// rows, plain divs) just start a new line.
const PARA = new Set(["P", "H1", "H2", "H3", "H4", "H5", "H6", "UL", "OL", "DL", "TABLE", "BLOCKQUOTE", "PRE",
  "FORM", "FIGURE", "SECTION", "ARTICLE", "HEADER", "FOOTER", "NAV", "ASIDE", "MAIN", "FIELDSET", "DETAILS"]);
// Placeholders that survive whitespace collapsing: a paragraph break, and
// the newlines and spaces of preformatted text.
const P_BREAK = "\u0001", PRE_NL = "\u0002", PRE_SP = "";
let preDepth = 0;

const all = [];
const mainOnly = [];
let textLen = 0;
let inMain = 0;
let frames = 0;
const items = [];

function out(s) {
  if (textLen >= MAX_TEXT) return;
  all.push(s);
  textLen += s.length;
  if (inMain) mainOnly.push(s);
}

function clean(s) {
  return (s || "").replace(/[-​-‍⁠﻿­]/g, "").replace(/\s+/g, " ").trim();
}

function short(s, n) {
  s = clean(s);
  return s.length > n ? s.slice(0, n - 1) + "…" : s;
}

function attr(el, name) {
  const v = el.getAttribute(name);
  return v ? clean(v) : "";
}

// The name a person would read for a control, and whether that name is
// already on screen as text (a <label>), so the marker need not repeat it.
let labelOnScreen = false;
function labelFor(el) {
  labelOnScreen = false;
  let l = attr(el, "aria-label");
  if (l) return l;
  const by = el.getAttribute("aria-labelledby");
  if (by) {
    const t = clean(by.split(/\s+/).map(function (id) {
      const e = doc.getElementById(id);
      return e ? e.textContent : "";
    }).join(" "));
    if (t) { labelOnScreen = true; return t; }
  }
  try {
    if (el.labels && el.labels.length) {
      const t = clean(Array.from(el.labels).map(function (x) { return x.textContent; }).join(" "));
      if (t) { labelOnScreen = true; return t; }
    }
  } catch (e) { /* not labelable */ }
  return attr(el, "placeholder") || attr(el, "title") || attr(el, "name") || attr(el, "id") || "";
}

function ownText(el) {
  let t = "";
  try { t = clean(el.innerText); } catch (e) { t = clean(el.textContent); }
  if (!t) {
    const img = el.querySelector ? el.querySelector("img[alt]") : null;
    if (img) t = attr(img, "alt");
  }
  if (!t) t = attr(el, "aria-label") || attr(el, "title");
  if (!t && typeof el.value === "string") t = clean(el.value);
  if (!t && el.tagName === "INPUT" && (el.type || "").toLowerCase() === "image") t = attr(el, "alt") || "image button";
  return t;
}

function classify(el, tag) {
  const role = (el.getAttribute("role") || "").toLowerCase();
  if (tag === "A" && el.hasAttribute("href")) {
    const href = el.getAttribute("href") || "";
    if (role === "button" || /^\s*javascript:/i.test(href)) return "button";
    return "link";
  }
  if (tag === "BUTTON" || tag === "SUMMARY") return "button";
  if (tag === "INPUT") {
    const t = (el.type || "text").toLowerCase();
    if (t === "hidden") return null;
    if (t === "submit" || t === "button" || t === "reset" || t === "image") return "button";
    return "field";
  }
  if (tag === "TEXTAREA" || tag === "SELECT") return "field";
  if (el.isContentEditable && !(el.parentElement && el.parentElement.isContentEditable)) return "field";
  if (role === "link") return "link";
  if (role === "textbox" || role === "searchbox" || role === "combobox" || role === "spinbutton" || role === "slider") return "field";
  if (role === "button" || role === "tab" || role === "menuitem" || role === "menuitemcheckbox" ||
      role === "menuitemradio" || role === "switch" || role === "checkbox" || role === "radio" || role === "option" ||
      role === "treeitem") return "button";
  if (el.hasAttribute("onclick")) return "button";
  return null;
}

function fieldKind(el, tag) {
  if (tag === "TEXTAREA") return "textarea";
  if (tag === "SELECT") return el.multiple ? "multiselect" : "select";
  if (tag === "INPUT") return (el.type || "text").toLowerCase();
  if (el.isContentEditable) return "editable";
  return (el.getAttribute("role") || "field").toLowerCase();
}

function fieldValue(el, tag, kind, it) {
  if (kind === "checkbox" || kind === "radio") return el.checked ? "checked" : "unchecked";
  if (kind === "password") return el.value ? "(" + el.value.length + " characters, hidden)" : "";
  if (tag === "SELECT") {
    it.options = Array.from(el.options).slice(0, 40).map(function (o) { return short(o.text, 60); });
    return Array.from(el.selectedOptions).map(function (o) { return clean(o.text); }).join(", ");
  }
  if (kind === "file") {
    return el.files && el.files.length ? Array.from(el.files).map(function (f) { return f.name; }).join(", ") : "";
  }
  if (el.isContentEditable && tag !== "INPUT" && tag !== "TEXTAREA") return short(el.innerText, 300);
  if (typeof el.value === "string") return el.value.length > 300 ? el.value.slice(0, 299) + "…" : el.value;
  return attr(el, "aria-valuenow");
}

function visibleBox(el) {
  try {
    if (el.checkVisibility && !el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: false })) return false;
  } catch (e) { /* older engine */ }
  return true;
}

function srOnly(el, cs) {
  if (cs.position !== "absolute" && cs.position !== "fixed") return false;
  const r = el.getBoundingClientRect();
  return r.width <= 1.5 && r.height <= 1.5 && (cs.overflow === "hidden" || cs.clip !== "auto");
}

function walkChildren(el, depth) {
  if (el.shadowRoot) {
    walk(el.shadowRoot, depth + 1);
    return;
  }
  if (el.tagName === "SLOT" && el.assignedNodes) {
    const assigned = el.assignedNodes({ flatten: true });
    if (assigned.length) {
      for (const n of assigned) walk(n, depth + 1);
      return;
    }
  }
  for (let c = el.firstChild; c; c = c.nextSibling) walk(c, depth + 1);
}

function walk(node, depth) {
  if (depth > 500) return;
  const nt = node.nodeType;
  if (nt === 3) {
    const p = node.parentElement;
    if (p && p.__starxHidden) return;
    // Icon-font glyphs (private-use characters) mean nothing as text.
    const t = node.data && node.data.replace(/[-]/g, "");
    if (!t) return;
    if (preDepth > 0) out(t.replace(/\r/g, "").replace(/\n/g, PRE_NL).replace(/[ \t]/g, PRE_SP));
    else if (/\S/.test(t)) out(t.replace(/\s+/g, " "));
    else out(" ");
    return;
  }
  if (nt === 11) { // shadow root or fragment
    for (let c = node.firstChild; c; c = c.nextSibling) walk(c, depth + 1);
    return;
  }
  if (nt !== 1) return;
  const el = node;
  const tag = (el.tagName || "").toUpperCase();
  if (SKIP.has(tag) || SKIP.has(el.tagName)) {
    if (tag === "IFRAME" || tag === "FRAME") frames++;
    return;
  }
  if (tag === "BR") { out("\n"); return; }
  let cs;
  try { cs = win.getComputedStyle(el); } catch (e) { cs = null; }
  if (!cs) return;
  if (cs.display === "none" || cs.contentVisibility === "hidden") return;
  if (cs.opacity === "0") return;
  if (!visibleBox(el)) return;
  if (srOnly(el, cs)) return;
  const shown = cs.visibility === "visible";
  const isMain = el === mainEl;
  if (isMain) inMain++;
  const block = BLOCK.has(cs.display) || tag === "P" || tag === "DIV" && cs.display !== "inline" && cs.display !== "inline-block" && cs.display !== "contents";
  const brk = PARA.has(tag) ? P_BREAK : "\n";
  if (block) out(brk);
  const pre = cs.whiteSpace && (cs.whiteSpace.indexOf("pre") === 0 || cs.whiteSpace === "break-spaces");
  if (pre) preDepth++;
  if (/^H[1-6]$/.test(tag)) out("#".repeat(+tag[1]) + " ");
  else if (tag === "LI") out("- ");
  else if (cs.display === "table-cell") out(" | ");
  else if (tag === "HR") out(P_BREAK + "---" + P_BREAK);
  else if (tag === "IMG" && shown) {
    const alt = attr(el, "alt");
    if (alt && alt.length > 2 && !el.closest("a,button")) out(" [image: " + short(alt, 80) + "] ");
  }

  const kind = shown && items.length < MAX_ITEMS ? classify(el, tag) : null;
  let skipChildren = false;
  if (kind) {
    const n = items.length + 1;
    const it = { n: n, kind: kind, el: el };
    if (el.disabled || el.getAttribute("aria-disabled") === "true") it.disabled = true;
    let visibleText = "";
    try { visibleText = clean(el.innerText); } catch (e) { visibleText = ""; }
    if (kind === "link") {
      it.text = short(ownText(el), 120);
      it.href = el.href || el.getAttribute("href") || "";
      out("[" + n + "]");
      // An icon link has no text of its own: say what it is called.
      if (!visibleText && it.text) { out(it.text + " "); skipChildren = true; }
    } else if (kind === "button") {
      it.text = short(ownText(el) || labelFor(el), 120);
      const role = (el.getAttribute("role") || "").toLowerCase();
      if (role === "checkbox" || role === "switch" || role === "radio" || role === "tab" || role === "option") {
        const st = el.getAttribute("aria-checked") || el.getAttribute("aria-selected") || el.getAttribute("aria-pressed");
        if (st) it.state = st;
      }
      out("[" + n + "]");
      if (tag === "INPUT" || (!visibleText && it.text)) { out(it.text + " "); skipChildren = true; }
    } else {
      const fk = fieldKind(el, tag);
      it.ftype = fk;
      it.label = short(labelFor(el), 80);
      const shownLabel = labelOnScreen ? "" : it.label;
      it.value = fieldValue(el, tag, fk, it);
      if (el.required) it.required = true;
      // [n:kind label=value]: the label only when it is not already on
      // screen, the value so a filled form reads as filled.
      let mark = "[" + n + ":" + fk + (shownLabel ? " " + short(shownLabel, 40) : "");
      if (fk === "checkbox" || fk === "radio") mark += el.checked ? "=on" : "=off";
      else if (fk === "password") mark += it.value ? "=(" + el.value.length + " chars)" : "";
      else if (it.value) mark += "=" + JSON.stringify(short(it.value, 40));
      out(" " + mark + "] ");
      skipChildren = true;
    }
    items.push(it);
  }
  if (!shown) el.__starxHidden = true;
  if (!skipChildren) walkChildren(el, depth);
  if (!shown) delete el.__starxHidden;
  if (pre) preDepth--;
  if (block) out(brk);
  if (isMain) inMain--;
}

function findMain() {
  if (SCOPE === "page") return null;
  const cands = doc.querySelectorAll("main, [role=main]");
  for (const c of cands) {
    if (visibleBox(c)) return c;
  }
  const arts = doc.querySelectorAll("article");
  if (arts.length === 1 && visibleBox(arts[0])) return arts[0];
  return null;
}

function finish(parts) {
  let s = parts.join("");
  s = s.replace(/[​-‍⁠﻿­]/g, "");
  s = s.replace(/[ \t ]+/g, " ");
  // Any run of plain line breaks is one newline; any run that holds a
  // paragraph break is one blank line.
  s = s.replace(/[ \n]*\n[ \n]*/g, "\n");
  s = s.replace(/[ \n\u0001]*\u0001[ \n\u0001]*/g, "\n\n");
  s = s.replace(/\n(?: ?\| ?)+/g, "\n| ");
  s = s.replace(/\u0002/g, "\n").replace(//g, " ");
  return s.trim();
}

const mainEl = findMain();
const root = doc.body || doc.documentElement;
if (root) walk(root, 0);
const allText = finish(all);
let text = allText;
let scope = "page";
if (mainEl) {
  const m = finish(mainOnly);
  // Only worth it when the main region holds most of what matters.
  if (m.length >= 200 || m.length >= allText.length * 0.5) {
    text = m;
    scope = "main";
  }
}
const se = doc.scrollingElement || doc.documentElement;
return {
  title: doc.title || "",
  url: String(win.location.href),
  text: text,
  scope: scope,
  frames: frames,
  items: items,
  scroll: {
    y: Math.round(win.scrollY || 0),
    height: se ? se.scrollHeight : 0,
    viewport: win.innerHeight || 0
  }
};
