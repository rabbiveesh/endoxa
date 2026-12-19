//! The endoxa memory viewer's static web UI, embedded at build time.
//!
//! `build.rs` builds the Svelte app in `ui/` with Vite when Node and `ui/node_modules` are
//! present (run `npm ci` in `ui/` once), or embeds an already-built `ui/dist/`. Without
//! either, it embeds a one-page placeholder and [`built`] returns false, so `mem` still
//! builds with no Node anywhere.

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// The file at `path` (relative, e.g. `index.html` or `assets/app.js`), if it's in the bundle.
pub fn get(path: &str) -> Option<&'static [u8]> {
    ASSETS.iter().find(|(p, _)| *p == path).map(|(_, b)| *b)
}

/// Whether the real UI is embedded (false = the placeholder page).
pub fn built() -> bool {
    BUILT
}

/// Every embedded path.
pub fn paths() -> impl Iterator<Item = &'static str> {
    ASSETS.iter().map(|(p, _)| *p)
}

#[cfg(test)]
mod tests {
    #[test]
    fn has_an_index() {
        assert!(super::get("index.html").is_some());
        assert!(super::get("nope.js").is_none());
    }
}
