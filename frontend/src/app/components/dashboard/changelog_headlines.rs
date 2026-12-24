//! Reads the headlines of new features out of the changelog. Used by the build script.

/// Keeps the list short enough to read and small in the web build.
const MAX_HEADLINES: usize = 60;

/// Bold headlines of the topmost list entries, newest first, each on one line and without markup.
/// Sections about fixes are left out.
pub fn changelog_headlines(changelog: &str) -> Vec<String> {
    let mut headlines: Vec<String> = Vec::new();
    let mut in_fixes = false;
    let mut lines = changelog.lines();
    while let Some(line) = lines.next() {
        if headlines.len() == MAX_HEADLINES {
            break;
        }
        if let Some(section) = line.strip_prefix("## ") {
            in_fixes = section.contains("Fixes");
        }
        let Some(start) = line.strip_prefix("- **").filter(|_| !in_fixes) else { continue };
        let mut text = start.to_string();
        // A headline can continue on the next lines, but not beyond its paragraph.
        while !text.contains("**") {
            let Some(next) = lines.next().map(str::trim).filter(|next| !next.is_empty()) else { break };
            text.push(' ');
            text.push_str(next);
        }
        let Some((headline, _)) = text.split_once("**") else { continue };
        let headline = headline.replace('`', "").trim().trim_end_matches(['.', ':']).to_string();
        if !headline.is_empty() && !headlines.contains(&headline) {
            headlines.push(headline);
        }
    }
    headlines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_bold_headlines_and_nothing_else() {
        let changelog = "# Changelog\n\n## Unreleased\n\n- **First feature.** Text with **bold** words.\n  More.\n\
            - Fixed: no headline here.\n- **Uses `a_key` and\n  wraps:** text\n- **Never closed\n\n- **Last one** text\n\
            ## Fixes 1.0\n- **A fix.** text\n## New Features 1.0\n- **Older feature.** text\n- **First feature.** again\n";
        assert_eq!(
            changelog_headlines(changelog),
            ["First feature", "Uses a_key and wraps", "Last one", "Older feature"]
        );
    }

    #[test]
    fn stops_at_the_limit() {
        let changelog: Vec<String> = (0..MAX_HEADLINES + 5).map(|i| format!("- **Feature {i}.** text")).collect();
        let headlines = changelog_headlines(&changelog.join("\n"));
        assert_eq!(headlines.len(), MAX_HEADLINES);
        assert_eq!(headlines.first().map(String::as_str), Some("Feature 0"));
    }

    #[test]
    fn a_changelog_without_headlines_gives_an_empty_list() {
        assert_eq!(changelog_headlines("# Changelog\n\n- plain entry\n"), Vec::<String>::new());
    }
}
