use core::fmt;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use crate::error::Error;

#[derive(Debug, Clone, PartialEq)]
pub enum EntryType {
    Style,
    Vocab,
    Rule,
}

#[derive(Debug, Clone)]
pub struct PathEntry {
    pub name: String,
    pub size: usize,
    pub path: PathBuf,
    pub kind: EntryType,
}

#[derive(Debug)]
pub struct StylesPath {
    roots: Vec<PathBuf>,
}

impl fmt::Display for EntryType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            EntryType::Style => write!(f, "Style"),
            EntryType::Vocab => write!(f, "Vocab"),
            EntryType::Rule => write!(f, "Rule"),
        }
    }
}

/// `StylesPath` provides an interface for managing one or more directories of
/// styles.
impl StylesPath {
    pub fn new(roots: Vec<PathBuf>) -> StylesPath {
        StylesPath { roots }
    }

    pub fn set_path(&mut self, path: PathBuf) {
        self.roots = vec![path];
    }

    /// The project-specific styles directory -- i.e., the last path Vale
    /// searches.
    pub fn path(&self) -> PathBuf {
        self.roots.last().cloned().unwrap_or_default()
    }

    pub fn add_to_accept(&self, name: &str, term: &str) -> Result<(), Error> {
        self.add_to_vocab(name, term, true)
    }

    pub fn add_to_reject(&self, name: &str, term: &str) -> Result<(), Error> {
        self.add_to_vocab(name, term, false)
    }

    pub fn count(&self, kind: EntryType) -> Result<usize, Error> {
        let idx = self.index()?;
        Ok(idx.iter().filter(|e| e.kind == kind).count())
    }

    pub fn get_vocab(&self) -> Result<Vec<PathEntry>, Error> {
        self.get(EntryType::Vocab)
    }

    pub fn get_styles(&self) -> Result<Vec<PathEntry>, Error> {
        let mut styles = vec![PathEntry {
            name: "Vale".to_string(),
            size: 4,
            path: "".into(),
            kind: EntryType::Style,
        }];
        styles.append(&mut self.get(EntryType::Style)?);

        Ok(styles)
    }

    /// `has` reports whether `path` is a rule in one of the styles.
    ///
    /// Vale and the client may spell a directory differently -- a symlink, or
    /// the case of a Windows drive -- so it's the real ones that compare.
    pub fn has(&self, path: &Path) -> bool {
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let Some(style) = path.parent().map(real) else {
            return false;
        };

        is_rule(path)
            && self
                .index()
                .unwrap_or_default()
                .iter()
                .any(|e| e.kind == EntryType::Style && real(&e.path) == style)
    }

    fn get(&self, kind: EntryType) -> Result<Vec<PathEntry>, Error> {
        let idx = self.index()?;
        let mut seen = HashSet::new();

        // A style or vocab may live in more than one search path; `index`
        // yields the most specific one first, so we keep that.
        Ok(idx
            .into_iter()
            .filter(|e| e.kind == kind)
            .filter(|e| seen.insert(e.name.clone()))
            .collect())
    }

    fn add_to_vocab(&self, name: &str, term: &str, accept: bool) -> Result<(), Error> {
        // Vale reads a vocabulary from the first search path that has it, and
        // `Vocab` is the pre-v3 location of `config/vocabularies`.
        let current = |root: &PathBuf| root.join("config").join("vocabularies").join(name);
        let dir = self
            .roots
            .iter()
            .map(current)
            .chain(self.roots.iter().map(|root| root.join("Vocab").join(name)))
            .find(|dir| dir.is_dir())
            .unwrap_or_else(|| current(&self.path()));

        // A YAML vocabulary takes the term when its list can be edited in
        // place; otherwise the term goes to the `.txt` file Vale also reads.
        for file in ["vocab.yml", "vocab.yaml"] {
            let yml = dir.join(file);
            if yml.is_file() {
                let content = fs::read_to_string(&yml)?;
                let key = if accept { "accept" } else { "reject" };
                if let Some(updated) = add_to_yaml_list(&content, key, term) {
                    fs::write(yml, updated)?;
                    return Ok(());
                }
                break;
            }
        }

        let path = dir.join(if accept { "accept.txt" } else { "reject.txt" });

        // Vale creates these on `sync`, but a project may have a vocabulary
        // it hasn't written a term to yet.
        fs::create_dir_all(&dir)?;
        let content = fs::read_to_string(&path).unwrap_or_default();

        // Its lines are patterns, and one that doesn't compile stops Vale.
        let pattern = pattern_for(term);
        let mut lines = content.lines().collect::<Vec<_>>();
        if lines
            .iter()
            .any(|l| l.trim() == term || l.trim() == pattern)
        {
            return Ok(());
        }

        // A comment belongs with the lines around it, so those stay put.
        let commented = lines.iter().any(|l| l.trim().starts_with("# "));
        lines.push(&pattern);
        if !commented {
            lines.sort_by_key(|line| line.to_lowercase());
        }

        fs::write(path, lines.join("\n") + "\n")?;

        Ok(())
    }

