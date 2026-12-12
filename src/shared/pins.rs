// SPDX-License-Identifier: GPL-3.0-only

//! The COSMIC git sources are pinned to the commits the installed session was built from
//! (`[package.metadata.pins]` in `Cargo.toml`); `Cargo.lock` must carry exactly those commits.
//! `libcosmic` cannot be pinned with `rev` in `[dependencies]` (the accessibility crates ask for it
//! without one and two sources become two copies), so this test is the guard against a stray
//! `cargo update` moving it.

const LOCK: &str = include_str!("../../Cargo.lock");
const MANIFEST: &str = include_str!("../../Cargo.toml");

/// (source url, sha) pairs of `[package.metadata.pins]`.
fn declared_pins(manifest: &str) -> Vec<(String, String)> {
    let mut in_section = false;
    let mut pins = Vec::new();
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_section = line == "[package.metadata.pins]";
            continue;
        }
        if !in_section || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let unquote = |s: &str| s.trim().trim_matches('"').to_owned();
        pins.push((unquote(key), unquote(value)));
    }
    pins
}

/// Distinct commit shas (after `#`) of lock lines `source = "git+<url>…"`; `<url>` matches with or
/// without a trailing `//` or `.git`, and whatever `?rev=`/`?tag=` follows.
fn lock_revs(lock: &str, url: &str) -> Vec<String> {
    let mut revs: Vec<String> = lock
        .lines()
        .filter_map(|line| line.strip_prefix("source = \"git+")?.strip_suffix('"'))
        .filter_map(|source| {
            let (location, sha) = source.split_once('#')?;
            let location = location.split('?').next()?;
            let location = location.trim_end_matches('/');
            let location = location.strip_suffix(".git").unwrap_or(location);
            (location == url).then(|| sha.to_owned())
        })
        .collect();
    revs.sort();
    revs.dedup();
    revs
}

#[test]
fn the_manifest_declares_the_six_cosmic_sources() {
    assert_eq!(declared_pins(MANIFEST).len(), 6);
}

#[test]
fn the_lock_has_exactly_the_revision_the_manifest_declares_for_each_source() {
    for (url, sha) in declared_pins(MANIFEST) {
        assert_eq!(lock_revs(LOCK, &url), vec![sha], "{url}");
    }
}
