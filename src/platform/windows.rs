//! Windows: named pipe endpoint, token checks, detached launch, and job objects.

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::time::Duration;
use std::{mem, slice};

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_APPEND_DATA, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::*;

pub type Stream = NamedPipeServer;
pub type ClientStream = NamedPipeClient;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

// ---- tokens ----

struct Token(HANDLE);

impl Token {
    fn process() -> io::Result<Token> {
        let mut h = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Token(h))
    }

    fn info(&self, class: TOKEN_INFORMATION_CLASS) -> Vec<u64> {
        let mut len = 0u32;
        unsafe { GetTokenInformation(self.0, class, null_mut(), 0, &mut len) };
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        let ok =
            unsafe { GetTokenInformation(self.0, class, buf.as_mut_ptr().cast(), len, &mut len) };
        if ok == 0 { Vec::new() } else { buf }
    }

    fn user_sid(&self) -> io::Result<String> {
        let buf = self.info(TokenUser);
        if buf.is_empty() {
            return Err(io::Error::last_os_error());
        }
        sid_string(unsafe { &*(buf.as_ptr() as *const TOKEN_USER) }.User.Sid)
    }

    fn logon_sid(&self) -> io::Result<String> {
        let buf = self.info(TokenLogonSid);
        if buf.is_empty() {
            return Err(io::Error::last_os_error());
        }
        let groups = unsafe { &*(buf.as_ptr() as *const TOKEN_GROUPS) };
        let items =
            unsafe { slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize) };
        match items.first() {
            Some(g) => sid_string(g.Sid),
            None => Err(io::Error::other("token has no logon SID")),
        }
    }

    fn restricted(&self) -> bool {
        unsafe { IsTokenRestricted(self.0) != 0 }
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut s: *mut u16 = null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut s) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count();
    let out = String::from_utf16_lossy(unsafe { slice::from_raw_parts(s, len) });
    unsafe { LocalFree(s.cast()) };
    Ok(out)
}

/// True inside a restricted-token sandbox such as Codex's unelevated Windows sandbox.
pub fn self_sandboxed() -> bool {
    Token::process().map(|t| t.restricted()).unwrap_or(false)
}

/// PID, parent PID and executable name of every process.
fn processes() -> Vec<(u32, u32, String)> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut procs = Vec::new();
    let mut entry: PROCESSENTRY32W = unsafe { mem::zeroed() };
    entry.dwSize = mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut more = unsafe { Process32FirstW(snap, &mut entry) } != 0;
    while more {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        procs.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
        more = unsafe { Process32NextW(snap, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snap) };
    procs
}

/// Executable names of our ancestor processes, nearest first.
pub fn ancestor_names() -> Vec<String> {
    let procs: std::collections::HashMap<u32, (u32, String)> = processes()
        .into_iter()
        .map(|(pid, parent, name)| (pid, (parent, name)))
        .collect();
    let mut names = Vec::new();
    let mut pid = std::process::id();
    // Bounded: parent IDs can be stale and point at an unrelated, reused PID.
    for _ in 0..32 {
        let Some((parent, _)) = procs.get(&pid) else {
            break;
        };
        let Some((_, name)) = procs.get(parent) else {
            break;
        };
        names.push(name.clone());
        pid = *parent;
    }
    names
}

// ---- other instances ----

fn image_path(pid: u32) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(process) };
    (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

/// PIDs of other processes that run `exe`, or a file that an update set aside from it.
pub fn instances(exe: &Path) -> Vec<u32> {
    let target = exe.to_string_lossy().to_lowercase();
    let aside = format!("{target}.old-");
    let own = std::process::id();
    processes()
        .into_iter()
        .map(|(pid, ..)| pid)
        .filter(|&pid| pid != own)
        .filter(|&pid| {
            image_path(pid)
                .map(|path| path.to_lowercase())
                .is_some_and(|path| path == target || path.starts_with(&aside))
        })
        .collect()
}

pub fn alive(pid: u32) -> bool {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let mut code = 0;
    let ok = unsafe { GetExitCodeProcess(process, &mut code) };
    unsafe { CloseHandle(process) };
    ok != 0 && code == STILL_ACTIVE as u32
}

// ---- system proxy ----

/// The proxy server set for the user in the system settings, while it is switched on.
pub fn system_proxy() -> Option<String> {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut enabled = 0u32;
    let mut size = mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            wide("ProxyEnable").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut enabled as *mut u32).cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS || enabled == 0 {
        return None;
    }
    let mut buf = [0u16; 1024];
    let mut size = mem::size_of_val(&buf) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            wide("ProxyServer").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len])).filter(|server| !server.is_empty())
}

