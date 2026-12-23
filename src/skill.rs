use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::ipc::Agent;

const NAME: &str = "axiopera-multi-harness-delegation";
const CONTENT: &str =
    include_str!("../plugins/axiopera/skills/axiopera-multi-harness-delegation/SKILL.md");

// Generated from release tags by scripts/release.py prepare.
const HISTORY: &str = include_str!("skill-history.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Host {
    Claude,
    Codebuddy,
    Codex,
    Grok,
    Agy,
    Pi,
    Dsh,
    Opencode,
    All,
}

impl Host {
    fn agents(self) -> &'static [Agent] {
        match self {
            Self::Claude => &[Agent::Claude],
            Self::Codebuddy => &[Agent::Codebuddy],
            Self::Codex => &[Agent::Codex],
            Self::Grok => &[Agent::Grok],
            Self::Agy => &[Agent::Agy],
            Self::Pi => &[Agent::Pi],
            Self::Dsh => &[Agent::Dsh],
            Self::Opencode => &[Agent::Opencode],
            Self::All => <Agent as clap::ValueEnum>::value_variants(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Install,
    Force,
    Update,
}

#[derive(Debug)]
struct Outcome {
    path: PathBuf,
    changed: bool,
    warnings: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Report {
    pub updated: Vec<String>,
    pub warnings: Vec<String>,
}

pub fn sync() -> Report {
    sync_into(&crate::agent::home_dir(), HISTORY)
}

fn sync_into(home: &Path, history: &str) -> Report {
    let mut report = Report::default();
    for &agent in Host::All.agents() {
        match install_at(home, agent, Mode::Update, history) {
            Ok(outcome) => {
                if outcome.changed {
                    report.updated.push(outcome.path.display().to_string());
                }
                report.warnings.extend(outcome.warnings);
            }
            Err(error) => report.warnings.push(format!("{error:#}")),
        }
    }
    report
}

pub fn install(host: Host, force: bool, json: bool) -> i32 {
    let home = crate::agent::home_dir();
    install_into(&home, host, force, json)
}

fn install_into(home: &Path, host: Host, force: bool, json: bool) -> i32 {
    let mode = if force { Mode::Force } else { Mode::Install };
    let mut results = Vec::new();
    let mut code = crate::ipc::exit::OK;
    let mut installed = false;
    for &agent in host.agents() {
        let result = match install_at(home, agent, mode, HISTORY) {
            Ok(Outcome {
                path,
                changed,
                warnings,
            }) => {
                installed = true;
                if !json {
                    let status = if changed {
                        "Installed"
                    } else {
                        "Already installed"
                    };
                    println!("{status}: {}", path.display());
                    for message in &warnings {
                        eprintln!("axiopera: {message}");
                    }
                }
                let mut row = serde_json::json!({"host": agent, "path": path, "changed": changed});
                if !warnings.is_empty() {
                    row["warning"] = warnings.join("\n").into();
                }
                row
            }
            Err(error) => {
                code = crate::ipc::exit::ERROR;
                if !json {
                    eprintln!("axiopera: {error:#}");
                }
                serde_json::json!({"host": agent, "error": format!("{error:#}")})
            }
        };
        results.push(result);
    }
    if json {
        let output = if host == Host::All {
            serde_json::Value::Array(results)
        } else {
            results.remove(0)
        };
        println!("{output}");
    } else if installed {
        println!("Start a new agent session to use the skill.");
    }
    code
}

#[derive(PartialEq, Eq)]
enum Existing {
    Missing,
    Current,
    Previous,
    Custom,
}

fn inspect(home: &Path, path: &Path, history: &str) -> Result<Existing> {
    // A skill directory can be a link to a shared checkout. Never migrate through it.
    let mut part = home.to_owned();
    for name in path.strip_prefix(home)? {
        part.push(name);
        let meta = match fs::symlink_metadata(&part) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Existing::Missing),
            Err(e) => return Err(e).with_context(|| format!("checking {}", part.display())),
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                bail!("skipped link at {}", part.display());
            }
        }
        if (part == path && !meta.is_file()) || (part != path && !meta.is_dir()) {
            bail!("unexpected file type at {}", part.display());
        }
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(Existing::Custom);
    };
    let normalized = text.replace("\r\n", "\n");
    if normalized == CONTENT {
        return Ok(Existing::Current);
    }
    let digest = crate::sha256::hex(normalized.as_bytes());
    Ok(if history.lines().any(|hash| hash == digest) {
        Existing::Previous
    } else {
        Existing::Custom
    })
}

