//! Machine-checked form of the crate rules (see FOUNDATION.org's first
//! invariant). Reads the workspace's real dependency graph:
//!
//! - `manifold-core` depends on no other workspace crate,
//! - `manifold-domains` depends on core only,
//! - plugins (`manifold-plugin-*`) and `manifold-lua` depend on core and
//!   domains only, never on each other,
//! - only the `manifold` binary may depend on anything.
//!
//! Crates that don't exist yet are simply not checked, so the rules apply
//! as the workspace grows.

use serde_json::Value;
use std::collections::BTreeSet;
use std::process::Command;

fn allowed(package: &str) -> Option<&'static [&'static str]> {
    match package {
        "manifold-core" => Some(&[]),
        "manifold-domains" => Some(&["manifold-core"]),
        "manifold-lua" => Some(&["manifold-core", "manifold-domains"]),
        p if p.starts_with("manifold-plugin-") => Some(&["manifold-core", "manifold-domains"]),
        _ => None, // the binary
    }
}

#[test]
fn crates_only_depend_on_what_the_layout_allows() {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.toml");
    let out = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .args(["--manifest-path", manifest])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: Value = serde_json::from_slice(&out.stdout).unwrap();
    let packages = meta["packages"].as_array().unwrap();
    let members: BTreeSet<&str> = packages
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();

    let mut checked = 0;
    for package in packages {
        let name = package["name"].as_str().unwrap();
        let Some(allowed) = allowed(name) else {
            continue;
        };
        checked += 1;
        for dep in package["dependencies"].as_array().unwrap() {
            let dep_name = dep["name"].as_str().unwrap();
            if members.contains(dep_name) {
                assert!(
                    allowed.contains(&dep_name),
                    "{name} must not depend on {dep_name}"
                );
            }
        }
    }
    assert!(checked >= 1, "the core crate was not found");
}
