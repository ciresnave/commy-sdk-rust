// SPDX-License-Identifier: MIT
//! README claims that no behaviour test can pin: API.md lists every public `Session` method, and the
//! install line names the crate's own `major.minor`.

use std::fs;

fn read(path: &str) -> String {
    fs::read_to_string(format!("{}/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// The names of `pub fn` / `pub async fn` at the first indent level of `src/session.rs`.
fn session_methods(src: &str) -> Vec<String> {
    src.lines()
        .filter_map(|l| {
            let rest = l
                .strip_prefix("    pub async fn ")
                .or_else(|| l.strip_prefix("    pub fn "))?;
            let end = rest.find(['(', '<'])?;
            Some(rest[..end].to_string())
        })
        .collect()
}

#[test]
fn api_md_lists_every_public_session_method() {
    let methods = session_methods(&read("src/session.rs"));
    // Positive control: the scan finds methods the README itself names.
    for known in ["create_service", "poll_shared_updates", "set_local_mapping"] {
        assert!(methods.iter().any(|m| m == known), "scan missed {known}");
    }
    let api = read("API.md");
    let missing: Vec<&String> = methods
        .iter()
        .filter(|m| {
            // API.md names a method as `name(args)`, `.name(` or a bare `name`.
            !(api.contains(&format!("`{m}("))
                || api.contains(&format!(".{m}("))
                || api.contains(&format!("`{m}`")))
        })
        .collect();
    assert!(missing.is_empty(), "API.md does not list: {missing:?}");
}

#[test]
fn the_install_line_names_this_crates_major_and_minor() {
    let mut v = env!("CARGO_PKG_VERSION").split('.');
    let series = format!("{}.{}", v.next().unwrap(), v.next().unwrap());
    let readme = read("README.md");
    assert!(
        readme.contains(&format!("commy-sdk-rust = \"{series}\"")),
        "README install line does not say {series}"
    );
}