    fn index(&self) -> Result<Vec<PathEntry>, Error> {
        let mut entries = Vec::new();

        // Most specific search path first, so that `get` reports the entry
        // Vale would actually use when a name appears in more than one.
        for root in self.roots.iter().rev() {
            // Vale reports all of its search paths, some of which may not
            // exist yet (e.g., a global styles directory).
            if !root.is_dir() {
                continue;
            }

            for path in fs::read_dir(root)? {
                let subdir = path?;
                let path = subdir.path();

                let dir_name = self.entry_name(path.clone());
                if dir_name == ".vale-config" {
                    continue;
                } else if dir_name == "config" && path.is_dir() {
                    // Vale >= 3.0 keeps vocabularies (and other assets) in
                    // `config/`, which isn't a style.
                    let vocab = path.join("vocabularies");
                    if vocab.is_dir() {
                        entries.append(&mut self.index_dir(vocab, EntryType::Vocab)?);
                    }
                } else if dir_name == "Vocab" && path.is_dir() {
                    entries.append(&mut self.index_dir(path.clone(), EntryType::Vocab)?);
                } else if path.is_dir() {
                    entries.push(PathEntry {
                        name: dir_name,
                        size: fs::read_dir(&path).map_or(0, |dir| dir.count()),
                        path: path.clone(),
                        kind: EntryType::Style,
                    });
                    entries.append(&mut self.index_dir(path.clone(), EntryType::Rule)?);
                }
            }
        }

        Ok(entries)
    }

    fn entry_name(&self, path: PathBuf) -> String {
        path.file_name()
            .unwrap_or("".as_ref())
            .to_string_lossy()
            .to_string()
    }

    fn index_dir(&self, path: PathBuf, kind: EntryType) -> Result<Vec<PathEntry>, Error> {
        // One directory we can't read shouldn't hide the others.
        let Ok(dir) = fs::read_dir(path) else {
            return Ok(vec![]);
        };

        Ok(dir
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| is_rule(path) || (path.is_dir() && kind == EntryType::Vocab))
            .map(|path| PathEntry {
                name: self.entry_name(path.clone()),
                size: 0,
                path,
                kind: kind.clone(),
            })
            .collect())
    }
}

/// `is_rule` reports whether `path` has an extension Vale loads rules from.
pub fn is_rule(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext == "yml" || ext == "yaml")
}

