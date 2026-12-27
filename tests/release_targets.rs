//! The targets a release builds, the formula it publishes, and what the docs
//! promise must agree: a missing archive breaks `brew install` only after the
//! release, when nothing can fix it.

use std::process::Command;

const BUILD: &str = include_str!("../.github/workflows/build.yml");
const FORMULA_SCRIPT: &str = include_str!("../.github/actions/homebrew-formula/formula.sh");
const INSTALL: &str = include_str!("../docs/user/install.md");

fn release_targets() -> Vec<&'static str> {
    BUILD.lines().filter_map(|l| l.trim().strip_prefix("- name: \"")).filter_map(|r| r.strip_suffix('"')).collect()
}

fn formula(digests: &[(&str, &str)]) -> std::process::Output {
    formula_with_dir(digests, |_| {})
}

fn formula_with_dir(digests: &[(&str, &str)], on_dir: impl FnOnce(&std::path::Path)) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    on_dir(dir);
    let sums = dir.join("SHA256SUMS");
    let mut content = String::new();
    for (target, digest) in digests {
        content.push_str(&format!("{digest}  xolotl-1.2.3-{target}.tar.gz\n"));
    }
    std::fs::write(&sums, content).unwrap();
    Command::new("bash").arg(".github/actions/homebrew-formula/formula.sh").arg("1.2.3").arg("1.2.3").arg(&sums).output().unwrap()
}

#[test]
fn release_builds_every_target_the_formula_and_docs_name() {
    let targets = release_targets();
    assert_eq!(targets, ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin"]);

    let mut in_script: Vec<&str> =
        FORMULA_SCRIPT.lines().filter_map(|l| l.split_once("$(digest ")).filter_map(|(_, r)| r.strip_suffix(')')).collect();
    let mut sorted = targets.clone();
    sorted.sort();
    in_script.sort();
    assert_eq!(in_script, sorted);

    for target in targets {
        assert!(INSTALL.contains(&format!("| `{target}` |")), "{target} is not in the install docs");
    }
}

#[test]
fn the_formula_names_each_archive_with_its_digest() {
    let digests: Vec<(&str, String)> = release_targets().into_iter().enumerate().map(|(i, t)| (t, format!("{i}").repeat(64))).collect();
    let refs: Vec<(&str, &str)> = digests.iter().map(|(t, d)| (*t, d.as_str())).collect();
    let output = formula(&refs);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    for (target, digest) in &refs {
        let url = format!("url \"https://github.com/wyrd-company/xolotl/releases/download/1.2.3/xolotl-1.2.3-{target}.tar.gz\"");
        let at = lines.iter().position(|l| *l == url).unwrap_or_else(|| panic!("{url}\n{text}"));
        assert_eq!(lines[at + 1], format!("sha256 \"{digest}\""), "{target}");
    }
    assert!(!lines.iter().any(|line| line.starts_with("version ")));
    assert!(text.contains(&format!("  url \"https://github.com/wyrd-company/xolotl/releases/download/1.2.3/xolotl-1.2.3-aarch64-apple-darwin.tar.gz\"\n  sha256 \"{}\"\n  license", refs.iter().find(|(target, _)| *target == "aarch64-apple-darwin").unwrap().1)));
    assert!(text.contains("  on_macos do\n    depends_on arch: :arm\n  end"));
}

#[test]
fn the_formula_fails_without_every_digest() {
    let digest = "a".repeat(64);
    let all = release_targets();
    let refs: Vec<(&str, &str)> = all.iter().map(|t| (*t, digest.as_str())).collect();
    for missing in 0..refs.len() {
        let mut some = refs.clone();
        some.remove(missing);
        assert!(!formula(&some).status.success(), "no digest for {}", refs[missing].0);
    }
    let mut empty = refs.clone();
    empty[0].1 = "";
    assert!(!formula(&empty).status.success(), "an empty digest");
}

#[test]
fn concurrent_formula_invocations_use_distinct_directories() {
    use std::sync::{Arc, Barrier};

    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut path = None;
                let digest = "a".repeat(64);
                let targets = release_targets();
                let refs: Vec<_> = targets.iter().map(|target| (*target, digest.as_str())).collect();
                let output = formula_with_dir(&refs, |dir| {
                    path = Some(dir.to_owned());
                    barrier.wait();
                });
                assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
                path.unwrap()
            })
        })
        .collect();
    let paths: Vec<_> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
    assert_ne!(paths[0], paths[1]);
}
