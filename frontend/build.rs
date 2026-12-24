//! Embeds the headlines of the newest changelog entries for the dashboard.

use std::{error::Error, fs, path::Path};

#[path = "src/app/components/dashboard/changelog_headlines.rs"]
mod changelog_headlines;

const CHANGELOG: &str = "../CHANGELOG.md";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={CHANGELOG}");
    println!("cargo::rerun-if-changed=src/app/components/dashboard/changelog_headlines.rs");
    let changelog = fs::read_to_string(CHANGELOG).map_err(|err| format!("cannot read {CHANGELOG}: {err}"))?;
    let headlines = changelog_headlines::changelog_headlines(&changelog).join("\n");
    fs::write(Path::new(&std::env::var("OUT_DIR")?).join("whats_new.txt"), headlines)?;
    Ok(())
}
