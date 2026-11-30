// Starx Lite: Orbit's Firefox.
//
// Re-laid by starx-init every time Firefox starts, so these hold whatever is
// changed in about:config. Three things shape them:
//
//   * 1 GB of RAM for the whole machine. One content process, no site
//     isolation, no GPU process, extensions in the parent, small caches, no
//     back/forward cache, tabs unloaded under memory pressure.
//   * No GPU. WebRender in software; nothing tries a GL context.
//   * Driven by bots over Marionette (port 2828, loopback only), with the
//     internet only through starx-agent's proxy on 127.0.0.1:3128. Nothing
//     phones home, nothing updates itself, nothing asks a question at startup.

// ---- memory -----------------------------------------------------------------
user_pref("fission.autostart", false);
user_pref("fission.webContentIsolationStrategy", 0);
user_pref("dom.ipc.processCount", 1);
user_pref("dom.ipc.processCount.webIsolated", 1);
user_pref("dom.ipc.processCount.file", 1);
user_pref("dom.ipc.processCount.extension", 1);
user_pref("dom.ipc.processPrelaunch.enabled", false);
user_pref("dom.ipc.keepProcessesAlive.web", 0);
user_pref("browser.preferences.defaultPerformanceSettings.enabled", false);
user_pref("extensions.webextensions.remote", false);
user_pref("layers.gpu-process.enabled", false);
user_pref("media.rdd-process.enabled", false);
user_pref("network.process.enabled", false);
// Measured on Starx Lite: with these on, Firefox ran a fork server (28 MB),
// a "Utility Process" (17 MB PSS, the JavaScript validator behind opaque
// response blocking), a separate process for file:// pages (the start page is
// one) and a "privileged" one for about: pages, beside the content process.
// One content process means one: everything shares it.
user_pref("media.utility-process.enabled", false);
user_pref("dom.ipc.forkserver.enable", false);
user_pref("browser.opaqueResponseBlocking.javascriptValidator", false);
user_pref("browser.tabs.remote.separateFileUriProcess", false);
user_pref("browser.tabs.remote.separatePrivilegedContentProcess", false);
user_pref("browser.tabs.remote.separatePrivilegedMozillaWebContentProcess", false);
user_pref("browser.newtab.preload", false);
// The profile backup service writes snapshots of the profile in the
// background (and logged a PathUtils error on every start here).
user_pref("browser.backup.enabled", false);
user_pref("browser.backup.scheduled.enabled", false);
user_pref("browser.backup.archive.enabled", false);
user_pref("browser.tabs.unloadOnLowMemory", true);
user_pref("browser.sessionhistory.max_total_viewers", 0);
user_pref("browser.cache.memory.capacity", 16384);
user_pref("browser.cache.disk.capacity", 262144);
user_pref("browser.cache.disk.smart_size.enabled", false);
user_pref("image.mem.surfacecache.max_size_kb", 65536);
user_pref("javascript.options.mem.gc_incremental_slice_ms", 10);
user_pref("browser.sessionstore.interval", 60000);
user_pref("browser.sessionstore.max_tabs_undo", 5);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.startup.preXulSkeletonUI", false);
user_pref("accessibility.force_disabled", 1);
user_pref("browser.pagethumbnails.capturing_disabled", true);

// ---- software rendering -----------------------------------------------------
user_pref("gfx.webrender.software", true);
user_pref("gfx.webrender.all", false);
user_pref("gfx.canvas.accelerated", false);
user_pref("webgl.disabled", false);
user_pref("webgl.force-enabled", false);
user_pref("media.hardware-video-decoding.enabled", false);
user_pref("widget.dmabuf.force-enabled", false);
user_pref("layout.frame_rate", 30);

