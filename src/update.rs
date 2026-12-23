//! `axiopera update`: update the executable and existing standalone skills.

use std::cmp::Ordering;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::client::{self, Client, Line, SANDBOX_HINT};
use crate::ipc::{self, Request};
use crate::{platform, skill};

const REPO: &str = env!("CARGO_PKG_REPOSITORY");
const CARGO: &str = "install with `cargo install axiopera --locked`";

/// The target whose release archive can replace this build. Archive names follow
/// `scripts/release.py`.
const TARGET: Option<&str> = if cfg!(all(windows, target_arch = "x86_64", target_env = "msvc")) {
    Some("x86_64-pc-windows-msvc")
} else if cfg!(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_env = "gnu"
)) {
    Some("x86_64-unknown-linux-gnu")
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    Some("x86_64-apple-darwin")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("aarch64-apple-darwin")
} else {
    None
};

pub struct Options {
    pub check: bool,
    pub from: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u64, u64, u64);

impl Version {
    /// `1.2.3` or `v1.2.3`; a pre-release or build suffix is left out.
    fn parse(text: &str) -> Option<Version> {
        let core = text.strip_prefix('v').unwrap_or(text);
        let mut parts = core.split(['-', '+']).next()?.split('.');
        let mut next = || parts.next()?.parse().ok();
        let version = Version(next()?, next()?, next()?);
        parts.next().is_none().then_some(version)
    }

    fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("the package version is numeric")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

fn binary_name() -> String {
    format!("axiopera{}", std::env::consts::EXE_SUFFIX)
}

fn asset(version: Version) -> Option<String> {
    let extension = if cfg!(windows) { "zip" } else { "tar.gz" };
    TARGET.map(|target| format!("axiopera-v{version}-{target}.{extension}"))
}

pub async fn run(client: &Client, caller: String, options: Options) -> Result<i32> {
    let current = Version::current();
    if !options.check && platform::self_sandboxed() {
        bail!("{SANDBOX_HINT}");
    }
    let mut latest = None;
    if options.from.is_none() {
        let found = latest_release().await?;
        if options.check || found <= current {
            let text = match found.cmp(&current) {
                Ordering::Greater => format!(
                    "axiopera {found} is available; {current} is installed. Run `axiopera update`."
                ),
                Ordering::Equal => format!("axiopera {current} is the latest release."),
                Ordering::Less => {
                    format!("axiopera {current} is newer than the latest release, {found}.")
                }
            };
            let data = json!({
                "installed": current.to_string(), "latest": found.to_string(), "updated": false,
            });
            emit(client.json, text, data, (!options.check).then(skill::sync));
            return Ok(ipc::exit::OK);
        }
        latest = Some(found);
    }
    // A daemon that keeps running tasks would refuse every command of the new version.
    if let Some(tasks) = running(client, &caller).await?
        && tasks > 0
    {
        return Err(busy(tasks));
    }
    let stage = Stage::new()?;
    let (binary, version) = match (&options.from, latest) {
        (Some(file), _) => {
            let binary = unpack(&stage.0, file).await?;
            let version = version_of(&binary).await.with_context(|| {
                format!(
                    "{} is not an axiopera executable or release archive for this system",
                    file.display()
                )
            })?;
            (binary, version)
        }
        (None, Some(version)) => {
            let binary = download(&stage.0, version).await?;
            // An archive built for a newer system library fails here, before anything changes.
            match version_of(&binary).await {
                Ok(reported) if reported == version => (binary, version),
                Ok(reported) => bail!("the {version} release reports version {reported}"),
                Err(e) => {
                    bail!("the {version} release does not run on this system ({e:#}); {CARGO}")
                }
            }
        }
        (None, None) => unreachable!("without --from the latest release is known"),
    };
    let exe = installed()?;
    // From here until the new file is in place, no other command may start a daemon: it would
    // be one of the old version.
    let _starting = client::launch_lock(&client.home)?;
    let _stopped = stop(client, &caller).await?;
    let earlier = install(&binary, &exe, current)?;
    sweep(&exe);
    let stale = earlier
        .into_iter()
        .filter(|pid| platform::alive(*pid))
        .count();

    let mut text = if version == current {
        format!("Reinstalled axiopera {version}: {}", exe.display())
    } else {
        format!("Updated axiopera {current} to {version}: {}", exe.display())
    };
    if latest.is_some() {
        text.push_str(&format!("\nRelease notes: {REPO}/releases/tag/v{version}"));
    }
    if stale > 0 {
        text.push_str(&if stale == 1 {
            "\n1 axiopera process started earlier still runs the previous executable, for example a Codex plugin hook or `axiopera top`. Restart it to switch.".to_string()
        } else {
            format!(
                "\n{stale} axiopera processes started earlier still run the previous executable, for example Codex plugin hooks or `axiopera top`. Restart them to switch."
            )
        });
    }
    let data = json!({
        "installed": version.to_string(),
        "latest": latest.map(|v| v.to_string()),
        "updated": true,
        "previous": current.to_string(),
        "path": exe.to_string_lossy(),
        "still_running": stale,
    });
    // The old process still embeds the old skill. Only the new executable knows
    // which versions it can migrate. Report a failed sync separately from the install.
    let skills = sync_installed(&exe)
        .await
        .unwrap_or_else(|error| skill::Report {
            warnings: vec![format!("could not update skills: {error:#}")],
            ..Default::default()
        });
    emit(client.json, text, data, Some(skills));
    Ok(ipc::exit::OK)
}

async fn sync_installed(exe: &Path) -> Result<skill::Report> {
    let output = Command::new(exe)
        .args(["skill", "sync"])
        .stdin(Stdio::null())
        .output()
        .await?;
    if !output.status.success() {
        bail!("{} skill sync exited with {}", exe.display(), output.status);
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn busy(tasks: u64) -> anyhow::Error {
    anyhow!(
        "{tasks} task{} running; update after {}. `axiopera daemon stop --force` interrupts tasks from all sessions, and `send` resumes them afterwards",
        if tasks == 1 { " is" } else { "s are" },
        if tasks == 1 {
            "it finishes"
        } else {
            "they finish"
        },
    )
}

fn emit(json: bool, mut text: String, mut data: Value, skills: Option<skill::Report>) {
    if let Some(skills) = skills {
        for path in &skills.updated {
            text.push_str(&format!("\nUpdated skill: {path}"));
        }
        for warning in &skills.warnings {
            text.push_str(&format!("\nWarning: {warning}"));
        }
        if !skills.updated.is_empty() {
            text.push_str("\nStart a new agent session to use the updated skill.");
        }
        data["skills"] = json!(skills);
    }
    if json {
        println!("{}", json!({"text": text, "data": data}));
    } else {
        println!("{text}");
    }
}

/// The answer to `request` from a daemon that is already running; None when none runs.
async fn ask(client: &Client, caller: &str, request: Request) -> Result<Option<Value>> {
    let (mut answer, mut error) = (Value::Null, None);
    let code = client
        .request_running(caller.to_string(), request, |line| match line {
            Line::Out { data, .. } => answer = data,
            Line::Error(message) => error = Some(message),
        })
        .await?;
    match (code, error) {
        (None, _) => Ok(None),
        (Some(ipc::exit::OK), None) => Ok(Some(answer)),
        (Some(_), Some(message)) => bail!(message),
        (Some(_), None) => bail!("the daemon refused the request"),
    }
}

/// How many tasks the daemon runs; None when no daemon answers.
async fn running(client: &Client, caller: &str) -> Result<Option<u64>> {
    let Some(answer) = ask(client, caller, Request::Ping).await? else {
        return Ok(None);
    };
    // A daemon of another build with the same version number does not count them.
    let tasks = answer["running"].as_u64().context(
        "the daemon is of another build; run `axiopera daemon stop` and then update again",
    )?;
    Ok(Some(tasks))
}

/// Stop the daemon. The lock returned is the one a daemon holds for as long as it lives:
/// having it shows that none is left, and keeps one from starting.
async fn stop(client: &Client, caller: &str) -> Result<File> {
    if let Some(tasks) = running(client, caller).await? {
        // Tasks may have started during the download.
        if tasks > 0 {
            return Err(busy(tasks));
        }
        ask(client, caller, Request::Stop { force: false })
            .await
            .context("stopping the daemon; nothing was changed")?;
    }
    let path = client.home.join("daemon").join("lock");
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // The daemon answers before it exits.
    let asked = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) if asked.elapsed() < Duration::from_secs(5) => {
                tokio::time::sleep(Duration::from_millis(20)).await
            }
            Err(TryLockError::WouldBlock) => bail!(
                "a daemon is still running in {} and did not stop; nothing was changed. End it with `axiopera daemon stop` or end its process, then update again",
                client.home.display()
            ),
            Err(TryLockError::Error(e)) => {
                return Err(anyhow!(e).context(format!("locking {}", path.display())));
            }
        }
    }
}