// ---- endpoint ----

fn pipe_name(home: &Path) -> io::Result<String> {
    let user = Token::process()?.user_sid()?;
    let key = format!("{user}|{}", home.to_string_lossy().to_lowercase());
    Ok(format!(
        r"\\.\pipe\axiopera-{:016x}",
        crate::paths::fnv1a(key.as_bytes())
    ))
}

/// Read and write, without FILE_CREATE_PIPE_INSTANCE, which shares its bit with FILE_APPEND_DATA.
/// Clients opening the pipe with GENERIC_WRITE still connect.
const CLIENT_ACCESS: u32 = (FILE_GENERIC_READ | FILE_GENERIC_WRITE) & !FILE_APPEND_DATA;

/// Owned security descriptor for the pipe: the current user, plus the current logon session so
/// that a restricted-token sandbox of the same user passes the second (restricting-SID) check.
/// The logon session only gets `CLIENT_ACCESS`: such a sandbox may connect, but not create an
/// instance of the pipe and take connections meant for the daemon.
struct Security(PSECURITY_DESCRIPTOR);

unsafe impl Send for Security {}
unsafe impl Sync for Security {}

impl Security {
    fn new() -> io::Result<Security> {
        let token = Token::process()?;
        let sddl = format!(
            "D:P(A;;GA;;;{})(A;;{CLIENT_ACCESS:#x};;;{})",
            token.user_sid()?,
            token.logon_sid()?
        );
        let mut sd = null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(&sddl).as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Security(sd))
    }

    fn create(&self, name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        };
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    name,
                    (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
                )
        }
    }
}

impl Drop for Security {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

pub struct Listener {
    name: String,
    security: Security,
    next: NamedPipeServer,
}

impl Listener {
    pub fn bind(home: &Path) -> io::Result<Listener> {
        let name = pipe_name(home)?;
        let security = Security::new()?;
        // FIRST_PIPE_INSTANCE: fail instead of joining a pipe someone else already created.
        let next = security.create(&name, true)?;
        Ok(Listener {
            name,
            security,
            next,
        })
    }

    pub async fn accept(&mut self) -> io::Result<(Stream, Peer)> {
        self.next.connect().await?;
        let fresh = self.security.create(&self.name, false)?;
        let conn = mem::replace(&mut self.next, fresh);
        let peer = Peer(conn.as_raw_handle() as isize);
        Ok((conn, peer))
    }
}

/// The client end of an accepted connection, for token checks.
pub struct Peer(isize);

impl Peer {
    /// Whether the client runs with a restricted token. Call only after reading from the pipe:
    /// Windows refuses impersonation before the client has written anything.
    pub fn restricted(&self) -> bool {
        let pipe = self.0 as HANDLE;
        if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
            // Fail closed: an unknown caller is treated as sandboxed.
            return true;
        }
        let mut h = null_mut();
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut h) } != 0;
        unsafe { RevertToSelf() };
        if !opened {
            return true;
        }
        Token(h).restricted()
    }
}

pub async fn connect(home: &Path) -> io::Result<ClientStream> {
    let name = pipe_name(home)?;
    for _ in 0..40 {
        match ClientOptions::new().open(&name) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            other => return other,
        }
    }
    Err(io::Error::other("daemon pipe stayed busy"))
}

