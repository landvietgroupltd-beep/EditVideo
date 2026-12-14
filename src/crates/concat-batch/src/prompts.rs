// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah and Concat contributors

//! The prompts PAO sends Gemini. Each one ships in `assets/prompts/` and is
//! copied to `<config>/batch-prompts/<name>.md` on first use, where the
//! user can edit it. Placeholders are `{{name}}`:
//!
//! - `analyze`: `text_language`;
//! - `script`: `voice_language`, `text_language`, `seconds`, `analysis`;
//! - `verify`: `text_language`;
//! - `caption`: `text_language`, `product`, `offers`, `script`.

use std::path::Path;

const DIR: &str = "batch-prompts";

/// The bundled copy of prompt `name`.
fn bundled(name: &str) -> Option<&'static str> {
    Some(match name {
        "analyze" => include_str!("../assets/prompts/analyze.md"),
        "script" => include_str!("../assets/prompts/script.md"),
        "script-adsafe" => include_str!("../assets/prompts/script-adsafe.md"),
        "verify" => include_str!("../assets/prompts/verify.md"),
        "caption" => include_str!("../assets/prompts/caption.md"),
        "caption-adsafe" => include_str!("../assets/prompts/caption-adsafe.md"),
        _ => return None,
    })
}

/// Earlier bundled copies of a prompt. A copy in the config folder that
/// is still exactly one of these was never edited by the user, so it is
/// replaced by the current bundled prompt rather than kept.
fn retired(name: &str) -> &'static [&'static str] {
    match name {
        "analyze" => &[include_str!("../assets/prompts/retired/analyze-1.md")],
        "script" => &[include_str!("../assets/prompts/retired/script-1.md")],
        "script-adsafe" => &[include_str!("../assets/prompts/retired/script-adsafe-1.md")],
        _ => &[],
    }
}

/// `a` and `b` are the same text, whatever their line endings.
fn same_text(a: &str, b: &str) -> bool {
    a.replace('\r', "").trim_end() == b.replace('\r', "").trim_end()
}

/// Reads `<config_dir>/batch-prompts/<name>.md`, first copying the bundled
/// default there when it is absent, or when it is an unedited copy of an
/// earlier default. When the file cannot be written or read, the bundled
/// default is used and the problem logged.
pub fn load(config_dir: &Path, name: &str) -> String {
    let Some(default) = bundled(name) else {
        log::error!("there is no bundled prompt named {name:?}");
        return String::new();
    };
    let dir = config_dir.join(DIR);
    let path = dir.join(format!("{name}.md"));
    if let Ok(kept) = std::fs::read_to_string(&path)
        && retired(name).iter().any(|old| same_text(&kept, old))
    {
        log::info!(
            "the {name} prompt in {} is an unedited earlier default; using the new one",
            path.display()
        );
        if let Err(e) = std::fs::write(&path, default) {
            log::warn!("could not update {}: {e}", path.display());
            return default.to_string();
        }
    }
    if !path.exists() {
        let wrote = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, default));
        if let Err(e) = wrote {
            log::warn!(
                "could not copy the {name} prompt to {}: {e}",
                path.display()
            );
            return default.to_string();
        }
    }
    match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            log::warn!(
                "could not read {}: {e}; using the bundled prompt",
                path.display()
            );
            default.to_string()
        }
    }
}

/// Replaces each `{{name}}` in `template` whose name is in `vars`. It works
/// in one pass, so placeholders inside a value are left alone; unknown
/// placeholders stay as they are.
pub fn fill(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let value = after.find("}}").and_then(|close| {
            Some((
                close,
                vars.iter().find(|(k, _)| *k == after[..close].trim())?.1,
            ))
        });
        match value {
            Some((close, v)) => {
                out.push_str(v);
                rest = &after[close + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_replaces_all_vars() {
        let out = fill(
            "{{a}} and {{b}}, again {{a}}; {{unknown}}",
            &[("a", "1"), ("b", "{{a}}")],
        );
        assert_eq!(out, "1 and {{a}}, again 1; {{unknown}}");
    }

    #[test]
    fn load_copies_default_and_keeps_user_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let first = load(tmp.path(), "caption");
        assert!(first.contains("{{text_language}}"));
        let file = tmp.path().join("batch-prompts").join("caption.md");
        std::fs::write(&file, "mine {{text_language}}").unwrap();
        assert_eq!(load(tmp.path(), "caption"), "mine {{text_language}}");
    }

    /// An unedited copy of the earlier analyze prompt (with Windows line
    /// endings, as a build on Windows wrote it) gives way to the new one;
    /// an edited copy stays.
    #[test]
    fn an_unedited_old_default_is_replaced_and_an_edit_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("batch-prompts");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("analyze.md");
        let old = retired("analyze")[0]
            .replace('\r', "")
            .replace('\n', "\r\n");
        std::fs::write(&file, &old).unwrap();
        let now = load(tmp.path(), "analyze");
        assert!(same_text(&now, bundled("analyze").unwrap()));
        assert!(same_text(&std::fs::read_to_string(&file).unwrap(), &now));
        let edited = format!("{old}\r\nAlso list emoji.");
        std::fs::write(&file, &edited).unwrap();
        assert_eq!(load(tmp.path(), "analyze"), edited);
    }

    #[test]
    fn bundled_prompts_use_only_documented_vars() {
        let documented: &[(&str, &[&str])] = &[
            ("analyze", &["text_language"]),
            (
                "script",
                &["voice_language", "text_language", "seconds", "analysis"],
            ),
            (
                "script-adsafe",
                &["voice_language", "text_language", "seconds", "analysis"],
            ),
            ("verify", &["text_language"]),
            ("caption", &["text_language", "product", "offers", "script"]),
            (
                "caption-adsafe",
                &["text_language", "product", "offers", "script"],
            ),
        ];
        for (name, vars) in documented {
            let text = bundled(name).unwrap();
            let pairs: Vec<(&str, &str)> = vars.iter().map(|v| (*v, "")).collect();
            let left = fill(text, &pairs);
            assert!(
                !left.contains("{{"),
                "{name} has an undocumented placeholder"
            );
            for v in *vars {
                assert!(
                    text.contains(&format!("{{{{{v}}}}}")),
                    "{name} never uses {v}"
                );
            }
        }
    }
}
