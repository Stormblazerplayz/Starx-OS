//! The Starx browser.
//!
//! Starx's own chrome — tabs, address bar, history controls, styling — wrapped
//! around WebKitGTK, which does the one job that cannot be written here. A
//! rendering engine is a decade of work by thousands of people; a browser is
//! the part around it, and that part is ours.
//!
//! The chrome is drawn entirely from the CSS below rather than from the system
//! theme, so it matches the rest of Starx on a machine with no theme installed
//! at all — which is exactly what the ISO is. The accent follows the one chosen
//! in Settings, so changing it there changes the browser too.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::gdk;
use gtk::prelude::*;
use webkit2gtk::{SettingsExt as WebkitSettingsExt, WebView, WebViewExt};

/// Where a new tab starts. A blank page rather than somebody's portal: this is
/// a browser, not an advertisement.
const HOME: &str = "about:blank";

/// What a bare word becomes. DuckDuckGo because it does not require a key and
/// does not track the query back to a profile.
const SEARCH: &str = "https://duckduckgo.com/?q=";

fn accent() -> String {
    let dir = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    let text = std::fs::read_to_string(format!("{dir}/starx/settings")).unwrap_or_default();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("accent=") {
            let v = v.trim().trim_start_matches("0x");
            if u32::from_str_radix(v, 16).is_ok() {
                return format!("#{v}");
            }
        }
    }
    // The same default the shell uses when nothing has been chosen.
    "#3b82f6".to_string()
}

/// Turn what was typed into something to load.
///
/// The rule every browser uses: if it looks like an address, treat it as one;
/// otherwise search. "Looks like" means a scheme, or a dot with no spaces —
/// which is why `localhost:8080` works and `how do i` does not become a URL.
fn to_uri(input: &str) -> String {
    let s = input.trim();
    if s.is_empty() {
        return HOME.to_string();
    }
    if s.contains("://") || s.starts_with("about:") || s.starts_with("file:") {
        return s.to_string();
    }
    let looks_like_host = !s.contains(' ')
        && (s.contains('.') || s.starts_with("localhost") || s.split(':').next().unwrap_or("") == "localhost");
    if looks_like_host {
        format!("https://{s}")
    } else {
        format!("{SEARCH}{}", urlencode(s))
    }
}

/// Percent-encode a search term. Small enough not to warrant a dependency.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Trim a title to something that fits a tab.
fn short(title: &str) -> String {
    let t = title.trim();
    if t.is_empty() {
        return "New tab".to_string();
    }
    if t.chars().count() <= 22 {
        return t.to_string();
    }
    let mut out: String = t.chars().take(21).collect();
    out.push('…');
    out
}

struct Browser {
    notebook: gtk::Notebook,
    url: gtk::Entry,
    back: gtk::Button,
    forward: gtk::Button,
    progress: gtk::ProgressBar,
}

impl Browser {
    /// The web view on the page currently shown, if there is one.
    fn current(&self) -> Option<WebView> {
        let page = self.notebook.current_page()?;
        self.notebook.nth_page(Some(page))?.downcast::<WebView>().ok()
    }

    /// Bring the address bar and history buttons in line with the active tab.
    ///
    /// Called on every event that could change any of them, because the
    /// alternative — updating each from its own handler — leaves the bar
    /// showing the previous tab's address after a switch.
    fn sync(&self) {
        let Some(view) = self.current() else { return };
        let uri = view.uri().map(|s| s.to_string()).unwrap_or_default();
        // Do not fight the user for the entry: rewriting it while they are
        // typing an address is the single most irritating thing a browser can
        // do, and page loads fire this repeatedly.
        if !self.url.has_focus() {
            self.url.set_text(if uri == HOME { "" } else { &uri });
        }
        self.back.set_sensitive(view.can_go_back());
        self.forward.set_sensitive(view.can_go_forward());

        let p = view.estimated_load_progress();
        let loading = view.is_loading() && p < 1.0;
        self.progress.set_visible(loading);
        self.progress.set_fraction(p);
    }
}

