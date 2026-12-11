use std::fs::{DirEntry, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Filename,
    #[default]
    Content,
}

#[derive(Deserialize)]
struct Search {
    query: String,
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    path: PathBuf,
}

pub(super) fn workspace(root: &Path, arguments: &Value) -> Result<Value> {
    const MAX_MATCHES: usize = 100;
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let Search { query, mode, path } = serde_json::from_value(arguments.clone())?;
    ensure!(!query.is_empty(), "expected a non-empty query");
    let dir = super::workspace_directory(root, &path)?;
    ensure!(
        dir.is_dir(),
        "expected a directory within the task workspace"
    );
    let root = root.canonicalize()?;
    // Starting at the root preserves its ignore rules when searching a subdirectory.
    let mut walk = Walk::new(&root, dir)?;
    let mut matches = Vec::new();
    let mut bytes = Vec::new();
    while let Some(entry) = walk.next_file()? {
        let file = entry.path();
        let path = file.strip_prefix(&root)?;
        if mode == Mode::Filename {
            if entry.file_name().to_string_lossy().contains(&query) {
                matches.push(json!({"path":path.to_string_lossy()}));
            }
        } else if !entry.metadata().is_ok_and(|meta| meta.len() > MAX_BYTES) {
            bytes.clear();
            File::open(&file)?
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_BYTES || bytes.contains(&0) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            for (i, line) in text.lines().enumerate() {
                if let Some(pos) = line.find(&query) {
                    let start = line[..pos]
                        .char_indices()
                        .rev()
                        .nth(79)
                        .map_or(0, |(j, _)| j);
                    matches.push(json!({"path":path.to_string_lossy(), "line":i + 1,
                                       "text":crate::agent::clip(&line[start..], 300)}));
                    if matches.len() > MAX_MATCHES {
                        break;
                    }
                }
            }
        }
        if matches.len() > MAX_MATCHES {
            break;
        }
    }
    let truncated = matches.len() > MAX_MATCHES;
    matches.truncate(MAX_MATCHES);
    Ok(json!({"matches":matches, "truncated":truncated}))
}

/// Ignore files of a directory, in order of precedence: a match in an earlier one decides,
/// whichever directory a match in a later one comes from.
const SOURCES: [&str; 3] = [".ignore", ".gitignore", ".git/info/exclude"];

/// Walks a workspace depth first in name order, leaving out hidden, ignored and linked entries.
struct Walk {
    /// Only files under this directory are returned.
    scope: PathBuf,
    /// The directories being read, outermost first: the entries still to visit, and the
    /// pattern counts to return to on leaving.
    open: Vec<(std::vec::IntoIter<DirEntry>, [usize; 3])>,
    /// Path of the innermost of them from the workspace.
    names: Vec<Vec<u8>>,
    rules: [Vec<Rule>; 3],
}

impl Walk {
    fn new(root: &Path, scope: PathBuf) -> Result<Self> {
        let mut walk = Self {
            scope,
            open: Vec::new(),
            names: Vec::new(),
            rules: Default::default(),
        };
        walk.enter(root)?;
        Ok(walk)
    }

    fn enter(&mut self, dir: &Path) -> Result<()> {
        let inherited = self.rules.each_ref().map(Vec::len);
        for (rules, file) in self.rules.iter_mut().zip(SOURCES) {
            load(&dir.join(file), self.names.len(), rules);
        }
        let mut entries = dir.read_dir()?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_cached_key(DirEntry::file_name);
        self.open.push((entries.into_iter(), inherited));
        Ok(())
    }

    fn next_file(&mut self) -> Result<Option<DirEntry>> {
        while let Some((entries, inherited)) = self.open.last_mut() {
            let Some(entry) = entries.next() else {
                for (rules, len) in self.rules.iter_mut().zip(*inherited) {
                    rules.truncate(len);
                }
                self.open.pop();
                self.names.pop();
                continue;
            };
            // A link is neither a file nor a directory.
            let kind = entry.file_type()?;
            let name = entry.file_name();
            let dotted = name.as_encoded_bytes().starts_with(b".");
            #[cfg(not(windows))]
            let hidden = dotted;
            #[cfg(windows)]
            let hidden = {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
                };
                let attributes = entry.metadata()?.file_attributes();
                if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    continue;
                }
                dotted || attributes & FILE_ATTRIBUTE_HIDDEN != 0
            };
            let path = entry.path();
            self.names.push(name.as_encoded_bytes().to_vec());
            // Within a source the last matching pattern decides. Nothing under an ignored
            // directory comes back, while a pattern that includes a hidden entry reveals it.
            let verdict = self.rules.iter().find_map(|source| {
                let applies =
                    |rule: &&Rule| (kind.is_dir() || !rule.dir_only) && rule.matches(&self.names);
                source.iter().rev().find(applies)
            });
            let wanted = !verdict.map_or(hidden, |rule| !rule.negated)
                && (path.starts_with(&self.scope)
                    || kind.is_dir() && self.scope.starts_with(&path));
            if wanted && kind.is_dir() {
                // Its name stays until the directory is left.
                self.enter(&path)?;
                continue;
            }
            self.names.pop();
            if wanted && kind.is_file() {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }
}

