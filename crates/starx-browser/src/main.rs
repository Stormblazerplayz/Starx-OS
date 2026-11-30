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
use webkit2gtk::{
    DownloadExt, FindController, FindControllerExt, FindOptions, NavigationPolicyDecision,
    NavigationPolicyDecisionExt, PolicyDecisionExt, PolicyDecisionType,
    ResponsePolicyDecision, ResponsePolicyDecisionExt, SettingsExt as WebkitSettingsExt,
    URIRequestExt, URIResponseExt, WebContext, WebContextExt, WebView, WebViewExt,
};

mod store;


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
    reload: gtk::Button,
    progress: gtk::ProgressBar,
    star: gtk::Button,
    books: gtk::Button,
    find_bar: gtk::Box,
    find_entry: gtk::Entry,
    find_label: gtk::Label,
    status: gtk::Label,
    history: RefCell<store::History>,
    bookmarks: RefCell<store::Bookmarks>,
    /// Addresses offered under the entry, as an ordered list the completion
    /// reads. Rebuilt as you type, from history.
    completions: gtk::ListStore,
    /// The bookmarks menu currently open, if any.
    menu: RefCell<Option<gtk::Menu>>,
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

        // Filled star for a page already kept, hollow otherwise.
        let saved = self.bookmarks.borrow().contains(&uri);
        self.star.set_label(if saved { "\u{2605}" } else { "\u{2606}" });

        let p = view.estimated_load_progress();
        let loading = view.is_loading() && p < 1.0;
        self.progress.set_visible(loading);
        self.progress.set_fraction(p);
        self.set_reload_face(loading);
    }

    /// Note a finished page load in history.
    fn remember(&self, view: &WebView) {
        let uri = view.uri().map(|s| s.to_string()).unwrap_or_default();
        let title = view.title().map(|s| s.to_string()).unwrap_or_default();
        self.history.borrow_mut().record(&uri, &title);
    }

    /// Fill in the title of somewhere already recorded.
    fn remember_title(&self, view: &WebView) {
        let uri = view.uri().map(|s| s.to_string()).unwrap_or_default();
        let title = view.title().map(|s| s.to_string()).unwrap_or_default();
        self.history.borrow_mut().retitle(&uri, &title);
    }

    /// Offer addresses from history for what has been typed so far.
    fn suggest(&self) {
        let typed = self.url.text().to_string();
        self.completions.clear();
        for (url, title) in self.history.borrow().matches(&typed, 8) {
            let shown = if title.is_empty() {
                url.clone()
            } else {
                format!("{url}  —  {title}")
            };
            let row = self.completions.append();
            self.completions.set(&row, &[(0, &shown), (1, &url)]);
        }
    }

    /// Say something briefly along the bottom of the window.
    ///
    /// It clears itself after a few seconds. A status line that stays put ends
    /// up describing something that finished long ago, which is worse than an
    /// empty one.
    fn say(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_visible(!text.is_empty());
        let status = self.status.clone();
        let shown = text.to_string();
        glib::timeout_add_seconds_local_once(6, move || {
            // Only if nothing else has been said since.
            if status.text() == shown {
                status.set_text("");
                status.hide();
            }
        });
    }

    /// Drop the bookmark list open under its button.
    ///
    /// Rebuilt on every open rather than kept in step with the list: it is a
    /// handful of rows, and a stale menu is a worse bug than a rebuilt one is
    /// a cost.
    fn show_bookmarks(&self) {
        let menu = gtk::Menu::new();
        let saved = self.bookmarks.borrow();
        if saved.all().is_empty() {
            let item = gtk::MenuItem::with_label("No bookmarks yet");
            item.set_sensitive(false);
            menu.append(&item);
        }
        for (uri, title) in saved.all() {
            let label = if title.is_empty() { uri.clone() } else { title.clone() };
            let item = gtk::MenuItem::with_label(&short(&label));
            item.set_tooltip_text(Some(uri));
            let notebook = self.notebook.clone();
            let uri = uri.clone();
            item.connect_activate(move |_| {
                if let Some(page) = notebook.nth_page(notebook.current_page()) {
                    if let Ok(view) = page.downcast::<WebView>() {
                        view.load_uri(&uri);
                    }
                }
            });
            menu.append(&item);
        }
        drop(saved);
        // Held here rather than dropped on the floor. A menu built on every
        // open and never kept is a widget tree leaked per click; keeping the
        // latest one means there is only ever the one.
        *self.menu.borrow_mut() = Some(menu.clone());
        menu.show_all();
        menu.popup_at_widget(
            &self.books,
            gdk::Gravity::SouthWest,
            gdk::Gravity::NorthWest,
            None,
        );
    }

    fn find_controller(&self) -> Option<FindController> {
        self.current().and_then(|v| v.find_controller())
    }

    /// Run the current search from the top.
    fn find(&self, forward: bool) {
        let Some(fc) = self.find_controller() else { return };
        let text = self.find_entry.text().to_string();
        if text.is_empty() {
            fc.search_finish();
            self.find_label.set_text("");
            return;
        }
        let opts = FindOptions::CASE_INSENSITIVE | FindOptions::WRAP_AROUND;
        let opts = if forward {
            opts
        } else {
            opts | FindOptions::BACKWARDS
        };
        fc.search(&text, opts.bits(), 1000);
    }

    /// Advance or retreat through the open tabs.
    ///
    /// Wrapping rather than stopping at the ends matches every other browser,
    /// and Ctrl+Tab is otherwise a dead key once you are on the last page.
    fn cycle_tab(&self, forward: bool) {
        let n = self.notebook.n_pages() as i32;
        if n == 0 {
            return;
        }
        let cur = self.notebook.current_page().unwrap_or(0) as i32;
        let next = if forward {
            (cur + 1) % n
        } else {
            (cur - 1 + n) % n
        };
        self.notebook.set_current_page(Some(next as u32));
    }

    /// The reload button is also Stop while a page is loading.
    ///
    /// One control instead of two: a second button that is only useful during
    /// a load is chrome the rest of the time, and a Reload that cannot cancel
    /// a hung request feels broken the first time you need it.
    fn set_reload_face(&self, loading: bool) {
        if loading {
            self.reload.set_label("\u{25a0}");
            self.reload.set_tooltip_text(Some("Stop loading"));
        } else {
            self.reload.set_label("\u{21bb}");
            self.reload.set_tooltip_text(Some("Reload  (Ctrl+R)"));
        }
    }

    fn close_find(&self) {
        if let Some(fc) = self.find_controller() {
            fc.search_finish();
        }
        self.find_bar.hide();
        self.find_label.set_text("");
        if let Some(v) = self.current() {
            v.grab_focus();
        }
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
        let browser = browser.clone();
        view.connect_title_notify(move |v| {
            let title = v.title().map(|s| s.to_string()).unwrap_or_default();
            label.set_text(&short(&title));
            // Also into history. A title usually arrives after the load has
            // finished, so recording only on Finished stored the address with
            // no name against it. Only the title though: a page that changes
            // its title as it loads is not somewhere you went twice.
            if let Some(b) = browser.borrow().as_ref() {
                b.remember_title(v);
            }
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

    // History is recorded when the page finishes, not when it starts: a title
    // only exists by then, and a load that fails is not somewhere you went.
    {
        let browser = browser.clone();
        view.connect_load_changed(move |v, event| {
            if event == webkit2gtk::LoadEvent::Finished {
                if let Some(b) = browser.borrow().as_ref() {
                    b.remember(v);
                    b.sync();
                }
            }
        });
    }

    // A failed load used to look identical to a link that did nothing: the
    // address stayed put, the progress bar vanished, and nobody said why.
    {
        let browser = browser.clone();
        view.connect_load_failed(move |v, _event, failing_uri, err| {
            if let Some(b) = browser.borrow().as_ref() {
                let where_to = if failing_uri.is_empty() {
                    v.uri().map(|s| s.to_string()).unwrap_or_else(|| "page".into())
                } else {
                    failing_uri.to_string()
                };
                b.say(&format!("Could not load {where_to}: {err}"));
                b.sync();
            }
            // false: let WebKit show its own error page as well.
            false
        });
    }

    // A response WebKit cannot display is a download.
    //
    // Nothing does this for us: WebKit fetches the file, finds it is not
    // something it can render, and drops it on the floor. From the outside that
    // looks exactly like a download link doing nothing at all, which is what it
    // did before this.
    let opener = (browser.clone(), notebook.clone());
    view.connect_decide_policy(move |_, decision, kind| {
        // A link asking for a new window gets a new tab. Left alone these are
        // simply refused, so target=_blank links appear dead.
        if kind == PolicyDecisionType::NewWindowAction {
            if let Some(d) = decision.downcast_ref::<NavigationPolicyDecision>() {
                let uri = d
                    .navigation_action()
                    .and_then(|a| a.request())
                    .and_then(|r| r.uri())
                    .map(|s| s.to_string());
                if let Some(uri) = uri.filter(|u| !u.is_empty()) {
                    let (cell, notebook) = &opener;
                    new_tab(cell, notebook, &uri);
                    decision.ignore();
                    return true;
                }
            }
        }
        if kind == PolicyDecisionType::Response {
            if let Some(d) = decision.downcast_ref::<ResponsePolicyDecision>() {
                if !d.is_mime_type_supported() {
                    d.download();
                    return true;
                }
            }
        }
        false
    });

    if let Some(fc) = view.find_controller() {
        {
            let browser = browser.clone();
            fc.connect_found_text(move |_, count| {
                if let Some(b) = browser.borrow().as_ref() {
                    b.find_label
                        .set_text(&if count == 1 { "1 match".into() } else { format!("{count} matches") });
                }
            });
        }
        {
            let browser = browser.clone();
            fc.connect_failed_to_find_text(move |_| {
                if let Some(b) = browser.borrow().as_ref() {
                    b.find_label.set_text("no matches");
                }
            });
        }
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
        label.dim {{ color: rgba(236,240,250,0.55); }}
        label.status {{
            color: rgba(236,240,250,0.75);
            background: #14151f;
            border-top: 1px solid rgba(255,255,255,0.07);
            padding: 4px 12px;
        }}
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
    reload.set_tooltip_text(Some("Reload  (Ctrl+R)"));
    let newtab = gtk::Button::with_label("+");
    let url = gtk::Entry::new();
    url.set_placeholder_text(Some("Search, or enter an address"));
    url.set_width_chars(60);

    let star = gtk::Button::with_label("\u{2606}");
    star.set_tooltip_text(Some("Bookmark this page  (Ctrl+D)"));

    // A plain button rather than a MenuButton. A MenuButton shows whatever
    // popup it already has the moment it is clicked, so a menu built inside the
    // click handler always arrives one click late.
    let books = gtk::Button::with_label("\u{2261}");
    books.set_tooltip_text(Some("Bookmarks  (Ctrl+B)"));

    // Addresses from history, offered as you type. Two columns: what is shown,
    // and the bare URL to load — the shown text carries the page title too, and
    // loading that would not work.
    let completions = gtk::ListStore::new(&[String::static_type(), String::static_type()]);
    let completion = gtk::EntryCompletion::new();
    completion.set_model(Some(&completions));
    completion.set_text_column(0);
    completion.set_minimum_key_length(1);
    // The history match is not a prefix of what was typed, so GTK's own
    // filtering would reject every row we just chose.
    completion.set_match_func(|_, _, _| true);
    completion.set_popup_completion(true);
    url.set_completion(Some(&completion));

    header.pack_start(&back);
    header.pack_start(&forward);
    header.pack_start(&reload);
    header.set_custom_title(Some(&url));
    header.pack_end(&newtab);
    header.pack_end(&books);
    header.pack_end(&star);
    window.set_titlebar(Some(&header));

    // --- find bar, hidden until asked for ---------------------------------
    let find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let find_entry = gtk::Entry::new();
    find_entry.set_placeholder_text(Some("Find on page"));
    find_entry.set_width_chars(32);
    let find_label = gtk::Label::new(None);
    find_label.style_context().add_class("dim");
    let find_prev = gtk::Button::with_label("\u{2039}");
    let find_next = gtk::Button::with_label("\u{203a}");
    let find_close = gtk::Button::with_label("\u{00d7}");
    find_bar.set_border_width(6);
    find_bar.pack_start(&find_entry, false, false, 0);
    find_bar.pack_start(&find_prev, false, false, 0);
    find_bar.pack_start(&find_next, false, false, 0);
    find_bar.pack_start(&find_label, false, false, 6);
    find_bar.pack_end(&find_close, false, false, 0);
    // Mark the children visible once, then hide the container.
    //
    // The order matters: show_all() on a widget carrying no-show-all does
    // nothing whatsoever, so setting the flag first left Ctrl+F opening a bar
    // whose every child was still hidden, which looked like the key being
    // ignored. Showing first and flagging second means the window-wide
    // show_all skips the bar, while a later show() on it is enough.
    find_bar.show_all();
    find_bar.set_no_show_all(true);
    find_bar.hide();

    // --- a line for downloads and other passing news ----------------------
    let status = gtk::Label::new(None);
    status.set_no_show_all(true);
    status.set_xalign(0.0);
    status.style_context().add_class("status");

    let notebook = gtk::Notebook::new();
    notebook.set_scrollable(true);
    notebook.set_show_border(false);

    let progress = gtk::ProgressBar::new();
    progress.set_no_show_all(true);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.pack_start(&progress, false, false, 0);
    root.pack_start(&find_bar, false, false, 0);
    root.pack_start(&notebook, true, true, 0);
    root.pack_start(&status, false, false, 0);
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
        reload: reload.clone(),
        progress: progress.clone(),
        star: star.clone(),
        books: books.clone(),
        find_bar: find_bar.clone(),
        find_entry: find_entry.clone(),
        find_label: find_label.clone(),
        status: status.clone(),
        history: RefCell::new(store::History::load()),
        bookmarks: RefCell::new(store::Bookmarks::load()),
        completions: completions.clone(),
        menu: RefCell::new(None),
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
                if v.is_loading() {
                    v.stop_loading();
                } else {
                    v.reload();
                }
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
        notebook.connect_switch_page(move |_, _, _| {
            b.sync();
            // Find is per-view. Leaving the last page's match count on a new
            // tab is a lie; re-running against the same query is what Chrome
            // does and costs nothing when the bar is hidden.
            if b.find_bar.is_visible() {
                b.find(true);
            }
        });
    }

    // --- bookmarks ---------------------------------------------------------
    {
        let b = browser.clone();
        star.connect_clicked(move |_| {
            let Some(v) = b.current() else { return };
            let uri = v.uri().map(|s| s.to_string()).unwrap_or_default();
            let title = v.title().map(|s| s.to_string()).unwrap_or_default();
            let saved = b.bookmarks.borrow_mut().toggle(&uri, &title);
            b.say(if saved { "Bookmarked" } else { "Bookmark removed" });
            b.sync();
        });
    }

    {
        let b = browser.clone();
        books.connect_clicked(move |_| b.show_bookmarks());
    }

    // --- address suggestions ----------------------------------------------
    {
        let b = browser.clone();
        url.connect_changed(move |entry| {
            // Only while the address bar has focus: sync() writes the current
            // page into it on every load, and suggesting against that would
            // pop a list open at random.
            if entry.has_focus() {
                b.suggest();
            }
        });
    }
    {
        let b = browser.clone();
        completion.connect_match_selected(move |_, model, iter| {
            if let Ok(target) = model.value(iter, 1).get::<String>() {
                b.url.set_text(&target);
                if let Some(v) = b.current() {
                    v.load_uri(&target);
                    v.grab_focus();
                }
            }
            glib::Propagation::Stop
        });
    }

    // --- find on page ------------------------------------------------------
    {
        let b = browser.clone();
        find_entry.connect_changed(move |_| b.find(true));
    }
    {
        let b = browser.clone();
        find_entry.connect_activate(move |_| b.find(true));
    }
    {
        let b = browser.clone();
        find_next.connect_clicked(move |_| {
            if let Some(fc) = b.find_controller() {
                fc.search_next();
            }
        });
    }
    {
        let b = browser.clone();
        find_prev.connect_clicked(move |_| {
            if let Some(fc) = b.find_controller() {
                fc.search_previous();
            }
        });
    }
    {
        let b = browser.clone();
        find_close.connect_clicked(move |_| b.close_find());
    }
    {
        let b = browser.clone();
        find_entry.connect_key_press_event(move |_, key| {
            if key.keyval() == gdk::keys::constants::Escape {
                b.close_find();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    // --- downloads ---------------------------------------------------------
    //
    // WebKit asks where to put each one and then reports progress. Without a
    // destination it cancels, which is why a download link did nothing at all
    // before this.
    if let Some(ctx) = WebContext::default() {
        // The WebKit process sandbox is deliberately NOT enabled here.
        //
        // It should be: this browser runs as root on the ISO, and an
        // unsandboxed renderer there is one bug in a font parser away from
        // owning the machine.
        //
        // What is known: enabling it without bubblewrap present aborts the
        // whole process ("Failed to start dbus proxy"), so it would need a
        // check for bwrap first. bubblewrap and xdg-dbus-proxy are shipped in
        // the image for that reason. It is off until someone has watched a
        // sandboxed browser actually open a page on the ISO -- the development
        // prefix has no bubblewrap, so it cannot be settled here.

        let b = browser.clone();
        ctx.connect_download_started(move |_, download| {
            let b = b.clone();
            {
                let b = b.clone();
                download.connect_decide_destination(move |d, suggested| {
                    let dir = store::download_dir();
                    let name = d
                        .response()
                        .and_then(|r| r.suggested_filename())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| suggested.to_string());
                    let path = store::unique_path(&dir, &name);
                    d.set_destination(&path.to_string_lossy());
                    b.say(&format!("Downloading {}", path.display()));
                    true
                });
            }
            {
                let b = b.clone();
                download.connect_finished(move |d| {
                    let where_to = d
                        .destination()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "your download folder".into());
                    b.say(&format!("Saved to {where_to}"));
                });
            }
            {
                let b = b.clone();
                download.connect_failed(move |_, err| {
                    b.say(&format!("Download failed: {err}"));
                });
            }
        });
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
                (true, _, gdk::keys::constants::f) => {
                    b.find_bar.show();
                    b.find_entry.grab_focus();
                    b.find_entry.select_region(0, -1);
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::b) => {
                    b.show_bookmarks();
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::d) => {
                    if let Some(v) = b.current() {
                        let uri = v.uri().map(|s| s.to_string()).unwrap_or_default();
                        let title = v.title().map(|s| s.to_string()).unwrap_or_default();
                        let saved = b.bookmarks.borrow_mut().toggle(&uri, &title);
                        b.say(if saved { "Bookmarked" } else { "Bookmark removed" });
                        b.sync();
                    }
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::r) => {
                    if let Some(v) = b.current() {
                        if v.is_loading() {
                            v.stop_loading();
                        } else {
                            v.reload();
                        }
                    }
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::Tab) => {
                    let shift = key.state().contains(gdk::ModifierType::SHIFT_MASK);
                    b.cycle_tab(!shift);
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::ISO_Left_Tab) => {
                    // Shift+Tab often arrives as this keyval rather than Tab+Shift.
                    b.cycle_tab(false);
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::Page_Down) => {
                    b.cycle_tab(true);
                    glib::Propagation::Stop
                }
                (true, _, gdk::keys::constants::Page_Up) => {
                    b.cycle_tab(false);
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
                (_, _, gdk::keys::constants::Escape) if b.find_bar.is_visible() => {
                    b.close_find();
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