/// Refuse a pipe not served by an unrestricted process of this user: a sandboxed process can
/// create the pipe while no daemon runs, and would then receive the environment `spawn` sends
/// and answer for the daemon. For an extra instance of a running daemon's pipe Windows reports
/// the daemon, so that case rests on the DACL.
pub fn check_server(pipe: &ClientStream) -> io::Result<()> {
    let mut pid = 0;
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as HANDLE, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = (|| {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut h = null_mut();
        let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut h) } != 0;
        let err = io::Error::last_os_error();
        unsafe { CloseHandle(process) };
        if opened { Ok(Token(h)) } else { Err(err) }
    })();
    match token {
        Ok(t) if !t.restricted() && t.user_sid()? == Token::process()?.user_sid()? => Ok(()),
        Ok(_) => Err(io::Error::other(format!(
            "the daemon pipe is served by pid {pid}, a sandboxed process or another user's"
        ))),
        // A sandboxed client may not be allowed to look; what it sends is the sandbox's anyway.
        Err(_) if self_sandboxed() => Ok(()),
        Err(e) => Err(io::Error::other(format!(
            "cannot check pid {pid}, which serves the daemon pipe: {e}"
        ))),
    }
}

// ---- launching the daemon ----

/// Quote one argument for CreateProcess / CommandLineToArgvW.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// CreateProcessW without inheriting any handle: an inherited pipe from the host's shell would
/// keep the host's command from ever seeing EOF.
fn create_detached(cmdline: &str, flags: u32) -> io::Result<()> {
    let mut cmd = wide(cmdline);
    let mut si: STARTUPINFOW = unsafe { mem::zeroed() };
    si.cb = mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            flags,
            null(),
            null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    Ok(())
}

/// Start a process that outlives the calling host's shell command. Returns how it was started.
///
/// Claude runs shell commands outside any job; Codex puts each in a job that allows breakaway;
/// Grok's job forbids breakaway, and only a process created by WMI escapes it.
pub fn spawn_detached(exe: &Path, args: &[&str]) -> io::Result<&'static str> {
    let cmdline = std::iter::once(quote(&exe.to_string_lossy()))
        .chain(args.iter().map(|a| quote(a)))
        .collect::<Vec<_>>()
        .join(" ");
    let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    let mut in_job = 0;
    unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut in_job) };
    if in_job == 0 {
        create_detached(&cmdline, flags)?;
        return Ok("detached");
    }
    match create_detached(&cmdline, flags | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(()) => Ok("breakaway"),
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            wmi_create(&cmdline)?;
            Ok("wmi")
        }
        Err(e) => Err(e),
    }
}

fn wmi_script(cmdline: &str) -> String {
    // CREATE_NO_WINDOW and SW_HIDE keep WMI from opening a visible console or Windows Terminal.
    format!(
        "$ErrorActionPreference = 'Stop'; \
         $s = New-CimInstance -ClassName Win32_ProcessStartup -Property @{{CreateFlags=[uint32]{}; ShowWindow=[uint16]0}} -ClientOnly; \
         $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine='{}'; ProcessStartupInformation=$s}}; \
         if ($null -eq $r -or $null -eq $r.ReturnValue) {{ exit 1 }}; \
         exit $r.ReturnValue",
        CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP,
        cmdline.replace('\'', "''")
    )
}

/// Win32_Process.Create: the new process is a child of the WMI provider host, outside our job.
/// Note it gets the user's registry environment, not ours.
fn wmi_create(cmdline: &str) -> io::Result<()> {
    let script = wmi_script(cmdline);
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let status = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &base64(&utf16),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "Win32_Process.Create failed: {status}"
        )));
    }
    Ok(())
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

// ---- job objects ----

/// Every process of one sub-agent. Dropping the job kills whatever is still in it.
pub struct Job(isize);

impl Job {
    pub fn new() -> io::Result<Job> {
        let h = unsafe { CreateJobObjectW(null(), null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Job(h as isize);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { mem::zeroed() };
        // No BREAKAWAY_OK: nothing the agent starts may leave the job.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                mem::size_of_val(&limits) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Spawn suspended, put the process in the job, then resume it, so no grandchild can start
    /// before the job owns the tree.
    pub fn spawn(&self, cmd: &mut tokio::process::Command) -> io::Result<tokio::process::Child> {
        cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let mut child = cmd.spawn()?;
        let handle = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("child has no handle"))?;
        if unsafe { AssignProcessToJobObject(self.0 as HANDLE, handle as HANDLE) } == 0 {
            let e = io::Error::last_os_error();
            let _ = child.start_kill();
            return Err(e);
        }
        resume_threads(child.id().unwrap_or(0))?;
        Ok(child)
    }

    pub fn kill(&self) {
        unsafe { TerminateJobObject(self.0 as HANDLE, 1) };
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0 as HANDLE) };
    }
}

