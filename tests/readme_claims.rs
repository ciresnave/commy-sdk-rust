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

/// The methods in `methods` that `api` does not name. API.md names a method as `name(args)`, `.name(` or a bare `name`.
fn unlisted(methods: &[String], api: &str) -> Vec<String> {
    methods
        .iter()
        .filter(|m| {
            !(api.contains(&format!("`{m}("))
                || api.contains(&format!(".{m}("))
                || api.contains(&format!("`{m}`")))
        })
        .cloned()
        .collect()
}

#[test]
fn api_md_lists_every_public_session_method() {
    let methods = session_methods(&read("src/session.rs"));
    // Positive control: the scan finds methods the README itself names.
    for known in ["create_service", "poll_shared_updates", "set_local_mapping"] {
        assert!(methods.iter().any(|m| m == known), "scan missed {known}");
    }
    let missing = unlisted(&methods, &read("API.md"));
    assert!(missing.is_empty(), "API.md does not list: {missing:?}");
}

#[test]
fn the_api_md_check_goes_red_when_a_row_is_removed() {
    let methods = session_methods(&read("src/session.rs"));
    let api = read("API.md");
    // Known-bad: the same check against API.md with each of three differently written entries removed.
    for (name, marker) in [
        ("read_audit", "`read_audit("),
        ("set_local_mapping", "`set_local_mapping("),
        ("begin_fill", "`begin_fill`"),
    ] {
        assert!(
            api.contains(marker),
            "{marker} is not in API.md: the control is void"
        );
        let without = api.replace(marker, "REMOVED");
        let missing = unlisted(&methods, &without);
        assert!(
            missing.iter().any(|m| m == name),
            "removing {marker} was not reported (missing: {missing:?})"
        );
    }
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

/// The minor numbers N of every `## [0.N.0] ... - Breaking` heading in `changelog`.
fn breaking_minors(changelog: &str) -> Vec<u32> {
    changelog
        .lines()
        .filter(|l| l.starts_with("## [0.") && l.trim_end().ends_with("- Breaking"))
        .filter_map(|l| l.strip_prefix("## [0.")?.split('.').next()?.parse().ok())
        .collect()
}

/// The breaking minors that have no `0.<N-1> to 0.<N>.0` heading in `guide`.
fn without_a_guide_section(minors: &[u32], guide: &str) -> Vec<u32> {
    minors
        .iter()
        .copied()
        .filter(|n| !guide.contains(&format!("## 0.{} to 0.{n}.0", n - 1)))
        .collect()
}

#[test]
fn every_breaking_release_in_the_changelog_has_a_migration_section() {
    let minors = breaking_minors(&read("CHANGELOG.md"));
    // Positive control: the scan finds the releases the changelog marks Breaking (0.19 to 0.23 at least).
    for known in [19, 20, 21, 22, 23] {
        assert!(
            minors.contains(&known),
            "scan missed 0.{known}.0: {minors:?}"
        );
    }
    let guide = read("MIGRATION_GUIDE.md");
    assert!(
        without_a_guide_section(&minors, &guide).is_empty(),
        "MIGRATION_GUIDE.md has no section for {:?}",
        without_a_guide_section(&minors, &guide)
    );
    // Known-bad: with one heading renamed the same check reports that release.
    let broken = guide.replace("## 0.21 to 0.22.0", "## REMOVED");
    assert_eq!(without_a_guide_section(&minors, &broken), vec![22]);
}

/// The migration-guide minors in `from..=to` that have no heading starting `## 0.<N-1> to 0.<N>`.
fn missing_sections(guide: &str, from: u32, to: u32) -> Vec<u32> {
    (from..=to)
        .filter(|n| {
            let prefix = format!("## 0.{} to 0.{n}", n - 1);
            !guide.lines().any(|l| l.starts_with(&prefix))
        })
        .collect()
}

#[test]
fn the_migration_guide_has_a_section_for_every_minor_from_0_15_to_0_23() {
    // Not derivable from the changelog: it marks 0.15 to 0.18 only in prose, so the README's "0.14 and later" is checked directly.
    let guide = read("MIGRATION_GUIDE.md");
    assert_eq!(missing_sections(&guide, 15, 23), Vec::<u32>::new());
    // Known-bad: with the 0.16 heading renamed the same check reports 16 and only 16.
    let broken = guide.replace("## 0.15 to 0.16.0", "## REMOVED");
    assert_eq!(missing_sections(&broken, 15, 23), vec![16]);
}

#[test]
fn the_pre_1_0_status_matches_the_crate_version() {
    // The README says "pre-1.0, any minor version may break": that is only true while the crate is 0.x.
    let readme = read("README.md");
    assert!(readme.contains("**Status: pre-1.0.**"));
    let cargo = read("Cargo.toml");
    let version = cargo
        .lines()
        .find_map(|l| l.strip_prefix("version = \"").filter(|_| !l.contains("[")))
        .expect("a version line");
    assert!(
        version.starts_with("0."),
        "README says pre-1.0 but Cargo.toml has version {version}"
    );
    // The changelog states the same rule the README relies on.
    assert!(
        read("CHANGELOG.md").contains("while it is below 1.0 the minor number is the breaking one")
    );
}

/// README: a `Session` is `Clone`, `Send` and `Sync`.
#[test]
fn a_session_is_clone_send_and_sync() {
    fn assert_all<T: Clone + Send + Sync>() {}
    assert_all::<commy_sdk_rust::Session>();
}
