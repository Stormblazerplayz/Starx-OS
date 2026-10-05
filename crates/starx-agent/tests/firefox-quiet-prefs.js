// Prefs that stop what Starx Lite's Firefox reached for by itself in the
// sealed test (tests/run-firefox-contacts.sh), for guest-image to consider.
// None of them is about consent or the Terms of Use.

// push.services.mozilla.com: Web Push's always-on connection.
user_pref("dom.push.connection.enabled", false);
user_pref("dom.push.enabled", false);

// update.googleapis.com: the media-plugin (Widevine / OpenH264) updater.
user_pref("media.gmp-manager.updateEnabled", false);
user_pref("media.gmp-manager.url", "data:text/plain,");

// firefox.settings.services.mozilla.com: Remote Settings. NOTE: this is also
// how Firefox gets certificate revocations, add-on blocklists and other
// security lists, so turning it off trades safety for silence. Mozilla's own
// test runs point it at this dummy value.
user_pref("services.settings.server", "data:,#remote-settings-dummy/v1");
