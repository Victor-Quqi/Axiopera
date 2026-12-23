//! `axiopera plugin cleanup`: remove what Codex keeps of the Axiopera plugin after the user
//! uninstalled it: the hooks' trust records in `config.toml`, which would trust the same hooks
//! again on a reinstall without review, the baseline Codex keeps of the plugin's contents, and
//! empty folders. Nothing is touched while the plugin is still installed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::agent::{self, codex_remote::Remote};
use crate::ipc::Agent;

const PLUGIN: &str = "axiopera";
/// The plugin's ID from this repository's marketplace, tried even without a trust record left.
const PLUGIN_ID: &str = "axiopera@axiopera";
/// Codex keys a plugin hook's trust record `<plugin ID>:<hooks file>:<event>:...`.
const HOOKS_FILE: &str = "codex/hooks.json:";

pub async fn cleanup(home: &Path) -> Result<i32> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| agent::home_dir().join(".codex"));
    let mut done = Vec::new();
    let file = codex_home.join("config.toml");
    let keys = match std::fs::read_to_string(&file) {
        Ok(text) => trust_records(&text).with_context(|| format!("reading {}", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
    };
    if !keys.is_empty() {
        let configured = crate::config::load(home)?
            .agents
            .get(Agent::Codex)
            .path
            .clone();
        let env: Vec<(String, String)> = std::env::vars().collect();
        let exe = agent::resolve_exe(Agent::Codex, configured.as_deref(), &env)?;
        let paths: Vec<String> = keys
            .iter()
            .map(|k| format!("hooks.state.\"{k}\""))
            .collect();
        Remote::private(&exe, Some(&codex_home))
            .await?
            .clear_config(&paths)
            .await?;
        done.push(format!(
            "removed {} hook trust record(s) from {}",
            keys.len(),
            file.display()
        ));
    }
    let ids: BTreeSet<&str> = keys
        .iter()
        .filter_map(|k| k.split_once(':').map(|(id, _)| id))
        .chain([PLUGIN_ID])
        .collect();
    let trust_dir = codex_home.join(".hook-trust");
    let mut baselines = 0;
    for path in trust_baselines(&codex_home, &ids) {
        match std::fs::remove_file(&path) {
            Ok(()) => baselines += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
    }
    let mut folders = vec![codex_home.join("plugins").join("cache").join(PLUGIN)];
    if baselines > 0 {
        done.push(format!(
            "removed {baselines} hook trust baseline(s) from {}",
            trust_dir.display()
        ));
        // Emptied by us, it held only our baselines.
        folders.insert(0, trust_dir);
    }
    for dir in folders {
        let empty = std::fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_none());
        if empty {
            std::fs::remove_dir(&dir).with_context(|| format!("removing {}", dir.display()))?;
            done.push(format!("removed the empty folder {}", dir.display()));
        }
    }
    if done.is_empty() {
        done.push("nothing to clean up".to_string());
    }
    println!("{}", done.join("\n"));
    Ok(crate::ipc::exit::OK)
}

/// The keys of our hooks' trust records; an error while the plugin is installed.
fn trust_records(config_toml: &str) -> Result<Vec<String>> {
    let config: toml::Table = toml::from_str(config_toml)?;
    let installed = config
        .get("plugins")
        .and_then(|p| p.as_table())
        .and_then(|p| p.keys().find(|id| is_ours(id)));
    if let Some(id) = installed {
        bail!("the plugin is still installed; remove it first with `codex plugin remove {id}`");
    }
    let states = config
        .get("hooks")
        .and_then(|h| h.get("state"))
        .and_then(|s| s.as_table());
    Ok(states
        .into_iter()
        .flat_map(|s| s.keys())
        .filter(|k| {
            k.split_once(':')
                .is_some_and(|(id, rest)| is_ours(id) && rest.starts_with(HOOKS_FILE))
        })
        .cloned()
        .collect())
}

/// Plugin IDs are `<plugin>@<marketplace>`.
fn is_ours(id: &str) -> bool {
    id.split_once('@').is_some_and(|(name, _)| name == PLUGIN)
}

/// Codex 0.164 pins a trusted plugin's contents in `.hook-trust/<name>`, named after the user
/// `config.toml` and the plugin ID, and keeps the file after an uninstall. Codex canonicalizes
/// `CODEX_HOME` but not the default home, so both spellings are tried.
fn trust_baselines(codex_home: &Path, ids: &BTreeSet<&str>) -> BTreeSet<PathBuf> {
    let mut homes = vec![codex_home.to_path_buf()];
    if let Ok(canonical) = std::fs::canonicalize(codex_home) {
        homes.push(without_verbatim_prefix(canonical));
    }
    let dir = codex_home.join(".hook-trust");
    let mut paths = BTreeSet::new();
    for home in homes {
        let config_toml = home.join("config.toml");
        for id in ids {
            paths.insert(dir.join(baseline_name(&config_toml, id)));
        }
    }
    paths
}

/// SHA-256 of both parts, each preceded by its length, as Codex names the file.
fn baseline_name(config_toml: &Path, id: &str) -> String {
    let mut data = Vec::new();
    for part in [config_toml.as_os_str().as_encoded_bytes(), id.as_bytes()] {
        data.extend((part.len() as u64).to_le_bytes());
        data.extend(part);
    }
    crate::sha256::hex(&data)
}

/// A canonical Windows path as Codex keeps it: `\\?\C:\...` becomes `C:\...` and
/// `\\?\UNC\server\...` becomes `\\server\...`.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_hooks_trust_records_go() {
        let config = r#"
[hooks.state."axiopera@axiopera:codex/hooks.json:stop:0:0"]
trusted_hash = "sha256:a"

[hooks.state."axiopera@fork:codex/hooks.json:post_tool_use:0:0"]
trusted_hash = "sha256:b"

[hooks.state."axiopera-extra@axiopera:codex/hooks.json:stop:0:0"]
trusted_hash = "sha256:c"

[hooks.state."/home/me/.codex/config.toml:stop:0:0"]
trusted_hash = "sha256:d"
"#;
        let mut keys = trust_records(config).unwrap();
        keys.sort();
        assert_eq!(
            keys,
            [
                "axiopera@axiopera:codex/hooks.json:stop:0:0",
                "axiopera@fork:codex/hooks.json:post_tool_use:0:0",
            ]
        );
        let installed = format!("{config}\n[plugins.\"axiopera@axiopera\"]\nenabled = true\n");
        assert!(trust_records(&installed).is_err());
    }

    #[test]
    fn baselines_are_named_as_codex_names_them() {
        assert_eq!(
            baseline_name(Path::new(r"C:\Users\me\.codex\config.toml"), PLUGIN_ID),
            "af40b214d4e05684a7d253a37a68ef13e2f2cc1fefe19ccb822aaa73e20337f9"
        );
        assert_eq!(
            baseline_name(Path::new("/home/me/.codex/config.toml"), PLUGIN_ID),
            "4fe4816e06763323b5f8260d7a0cf7dddc4679d13a4cd658192fa7b6f8676792"
        );
    }

    #[test]
    fn canonical_windows_paths_lose_the_verbatim_prefix() {
        let simple = |p: &str| without_verbatim_prefix(PathBuf::from(p));
        assert_eq!(simple(r"\\?\C:\Users\me"), PathBuf::from(r"C:\Users\me"));
        assert_eq!(simple(r"\\?\UNC\srv\share"), PathBuf::from(r"\\srv\share"));
        assert_eq!(
            simple(r"\\?\Volume{x}\me"),
            PathBuf::from(r"\\?\Volume{x}\me")
        );
        assert_eq!(simple("/home/me"), PathBuf::from("/home/me"));
    }
}
