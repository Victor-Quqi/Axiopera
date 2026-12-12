//! Unix: socket endpoint, detached launch, and process groups.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tokio::net::{UnixListener, UnixStream};

pub type Stream = UnixStream;
pub type ClientStream = UnixStream;

fn socket_path(home: &Path) -> PathBuf {
    home.join("daemon").join("sock")
}

/// macOS asks Seatbelt directly: a daemon started from inside a sandbox would keep it and pass it
/// on to every sub-agent, and take sandboxed callers for its peers.
#[cfg(target_os = "macos")]
pub fn self_sandboxed() -> bool {
    seatbelt(unsafe { libc::getpid() })
}

/// On Linux the daemon decides, by comparing the caller with itself (see `more_confined`): a
/// whole container may look confined, and only the daemon knows the baseline.
#[cfg(not(target_os = "macos"))]
pub fn self_sandboxed() -> bool {
    false
}

/// Whether `pid` is more confined than this process, i.e. inside an agent's sandbox. Comparing
/// with ourselves keeps a container that confines everything usable.
#[cfg(target_os = "linux")]
fn more_confined(pid: libc::pid_t) -> bool {
    // Landlock, seccomp and bubblewrap all need no_new_privs, which children inherit; every
    // seccomp layer adds a filter.
    let read = |pid: &str| -> Option<(u32, u32)> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let field = |name: &str| {
            s.lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0)
        };
        Some((field("NoNewPrivs:"), field("Seccomp_filters:")))
    };
    match (read(&pid.to_string()), read("self")) {
        (Some(peer), Some(own)) => peer.0 > own.0 || peer.1 > own.1,
        _ => true,
    }
}

/// Whether Seatbelt, as used by `sandbox-exec` and the App Sandbox, confines `pid`.
#[cfg(target_os = "macos")]
fn seatbelt(pid: libc::pid_t) -> bool {
    unsafe extern "C" {
        // libsystem_sandbox; without an operation it tells whether the process is sandboxed.
        fn sandbox_check(
            pid: libc::pid_t,
            operation: *const libc::c_char,
            kind: libc::c_int,
            ...
        ) -> libc::c_int;
    }
    unsafe { sandbox_check(pid, std::ptr::null(), 0) != 0 }
}

#[cfg(target_os = "macos")]
fn more_confined(pid: libc::pid_t) -> bool {
    seatbelt(pid) && !seatbelt(unsafe { libc::getpid() })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn more_confined(_: libc::pid_t) -> bool {
    false
}

/// Executable names of our ancestor processes, nearest first. Linux only; elsewhere empty.
pub fn ancestor_names() -> Vec<String> {
    let mut names = Vec::new();
    let mut pid = std::process::id();
    for _ in 0..32 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            break;
        };
        // pid (comm) state ppid ...; comm may contain spaces, so split after the last ')'.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
            break;
        };
        let Some(ppid) = rest
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok())
        else {
            break;
        };
        if ppid <= 1 {
            break;
        }
        match std::fs::read_to_string(format!("/proc/{ppid}/comm")) {
            Ok(comm) => names.push(comm.trim().to_string()),
            Err(_) => break,
        }
        pid = ppid;
    }
    names
}

/// PIDs of other processes that run `exe`, including a file since replaced at that path.
#[cfg(target_os = "linux")]
pub fn instances(exe: &Path) -> Vec<u32> {
    let mut replaced = exe.as_os_str().to_owned();
    replaced.push(" (deleted)");
    let own = std::process::id();
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|&pid: &u32| pid != own)
        .filter(|pid| {
            std::fs::read_link(format!("/proc/{pid}/exe"))
                .is_ok_and(|path| path == exe || path.as_os_str() == replaced)
        })
        .collect()
}

/// PIDs of other processes that run `exe`.
#[cfg(target_os = "macos")]
pub fn instances(exe: &Path) -> Vec<u32> {
    use std::os::unix::ffi::OsStrExt;
    let mut pids = vec![0 as libc::pid_t; 8192];
    let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(count.max(0) as usize);
    let own = std::process::id() as libc::pid_t;
    pids.into_iter()
        .filter(|&pid| pid > 0 && pid != own)
        .filter(|&pid| {
            let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
            len > 0 && Path::new(std::ffi::OsStr::from_bytes(&buf[..len as usize])) == exe
        })
        .map(|pid| pid as u32)
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn instances(_: &Path) -> Vec<u32> {
    Vec::new()
}

pub fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

pub struct Listener(UnixListener);

impl Listener {
    pub fn bind(home: &Path) -> io::Result<Listener> {
        let dir = home.join("daemon");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let path = socket_path(home);
        // Only the daemon holding the lock gets here, so a leftover socket is stale.
        let _ = std::fs::remove_file(&path);
        Ok(Listener(UnixListener::bind(&path)?))
    }

    pub async fn accept(&mut self) -> io::Result<(Stream, Peer)> {
        loop {
            let (stream, _) = self.0.accept().await?;
            let cred = stream.peer_cred()?;
            if cred.uid() == unsafe { libc::geteuid() } {
                let restricted = cred.pid().is_some_and(more_confined);
                return Ok((stream, Peer { restricted }));
            }
        }
    }
}

pub struct Peer {
    restricted: bool,
}

impl Peer {
    /// Whether the client is more confined than the daemon, i.e. inside an agent's sandbox.
    pub fn restricted(&self) -> bool {
        self.restricted
    }
}

pub async fn connect(home: &Path) -> io::Result<ClientStream> {
    UnixStream::connect(socket_path(home)).await
}

/// Only processes that can write the data directory can serve its socket.
pub fn check_server(_: &ClientStream) -> io::Result<()> {
    Ok(())
}

pub fn spawn_detached(exe: &Path, args: &[&str]) -> io::Result<&'static str> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok("setsid")
}

/// Every process of one sub-agent, as a process group.
pub struct Job(Mutex<Option<i32>>);

impl Job {
    pub fn new() -> io::Result<Job> {
        Ok(Job(Mutex::new(None)))
    }

    pub fn spawn(&self, cmd: &mut tokio::process::Command) -> io::Result<tokio::process::Child> {
        cmd.process_group(0);
        let child = cmd.spawn()?;
        *self.0.lock().unwrap() = child.id().map(|p| p as i32);
        Ok(child)
    }

    pub fn kill(&self) {
        if let Some(pgid) = *self.0.lock().unwrap() {
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.kill();
    }
}

// ---- terminal ----

/// Columns and rows of the terminal that shows stdout, if stdout is one.
pub fn terminal_size() -> Option<(usize, usize)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } != 0 {
        return None;
    }
    (size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col as usize, size.ws_row as usize))
}

/// Terminals take escape sequences as they are.
pub struct Ansi;

impl Ansi {
    pub fn enable() -> Ansi {
        Ansi
    }
}

/// Keys read one at a time from a stdin terminal, without echo, and with Ctrl-C and Ctrl-Z
/// as keys rather than signals. `None` when stdin is not a terminal. The previous mode comes
/// back on drop.
pub struct Keys(libc::termios);

impl Keys {
    pub fn enable() -> Option<Keys> {
        let mut old: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut old) } != 0 {
            return None;
        }
        let mut raw = old;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        (unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } == 0)
            .then_some(Keys(old))
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}