/// The newest release, read from where its page redirects. The GitHub API would also tell, but
/// allows 60 requests an hour for an address, which the users of one proxy share. A curl set
/// up in `.curlrc` to follow redirects reports the release as the page it ended on.
async fn latest_release() -> Result<Version> {
    let url = format!("{REPO}/releases/latest");
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let args = [
        "-o",
        null,
        "-w",
        "%{redirect_url} %{url_effective}",
        "--max-time",
        "30",
        url.as_str(),
    ];
    let pages = curl(&args, None).await.map_err(|e| offline(e, &url))?;
    tag_of(&pages).ok_or_else(|| anyhow!("{url} did not lead to a release"))
}

/// The version in the first of `pages`, separated by spaces, that is the page of a release.
fn tag_of(pages: &str) -> Option<Version> {
    pages
        .split_whitespace()
        .find_map(|page| Version::parse(page.rsplit_once("/releases/tag/")?.1))
}

fn offline(error: anyhow::Error, url: &str) -> anyhow::Error {
    anyhow!(
        "{error:#}\nIn an agent sandbox, {SANDBOX_HINT}. Behind a proxy, set HTTPS_PROXY. Or download the archive for this system from {url} and run `axiopera update --from <file>`"
    )
}

async fn download(stage: &Path, version: Version) -> Result<PathBuf> {
    let Some(asset) = asset(version) else {
        bail!("releases have no build for this platform; {CARGO}");
    };
    let page = format!("{REPO}/releases/tag/v{version}");
    let url = format!("{REPO}/releases/download/v{version}/{asset}");
    let args = [
        "-L",
        "-o",
        asset.as_str(),
        "--max-time",
        "300",
        // Give up on a stalled transfer long before that.
        "--speed-limit",
        "1024",
        "--speed-time",
        "30",
        url.as_str(),
    ];
    curl(&args, Some(stage))
        .await
        .map_err(|e| offline(e, &page))?;
    extract(stage, &asset).await
}

/// Bring a release archive or a bare executable into `stage`.
async fn unpack(stage: &Path, file: &Path) -> Result<PathBuf> {
    let reading = || format!("reading {}", file.display());
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let name = name.to_ascii_lowercase();
    let archive = [".zip", ".tar.gz", ".tgz"]
        .into_iter()
        .find(|extension| name.ends_with(*extension));
    let Some(extension) = archive else {
        let binary = stage.join(binary_name());
        std::fs::copy(file, &binary).with_context(reading)?;
        executable(&binary)?;
        return Ok(binary);
    };
    let local = format!("release{extension}");
    std::fs::copy(file, stage.join(&local)).with_context(reading)?;
    extract(stage, &local).await
}