fn new_tab(browser: &Rc<RefCell<Option<Rc<Browser>>>>, notebook: &gtk::Notebook, uri: &str) {
    let view = WebView::new();

    if let Some(settings) = WebViewExt::settings(&view) {
        settings.set_enable_developer_extras(true);
        settings.set_enable_smooth_scrolling(true);
        settings.set_javascript_can_open_windows_automatically(false);
        // Identify as a real browser. Sites serve broken layouts to anything
        // they do not recognise, which would look like our bug.
        settings.set_user_agent_with_application_details(Some("Starx"), Some("0.1"));
    }

    // --- the tab's own label, with a close button -------------------------
    let label_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let label = gtk::Label::new(Some("New tab"));
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    // Both bounds, and the lower one matters: with only a maximum, GTK gives
    // the label its minimum — which for an ellipsized label is the ellipsis
    // itself, so every tab read "…".
    label.set_width_chars(14);
    label.set_max_width_chars(22);
    label.set_xalign(0.0);
    let close = gtk::Button::new();
    close.set_relief(gtk::ReliefStyle::None);
    close.add(&gtk::Label::new(Some("\u{00d7}")));
    close.style_context().add_class("tab-close");
    label_box.pack_start(&label, true, true, 0);
    label_box.pack_end(&close, false, false, 0);
    label_box.show_all();

    let page = notebook.append_page(&view, Some(&label_box));
    notebook.set_tab_reorderable(&view, true);
    view.show();
    notebook.set_current_page(Some(page));

    // Closing removes this page wherever it has been dragged to, which is why
    // the view is looked up rather than the index remembered.
    {
        let notebook = notebook.clone();
        let view = view.clone();
        close.connect_clicked(move |_| {
            if let Some(n) = notebook.page_num(&view) {
                notebook.remove_page(Some(n));
            }
            if notebook.n_pages() == 0 {
                gtk::main_quit();
            }
        });
    }

    {
        let label = label.clone();
        view.connect_title_notify(move |v| {
            label.set_text(&short(&v.title().map(|s| s.to_string()).unwrap_or_default()));
        });
    }

    for signal in ["uri", "estimated-load-progress", "is-loading"] {
        let browser = browser.clone();
        view.connect_notify_local(Some(signal), move |_, _| {
            if let Some(b) = browser.borrow().as_ref() {
                b.sync();
            }
        });
    }

    view.load_uri(uri);
}

