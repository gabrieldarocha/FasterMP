//! Shared allowlist for both browser backends and their tests.
#![allow(dead_code)]
pub const PAGE: &str = "index.html";
pub const FILES: &[(&str, &[u8], &str)] = &[
    (
        PAGE,
        include_bytes!("index.html"),
        "text/html; charset=utf-8",
    ),
    (
        "menu-kit.js",
        include_bytes!("menu-kit.js"),
        "application/javascript; charset=utf-8",
    ),
    (
        "menu-kit.css",
        include_bytes!("menu-kit.css"),
        "text/css; charset=utf-8",
    ),
    (
        "directory.js",
        include_bytes!("directory.js"),
        "application/javascript; charset=utf-8",
    ),
    (
        "night.css",
        include_bytes!("night.css"),
        "text/css; charset=utf-8",
    ),
    ("rebinds.js", include_bytes!("rebinds.js"), "application/javascript; charset=utf-8"),
    ("rebinds.css", include_bytes!("rebinds.css"), "text/css; charset=utf-8"),
];
pub fn file(path: &str) -> Option<(&'static [u8], &'static str)> {
    FILES.iter().find(|v| v.0 == path).map(|v| (v.1, v.2))
}
pub fn bundle() -> std::collections::BTreeMap<String, Vec<u8>> {
    FILES
        .iter()
        .map(|v| (v.0.to_owned(), v.1.to_vec()))
        .collect()
}
pub fn matches(files: &std::collections::BTreeMap<String, Vec<u8>>) -> bool {
    files.len() == FILES.len()
        && FILES
            .iter()
            .all(|v| files.get(v.0).is_some_and(|b| b == v.1))
}
