use std::{env, str::FromStr};

use ropey::Rope;
use tower_lsp::lsp_types::*;

use crate::pkg;
use crate::styles;
use crate::vale;

pub(crate) fn make_title(action: String, matched: String, fix: String) -> String {
    match action.as_str() {
        "remove" => format!("Remove ‘{}’", matched),
        _ => format!("Replace with ‘{}’", fix),
    }
}

pub(crate) fn vale_arch() -> String {
    let platform = match env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        _ => "Linux",
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "64-bit",
        "arm" => "arm64",
        "aarch64" => "arm64",
        _ => "386",
    };
    format!("{}_{}", platform, arch)
}

pub(crate) fn position_to_range(p: Position, rope: &Rope) -> Option<Range> {
    let line = p.line as usize;
    let index = p.character as usize;

    // The cursor may be past the text we hold, or on an empty last line.
    let context = rope.get_line(line)?;
    let extent = context.len_chars().checked_sub(1)?;
    if index > extent + 1 {
        return None;
    }

    let mut start = index;
    while start > 0 && !context.char(start - 1).is_whitespace() {
        start -= 1;
    }

    let mut end = index;
    while end < extent && !context.char(end + 1).is_whitespace() {
        end += 1;
    }

    if start == end {
        return None;
    } else if end > index {
        // TODO: Why is this necessary?
        //
        // FIXME:
        //
        // BasedOnStyles = Vale
        //                   ^
        end += 1;
    }

    Some(Range::new(
        Position::new(line as u32, start as u32),
        Position::new(line as u32, end as u32),
    ))
}

pub(crate) fn range_to_token(r: Range, rope: &Rope) -> String {
    let start = r.start.character as usize;
    let end = r.end.character as usize;

    let context = rope.line(r.start.line as usize);
    let token = context.slice(start..end).as_str().unwrap_or("");

    token.to_string()
}

/// `locate` returns where an alert's match is in `rope`, in characters, or
/// `None` when the text there isn't the match: the document has changed, or
/// the match was read out of markup. A match may run past its line.
pub(crate) fn locate(alert: &vale::ValeAlert, rope: &Rope) -> Option<(usize, usize)> {
    let line = alert.line.checked_sub(1)?;
    let column = alert.span.0.checked_sub(1)?;
    if alert.matched.is_empty() || column >= rope.get_line(line)?.len_chars() {
        return None;
    }

    let start = rope.line_to_char(line) + column;
    let mut end = start;
    for want in alert.matched.chars() {
        // Vale reads `\r\n` as `\n`.
        if want == '\n' && rope.get_char(end) == Some('\r') {
            end += 1;
        }
        if rope.get_char(end) != Some(want) {
            return None;
        }
        end += 1;
    }
    Some((start, end))
}

/// `chars_to_range` turns character offsets into an LSP range, whose columns
/// count UTF-16 units.
pub(crate) fn chars_to_range((start, end): (usize, usize), rope: &Rope) -> Range {
    let position = |at: usize| {
        let line = rope.char_to_line(at);
        let column = rope.char_to_utf16_cu(at) - rope.char_to_utf16_cu(rope.line_to_char(line));
        Position::new(line as u32, column as u32)
    };
    Range::new(position(start), position(end))
}

/// `alert_to_range` is where to show an alert: on its match, or on the span
/// Vale gave, kept to its line, when the match isn't there as written.
pub(crate) fn alert_to_range(alert: &vale::ValeAlert, rope: &Rope) -> Range {
    if let Some(found) = locate(alert, rope) {
        return chars_to_range(found, rope);
    }

    let line = alert.line.saturating_sub(1);
    let (first, last) = (alert.span.0.saturating_sub(1), alert.span.1);
    let Some(text) = rope.get_line(line) else {
        return Range::new(
            Position::new(line as u32, first as u32),
            Position::new(line as u32, last as u32),
        );
    };
    let ending = text.chars().filter(|c| matches!(c, '\n' | '\r')).count();
    let length = text.len_chars() - ending;
    let base = rope.line_to_char(line);
    let first = first.min(length);
    chars_to_range((base + first, base + last.clamp(first, length)), rope)
}

/// `widen_removal` takes one adjacent space along with a removed match, so
/// that two aren't left behind, unless a word beside the match needs it. It
/// is the rule `vale fix --apply` follows.
pub(crate) fn widen_removal((start, end): (usize, usize), rope: &Rope) -> (usize, usize) {
    // These open or close text alike, so what is past them decides.
    let marks = |c: &char| "*_\"'`".contains(*c);

    if rope.get_char(end) == Some(' ') {
        let before = rope.chars_at(start).reversed().find(|c| !marks(c));
        if before.map_or(true, |c| c.is_whitespace() || "([{<“‘—–-/".contains(c)) {
            return (start, end + 1);
        }
    } else if start > 0 && rope.char(start - 1) == ' ' {
        let after = rope.chars_at(end).find(|c| !marks(c));
        if after.map_or(true, |c| c.is_whitespace() || ".,;:!?)]}>”’…—–".contains(c)) {
            return (start - 1, end);
        }
    }
    (start, end)
}