/// Unpack the archive `name` inside `stage`. tar runs there and gets a plain relative name:
/// GNU tar takes a colon in a path for a remote host.
async fn extract(stage: &Path, name: &str) -> Result<PathBuf> {
    let output = tool("tar")?
        .args(["-xf", name])
        .current_dir(stage)
        .output()
        .await
        .context("running tar")?;
    if !output.status.success() {
        bail!(
            "tar could not unpack {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let binary = stage.join(binary_name());
    if !binary.is_file() {
        bail!("{name} holds no {}", binary_name());
    }
    executable(&binary)?;
    Ok(binary)
}

/// A downloaded executable may arrive without the permission to run.
#[cfg(unix)]
fn executable(binary: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn executable(_: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The version `binary` reports, which also shows that it runs on this system.
async fn version_of(binary: &Path) -> Result<Version> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .await?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim()
        .strip_prefix("axiopera ")
        .and_then(Version::parse)
        .filter(|_| output.status.success())
        .ok_or_else(|| anyhow!("unexpected answer to --version"))
}

/// curl or tar. Windows has shipped both in System32 since Windows 10 1803; a `tar` found on
/// PATH there may be GNU tar from Git, which cannot read zip archives.
fn tool(name: &str) -> Result<Command> {
    let mut program = PathBuf::from(name);
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let own = Path::new(&root)
            .join("System32")
            .join(format!("{name}.exe"));
        if own.is_file() {
            program = own;
        } else if name == "tar" {
            bail!(
                "{} is missing; Windows has it since Windows 10 1803. Unpack the release archive yourself and run `axiopera update --from <path to axiopera.exe>`",
                own.display()
            );
        }
    }
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    Ok(command)
}

/// Run curl and return what it printed.
async fn curl(args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut command = tool("curl")?;
    command.args(["-sS", "--fail", "--connect-timeout", "15"]);
    if let Some(proxy) = proxy() {
        command.args(["--proxy", &proxy]);
    }
    command.args(args);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let output = command.output().await.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => anyhow!("curl is not installed"),
        _ => anyhow!(e).context("running curl"),
    })?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// curl takes a proxy from its environment variables only. On Windows, people often set one in
/// the system settings instead, which browsers follow.
fn proxy() -> Option<String> {
    #[cfg(windows)]
    {
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        if !set("HTTPS_PROXY") && !set("ALL_PROXY") {
            return platform::system_proxy().as_deref().and_then(curl_proxy);
        }
    }
    None
}

/// A WinINet `ProxyServer` value as a curl proxy. The value is one server for every protocol,
/// or `protocol=server` entries separated by semicolons.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn curl_proxy(setting: &str) -> Option<String> {
    let entries: Vec<&str> = setting
        .split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    let of = |protocol: &str| {
        entries.iter().find_map(|entry| {
            let (name, server) = entry.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case(protocol)
                .then_some(server.trim())
        })
    };
    let server = match entries.as_slice() {
        [one] if !one.contains('=') => one,
        _ => of("https").or_else(|| of("http"))?,
    };
    Some(if server.contains("://") {
        server.to_string()
    } else {
        format!("http://{server}")
    })
}

/// A directory for the download, removed when the command ends.
struct Stage(PathBuf);