/// A gitignore pattern. Patterns and names are compared as bytes, as git does.
struct Rule {
    /// Number of path components from the workspace to the directory the pattern is relative to.
    depth: usize,
    /// The pattern split at `/`.
    segments: Vec<Vec<u8>>,
    /// Matches the whole path below that directory rather than a name at any depth.
    anchored: bool,
    dir_only: bool,
    negated: bool,
}

impl Rule {
    /// `names` is the path of the entry from the workspace.
    fn matches(&self, names: &[Vec<u8>]) -> bool {
        if self.anchored {
            path_matches(&self.segments, &names[self.depth..])
        } else {
            names
                .last()
                .is_some_and(|name| glob(&self.segments[0], name))
        }
    }
}

/// Appends the patterns of an ignore file; an unreadable file has none.
fn load(file: &Path, depth: usize, rules: &mut Vec<Rule>) {
    let Ok(text) = std::fs::read(file) else {
        return;
    };
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&text);
    for line in text.split(|b| *b == b'\n') {
        let mut line = line.strip_suffix(b"\r").unwrap_or(line);
        // Trailing spaces count only when escaped.
        while let [rest @ .., b' '] = line
            && rest.last() != Some(&b'\\')
        {
            line = rest;
        }
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let negated = line[0] == b'!';
        line = &line[usize::from(negated)..];
        let dir_only = line.last() == Some(&b'/');
        line = &line[..line.len() - usize::from(dir_only)];
        rules.push(Rule {
            depth,
            segments: line
                .strip_prefix(b"/")
                .unwrap_or(line)
                .split(|b| *b == b'/')
                .map(<[u8]>::to_vec)
                .collect(),
            anchored: line.contains(&b'/'),
            dir_only,
            negated,
        });
    }
}

/// Matches path components one to one, except that `**` covers any number of them: none or
/// more in front of other components, one or more at the end.
fn path_matches(pattern: &[Vec<u8>], path: &[Vec<u8>]) -> bool {
    let (mut p, mut n) = (0, 0);
    // Pattern position after the last `**`, and how much of the path that `**` covers so far.
    let mut star = None;
    while n < path.len() {
        match pattern.get(p) {
            Some(segment) if segment == b"**" => {
                p += 1;
                if p == pattern.len() {
                    return true;
                }
                star = Some((p, n));
            }
            Some(segment) if glob(segment, &path[n]) => {
                p += 1;
                n += 1;
            }
            // Let the `**` cover one more component and retry what follows it.
            _ => {
                let Some((after, covered)) = star else {
                    return false;
                };
                p = after;
                n = covered + 1;
                star = Some((after, n));
            }
        }
    }
    p == pattern.len()
}

/// Matches one path component against `*`, `?`, `[...]` and backslash escapes.
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    // Pattern position after the last `*`, and how much of the name that `*` covers so far.
    let mut star = None;
    while n < name.len() {
        let step = match &pattern[p..] {
            [b'*', ..] => {
                p += 1;
                star = Some((p, n));
                continue;
            }
            [b'?', ..] => Some(1),
            [b'[', ..] => class(&pattern[p..], name[n]),
            [b'\\', c, ..] => (*c == name[n]).then_some(2),
            [c, ..] => (*c == name[n]).then_some(1),
            [] => None,
        };
        match (step, star) {
            (Some(len), _) => {
                p += len;
                n += 1;
            }
            // Let the `*` cover one more byte and retry what follows it.
            (None, Some((after, covered))) => {
                p = after;
                n = covered + 1;
                star = Some((after, n));
            }
            (None, None) => return false,
        }
    }
    pattern[p..].iter().all(|c| *c == b'*')
}