fn install_at(home: &Path, host: Agent, mode: Mode, history: &str) -> Result<Outcome> {
    if !home.is_absolute() {
        bail!("cannot locate an absolute user home directory");
    }
    let root = match host {
        Agent::Claude => ".claude",
        Agent::Codebuddy => ".codebuddy",
        Agent::Codex => ".codex",
        Agent::Grok => ".grok",
        Agent::Agy => ".gemini/config",
        Agent::Pi => ".pi/agent",
        Agent::Dsh => ".dsh",
        Agent::Opencode => ".config/opencode",
    };
    let skills = home.join(root).join("skills");
    let dir = skills.join(NAME);
    let path = dir.join("SKILL.md");
    let current = inspect(home, &path, history)?;
    if current == Existing::Custom && mode != Mode::Force {
        if mode == Mode::Install {
            bail!(
                "{} already has different contents; run again with --force to replace it",
                path.display()
            );
        }
        bail!("kept unrecognized skill at {}", path.display());
    }

    let mut result = Outcome {
        path,
        changed: false,
        warnings: Vec::new(),
    };

    // Remove the old-name and shared-root migration in 0.8.0.
    let mut old_dirs = vec![skills.join("axiopera")];
    if host == Agent::Codex {
        let shared = home.join(".agents").join("skills");
        old_dirs.extend([shared.join("axiopera"), shared.join(NAME)]);
    }
    let mut migrate = Vec::new();
    for old_dir in old_dirs {
        let old = old_dir.join("SKILL.md");
        match inspect(home, &old, history) {
            Ok(Existing::Missing) => {}
            Ok(Existing::Custom) => result
                .warnings
                .push(format!("kept unrecognized skill at {}", old.display())),
            Ok(known) => migrate.push((old, known)),
            Err(error) => result.warnings.push(format!("{error:#}")),
        }
    }
    result.warnings.dedup();
    if mode == Mode::Update && current == Existing::Missing && migrate.is_empty() {
        return Ok(result);
    }
    if current != Existing::Current {
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        write_skill(&result.path, current != Existing::Missing)
            .with_context(|| format!("writing {}", result.path.display()))?;
        result.changed = true;
    }
    // A retry can finish cleanup even if the new skill was already installed.
    for (old, known) in migrate {
        match inspect(home, &old, history) {
            Ok(found) if found == known => {}
            Ok(Existing::Missing) => continue,
            Ok(_) => {
                result.warnings.push(format!(
                    "old skill changed during installation at {}",
                    old.display()
                ));
                continue;
            }
            Err(error) => {
                result.warnings.push(format!("{error:#}"));
                continue;
            }
        }
        if let Err(e) = fs::remove_file(&old) {
            result
                .warnings
                .push(format!("could not remove {}: {e}", old.display()));
            continue;
        }
        result.changed = true;
        let old_dir = old.parent().unwrap();
        if let Err(e) = fs::remove_dir(old_dir)
            && !matches!(e.kind(), ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound)
        {
            result
                .warnings
                .push(format!("could not remove {}: {e}", old_dir.display()));
        }
    }
    Ok(result)
}