impl Stage {
    fn new() -> Result<Stage> {
        let dir = std::env::temp_dir().join(format!("axiopera-update-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Stage(dir))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The file to replace: this executable, or what a symlink on PATH points to.
fn installed() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("locating this executable")?;
    if cfg!(unix) {
        return std::fs::canonicalize(&exe).with_context(|| format!("resolving {}", exe.display()));
    }
    Ok(exe)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Put `new` in the place of `exe`, which may be running. `current` names what `exe` was.
/// Returns the other processes that were running `exe` just before.
fn install(new: &Path, exe: &Path, current: Version) -> Result<Vec<u32>> {
    let staged = suffixed(exe, &format!(".new-{}", std::process::id()));
    let failed = |e: std::io::Error| {
        let _ = std::fs::remove_file(&staged);
        match e.kind() {
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                anyhow!(
                    "cannot replace {}: {e}; in an agent sandbox, {SANDBOX_HINT}",
                    exe.display()
                )
            }
            _ => anyhow!(e).context(format!("replacing {}", exe.display())),
        }
    };
    // Copied next to `exe` first, so that the rename stays on one volume.
    std::fs::copy(new, &staged).map_err(failed)?;
    let earlier = platform::instances(exe);
    replace(&staged, exe, current).map_err(failed)?;
    Ok(earlier)
}

/// A running executable takes a rename over it; its processes keep the old file.
#[cfg(unix)]
fn replace(staged: &Path, exe: &Path, _: Version) -> std::io::Result<()> {
    std::fs::rename(staged, exe)
}

/// Windows lets a running executable be renamed, but neither overwritten nor deleted. It is set
/// aside for `sweep`.
#[cfg(windows)]
fn replace(staged: &Path, exe: &Path, current: Version) -> std::io::Result<()> {
    // An earlier update's file under the same name may still be running.
    let aside = (0..100)
        .map(|n| match n {
            0 => suffixed(exe, &format!(".old-{current}")),
            n => suffixed(exe, &format!(".old-{current}-{n}")),
        })
        .find(|path| std::fs::remove_file(path).is_ok() || !path.exists())
        .ok_or_else(|| std::io::Error::other("too many files of earlier updates"))?;
    std::fs::rename(exe, &aside)?;
    std::fs::rename(staged, exe).inspect_err(|_| {
        let _ = std::fs::rename(&aside, exe);
    })
}

/// Remove the executables that updates set aside next to `exe`, once nothing runs them.
pub fn sweep(exe: &Path) {
    if !cfg!(windows) {
        return;
    }
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name()) else {
        return;
    };
    let prefix = format!("{}.old-", name.to_string_lossy()).to_lowercase();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.strip_prefix(&prefix).is_some_and(set_aside) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether `label` is what `replace` puts after `.old-`: a version, and a number after a
/// hyphen when that name was taken. Other files named alike are the user's.
fn set_aside(label: &str) -> bool {
    let (version, number) = match label.split_once('-') {
        Some((version, number)) => (version, Some(number)),
        None => (label, None),
    };
    let numbered = |n: &str| {
        n.parse()
            .is_ok_and(|parsed: u8| (1..100).contains(&parsed) && parsed.to_string() == n)
    };
    Version::parse(version).is_some_and(|parsed| parsed.to_string() == version)
        && number.is_none_or(numbered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(Version::parse("0.5.6"), Some(Version(0, 5, 6)));
        assert_eq!(Version::parse("v1.20.3"), Some(Version(1, 20, 3)));
        assert_eq!(Version::parse("0.6.0-rc.1"), Some(Version(0, 6, 0)));
        for bad in ["", "0.5", "0.5.6.1", "0.5.x", "latest"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version(0, 10, 0) > Version(0, 9, 9));
        assert!(Version(1, 0, 0) > Version(0, 99, 99));
        assert_eq!(Version(0, 5, 6).to_string(), "0.5.6");
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn the_latest_release_is_read_from_its_redirect() {
        let tag = "https://github.com/Victor-Quqi/Axiopera/releases/tag/v0.5.6";
        assert_eq!(tag_of(tag), Some(Version(0, 5, 6)));
        let latest = "https://github.com/Victor-Quqi/Axiopera/releases/latest";
        assert_eq!(tag_of(&format!("{tag} {latest}")), Some(Version(0, 5, 6)));
        // curl followed the redirect itself.
        assert_eq!(tag_of(&format!(" {tag}")), Some(Version(0, 5, 6)));
        // A repository without releases redirects to the list.
        assert_eq!(
            tag_of("https://github.com/Victor-Quqi/Axiopera/releases"),
            None
        );
        assert_eq!(tag_of(&format!(" {latest}")), None);
        assert_eq!(tag_of(""), None);
    }

    #[test]
    fn archives_are_named_as_the_release_script_names_them() {
        let name = asset(Version(0, 5, 6));
        if cfg!(all(windows, target_arch = "x86_64", target_env = "msvc")) {
            assert_eq!(name.unwrap(), "axiopera-v0.5.6-x86_64-pc-windows-msvc.zip");
        } else if cfg!(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_env = "gnu"
        )) {
            assert_eq!(
                name.unwrap(),
                "axiopera-v0.5.6-x86_64-unknown-linux-gnu.tar.gz"
            );
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(name.unwrap(), "axiopera-v0.5.6-aarch64-apple-darwin.tar.gz");
        }
    }

    #[test]
    fn a_system_proxy_setting_becomes_a_curl_proxy() {
        for (setting, expected) in [
            ("127.0.0.1:7890", Some("http://127.0.0.1:7890")),
            (
                "http://proxy.example:8080",
                Some("http://proxy.example:8080"),
            ),
            (
                "http=127.0.0.1:1081;https=127.0.0.1:1082;socks=127.0.0.1:1080",
                Some("http://127.0.0.1:1082"),
            ),
            (
                "HTTP=127.0.0.1:1081; ftp=127.0.0.1:21",
                Some("http://127.0.0.1:1081"),
            ),
            ("socks=127.0.0.1:1080", None),
            ("", None),
        ] {
            assert_eq!(curl_proxy(setting).as_deref(), expected, "{setting}");
        }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            let dir = std::env::temp_dir().join(format!("axiopera-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            // Process listings name the resolved path, e.g. under /private on macOS.
            Dir(std::fs::canonicalize(&dir).map_or(dir, strip_verbatim))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn strip_verbatim(path: PathBuf) -> PathBuf {
        match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
            Some(plain) => PathBuf::from(plain),
            None => path,
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(60), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stands in for a process that keeps running the executable through an update.
    #[test]
    #[ignore = "only run by a_running_executable_is_replaced, as another process"]
    fn stand_in_process() {
        std::thread::sleep(Duration::from_secs(300));
    }

    #[test]
    fn a_running_executable_is_replaced() {
        let dir = Dir::new();
        let exe = dir.0.join(binary_name());
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args(["--ignored", "--exact", "update::tests::stand_in_process"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        until("the stand-in process is listed", || {
            platform::instances(&exe) == [child.id()]
        });

        let new = dir.0.join("new build");
        let kept = suffixed(&exe, ".old-backup");
        std::fs::write(&kept, "the user's").unwrap();
        for round in 1..=2u8 {
            std::fs::write(&new, [round]).unwrap();
            let earlier = install(&new, &exe, Version(1, 2, 3)).unwrap();
            // macOS names no path for a process whose file was replaced.
            if round == 1 || !cfg!(target_os = "macos") {
                assert_eq!(earlier, [child.id()]);
            }
            assert_eq!(std::fs::read(&exe).unwrap(), [round]);
            assert!(platform::alive(child.id()));
        }
        sweep(&exe);
        let aside = suffixed(&exe, ".old-1.2.3");
        // The stand-in still runs the first file set aside; nothing runs the second one.
        assert_eq!(aside.exists(), cfg!(windows));
        assert!(!suffixed(&exe, ".old-1.2.3-1").exists());

        child.kill().unwrap();
        child.wait().unwrap();
        until("the stand-in process is gone", || {
            !platform::alive(child.id())
        });
        until("the file set aside is removed", || {
            sweep(&exe);
            !aside.exists()
        });
        assert!(kept.exists());
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 3);
    }

    #[test]
    fn only_files_named_by_an_update_are_swept() {
        for label in ["0.5.6", "0.5.6-1", "10.0.12-99"] {
            assert!(set_aside(label), "{label}");
        }
        for label in [
            "",
            "backup",
            "0.5",
            "v0.5.6",
            "0.5.6-",
            "0.5.6-a",
            "0.5.6-1-2",
            "0.5.6-0",
            "0.5.6-01",
            "0.5.6-100",
            "0.5.6-20261212",
            "0.5.6.bak",
        ] {
            assert!(!set_aside(label), "{label}");
        }
    }
}