// ---- the network: the proxy, and nothing on its own --------------------------
user_pref("network.proxy.type", 1);
user_pref("network.proxy.http", "127.0.0.1");
user_pref("network.proxy.http_port", 3128);
user_pref("network.proxy.ssl", "127.0.0.1");
user_pref("network.proxy.ssl_port", 3128);
user_pref("network.proxy.share_proxy_settings", true);
user_pref("network.proxy.socks_remote_dns", true);
user_pref("network.proxy.no_proxies_on", "localhost, 127.0.0.1, ::1");
user_pref("network.trr.mode", 5);
user_pref("network.dns.disablePrefetch", true);
user_pref("network.prefetch-next", false);
user_pref("network.predictor.enabled", false);
user_pref("network.http.speculative-parallel-limit", 0);
user_pref("network.captive-portal-service.enabled", false);
user_pref("network.connectivity-service.enabled", false);
user_pref("browser.safebrowsing.malware.enabled", false);
user_pref("browser.safebrowsing.phishing.enabled", false);
user_pref("browser.safebrowsing.downloads.enabled", false);
user_pref("browser.safebrowsing.downloads.remote.enabled", false);
user_pref("browser.safebrowsing.blockedURIs.enabled", false);
user_pref("browser.safebrowsing.provider.google4.updateURL", "");
user_pref("browser.safebrowsing.provider.google.updateURL", "");
user_pref("browser.safebrowsing.provider.mozilla.updateURL", "");
user_pref("extensions.blocklist.enabled", false);
// Firefox's background services, measured on Starx Lite with a recording
// proxy (lite/test/netquiet.script) before these were set: in 150 s of
// sitting on its first-run page it tried firefox.settings.services.mozilla.com
// 110 times, update.googleapis.com 10 times (media plugin updates) and
// push.services.mozilla.com 6 times. An empty services.settings.server is not
// "off" -- it is a broken URL that is retried -- so it gets the inert data:
// URL Firefox's own automation uses.
user_pref("services.settings.server", "data:,#remote-settings-dummy/v1");
user_pref("services.settings.loglevel", "off");
user_pref("dom.push.connection.enabled", false);
user_pref("dom.push.serverURL", "");
user_pref("media.gmp-manager.updateEnabled", false);
user_pref("media.gmp-manager.chromium-update-url", "");
user_pref("browser.topsites.contile.enabled", false);
user_pref("browser.urlbar.merino.endpointURL", "");
user_pref("browser.urlbar.merino.ohttpConfigURL", "");
user_pref("browser.urlbar.merino.ohttpRelayURL", "");
user_pref("security.certerrors.mitm.priming.enabled", false);
user_pref("extensions.getAddons.discovery.api_url", "data:, ");
user_pref("geo.provider.network.url", "");
user_pref("geo.wifi.scan", false);
user_pref("network.sntp.pools", "");
user_pref("signon.management.page.breach-alerts.enabled", false);
user_pref("signon.management.page.vulnerable-passwords.enabled", false);
user_pref("general.useragent.updates.enabled", false);
user_pref("places.semanticHistory.featureGate", false);
user_pref("browser.newtabpage.activity-stream.showSponsoredTopSites", false);
user_pref("browser.region.update.enabled", false);
user_pref("browser.region.network.url", "");
user_pref("browser.search.update", false);
user_pref("browser.search.suggest.enabled", false);
user_pref("browser.urlbar.suggest.searches", false);
user_pref("browser.urlbar.quicksuggest.enabled", false);
user_pref("browser.urlbar.suggest.quicksuggest.sponsored", false);
user_pref("browser.urlbar.suggest.quicksuggest.nonsponsored", false);
user_pref("browser.urlbar.speculativeConnect.enabled", false);
user_pref("media.gmp-manager.url", "");
user_pref("media.gmp-gmpopenh264.enabled", false);
user_pref("media.gmp-widevinecdm.enabled", false);
user_pref("media.eme.enabled", false);
user_pref("security.OCSP.enabled", 0);
user_pref("security.remote_settings.crlite_filters.enabled", false);
user_pref("security.remote_settings.intermediates.enabled", false);
user_pref("privacy.query_stripping.enabled", true);