/// Point WebKit at its helper processes when they are not where it expects.
///
/// WebKit runs the network, GPU and page work in separate processes, and it
/// hard-codes their location at build time — /usr/lib/.../webkit2gtk-4.1. On
/// this machine WebKit was unpacked into a prefix instead of installed, so that
/// path does not exist and the first page load kills the browser with "Failed
/// to spawn child process". On the ISO WebKit is a real package and the default
/// is right, so this only does something when it needs to.
fn locate_webkit_helpers() {
    if std::env::var_os("WEBKIT_EXEC_PATH").is_some() {
        return;
    }
    const DEFAULT: &str = "/usr/lib/x86_64-linux-gnu/webkit2gtk-4.1";
    if std::path::Path::new(DEFAULT).is_dir() {
        return;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let prefix = format!("{home}/.local/prefix{DEFAULT}");
    if std::path::Path::new(&prefix).join("WebKitNetworkProcess").is_file() {
        std::env::set_var("WEBKIT_EXEC_PATH", &prefix);
        std::env::set_var("WEBKIT_INJECTED_BUNDLE_PATH", format!("{prefix}/injected-bundle"));
    }
}

fn main() {
    locate_webkit_helpers();

    if let Err(e) = gtk::init() {
        eprintln!("[browser] no display: {e}");
        std::process::exit(1);
    }

    // --- styling -----------------------------------------------------------
    let css = gtk::CssProvider::new();
    let sheet = format!(
        "
        window, headerbar {{ background: #14151f; color: #ecf0fa; }}
        headerbar {{ border-bottom: 1px solid rgba(255,255,255,0.07); }}
        button {{
            background: rgba(255,255,255,0.06);
            color: #ecf0fa;
            border: none;
            border-radius: 9px;
            padding: 4px 10px;
            margin: 0 2px;
        }}
        button:hover {{ background: rgba(255,255,255,0.13); }}
        button:disabled {{ color: rgba(236,240,250,0.28); background: rgba(255,255,255,0.03); }}
        button.tab-close {{ padding: 0 4px; margin: 0; background: transparent; }}
        button.tab-close:hover {{ background: rgba(244,63,94,0.75); }}
        entry {{
            background: rgba(255,255,255,0.07);
            color: #ecf0fa;
            border: 1px solid transparent;
            border-radius: 10px;
            padding: 6px 12px;
        }}
        entry:focus {{ border-color: {accent}; background: rgba(255,255,255,0.10); }}
        notebook header {{ background: #14151f; border: none; }}
        notebook tab {{
            background: transparent;
            color: rgba(236,240,250,0.6);
            padding: 4px 8px;
            border: none;
        }}
        notebook tab:checked {{
            color: #ecf0fa;
            box-shadow: inset 0 -2px 0 {accent};
        }}
        progressbar trough {{ background: transparent; min-height: 2px; }}
        progressbar progress {{ background: {accent}; min-height: 2px; }}
        ",
        accent = accent()
    );
    if css.load_from_data(sheet.as_bytes()).is_ok() {
        if let Some(screen) = gdk::Screen::default() {
            gtk::StyleContext::add_provider_for_screen(
                &screen,
                &css,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    }

    // --- chrome ------------------------------------------------------------
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_default_size(1100, 720);
    window.set_title("Starx Browser");

    let header = gtk::HeaderBar::new();
    header.set_show_close_button(true);
    header.set_title(Some("Starx Browser"));

    let back = gtk::Button::with_label("\u{2039}");
    let forward = gtk::Button::with_label("\u{203a}");
    let reload = gtk::Button::with_label("\u{21bb}");
    let newtab = gtk::Button::with_label("+");
    let url = gtk::Entry::new();
    url.set_placeholder_text(Some("Search, or enter an address"));
    url.set_width_chars(60);

    header.pack_start(&back);
    header.pack_start(&forward);
    header.pack_start(&reload);
    header.set_custom_title(Some(&url));
    header.pack_end(&newtab);
    window.set_titlebar(Some(&header));

    let notebook = gtk::Notebook::new();
    notebook.set_scrollable(true);
    notebook.set_show_border(false);

    let progress = gtk::ProgressBar::new();
    progress.set_no_show_all(true);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.pack_start(&progress, false, false, 0);
    root.pack_start(&notebook, true, true, 0);
    window.add(&root);

    // The browser needs to exist before the tabs that call back into it, and
    // the tabs need to exist before it has anything to show. One cell, filled
    // once, breaks the circle without leaking a reference.
    let cell: Rc<RefCell<Option<Rc<Browser>>>> = Rc::new(RefCell::new(None));
    let browser = Rc::new(Browser {
        notebook: notebook.clone(),
        url: url.clone(),
        back: back.clone(),
        forward: forward.clone(),
        progress: progress.clone(),
    });
    *cell.borrow_mut() = Some(browser.clone());

    // --- behaviour ---------------------------------------------------------
    {
        let b = browser.clone();
        back.connect_clicked(move |_| {
            if let Some(v) = b.current() {
                v.go_back();
            }
        });
    }
    {
        let b = browser.clone();
        forward.connect_clicked(move |_| {
            if let Some(v) = b.current() {
                v.go_forward();
            }
        });
    }
    {
        let b = browser.clone();
        reload.connect_clicked(move |_| {
            if let Some(v) = b.current() {
                v.reload();
            }
        });
    }
    {
        let cell = cell.clone();
        let notebook = notebook.clone();
        let url = url.clone();
        newtab.connect_clicked(move |_| {
            new_tab(&cell, &notebook, HOME);
            url.grab_focus();
        });
    }
    {
        let b = browser.clone();
        url.connect_activate(move |entry| {
            let target = to_uri(&entry.text());
            if let Some(v) = b.current() {
                v.load_uri(&target);
            }
            // Focus the page, so the next keystroke scrolls rather than edits.
            if let Some(v) = b.current() {
                v.grab_focus();
            }
        });
    }
    {
        let b = browser.clone();
        notebook.connect_switch_page(move |_, _, _| b.sync());
    }

    // --- keys --------------------------------------------------------------
    {
        let cell = cell.clone();
        let b = browser.clone();
        let notebook = notebook.clone();
        let url = url.clone();
        window.connect_key_press_event(move |_, key| {
            let ctrl = key.state().contains(gdk::ModifierType::CONTROL_MASK);
            let alt = key.state().contains(gdk::ModifierType::MOD1_MASK);
            match (ctrl, alt, key.keyval()) {
                (true, _, gdk::keys::constants::l) => {
                    url.grab_focus();
                    url.select_region(0, -1);
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::t) => {
                    new_tab(&cell, &notebook, HOME);
                    url.grab_focus();
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::w) => {
                    if let Some(n) = notebook.current_page() {
                        notebook.remove_page(Some(n));
                    }
                    if notebook.n_pages() == 0 {
                        gtk::main_quit();
                    }
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::r) => {
                    if let Some(v) = b.current() {
                        v.reload();
                    }
                    glib::Propagation::Stop
                }
                (_, true, gdk::keys::constants::Left) => {
                    if let Some(v) = b.current() {
                        v.go_back();
                    }
                    glib::Propagation::Stop
                }
                (_, true, gdk::keys::constants::Right) => {
                    if let Some(v) = b.current() {
                        v.go_forward();
                    }
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
    }

    window.connect_delete_event(|_, _| {
        gtk::main_quit();
        glib::Propagation::Proceed
    });

    // A URL on the command line opens in the first tab, so the browser can be
    // the handler for a link.
    let start = std::env::args().nth(1).map(|a| to_uri(&a)).unwrap_or_else(|| HOME.to_string());
    new_tab(&cell, &notebook, &start);

    window.show_all();
    progress.hide();
    url.grab_focus();
    gtk::main();
}
