use std::path::PathBuf;

use regex::Regex;
use tower_lsp::lsp_types::*;

use crate::error::Error;
use crate::pkg;
use crate::styles::StylesPath;
use crate::utils;

/// The names Vale accepts for a project's config file, including
/// `.config/vale.ini`.
const CONFIG_NAMES: [&str; 5] = [".vale.ini", "_vale.ini", "vale.ini", ".vale", "_vale"];

/// `is_config` reports whether `path` names a Vale config file.
pub fn is_config(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or("");
    CONFIG_NAMES.contains(&name)
}

pub fn key_to_info(key: &str) -> Option<&str> {
    // A section header is a token in its own right -- `[formats]` -- so the
    // brackets come along with it.
    match key.trim_matches(|c| c == '[' || c == ']') {
        "formats" => Some(include_str!("../doc/ini/section/Formats.md")),
        "asciidoctor" => Some(include_str!("../doc/ini/section/Asciidoctor.md")),
        "StylesPath" => Some(include_str!("../doc/ini/StylesPath.md")),
        "MinAlertLevel" => Some(include_str!("../doc/ini/MinAlertLevel.md")),
        "IgnoredScopes" => Some(include_str!("../doc/ini/IgnoredScopes.md")),
        "IgnoredClasses" => Some(include_str!("../doc/ini/IgnoredClasses.md")),
        "SkippedScopes" => Some(include_str!("../doc/ini/SkippedScopes.md")),
        "WordTemplate" => Some(include_str!("../doc/ini/WordTemplate.md")),
        "BasedOnStyles" => Some(include_str!("../doc/ini/BasedOnStyles.md")),
        "BlockIgnores" => Some(include_str!("../doc/ini/BlockIgnores.md")),
        "TokenIgnores" => Some(include_str!("../doc/ini/TokenIgnores.md")),
        "Transform" => Some(include_str!("../doc/ini/Transform.md")),
        "Vocab" => Some(include_str!("../doc/ini/Vocab.md")),
        "Packages" => Some(include_str!("../doc/ini/Packages.md")),
        "CommentDelimiters" => Some(include_str!("../doc/ini/CommentDelimiters.md")),
        "IgnorePatterns" => Some(include_str!("../doc/ini/IgnorePatterns.md")),
        "Lang" => Some(include_str!("../doc/ini/Lang.md")),
        "Grammars" => Some(include_str!("../doc/ini/Grammars.md")),
        "NLPEndpoint" => Some(include_str!("../doc/ini/NLPEndpoint.md")),
        "View" => Some(include_str!("../doc/ini/View.md")),
        _ => None,
    }
}

pub async fn complete(line: &str, styles: Vec<PathBuf>) -> Result<Vec<CompletionItem>, Error> {
    let mut completions = Vec::new();
    // `Style.Rule =`, in names that may hold a hyphen, as `write-good` does.
    let re = Regex::new(r"^\s*[^\s=]+\.[^\s=]+\s*=").unwrap();

    if line.contains("BasedOnStyles") {
        completions = get_styles(line, styles)?;
    } else if line.contains("MinAlertLevel") {
        vec!["suggestion", "warning", "error"]
            .into_iter()
            .for_each(|s| {
                completions.push(CompletionItem {
                    label: s.to_string(),
                    kind: Some(CompletionItemKind::VALUE),
                    ..CompletionItem::default()
                })
            });
    } else if line.contains("IgnoredScopes") {
        completions = inline_tags();
    } else if line.contains("SkippedScopes") {
        completions = block_tags();
    } else if re.is_match(line) {
        completions = rule_options();
    } else if line.contains("Vocab") {
        completions = get_vocab(line, styles)?;
    } else if line.contains("Packages") {
        completions = get_pkgs(line).await?;
    }

    Ok(completions)
}

/// `lists` reports whether `name` is among the values on `line`. It has to be
/// one in full: a line with `Google` doesn't have `Go`.
fn lists(line: &str, name: &str) -> bool {
    line.split(|c: char| c == '=' || c == ',' || c.is_whitespace())
        .any(|value| value == name)
}

async fn get_pkgs(line: &str) -> Result<Vec<CompletionItem>, Error> {
    let pkgs: Vec<pkg::Package> = pkg::fetch().await?;

    let completions = pkgs
        .into_iter()
        .filter(|v| !lists(line, &v.name))
        .map(utils::pkg_to_completion)
        .collect();

    Ok(completions)
}

fn get_vocab(line: &str, styles: Vec<PathBuf>) -> Result<Vec<CompletionItem>, Error> {
    let p = StylesPath::new(styles);

    let completions = p
        .get_vocab()?
        .into_iter()
        .filter(|v| !lists(line, &v.name))
        .map(utils::entry_to_completion)
        .collect();

    Ok(completions)
}

fn get_styles(line: &str, styles: Vec<PathBuf>) -> Result<Vec<CompletionItem>, Error> {
    let p = StylesPath::new(styles);

    let completions = p
        .get_styles()?
        .into_iter()
        .filter(|v| !lists(line, &v.name))
        .map(utils::entry_to_completion)
        .collect();

    Ok(completions)
}

fn rule_options() -> Vec<CompletionItem> {
    let mut completions = Vec::new();

    let options = [
        ("YES", "Enable the given rule in this scope."),
        ("NO", "Disable the given rule in this scope."),
        ("suggestion", "Set the severity to 'suggestion'."),
        ("warning", "Set the severity to 'warning'."),
        ("error", "Set the severity to 'error'."),
    ];

    for (key, value) in options {
        completions.push(CompletionItem {
            label: key.to_string(),
            kind: Some(CompletionItemKind::VALUE),
            label_details: Some(CompletionItemLabelDetails {
                description: Some(value.to_string()),
                ..CompletionItemLabelDetails::default()
            }),
            ..CompletionItem::default()
        });
    }

    completions
}

fn inline_tags() -> Vec<CompletionItem> {
    vec!["small", "abbr", "em", "kbd", "tt", "code", "b", "i"]
        .into_iter()
        .map(|s| CompletionItem {
            label: s.to_string(),
            kind: Some(CompletionItemKind::VALUE),
            ..CompletionItem::default()
        })
        .collect()
}

fn block_tags() -> Vec<CompletionItem> {
    vec!["script", "style", "pre", "figure"]
        .into_iter()
        .map(|s| CompletionItem {
            label: s.to_string(),
            kind: Some(CompletionItemKind::VALUE),
            ..CompletionItem::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_names() {
        for path in [
            "/a/.vale.ini",
            "/a/_vale.ini",
            "/a/vale.ini",
            "/a/.vale",
            "/a/.config/vale.ini",
        ] {
            assert!(is_config(path), "{path}");
        }
        for path in ["/a/README.md", "/a/.vale.ini.bak", "/a/vale/W.yml"] {
            assert!(!is_config(path), "{path}");
        }
    }

    #[tokio::test]
    async fn completions_leave_out_only_what_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        for style in ["Go", "Google", "write-good"] {
            std::fs::create_dir(dir.path().join(style)).unwrap();
        }
        let labels = |line: &'static str| {
            let roots = vec![dir.path().to_path_buf()];
            async move {
                let items = complete(line, roots).await.unwrap();
                let mut labels: Vec<_> = items.into_iter().map(|i| i.label).collect();
                labels.sort();
                labels
            }
        };

        assert_eq!(
            labels("BasedOnStyles = Vale, Google, ").await,
            ["Go", "write-good"]
        );
        for line in ["Vale.Spelling = ", "write-good.E-Prime=", "A.B ="] {
            assert_eq!(labels(line).await.len(), 5, "{line}");
        }
    }
}