pub(crate) fn severity_to_level(severity: String) -> DiagnosticSeverity {
    match severity.as_str() {
        "error" => DiagnosticSeverity::ERROR,
        "warning" => DiagnosticSeverity::WARNING,
        "suggestion" => DiagnosticSeverity::INFORMATION,
        _ => DiagnosticSeverity::HINT,
    }
}

pub(crate) fn entry_to_completion(v: styles::PathEntry) -> CompletionItem {
    CompletionItem {
        label: v.name.clone(),
        insert_text: Some(v.name.clone()),
        kind: Some(CompletionItemKind::VALUE),
        documentation: Some(Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: v.path.display().to_string(),
        })),
        detail: Some(v.kind.to_string()),
        ..CompletionItem::default()
    }
}

pub(crate) fn pkg_to_completion(pkg: pkg::Package) -> CompletionItem {
    CompletionItem {
        label: pkg.name.clone(),
        insert_text: Some(pkg.name.clone()),
        kind: Some(CompletionItemKind::VALUE),
        label_details: Some(CompletionItemLabelDetails {
            description: Some(pkg.description),
            ..CompletionItemLabelDetails::default()
        }),
        detail: Some("Package".to_string()),
        preselect: Some(true),
        ..CompletionItem::default()
    }
}

pub(crate) fn alert_to_diagnostic(alert: &vale::ValeAlert, rope: &Rope) -> Diagnostic {
    let mut d = Diagnostic {
        range: alert_to_range(alert, rope),
        severity: Some(severity_to_level(alert.severity.clone())),
        code: Some(NumberOrString::String(alert.check.clone())),
        source: Some("vale-ls".to_string()),
        message: alert.message.clone(),
        related_information: None,
        code_description: None,
        tags: None,
        data: Some(serde_json::to_value(alert).unwrap()),
    };

    if alert.link != "" {
        let uri = Url::from_str(&alert.link);
        if uri.is_ok() {
            d.code_description = Some(CodeDescription {
                href: Some(uri.unwrap()).unwrap(),
            });
        }
    }

    d
}

/// `error_to_diagnostic` places an error Vale reported in a file -- a
/// `.vale.ini` or a rule, as an E201 is -- as a diagnostic on that file, from
/// its column to the end of the line. An error with no position, such as an
/// E100, has nowhere to go and returns `None`.
pub(crate) fn error_to_diagnostic(err: &vale::ValeError) -> Option<(Url, Diagnostic)> {
    if err.path.is_empty() || err.line == 0 {
        return None;
    }
    let uri = Url::from_file_path(&err.path).ok()?;

    let line = err.line - 1;
    let start = err.span.saturating_sub(1);
    let end = std::fs::read_to_string(&err.path)
        .ok()
        .and_then(|src| {
            src.lines()
                .nth(line as usize)
                .map(|l| l.chars().count() as u32)
        })
        .filter(|&len| len > start)
        .unwrap_or(start + 1);

    let code = if err.code.is_empty() {
        "E201"
    } else {
        &err.code
    };
    Some((
        uri,
        Diagnostic {
            range: Range {
                start: Position {
                    line,
                    character: start,
                },
                end: Position {
                    line,
                    character: end,
                },
            },
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String(code.to_string())),
            source: Some("vale-ls".to_string()),
            message: err.text.clone(),
            ..Diagnostic::default()
        },
    ))
}