/// Length of the bracket expression that opens `pattern`, if it accepts `c`.
fn class(pattern: &[u8], c: u8) -> Option<usize> {
    let negated = matches!(pattern.get(1), Some(b'!' | b'^'));
    let start = 1 + usize::from(negated);
    // A `]` in first place is a member, so the closing one comes later.
    let end = start + 1 + pattern.get(start + 1..)?.iter().position(|x| *x == b']')?;
    let mut members = &pattern[start..end];
    let mut found = false;
    while let [first, rest @ ..] = members {
        if let [b'-', last, rest @ ..] = rest {
            found |= (*first..=*last).contains(&c);
            members = rest;
        } else {
            found |= *first == c;
            members = rest;
        }
    }
    (found != negated).then_some(end + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn searches_names_and_numbered_lines_within_the_workspace() {
        let tmp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let root = tmp.join("repo");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(src.join("样本.txt"), "first\nneedle\n").unwrap();
        fs::write(src.join("ignored.txt"), "needle").unwrap();
        fs::write(src.join("binary"), b"needle\0").unwrap();
        fs::write(tmp.join("outside.txt"), "needle").unwrap();
        fs::write(root.join("above.txt"), "needle").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&tmp, src.join("link")).unwrap();
        let result = workspace(&root, &json!({"query":"needle","path":"src"})).unwrap();
        let path = Path::new("src").join("样本.txt");
        assert_eq!(
            result,
            json!({"matches":[{"path":path,"line":2,"text":"needle"}],"truncated":false})
        );
        let names = workspace(&root, &json!({"mode":"filename","query":"样本"})).unwrap();
        assert_eq!(names["matches"], json!([{"path":path}]));
        assert!(workspace(&root, &json!({"query":"needle","path":".."})).is_err());
        assert!(workspace(&root, &json!({"query":""})).is_err());
        fs::write(src.join("many.txt"), "needle\n".repeat(101)).unwrap();
        let many = workspace(&root, &json!({"query":"needle"})).unwrap();
        assert_eq!(many["matches"].as_array().unwrap().len(), 100);
        assert_eq!(many["truncated"], true);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn ignore_files_apply_like_git() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let files = [
            // Kept, in the order the search returns them.
            (".shown/x", true),
            ("a/deep/out", true),
            ("a/keep.log", true),
            ("a/sub/b.tmp", true),
            ("a/sub/out/x", true),
            ("a/x.rs", true),
            ("docs/api/keep", true),
            ("docs/build/x", true),
            ("docs/x.md", true),
            ("docs/样.txt", true),
            ("gen-ab.rs", true),
            ("src/[x].rs", true),
            // Left out.
            ("!x", false),
            (".hidden/x", false),
            ("a/b.tmp", false),
            ("a/b/c/gen.rs", false),
            ("a/gen.rs", false),
            ("a/out/x", false),
            ("a/shadow.txt", false),
            ("a/sub/nested.txt", false),
            ("a/x.log", false),
            ("build/x", false),
            ("docs/api/x", false),
            ("docs/y.txt", false),
            ("excluded/x", false),
            ("gen-a.rs", false),
            ("local.cfg", false),
            ("src/x.rs", false),
        ];
        for (file, _) in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "needle").unwrap();
        }
        for repo in ["", "a/sub"] {
            fs::create_dir_all(root.join(repo).join(".git/info")).unwrap();
        }
        fs::write(root.join(".git/info/exclude"), "excluded\n").unwrap();
        fs::write(root.join("a/sub/.git/info/exclude"), "nested.txt\n").unwrap();
        // The line that is not UTF-8 leaves the others in force.
        fs::write(
            root.join(".gitignore"),
            b"# comment\r\n\xff\n\n/build/\n*.log\n!keep.log\na/**/**/gen.rs\nout/\ndocs/api/** \n\
              !docs/api/keep\ndocs/?.txt\ngen-?.rs\nsrc/[a-x].rs\n\\!x\n!.shown/\n",
        )
        .unwrap();
        // A match here outranks the deeper `.gitignore` below.
        fs::write(root.join(".ignore"), "local.cfg\nshadow.txt\n").unwrap();
        fs::write(root.join("a/.gitignore"), "/*.tmp\n!shadow.txt\n").unwrap();
        fs::write(root.join("a/sub/.gitignore"), "!out/\n").unwrap();
        let result = workspace(&root, &json!({"query":"needle"})).unwrap();
        let found: Vec<_> = result["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap().replace('\\', "/"))
            .collect();
        let kept: Vec<_> = files.iter().filter(|f| f.1).map(|f| f.0).collect();
        assert_eq!(found, kept);
        fs::remove_dir_all(root).unwrap();
    }
}
