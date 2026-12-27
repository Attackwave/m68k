//! The files a symbol can be used in: those of every program, a main file
//! with all it includes, that the document at hand belongs to.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use m68k_asm::directives::resolve_include_path_in;
use tower_lsp::lsp_types::Url;

use crate::diagnostics::LinterConfig;
use crate::document::Document;

/// The programs known to the server, each read from its main file.
pub struct Programs {
    files: HashMap<PathBuf, Document>,
    /// The files of each program.
    members: Vec<HashSet<PathBuf>>,
    /// Included files that exist but could not be read, by including file.
    unreadable: Vec<(PathBuf, PathBuf)>,
}

impl Programs {
    /// Read the configured main file and every open document as a program.
    /// Open documents count as they are in the editor.
    pub fn read(open: &HashMap<Url, Document>, config: &LinterConfig) -> Self {
        let mut programs = Self {
            files: HashMap::new(),
            members: Vec::new(),
            unreadable: Vec::new(),
        };
        let mut roots = Vec::new();
        if let Some(main) = &config.main_file {
            roots.push(clean(main));
        }
        for (uri, doc) in open {
            if let Some(path) = path_of(uri) {
                programs.files.insert(path.clone(), doc.clone());
                roots.push(path);
            }
        }
        for root in roots {
            let members = programs.collect(&root, config);
            programs.members.push(members);
        }
        programs
    }

    /// The program that starts at `root`.
    fn collect(&mut self, root: &Path, config: &LinterConfig) -> HashSet<PathBuf> {
        let mut members = HashSet::new();
        let mut dirs = config.include_paths.clone();
        let mut queue = vec![root.to_path_buf()];
        while let Some(path) = queue.pop() {
            if members.contains(&path) || !self.load(&path) {
                continue;
            }
            let here = path.parent().unwrap_or(Path::new("")).to_path_buf();
            let mut included = Vec::new();
            for line in &self.files[&path].parsed_lines {
                let name = std::iter::once(&line.size)
                    .chain(&line.operands)
                    .find(|a| !a.is_empty())
                    .map(|a| a.trim().trim_matches(['"', '\'']));
                match (line.mnemonic.as_str(), name) {
                    ("incdir", Some(dir)) => dirs.push(here.join(dir)),
                    ("include", Some(name)) => {
                        if let Ok(found) = resolve_include_path_in(name, &here, &dirs) {
                            // `./x` comes back as written.
                            included.push(clean(&here.join(found)));
                        }
                    }
                    _ => {}
                }
            }
            for file in &included {
                if file.is_file() && !self.load(file) {
                    self.unreadable.push((path.clone(), file.clone()));
                }
            }
            queue.extend(included);
            members.insert(path);
        }
        members
    }

    fn load(&mut self, path: &Path) -> bool {
        if !self.files.contains_key(path) {
            let (Ok(text), Ok(uri)) = (std::fs::read_to_string(path), Url::from_file_path(path))
            else {
                return false;
            };
            self.files
                .insert(path.to_path_buf(), Document::new(uri, 0, text));
        }
        true
    }

    /// Every file sharing a program with one of `paths`, themselves left out.
    fn sharing(&self, paths: &HashSet<PathBuf>) -> HashSet<PathBuf> {
        self.members
            .iter()
            .filter(|m| !m.is_disjoint(paths))
            .flatten()
            .filter(|p| !paths.contains(*p))
            .cloned()
            .collect()
    }

    /// The other files of the programs `doc` is part of.
    pub fn around(&self, doc: &Document) -> Vec<&Document> {
        let Some(path) = path_of(&doc.uri) else {
            return Vec::new();
        };
        self.documents(&self.sharing(&HashSet::from([path])))
    }

    /// The other files of the programs that `doc` or a document in `changed`
    /// is part of.
    pub fn around_all(&self, doc: &Document, changed: &[Url]) -> Vec<&Document> {
        let Some(path) = path_of(&doc.uri) else {
            return Vec::new();
        };
        let mut paths: HashSet<PathBuf> = changed.iter().filter_map(path_of).collect();
        paths.insert(path.clone());
        let mut around = self.sharing(&paths);
        paths.remove(&path);
        around.extend(paths);
        self.documents(&around)
    }

    fn documents(&self, paths: &HashSet<PathBuf>) -> Vec<&Document> {
        let mut paths: Vec<_> = paths.iter().collect();
        paths.sort();
        paths.iter().filter_map(|p| self.files.get(*p)).collect()
    }

    /// A file included by `doc` or by one of `others` that cannot be read.
    pub fn unreadable(&self, doc: &Document, others: &[&Document]) -> Option<&Path> {
        self.unreadable
            .iter()
            .find(|(by, _)| {
                let by = Url::from_file_path(by).ok();
                by.as_ref() == Some(&doc.uri) || others.iter().any(|o| Some(&o.uri) == by.as_ref())
            })
            .map(|(_, file)| file.as_path())
    }

    /// Whether another file includes `doc`.
    pub fn is_included(&self, doc: &Document) -> bool {
        path_of(&doc.uri)
            .is_some_and(|p| self.members.iter().filter(|m| m.contains(&p)).count() > 1)
    }
}

fn path_of(uri: &Url) -> Option<PathBuf> {
    uri.to_file_path().ok().map(|p| clean(&p))
}