/// `pattern_for` returns `term` as a pattern that matches it. A lone `.` is
/// left as is: it already matches, and `Node.js` reads better that way.
fn pattern_for(term: &str) -> String {
    if !term.contains(|c| r"\+*?()[]{}|^$".contains(c)) {
        return term.to_string();
    }
    let mut pattern = String::new();
    for c in term.chars() {
        if r"\.+*?()[]{}|^$".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

/// `add_to_yaml_list` returns `content` with `term` appended to its
/// top-level `key` list, keeping comments and order, or `None` when the list
/// is in flow style (`[a, b]`), which this doesn't edit.
fn add_to_yaml_list(content: &str, key: &str, term: &str) -> Option<String> {
    let header = format!("{key}:");
    let item = format!("- {}", yaml_scalar(term));
    let mut lines: Vec<String> = content.lines().map(String::from).collect();

    // The key's own line, which may carry a comment or an empty flow list.
    let start = lines.iter().position(|l| {
        l.strip_prefix(&header).is_some_and(|rest| {
            let rest = rest.trim();
            rest.is_empty() || rest.starts_with('#') || rest == "[]"
        })
    });

    let Some(start) = start else {
        if lines.iter().any(|l| l.starts_with(&header)) {
            return None;
        }
        lines.push(header);
        lines.push(format!("  {item}"));
        return Some(lines.join("\n") + "\n");
    };

    if lines[start].trim_end().ends_with("[]") {
        lines[start] = header;
        lines.insert(start + 1, format!("  {item}"));
        return Some(lines.join("\n") + "\n");
    }

    // The list runs until the next line at column 0 that isn't an item or
    // a comment.
    let mut last = start;
    let mut indent = String::from("  ");
    let mut found_item = false;
    for (i, line) in lines.iter().enumerate().skip(start + 1) {
        let trimmed = line.trim_start();
        let top_level = trimmed.len() == line.len();
        if !trimmed.is_empty()
            && top_level
            && !trimmed.starts_with('-')
            && !trimmed.starts_with('#')
        {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("- ") {
            if !found_item {
                indent = line[..line.len() - trimmed.len()].to_string();
                found_item = true;
            }
            if entry_term(value) == term {
                return Some(content.to_string());
            }
        }
        if !trimmed.is_empty() && !(top_level && trimmed.starts_with('#')) {
            last = i;
        }
    }

    lines.insert(last + 1, format!("{indent}{item}"));
    Some(lines.join("\n") + "\n")
}

/// `yaml_scalar` returns `term` as a YAML scalar, quoted when YAML would
/// otherwise read it as something else.
fn yaml_scalar(term: &str) -> String {
    let special = term.is_empty()
        || term.trim() != term
        || term.contains(": ")
        || term.contains(" #")
        || term.ends_with(':')
        || term.starts_with(|c| "-?:,[]{}#&*!|>'\"%@`".contains(c))
        || ["true", "false", "yes", "no", "null", "on", "off", "~"]
            .contains(&term.to_lowercase().as_str());
    if special {
        format!("'{}'", term.replace('\'', "''"))
    } else {
        term.to_string()
    }
}

/// `entry_term` returns the term of a list item's text: a bare or quoted
/// term, or the key of a term mapped to its options (`term: {flags: S}`).
fn entry_term(item: &str) -> String {
    let item = item.trim();
    for quote in ['\'', '"'] {
        if let Some(rest) = item.strip_prefix(quote) {
            let end = if quote == '\'' {
                // A doubled quote is an escaped one.
                let mut i = 0;
                let bytes = rest.as_bytes();
                loop {
                    match rest[i..].find('\'') {
                        Some(j) if bytes.get(i + j + 1) == Some(&b'\'') => i += j + 2,
                        Some(j) => break i + j,
                        None => break rest.len(),
                    }
                }
            } else {
                rest.find('"').unwrap_or(rest.len())
            };
            let text = &rest[..end];
            return if quote == '\'' {
                text.replace("''", "'")
            } else {
                text.to_string()
            };
        }
    }
    let item = item.split(" #").next().unwrap_or("");
    let key = item.split(": ").next().unwrap_or(item);
    key.strip_suffix(':').unwrap_or(key).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two styles, with eight rules between them, and a vocabulary.
    fn sample() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (style, rules) in [("Readability", 7), ("Test", 1)] {
            fs::create_dir(dir.path().join(style)).unwrap();
            for i in 0..rules {
                fs::write(dir.path().join(style).join(format!("{i}.yml")), "").unwrap();
            }
        }
        fs::create_dir_all(dir.path().join("config/vocabularies/LSP")).unwrap();
        dir
    }

    #[test]
    fn index() {
        let dir = sample();
        let p = StylesPath::new(vec![dir.path().to_path_buf()]);

        assert_eq!(p.count(EntryType::Style).unwrap(), 2);
        assert_eq!(p.count(EntryType::Rule).unwrap(), 8);
        assert_eq!(p.count(EntryType::Vocab).unwrap(), 1);

        let style = p
            .get_styles()
            .unwrap()
            .into_iter()
            .find(|s| s.name == "Test")
            .unwrap();

        assert_eq!(style.name, "Test");
        assert_eq!(style.size, 1);
    }

    #[test]
    fn index_skips_missing_paths() {
        let dir = sample();
        let p = StylesPath::new(vec![
            PathBuf::from("does-not-exist"),
            dir.path().to_path_buf(),
        ]);

        assert_eq!(p.count(EntryType::Style).unwrap(), 2);
        assert_eq!(p.count(EntryType::Rule).unwrap(), 8);
        assert_eq!(p.count(EntryType::Vocab).unwrap(), 1);
    }

    #[test]
    fn modern_vocab_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("config").join("vocabularies").join("Proj")).unwrap();
        fs::create_dir_all(root.join("MyStyle")).unwrap();
        fs::write(root.join("MyStyle").join("Rule.yml"), "extends: existence").unwrap();

        let p = StylesPath::new(vec![root.to_path_buf()]);

        // `config` holds vocabularies, dictionaries, etc. -- not styles.
        assert_eq!(p.count(EntryType::Style).unwrap(), 1);
        assert_eq!(p.count(EntryType::Rule).unwrap(), 1);

        let vocab = p.get_vocab().unwrap();
        assert_eq!(vocab.len(), 1);
        assert_eq!(vocab[0].name, "Proj");
    }

    #[test]
    fn add_to_vocab_writes_sorted_terms() {
        let dir = tempfile::tempdir().unwrap();
        let vocab = dir.path().join("config").join("vocabularies").join("Proj");

        fs::create_dir_all(&vocab).unwrap();
        fs::write(vocab.join("accept.txt"), "beta\n").unwrap();

        let p = StylesPath::new(vec![dir.path().to_path_buf()]);
        p.add_to_accept("Proj", "alpha").unwrap();
        p.add_to_accept("Proj", "Gamma").unwrap();

        // Sorted case-insensitively, and Vale wants a trailing newline.
        let content = fs::read_to_string(vocab.join("accept.txt")).unwrap();
        assert_eq!(content, "alpha\nbeta\nGamma\n");

        // Adding a term twice is a no-op, not a duplicate line.
        p.add_to_accept("Proj", "alpha").unwrap();
        assert_eq!(
            fs::read_to_string(vocab.join("accept.txt")).unwrap(),
            "alpha\nbeta\nGamma\n"
        );

        // A vocabulary that has no file yet still works.
        p.add_to_reject("Proj", "nope").unwrap();
        assert_eq!(
            fs::read_to_string(vocab.join("reject.txt")).unwrap(),
            "nope\n"
        );
    }

    #[test]
    fn add_to_vocab_appends_to_a_yaml_vocabulary() {
        let dir = tempfile::tempdir().unwrap();
        let vocab = dir.path().join("config").join("vocabularies").join("Proj");
        fs::create_dir_all(&vocab).unwrap();
        fs::write(
            vocab.join("vocab.yml"),
            "# Our terms.\naccept:\n  - beta   # keep\n  - Gamma:\n      ignorecase: true\n  - failover: {flags: S}\n\nreject:\n  - k8s\n",
        )
        .unwrap();

        let p = StylesPath::new(vec![dir.path().to_path_buf()]);
        p.add_to_accept("Proj", "alpha").unwrap();
        p.add_to_accept("Proj", "C: drive").unwrap();
        p.add_to_reject("Proj", "nope").unwrap();

        // Appended in place: comments, order, and other entries survive.
        assert_eq!(
            fs::read_to_string(vocab.join("vocab.yml")).unwrap(),
            "# Our terms.\naccept:\n  - beta   # keep\n  - Gamma:\n      ignorecase: true\n  - failover: {flags: S}\n  - alpha\n  - 'C: drive'\n\nreject:\n  - k8s\n  - nope\n"
        );

        // A term already listed, bare or with options, is a no-op.
        p.add_to_accept("Proj", "beta").unwrap();
        p.add_to_accept("Proj", "Gamma").unwrap();
        p.add_to_accept("Proj", "failover").unwrap();
        p.add_to_accept("Proj", "C: drive").unwrap();
        assert_eq!(
            fs::read_to_string(vocab.join("vocab.yml"))
                .unwrap()
                .matches("Gamma")
                .count(),
            1
        );
        assert!(!vocab.join("accept.txt").exists());
    }

    #[test]
    fn add_to_yaml_list_handles_each_shape() {
        // No key yet.
        assert_eq!(
            add_to_yaml_list("reject:\n  - k8s\n", "accept", "alpha").unwrap(),
            "reject:\n  - k8s\naccept:\n  - alpha\n"
        );
        // An empty flow list.
        assert_eq!(
            add_to_yaml_list("accept: []\n", "accept", "alpha").unwrap(),
            "accept:\n  - alpha\n"
        );
        // Items at the key's own indentation.
        assert_eq!(
            add_to_yaml_list("accept:\n- beta\nreject:\n- k8s\n", "accept", "alpha").unwrap(),
            "accept:\n- beta\n- alpha\nreject:\n- k8s\n"
        );
        // A flow list with items isn't edited.
        assert!(add_to_yaml_list("accept: [beta]\n", "accept", "alpha").is_none());
    }

    #[test]
    fn entry_term_reads_each_shape() {
        assert_eq!(entry_term("beta"), "beta");
        assert_eq!(entry_term("beta   # keep"), "beta");
        assert_eq!(entry_term("Gamma:"), "Gamma");
        assert_eq!(entry_term("failover: {flags: S}"), "failover");
        assert_eq!(entry_term("'C: drive'"), "C: drive");
        assert_eq!(entry_term("'it''s': {ignorecase: true}"), "it's");
        assert_eq!(entry_term("\"[Pp]ython\": {regex: true}"), "[Pp]ython");
    }

    #[test]
    fn add_to_vocab_falls_back_from_a_flow_list() {
        let dir = tempfile::tempdir().unwrap();
        let vocab = dir.path().join("config").join("vocabularies").join("Proj");
        fs::create_dir_all(&vocab).unwrap();
        fs::write(vocab.join("vocab.yml"), "accept: [beta]\n").unwrap();

        let p = StylesPath::new(vec![dir.path().to_path_buf()]);
        p.add_to_accept("Proj", "alpha").unwrap();

        assert_eq!(
            fs::read_to_string(vocab.join("vocab.yml")).unwrap(),
            "accept: [beta]\n"
        );
        assert_eq!(
            fs::read_to_string(vocab.join("accept.txt")).unwrap(),
            "alpha\n"
        );
    }

    #[test]
    fn add_to_vocab_honors_the_legacy_layout() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("Vocab").join("Proj");
        fs::create_dir_all(&legacy).unwrap();

        let p = StylesPath::new(vec![dir.path().to_path_buf()]);
        p.add_to_accept("Proj", "alpha").unwrap();

        assert_eq!(
            fs::read_to_string(legacy.join("accept.txt")).unwrap(),
            "alpha\n"
        );
        assert!(!dir.path().join("config").exists());
    }

    #[test]
    fn duplicates_are_reported_once() {
        let dir = sample();
        let root = dir.path().to_path_buf();
        let p = StylesPath::new(vec![root.clone(), root]);

        // "Vale" is built in, so it's always included.
        assert_eq!(p.get_styles().unwrap().len(), 3);
        assert_eq!(p.get_vocab().unwrap().len(), 1);
    }

    #[test]
    fn a_term_is_added_as_a_pattern_that_matches_it() {
        for (before, term, want) in [
            ("", "C++", "C\\+\\+\n"),
            ("C\\+\\+\n", "C++", "C\\+\\+\n"),
            ("", "Node.js", "Node.js\n"),
            ("", "f(x)", "f\\(x\\)\n"),
            // Sorting would part a comment from what it's about.
            (
                "# People\nZoe\n# Tools\ngit\n",
                "Ann",
                "# People\nZoe\n# Tools\ngit\nAnn\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let vocab = dir.path().join("config").join("vocabularies").join("Proj");
            fs::create_dir_all(&vocab).unwrap();
            fs::write(vocab.join("accept.txt"), before).unwrap();

            let p = StylesPath::new(vec![dir.path().to_path_buf()]);
            p.add_to_accept("Proj", term).unwrap();
            let got = fs::read_to_string(vocab.join("accept.txt")).unwrap();
            assert_eq!(got, want, "{term}");
            if term != "Ann" {
                let line = regex::Regex::new(&format!("^(?:{})$", got.trim())).unwrap();
                assert!(line.is_match(term));
            }
        }
    }

    #[test]
    fn a_term_goes_to_the_vocabulary_vale_reads() {
        let dir = tempfile::tempdir().unwrap();
        let (global, project) = (dir.path().join("global"), dir.path().join("project"));
        let vocab = global.join("config").join("vocabularies").join("Team");
        fs::create_dir_all(&vocab).unwrap();
        fs::create_dir_all(&project).unwrap();

        let p = StylesPath::new(vec![global, project.clone()]);
        p.add_to_accept("Team", "alpha").unwrap();
        assert!(vocab.join("accept.txt").exists());

        // One that's nowhere yet is the project's.
        p.add_to_accept("New", "alpha").unwrap();
        assert!(project.join("config/vocabularies/New/accept.txt").exists());
    }

    #[test]
    fn rules_are_known_by_either_extension() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("My Styles");
        fs::create_dir_all(root.join("Mine")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        for rule in ["A.yml", "B.yaml", "README.md"] {
            fs::write(root.join("Mine").join(rule), "").unwrap();
        }

        let p = StylesPath::new(vec![root.clone()]);
        assert_eq!(p.count(EntryType::Rule).unwrap(), 2);
        for (path, want) in [
            ("Mine/A.yml", true),
            ("Mine/B.yaml", true),
            ("Mine/README.md", false),
            ("Mine/../Mine/A.yml", true),
            ("config/A.yml", false),
            ("A.yml", false),
        ] {
            assert_eq!(p.has(&root.join(path)), want, "{path}");
        }

        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            assert!(p.has(&link.join("Mine").join("A.yml")));
        }
    }
}