/// `metrics_summary` condenses Vale's metrics into a one-line code lens.
pub(crate) fn metrics_summary(metrics: &serde_json::Map<String, serde_json::Value>) -> String {
    let count = |key: &str| metrics.get(key).and_then(|v| v.as_i64());

    let parts: Vec<String> = [("words", "word"), ("sentences", "sentence")]
        .iter()
        .filter_map(|(key, noun)| {
            let n = count(key)?;
            Some(format!("{} {}{}", n, noun, if n == 1 { "" } else { "s" }))
        })
        .collect();

    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_land_on_their_line() {
        let dir = tempfile::tempdir().unwrap();
        let ini = dir.path().join(".vale.ini");
        std::fs::write(
            &ini,
            "StylesPath = styles\n\n[*.md]\nBasedOnStyles = Vale, Nope\n",
        )
        .unwrap();

        let err = vale::ValeError {
            path: ini.display().to_string(),
            text: "Style 'Nope' isn't on the StylesPath.".to_string(),
            line: 4,
            span: 23,
            code: "E201".to_string(),
        };
        let (uri, d) = error_to_diagnostic(&err).unwrap();
        assert_eq!(uri, Url::from_file_path(&ini).unwrap());
        assert_eq!((d.range.start.line, d.range.start.character), (3, 22));
        assert_eq!(d.range.end.character, 26);
        assert_eq!(d.code, Some(NumberOrString::String("E201".to_string())));

        let runtime = vale::ValeError {
            path: String::new(),
            text: "one argument expected".to_string(),
            line: 0,
            span: 0,
            code: "E100".to_string(),
        };
        assert!(error_to_diagnostic(&runtime).is_none());
    }

    #[test]
    fn removals_keep_words_apart() {
        for (text, matched, want) in [
            ("Wait... what", "...", "Wait what"),
            ("*Wait*... what", "...", "*Wait* what"),
            ("Wait ...what", "...", "Wait what"),
            ("a very good one", "very", "a good one"),
            ("Very good", "Very", "good"),
            ("(very good)", "very", "(good)"),
            ("is *very good*", "very", "is *good*"),
            ("is good, very.", "very", "is good,."),
            ("is good very", "very", "is good"),
            ("is good very\nnext", "very", "is good\nnext"),
            ("“Größe” is very good", "very", "“Größe” is good"),
        ] {
            let rope = Rope::from_str(text);
            let start = text[..text.find(matched).unwrap()].chars().count();
            let (start, end) = widen_removal((start, start + matched.chars().count()), &rope);

            let mut got = rope.clone();
            got.remove(start..end);
            assert_eq!(got.to_string(), want, "{:?} from {:?}", matched, text);
        }
    }

    fn alert(line: usize, span: (usize, usize), matched: &str) -> vale::ValeAlert {
        serde_json::from_value(serde_json::json!({
            "Action": {"Name": "", "Params": null}, "Check": "T.R", "Match": matched,
            "Description": "", "Link": "", "Line": line, "Span": [span.0, span.1],
            "Severity": "error", "Message": "", "Groups": ["a"]
        }))
        .unwrap()
    }

    #[test]
    fn ranges_count_utf16_units_and_lines() {
        let range = |a, b, c, d| Range::new(Position::new(a, b), Position::new(c, d));
        for (text, a, want) in [
            ("a very b", alert(1, (3, 6), "very"), range(0, 2, 0, 6)),
            ("🎉🎉 very", alert(1, (4, 7), "very"), range(0, 5, 0, 9)),
            (
                "in order\nto win",
                alert(1, (1, 11), "in order\nto"),
                range(0, 0, 1, 2),
            ),
            (
                "in order\r\nto win",
                alert(1, (1, 11), "in order\nto"),
                range(0, 0, 1, 2),
            ),
            // A line separator is a character, not the end of a line.
            (
                "a\u{2028}b\nvery",
                alert(2, (1, 4), "very"),
                range(1, 0, 1, 4),
            ),
            // Not there as written: the span, kept to its line.
            (
                "> in order\n> to win",
                alert(1, (3, 13), "in order\nto"),
                range(0, 2, 0, 10),
            ),
            ("🎉 *a* b\n", alert(1, (3, 7), "a b"), range(0, 3, 0, 8)),
            ("short", alert(4, (2, 3), "x"), range(3, 1, 3, 3)),
        ] {
            assert_eq!(alert_to_range(&a, &Rope::from_str(text)), want, "{text:?}");
        }
        assert_eq!(
            locate(&alert(1, (1, 4), "very"), &Rope::from_str("much")),
            None
        );
    }

    #[test]
    fn an_alert_keeps_what_it_came_with() {
        let kept = serde_json::to_value(alert(1, (1, 1), "x")).unwrap();
        assert_eq!(kept["Groups"], serde_json::json!(["a"]));
    }

    #[test]
    fn a_cursor_outside_the_text_has_no_token() {
        let rope = Rope::from_str("Vocab = X\n");
        for (line, character) in [(1, 0), (9, 0), (0, 99)] {
            assert_eq!(
                position_to_range(Position::new(line, character), &rope),
                None
            );
        }
        assert!(position_to_range(Position::new(0, 2), &rope).is_some());
    }

    #[test]
    fn an_exact_action_stays_exact() {
        let exact: vale::ValeAction =
            serde_json::from_str(r#"{"Name": "remove", "Params": null, "Exact": true}"#).unwrap();
        assert!(exact.exact);
        assert_eq!(serde_json::to_value(&exact).unwrap()["Exact"], true);

        let plain: vale::ValeAction =
            serde_json::from_str(r#"{"Name": "remove", "Params": null}"#).unwrap();
        assert!(!plain.exact);
    }

    #[test]
    fn summary() {
        let one: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"words": 1, "sentences": 1, "characters": 4}"#).unwrap();
        assert_eq!(metrics_summary(&one), "1 word, 1 sentence");

        let many: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"words": 12, "sentences": 3}"#).unwrap();
        assert_eq!(metrics_summary(&many), "12 words, 3 sentences");

        // Vale reported something we don't recognize.
        let empty: serde_json::Map<String, serde_json::Value> = serde_json::from_str("{}").unwrap();
        assert_eq!(metrics_summary(&empty), "");
    }

    #[test]
    fn arch() {
        let arch = vale_arch();
        match env::consts::OS {
            "windows" => assert_eq!(arch, "Windows_64-bit"),
            "macos" => assert!(arch == "macOS_64-bit" || arch == "macOS_arm64"),
            _ => assert_eq!(arch, "Linux_64-bit"),
        }
    }
}
