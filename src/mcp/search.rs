use std::fs::File;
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
    let mut walk = ignore::WalkBuilder::new(&root);
    walk.parents(false)
        .git_global(false)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                if !e
                    .metadata()
                    .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
                {
                    return false;
                }
            }
            e.path().starts_with(&dir) || dir.starts_with(e.path())
        });
    if mode == Mode::Content {
        walk.max_filesize(Some(MAX_BYTES));
    }
    let mut matches = Vec::new();
    let mut bytes = Vec::new();
    for entry in walk.build() {
        let entry = entry?;
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path().strip_prefix(&root)?;
        if mode == Mode::Filename {
            if entry.file_name().to_string_lossy().contains(&query) {
                matches.push(json!({"path":path.to_string_lossy()}));
            }
        } else {
            bytes.clear();
            File::open(entry.path())?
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
}