// ---- nothing phones home, nothing updates -------------------------------------
user_pref("app.update.auto", false);
user_pref("app.update.enabled", false);
user_pref("app.update.checkInstallTime", false);
user_pref("extensions.update.enabled", false);
user_pref("extensions.update.autoUpdateDefault", false);
user_pref("extensions.getAddons.cache.enabled", false);
user_pref("extensions.systemAddon.update.enabled", false);
user_pref("toolkit.telemetry.enabled", false);
user_pref("toolkit.telemetry.unified", false);
user_pref("toolkit.telemetry.archive.enabled", false);
user_pref("toolkit.telemetry.server", "");
user_pref("toolkit.telemetry.newProfilePing.enabled", false);
user_pref("toolkit.telemetry.shutdownPingSender.enabled", false);
user_pref("toolkit.telemetry.updatePing.enabled", false);
user_pref("toolkit.telemetry.bhrPing.enabled", false);
user_pref("toolkit.telemetry.firstShutdownPing.enabled", false);
user_pref("toolkit.coverage.opt-out", true);
user_pref("datareporting.healthreport.uploadEnabled", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("datareporting.usage.uploadEnabled", false);
user_pref("app.shield.optoutstudies.enabled", false);
user_pref("app.normandy.enabled", false);
user_pref("app.normandy.api_url", "");
user_pref("browser.ping-centre.telemetry", false);
user_pref("browser.discovery.enabled", false);
user_pref("breakpad.reportURL", "");
user_pref("browser.tabs.crashReporting.sendReport", false);
user_pref("browser.crashReports.unsubmittedCheck.enabled", false);
user_pref("extensions.pocket.enabled", false);
user_pref("browser.newtabpage.enabled", false);
user_pref("browser.newtabpage.activity-stream.feeds.telemetry", false);
user_pref("browser.newtabpage.activity-stream.telemetry", false);
user_pref("browser.newtabpage.activity-stream.feeds.section.topstories", false);
user_pref("browser.newtabpage.activity-stream.feeds.topsites", false);
user_pref("browser.newtabpage.activity-stream.showSponsored", false);
user_pref("browser.newtabpage.activity-stream.showSponsoredTopSites", false);
user_pref("browser.newtabpage.activity-stream.feeds.snippets", false);
user_pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.addons", false);
user_pref("browser.newtabpage.activity-stream.asrouter.userprefs.cfr.features", false);
user_pref("messaging-system.rsexperimentloader.enabled", false);
user_pref("nimbus.rollouts.enabled", false);

// ---- no models in the browser either ------------------------------------------
user_pref("browser.ml.enable", false);
user_pref("browser.ml.chat.enabled", false);
user_pref("browser.ml.linkPreview.enabled", false);
user_pref("browser.tabs.groups.smart.enabled", false);
user_pref("extensions.ml.enabled", false);
user_pref("pdfjs.enableAltText", false);
user_pref("browser.translations.enable", false);

// ---- no questions at startup or shutdown ----------------------------------------
// Except one, on purpose: Firefox's first-run welcome, which carries its Terms
// of Use, is left exactly as Firefox ships it. Agreeing to terms is Storm's to
// do, once, on the real machine (the answer then lives in the profile on the
// data disk); nothing here accepts, pre-answers or skips it. That is why the
// welcome-page and first-run prefs are absent from this file.
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("toolkit.startup.max_resumed_crashes", -1);
user_pref("browser.tabs.warnOnClose", false);
user_pref("browser.tabs.warnOnCloseOtherTabs", false);
user_pref("browser.warnOnQuit", false);
user_pref("browser.warnOnQuitShortcut", false);
user_pref("browser.sessionstore.warnOnQuit", false);
// The "Open previous tabs?" bar, from the second start on: it sat across the
// top of the page the bots read. A negative count is Firefox's own "never".
user_pref("browser.startup.couldRestoreSession.count", -1);
user_pref("browser.download.useDownloadDir", true);
user_pref("browser.download.always_ask_before_handling_new_types", false);
user_pref("browser.download.manager.addToRecentDocs", false);
user_pref("browser.download.panel.shown", true);
user_pref("signon.rememberSignons", false);
user_pref("signon.autofillForms", false);
user_pref("extensions.formautofill.addresses.enabled", false);
user_pref("extensions.formautofill.creditCards.enabled", false);
user_pref("browser.uitour.enabled", false);
user_pref("browser.vpn_promo.enabled", false);
user_pref("identity.fxaccounts.enabled", false);
user_pref("browser.startup.page", 1);
user_pref("browser.startup.homepage", "file:///usr/share/starx-lite/start.html");
user_pref("browser.toolbars.bookmarks.visibility", "never");

// No desktop portals on this machine; asking one costs a D-Bus timeout.
user_pref("widget.use-xdg-desktop-portal.file-picker", 0);
user_pref("widget.use-xdg-desktop-portal.mime-handler", 0);
user_pref("widget.use-xdg-desktop-portal.settings", 0);
user_pref("widget.use-xdg-desktop-portal.location", 0);
user_pref("widget.use-xdg-desktop-portal.open-uri", 0);

// ---- remote control: Marionette, loopback only ----------------------------------
user_pref("marionette.port", 2828);
// NOT Marionette's "recommended preferences". Started with --marionette,
// Firefox would otherwise apply its automation set, and in Firefox 155 that
// set includes termsofuse.bypassNotification=true, browser.preonboarding.
// enabled=false and a blank welcome page -- i.e. it skips the Terms of Use
// for whoever is at the machine. Storm agrees to those himself. The few
// automation settings worth having, none of which is about consent, are
// set explicitly below instead.
user_pref("remote.prefs.recommended", false);
// Firefox's own default, written out: a Firefox that ran with the automation
// set and was then killed can leave the bypass behind in prefs.js.
user_pref("termsofuse.bypassNotification", false);
// The window keeps behaving as focused while another desktop is on screen,
// so a bot driving it through Marionette is not fighting focus.
user_pref("focusmanager.testmode", true);
// No "this page is slowing down Firefox" dialog in the way of a script.
user_pref("dom.max_script_run_time", 0);
user_pref("dom.max_chrome_script_run_time", 0);
// Dark, like the rest of Starx.
user_pref("layout.css.prefers-color-scheme.content-override", 0);
user_pref("ui.systemUsesDarkTheme", 1);
