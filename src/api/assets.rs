//! The built-in web front end: one page plus one script, both embedded.
//!
//! The page is embedded as source on purpose. A front end that needs a
//! bundler, a node_modules directory, or a build step before `cargo build`
//! is a front end that will be stale or broken in six months, and it makes
//! the "web UI" a second product instead of a window onto the one that
//! exists. This is one HTML file plus one script, both inline, calling the
//! endpoints `routes.rs` already serves — so there is exactly one source of
//! truth for what the system can do.
//!
//! What it covers: every screen's live state and queue, plus the actions
//! that need no extra arguments (stop, next, previous, transcribe-current,
//! move a stream between screens).
//!
//! The same page is the first Android milestone: a phone-first remote. The
//! manifest and icon below let it be installed to the Android home screen as
//! a standalone app when the server is reached over a secure origin
//! (`https://` or `localhost`). Over plain LAN `http://` it still works in a
//! mobile browser, but Android/PWA install rules are the platform's, not
//! something this file can override.

/// The page served at `/`.
pub const INDEX_HTML: &str = include_str!("../../assets/ui/index.html");

/// The script the page loads (kept in one file so the HTML stays readable).
pub const APP_JS: &str = include_str!("../../assets/ui/app.js");

/// The web app manifest served at `/manifest.webmanifest`.
pub const MANIFEST_JSON: &str = include_str!("../../assets/ui/manifest.webmanifest");

/// The phone home-screen icon served at `/icon.svg`.
pub const ICON_SVG: &str = include_str!("../../assets/ui/icon.svg");

/// Android launcher icon, 192px.
pub const ICON_192_PNG: &[u8] = include_bytes!("../../assets/ui/icon-192.png");

/// Android launcher icon, 512px.
pub const ICON_512_PNG: &[u8] = include_bytes!("../../assets/ui/icon-512.png");

/// The service worker that makes the remote installable. It caches the shell
/// only and deliberately leaves LiveLink API reads on the network.
pub const SERVICE_WORKER_JS: &str = include_str!("../../assets/ui/service-worker.js");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_index_links_pwa_manifest_and_icon() {
        assert!(INDEX_HTML.contains("/manifest.webmanifest"));
        assert!(INDEX_HTML.contains("/icon.svg"));
    }

    #[test]
    fn manifest_declares_standalone_phone_install() {
        assert!(MANIFEST_JSON.contains("\"display\": \"standalone\""));
        assert!(MANIFEST_JSON.contains("\"start_url\": \"/\""));
    }

    #[test]
    fn service_worker_caches_shell_but_not_live_state() {
        assert!(SERVICE_WORKER_JS.contains("livelink-remote-v1"));
        assert!(SERVICE_WORKER_JS.contains("'/status'"));
    }
}