/// `path` made absolute, with `.` and `..` resolved in the text: links stay
/// as the editor names them.
pub(crate) fn clean(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            part => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::references::references_in;
    use crate::rename::rename_in;
    use tower_lsp::lsp_types::Position;

    struct Files(PathBuf, HashMap<Url, Document>, LinterConfig);

    impl Files {
        fn new(name: &str, files: &[(&str, &str)]) -> Self {
            let dir = std::env::temp_dir().join(format!("m68k-{name}-{}", std::process::id()));
            for (file, text) in files {
                let path = dir.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            Self(dir, HashMap::new(), LinterConfig::default())
        }

        fn uri(&self, name: &str) -> Url {
            Url::from_file_path(self.0.join(name)).unwrap()
        }

        fn open(&mut self, name: &str) {
            let text = std::fs::read_to_string(self.0.join(name)).unwrap();
            let uri = self.uri(name);
            self.1.insert(uri.clone(), Document::new(uri, 1, text));
        }

        /// The files a rename edits, with the number of edits in each.
        fn rename(&self, file: &str, line: u32, new: &str) -> Result<Vec<(String, usize)>, String> {
            let programs = Programs::read(&self.1, &self.2);
            let doc = &self.1[&self.uri(file)];
            let edit = rename_in(doc, &programs, Some(&self.0), Position::new(line, 0), new)?;
            let mut out: Vec<(String, usize)> = edit
                .and_then(|e| e.changes)
                .unwrap_or_default()
                .into_iter()
                .map(|(uri, edits)| {
                    let name = uri.path_segments().unwrap().next_back().unwrap();
                    (name.to_string(), edits.len())
                })
                .collect();
            out.sort();
            Ok(out)
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn list(files: &[(&str, usize)]) -> Vec<(String, usize)> {
        files.iter().map(|(f, n)| (f.to_string(), *n)).collect()
    }

    #[test]
    fn rename_edits_every_file_of_the_program() {
        let mut f = Files::new(
            "rename",
            &[
                (
                    "main.s",
                    "Start: bsr Fill\n Put 1\n include \"inc/a.i\"\n include 'b.i'\n",
                ),
                (
                    "inc/a.i",
                    "Fill: bra Fill.x\n.x: rts\n include \"../b.i\"\n",
                ),
                ("b.i", "Put macro\n bsr Fill\n endm\n; Fill\nOther: rts\n"),
                ("alone.s", "Fill: rts\n"),
            ],
        );
        f.open("inc/a.i");
        f.open("alone.s");
        // Without a main file only what a.i includes is known.
        let below = list(&[("a.i", 2), ("b.i", 1)]);
        assert_eq!(f.rename("inc/a.i", 0, "New").unwrap(), below);
        f.2.main_file = Some(f.0.join("main.s"));
        let all = list(&[("a.i", 2), ("b.i", 1), ("main.s", 1)]);
        assert_eq!(f.rename("inc/a.i", 0, "New").unwrap(), all);
        // Taken in another file of the program.
        assert_eq!(f.rename("inc/a.i", 0, "Start").unwrap(), []);
        assert_eq!(f.rename("inc/a.i", 0, "put").unwrap(), []);
        f.open("b.i");
        let calls = list(&[("b.i", 1), ("main.s", 1)]);
        assert_eq!(f.rename("b.i", 0, "Write").unwrap(), calls);
        assert_eq!(
            f.rename("alone.s", 0, "Start").unwrap(),
            list(&[("alone.s", 1)])
        );

        let programs = Programs::read(&f.1, &f.2);
        let doc = &f.1[&f.uri("inc/a.i")];
        let others = programs.around(doc);
        assert_eq!(
            references_in(doc, &others, Position::new(0, 0), true).len(),
            4
        );
    }

    /// A header two programs share: renaming what it defines reaches both,
    /// renaming a symbol of one leaves the other alone.
    #[test]
    fn programs_sharing_a_header_stay_apart() {
        let mut f = Files::new(
            "shared",
            &[
                ("a.s", "Start: dc.w Size\n include \"h.i\"\n"),
                ("b.s", "Start: dc.w Size\n include \"h.i\"\n"),
                ("h.i", "Size equ 4\n"),
            ],
        );
        f.open("a.s");
        f.open("b.s");
        assert_eq!(f.rename("a.s", 0, "Go").unwrap(), list(&[("a.s", 1)]));
        f.open("h.i");
        let all = list(&[("a.s", 1), ("b.s", 1), ("h.i", 1)]);
        assert_eq!(f.rename("h.i", 0, "Len").unwrap(), all);
        assert_eq!(f.rename("h.i", 0, "Start").unwrap(), []);
    }

    #[test]
    fn rename_refuses_what_it_cannot_complete() {
        let mut f = Files::new(
            "refuse",
            &[
                (
                    "p/main.s",
                    "Go: bsr Fill\n include \"../lib/x.i\"\n include \"bad.i\"\n",
                ),
                ("lib/x.i", "Fill: rts\n"),
                ("p/bad.i", ""),
                ("p/loc.s", "A: nop\n include \"loc.i\"\n bra .l\n"),
                ("p/loc.i", ".l: nop\n"),
            ],
        );
        f.open("p/main.s");
        let root = f.0.join("p");
        let rename = |f: &Files, at: Position| {
            let programs = Programs::read(&f.1, &f.2);
            let doc = &f.1[&f.uri("p/main.s")];
            rename_in(doc, &programs, Some(&root), at, "New")
        };
        let error = rename(&f, Position::new(0, 9)).unwrap_err();
        assert!(
            error.contains("x.i") && error.contains("outside"),
            "{error}"
        );
        assert!(rename(&f, Position::new(0, 0)).unwrap().is_some());
        std::fs::write(f.0.join("p/bad.i"), b"; \xE4\n").unwrap();
        let error = rename(&f, Position::new(0, 0)).unwrap_err();
        assert!(error.contains("bad.i"), "{error}");
        // The routine a local label belongs to is in the including file.
        f.open("p/loc.s");
        f.open("p/loc.i");
        assert_eq!(f.rename("p/loc.i", 0, ".m").unwrap(), []);
    }
}
