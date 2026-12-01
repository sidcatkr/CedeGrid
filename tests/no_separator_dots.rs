//! No middle dot or similar decorative separator anywhere in the repository: not in output,
//! help, docs, specs, scripts or tests (contracts/cli.md, the user's standing rule). A
//! multiplication in a formula is written with the times sign.

use std::path::Path;

/// The characters refused: middle dot, bullet, hyphenation point, dot operator and bullet
/// operator. Built from their code points so this file holds none of them.
fn refused() -> Vec<char> {
    [0x00b7, 0x2022, 0x2027, 0x22c5, 0x2219]
        .into_iter()
        .filter_map(char::from_u32)
        .collect()
}

/// Every file below `dir`, skipping build output, dependencies and version control.
fn files(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(name.as_ref(), "target" | ".git" | "node_modules" | "dist")
            || name.ends_with(".cedegrid-control")
            || name.starts_with(".distributed-service-")
            || name.starts_with(".agent-test-")
        {
            continue;
        }
        if path.is_dir() {
            files(&path, found);
        } else {
            found.push(path);
        }
    }
}

#[test]
fn no_file_holds_a_middle_dot_or_similar_separator() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let refused = refused();
    let mut found = Vec::new();
    for top in [
        "src",
        "tests",
        "docs",
        "specs",
        "python",
        "npm",
        "tools",
        "packaging",
        "examples",
        ".github",
    ] {
        files(&root.join(top), &mut found);
    }
    for file in ["README.md", "CHANGELOG.md", "CLAUDE.md", "Cargo.toml"] {
        found.push(root.join(file));
    }
    let mut hits = Vec::new();
    for path in found {
        // Binary files hold no text to check.
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (number, line) in text.lines().enumerate() {
            if line.chars().any(|c| refused.contains(&c)) {
                hits.push(format!(
                    "{}:{}: {line}",
                    path.strip_prefix(root).unwrap_or(&path).display(),
                    number + 1
                ));
            }
        }
    }
    assert!(hits.is_empty(), "separator dots:\n{}", hits.join("\n"));
}
