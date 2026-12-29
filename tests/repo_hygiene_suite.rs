//! Deterministic repository hygiene guardrails for this fork.
//!
//! Enforces domain-based module/file naming and prevents implementation-milestone
//! or scratch labels (`phase2.rs`, `Phase 2`, mockup `.png` references, `wip`, etc.)
//! from creeping into `src/` or `tests/`.

use std::path::{Path, PathBuf};

const FORBIDDEN_FILENAME_TOKENS: &[&str] = &[
    "milestone",
    "wip",
    "tmp",
    "temp",
    "scratch",
    "draft",
    "old",
    "bak",
    "backup",
];

const FORBIDDEN_DOC_PHRASES: &[&str] = &[
    "phase 1",
    "phase 2",
    "phase a",
    "deskdive-live-notes-teleprompter.png",
    "deskdive-hud-states-",
    "deskdive-pause-annotate.png",
];

fn collect_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn is_milestone_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if FORBIDDEN_FILENAME_TOKENS.contains(&lower.as_str()) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("phase")
        && (rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit()))
    {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("step")
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

#[test]
fn source_and_test_filenames_use_domain_names_never_milestones_or_scratch() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_files(&manifest_dir.join("src"), &mut files);
    collect_files(&manifest_dir.join("tests"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(manifest_dir).unwrap_or(&path);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        for token in stem.split(['_', '-', '.']) {
            if is_milestone_token(token) {
                violations.push(format!(
                    "{} (disallowed filename token '{token}')",
                    rel.display()
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Rename milestone/scratch files to permanent domain names:\n  - {}",
        violations.join("\n  - ")
    );
}

#[test]
fn doc_comments_do_not_leak_milestone_labels_or_local_mockup_filenames() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_files(&manifest_dir.join("src"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(ext, "rs" | "m" | "h") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let rel = path.strip_prefix(manifest_dir).unwrap_or(&path);
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            let lower = trimmed.to_ascii_lowercase();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                for phrase in FORBIDDEN_DOC_PHRASES {
                    if lower.contains(phrase) {
                        violations.push(format!(
                            "{}:{} contains '{}'",
                            rel.display(),
                            idx + 1,
                            phrase
                        ));
                    }
                }
            } else {
                for ident_token in ["phase1", "phase2", "phase_1", "phase_2"] {
                    if lower.contains(ident_token) {
                        violations.push(format!(
                            "{}:{} contains milestone identifier '{}'",
                            rel.display(),
                            idx + 1,
                            ident_token
                        ));
                    }
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Remove milestone/mockup cruft from comments:\n  - {}",
        violations.join("\n  - ")
    );
}