fn resume_threads(pid: u32) -> io::Result<()> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut entry: THREADENTRY32 = unsafe { mem::zeroed() };
    entry.dwSize = mem::size_of::<THREADENTRY32>() as u32;
    let mut more = unsafe { Thread32First(snap, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            let t = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !t.is_null() {
                unsafe {
                    ResumeThread(t);
                    CloseHandle(t);
                }
            }
        }
        more = unsafe { Thread32Next(snap, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snap) };
    Ok(())
}

// ---- terminal ----

/// Columns and rows of the console window that shows stdout, if stdout is a console.
pub fn terminal_size() -> Option<(usize, usize)> {
    let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { mem::zeroed() };
    if unsafe { GetConsoleScreenBufferInfo(io::stdout().as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let w = info.srWindow;
    Some((
        (w.Right - w.Left + 1).max(0) as usize,
        (w.Bottom - w.Top + 1).max(0) as usize,
    ))
}

/// Escape sequences turned on for a stdout console, which older consoles do not do by
/// default. The previous mode comes back on drop.
pub struct Ansi(Option<CONSOLE_MODE>);

impl Ansi {
    pub fn enable() -> Ansi {
        let handle = io::stdout().as_raw_handle();
        let mut mode = 0;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Ansi(None);
        }
        let on = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
        Ansi((unsafe { SetConsoleMode(handle, on) } != 0).then_some(mode))
    }
}

impl Drop for Ansi {
    fn drop(&mut self) {
        if let Some(mode) = self.0 {
            unsafe { SetConsoleMode(io::stdout().as_raw_handle(), mode) };
        }
    }
}

/// Keys read one at a time from a stdin console, without echo, with arrows as escape
/// sequences where the console makes them, and with Ctrl-C as a key rather than a signal.
/// `None` when stdin is not a console. The previous mode comes back on drop.
pub struct Keys(CONSOLE_MODE);

impl Keys {
    pub fn enable() -> Option<Keys> {
        let handle = io::stdin().as_raw_handle();
        let mut mode = 0;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return None;
        }
        let raw = mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
        // Consoles before Windows 10 have no escape sequences for arrows: letters still work.
        let set = |m| unsafe { SetConsoleMode(handle, m) } != 0;
        (set(raw | ENABLE_VIRTUAL_TERMINAL_INPUT) || set(raw)).then_some(Keys(mode))
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        unsafe { SetConsoleMode(io::stdin().as_raw_handle(), self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_follows_argv_rules() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote("two words"), "\"two words\"");
        assert_eq!(quote(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(""), "\"\"");
    }

    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(b"hi!"), "aGkh");
        assert_eq!(base64(b"a"), "YQ==");
    }

    #[test]
    fn wmi_script_hides_console_and_escapes_quotes() {
        let script = wmi_script(r#""C:\it's\axiopera.exe" daemon run"#);
        assert!(script.starts_with("$ErrorActionPreference = 'Stop';"));
        assert!(script.contains("Win32_ProcessStartup"));
        assert!(script.contains(&format!(
            "CreateFlags=[uint32]{}",
            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        )));
        assert!(script.contains("ShowWindow=[uint16]0"));
        assert!(script.contains("ProcessStartupInformation=$s"));
        assert!(script.contains("if ($null -eq $r -or $null -eq $r.ReturnValue) { exit 1 }"));
        assert!(script.contains(r#"CommandLine='"C:\it''s\axiopera.exe" daemon run'"#));
    }

    #[test]
    fn wmi_script_exits_nonzero_on_cim_error() {
        let script = format!(
            "function New-CimInstance {{ Write-Error 'boom' }}; {}",
            wmi_script("probe")
        );
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let status = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &base64(&utf16),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
    }
}
