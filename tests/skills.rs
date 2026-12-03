//! Keeps the agent skills (benouarets-dev/opngw-skills) in step with the command tree: every
//! `opngw <command>` in their shell and text blocks has to parse. A failure means the skill has to
//! be updated together with the tool.
//!
//! The skills are read from `OPNGW_SKILLS_DIR`, else from a checkout of `opngw-skills` next to this
//! repository; without one the test skips (`scripts/check.sh` requires it).

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    std::env::var_os("OPNGW_SKILLS_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../opngw-skills"),
        PathBuf::from,
    )
}

/// Whether the skills are checked out; the test skips without them.
fn present() -> bool {
    let found = root().join("opngw/SKILL.md").is_file();
    // A set but wrong directory is a mistake, not a reason to skip.
    assert!(
        found || std::env::var_os("OPNGW_SKILLS_DIR").is_none(),
        "OPNGW_SKILLS_DIR has no skills: {} (use an absolute path)",
        root().display()
    );
    if !found {
        eprintln!("skipped: no opngw-skills checkout (set OPNGW_SKILLS_DIR)");
    }
    found
}

/// Every Markdown file of the skills (`SKILL.md` and `references/*.md`): path and text.
fn documents() -> Vec<(String, String)> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(root()).unwrap() {
        let skill = entry.unwrap().path();
        if !skill.join("SKILL.md").is_file() {
            continue;
        }
        paths.push(skill.join("SKILL.md"));
        if let Ok(references) = std::fs::read_dir(skill.join("references")) {
            paths.extend(references.map(|e| e.unwrap().path()));
        }
    }
    paths.sort();
    paths
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            (p.strip_prefix(root()).unwrap().display().to_string(), text)
        })
        .collect()
}

/// Fenced code blocks of a language, without their indentation.
fn blocks(text: &str, language: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut open: Option<(usize, bool, String)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        match (&mut open, trimmed.strip_prefix("```")) {
            (None, Some(info)) => open = Some((indent, info == language, String::new())),
            (Some(_), Some(_)) => {
                let (_, wanted, block) = open.take().unwrap();
                if wanted {
                    found.push(block);
                }
            }
            (Some((indent, _, block)), None) => {
                block.push_str(line.get(*indent..).unwrap_or_default());
                block.push('\n');
            }
            (None, None) => {}
        }
    }
    assert!(open.is_none(), "unclosed code block");
    found
}

/// The `opngw <command> …` invocation in `line`, up to a comment (two spaces) or a pipe.
fn invocation(line: &str, commands: &[String]) -> Option<String> {
    let mut from = 0;
    while let Some(at) = line[from..].find("opngw ").map(|i| i + from) {
        from = at + 1;
        // `docker-credential-opngw get`, `.opngw/…` and the like are not the tool.
        let before = line[..at].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')) {
            continue;
        }
        let rest = &line[at..];
        let word = rest["opngw ".len()..].split_whitespace().next()?;
        if !commands.iter().any(|c| c == word) {
            continue;
        }
        let end = [rest.find("  "), rest.find(" |"), rest.find(" #")]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(rest.len());
        return Some(rest[..end].replace('"', ""));
    }
    None
}

#[test]
fn skills_commands_parse() {
    if !present() {
        return;
    }
    let commands: Vec<String> = opngw_cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_owned())
        .collect();
    let mut checked = 0;
    for (path, text) in documents() {
        let lines = [blocks(&text, "sh"), blocks(&text, "text")]
            .concat()
            .join("\n");
        for line in lines.lines() {
            let Some(command) = invocation(line, &commands) else {
                continue;
            };
            let parsed = opngw_cli::command().try_get_matches_from(command.split_whitespace());
            assert!(parsed.is_ok(), "{path}: {command}: {}", parsed.unwrap_err());
            checked += 1;
        }
    }
    assert!(checked >= 15, "{checked}");
}