// Never truncate the previous copy if a write fails or the file is hard-linked.
fn write_skill(path: &Path, replace: bool) -> std::io::Result<()> {
    let dest = if replace {
        path.with_file_name(format!(".axiopera-{}", uuid::Uuid::new_v4()))
    } else {
        path.to_owned()
    };
    let mut file = File::create_new(&dest)?;
    let written = file.write_all(CONTENT.as_bytes());
    drop(file);
    written
        .and_then(|()| {
            if replace {
                fs::rename(&dest, path)
            } else {
                Ok(())
            }
        })
        .inspect_err(|_| {
            let _ = fs::remove_file(dest);
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home(PathBuf);

    impl Home {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("axiopera skill {}", uuid::Uuid::new_v4())))
        }

        fn sync(&self) -> Report {
            sync_into(&self.0, &crate::sha256::hex(OLD.as_bytes()))
        }

        fn install(&self, host: Agent, mode: Mode) -> Result<Outcome> {
            install_at(&self.0, host, mode, &crate::sha256::hex(OLD.as_bytes()))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            if self.0.exists() {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
    }

    // Keep test data independent of the rolling window of released skills.
    const OLD: &str = "previous skill\n";

    fn put(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn bundled_name_and_fingerprints_are_in_sync() {
        assert!(CONTENT.starts_with(&format!("---\nname: {NAME}\n")));
        let history: Vec<_> = HISTORY.lines().collect();
        assert_eq!(history.len(), 5);
        for (index, hash) in history.iter().enumerate() {
            assert_eq!(hash.len(), 64);
            assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(!history[..index].contains(hash));
        }
    }

    #[test]
    fn sync_only_updates_known_copies_and_retries_cleanup() {
        let home = Home::new();
        assert!(home.sync().updated.is_empty());
        assert!(!home.0.exists());
        let old = home.0.join(".agents/skills/axiopera/SKILL.md");
        let new = home.0.join(".codex/skills").join(NAME).join("SKILL.md");
        let extra = old.with_file_name("notes.md");
        put(&old, &OLD.replace('\n', "\r\n"));
        put(&extra, "keep");
        let report = home.sync();
        assert!(report.warnings.is_empty());
        assert_eq!(report.updated.len(), 1);
        assert_eq!(Path::new(&report.updated[0]), new);
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(&extra).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&new).unwrap(), CONTENT);
        assert!(!home.0.join(".claude").exists());

        let modified = fs::metadata(&new).unwrap().modified().unwrap();
        fs::remove_file(extra).unwrap();
        put(&old, OLD);
        assert!(home.install(Agent::Codex, Mode::Install).unwrap().changed);
        assert!(!old.parent().unwrap().exists());
        assert!(home.sync().updated.is_empty());
        assert_eq!(fs::metadata(&new).unwrap().modified().unwrap(), modified);

        put(&new, OLD);
        assert_eq!(home.sync().updated.len(), 1);
        assert_eq!(fs::read_to_string(&new).unwrap(), CONTENT);
        put(&new, &CONTENT.replace('\n', "\r\n"));
        assert!(home.sync().updated.is_empty());
    }

    #[test]
    fn codex_migrates_both_names_from_the_shared_root_and_the_private_old_name() {
        let home = Home::new();
        let shared = home.0.join(".agents/skills");
        let private = home.0.join(".codex/skills");
        let target = private.join(NAME).join("SKILL.md");
        let renamed = shared.join(NAME).join("SKILL.md");
        let other = shared.join("unrelated/SKILL.md");
        put(&renamed, CONTENT);
        put(&other, CONTENT);
        let report = home.sync();
        assert!(report.warnings.is_empty());
        assert_eq!(report.updated.len(), 1);
        assert_eq!(Path::new(&report.updated[0]), target);
        assert!(!renamed.exists());
        assert_eq!(fs::read_to_string(&target).unwrap(), CONTENT);

        let private_old = private.join("axiopera/SKILL.md");
        let shared_old = shared.join("axiopera/SKILL.md");
        put(&private_old, OLD);
        put(&shared_old, OLD);
        put(&renamed, OLD);
        let installed = home.install(Agent::Codex, Mode::Install).unwrap();
        assert!(installed.changed && installed.warnings.is_empty());
        assert_eq!(installed.path, target);
        assert!(!private_old.exists() && !shared_old.exists() && !renamed.exists());
        assert_eq!(fs::read_to_string(&other).unwrap(), CONTENT);
        assert!(home.sync().updated.is_empty());
    }

    #[test]
    fn codex_keeps_shared_copies_until_the_private_install_succeeds() {
        let home = Home::new();
        let target = home.0.join(".codex/skills").join(NAME).join("SKILL.md");
        let shared = home.0.join(".agents/skills/axiopera/SKILL.md");
        let custom = home.0.join(".agents/skills").join(NAME).join("SKILL.md");
        put(&shared, OLD);
        put(&custom, "keep shared");
        put(&target, "keep private");
        let report = home.sync();
        assert!(report.updated.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(home.install(Agent::Codex, Mode::Install).is_err());
        assert_eq!(fs::read_to_string(&shared).unwrap(), OLD);
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep private");
        let forced = home.install(Agent::Codex, Mode::Force).unwrap();
        assert!(forced.changed);
        assert_eq!(forced.warnings.len(), 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), CONTENT);
        assert!(!shared.exists());
        assert_eq!(fs::read_to_string(&custom).unwrap(), "keep shared");
    }

    #[test]
    fn other_install_targets_leave_codex_untouched() {
        let home = Home::new();
        let shared = home.0.join(".agents/skills/axiopera/SKILL.md");
        put(&shared, OLD);
        home.install(Agent::Pi, Mode::Install).unwrap();
        assert_eq!(fs::read_to_string(&shared).unwrap(), OLD);
        assert!(!home.0.join(".codex").exists());
    }

    #[test]
    fn custom_or_blocked_destinations_keep_the_old_copy_and_other_hosts_still_migrate() {
        let home = Home::new();
        let old = home.0.join(".claude/skills/axiopera/SKILL.md");
        let new = home.0.join(".claude/skills").join(NAME).join("SKILL.md");
        put(&old, OLD);
        put(&new, "custom");
        put(&home.0.join(".pi/agent/skills/axiopera/SKILL.md"), OLD);
        let report = home.sync();
        assert_eq!(report.warnings.len(), 1);
        assert_eq!(report.updated.len(), 1);
        assert_eq!(fs::read_to_string(&new).unwrap(), "custom");
        assert_eq!(fs::read_to_string(&old).unwrap(), OLD);
        fs::remove_file(&new).unwrap();
        fs::create_dir(&new).unwrap();
        assert!(home.install(Agent::Claude, Mode::Force).is_err());
        assert_eq!(fs::read_to_string(&old).unwrap(), OLD);
    }

    #[test]
    fn even_force_leaves_an_edited_legacy_skill_alone() {
        let home = Home::new();
        let old = home.0.join(".agents/skills/axiopera/SKILL.md");
        let edited = format!("{OLD}\nMy instructions\n");
        put(&old, &edited);
        let report = home.sync();
        assert!(report.updated.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(!home.0.join(".codex").exists());
        let forced = home.install(Agent::Codex, Mode::Force).unwrap();
        assert!(forced.changed && forced.warnings.len() == 1);
        assert_eq!(fs::read_to_string(&old).unwrap(), edited);
    }

    #[cfg(unix)]
    #[test]
    fn sync_does_not_follow_a_shared_skill_directory() {
        let home = Home::new();
        let shared = home.0.join("shared");
        put(&shared.join("axiopera/SKILL.md"), OLD);
        fs::create_dir(home.0.join(".agents")).unwrap();
        std::os::unix::fs::symlink(&shared, home.0.join(".agents/skills")).unwrap();
        let report = home.sync();
        assert!(report.updated.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(shared.join("axiopera/SKILL.md").exists());
        assert!(!shared.join(NAME).exists());
    }

    #[test]
    fn installs_once_and_requires_force_to_replace_changed_contents() {
        let home = Home::new();
        for (host, root) in [
            (Agent::Claude, ".claude"),
            (Agent::Codebuddy, ".codebuddy"),
            (Agent::Codex, ".codex"),
            (Agent::Grok, ".grok"),
            (Agent::Agy, ".gemini/config"),
            (Agent::Pi, ".pi/agent"),
            (Agent::Dsh, ".dsh"),
            (Agent::Opencode, ".config/opencode"),
        ] {
            let expected = home.0.join(root).join("skills").join(NAME).join("SKILL.md");
            let Outcome { path, changed, .. } = home.install(host, Mode::Install).unwrap();
            assert_eq!(path, expected);
            assert!(changed);
            assert_eq!(fs::read(&path).unwrap(), CONTENT.as_bytes());
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            assert!(!home.install(host, Mode::Install).unwrap().changed);
            assert!(!home.install(host, Mode::Force).unwrap().changed);
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);

            let extra = path.with_file_name("notes.md");
            fs::write(&extra, "keep").unwrap();
            fs::write(&path, "custom skill").unwrap();
            let error = home.install(host, Mode::Install).unwrap_err();
            assert!(error.to_string().contains("--force"));
            assert_eq!(fs::read_to_string(&path).unwrap(), "custom skill");
            assert!(home.install(host, Mode::Force).unwrap().changed);
            assert_eq!(fs::read(&path).unwrap(), CONTENT.as_bytes());
            assert_eq!(fs::read_to_string(&extra).unwrap(), "keep");
        }
    }

    #[test]
    fn all_continues_after_conflicts_and_force_replaces_them() {
        let home = Home::new();
        let conflict = home.0.join(".claude/skills").join(NAME).join("SKILL.md");
        fs::create_dir_all(conflict.parent().unwrap()).unwrap();
        fs::write(&conflict, "custom skill").unwrap();

        assert_eq!(
            install_into(&home.0, Host::All, false, true),
            crate::ipc::exit::ERROR
        );
        assert_eq!(fs::read_to_string(&conflict).unwrap(), "custom skill");
        assert!(!home.0.join(".agents").exists());
        for root in [".codex", ".grok", ".gemini/config"] {
            assert_eq!(
                fs::read(home.0.join(root).join("skills").join(NAME).join("SKILL.md")).unwrap(),
                CONTENT.as_bytes()
            );
        }
        assert_eq!(
            install_into(&home.0, Host::All, true, false),
            crate::ipc::exit::OK
        );
        assert_eq!(fs::read(&conflict).unwrap(), CONTENT.as_bytes());
        assert_eq!(
            install_into(&home.0, Host::All, false, true),
            crate::ipc::exit::OK
        );
    }

    #[test]
    fn invalid_destinations_fail_without_writing() {
        assert!(install_at(Path::new(""), Agent::Codex, Mode::Install, HISTORY).is_err());
        assert!(install_at(Path::new("relative"), Agent::Codex, Mode::Force, HISTORY).is_err());
        let home = Home::new();
        let path = home.0.join(".codex/skills").join(NAME).join("SKILL.md");
        fs::create_dir_all(&path).unwrap();
        for mode in [Mode::Install, Mode::Force, Mode::Update] {
            assert!(home.install(Agent::Codex, mode).is_err());
            assert!(path.is_dir());
        }
    }
}
