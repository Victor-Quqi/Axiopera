//! `axiopera top`: every task on one line, its name, its state and what it last said, redrawn
//! each second for a person watching sub-agents work. The arrow keys choose a task and Enter
//! shows it in detail, as `top <task>` does; Esc goes back. It only reads the data directory
//! and never connects to the daemon, so it starts nothing, takes no messages and marks no
//! result delivered.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};
use serde_json::Value;

use crate::daemon::render;
use crate::identity;
use crate::platform;
use crate::store::{self, Event, Status, Store, Task};

mod markdown;

const REFRESH: Duration = Duration::from_secs(1);
/// How long a stopped task stays in view after its last change, without `--all`.
const RECENT_MS: u64 = 60 * 60 * 1000;
/// Messages, tool calls and turns of each task kept for its view.
const LOGGED: usize = 300;
/// Messages shown in a task's view when the output is not a terminal.
const PLAIN_MESSAGES: usize = 20;
/// Columns of the label of a line under a task's title in its view: what it waits for, or how
/// it ended badly.
const LABEL: usize = 8;
/// Columns before the text of what was said in a task's view: a mark on its first row.
const GUTTER: usize = 2;
/// The marks of the task text and of a message, as Codex marks a prompt and a message.
const TASK_MARK: (&str, &str) = ("› ", "1;2");
const SAID_MARK: (&str, &str) = ("• ", DIM);
/// Bytes read of a task text or a result. Past them, the view points to the file.
const READ_BYTES: u64 = 64 * 1024;
/// The rank of a line that goes only with the lines of its tasks: a session's line.
const WITH_TASKS: u8 = u8::MAX;
/// How long the rest of an escape sequence is waited for before an escape alone is the Esc
/// key.
const ESC_WAIT: Duration = Duration::from_millis(100);
/// Assumed when the terminal does not tell its size.
const FALLBACK_SIZE: (usize, usize) = (100, 30);
/// Columns of a task's name shown in its line.
const NAME: usize = 20;
/// Characters of a host session's ID shown: enough to tell sessions apart.
const SESSION: usize = 8;
/// Columns of the state cell: its longest word, `interrupted`, so that a state that comes and
/// goes does not move the cells after it.
const STATE: usize = 11;

const BOLD: &str = "1";
const DIM: &str = "2";
/// The chosen task's line, given as the color of an empty first piece: see `paint`.
const CHOSEN: &str = "7";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";

/// Text and the SGR color it is shown in, empty for none.
type Seg = (String, &'static str);

pub async fn run(home: &Path, task: Option<&str>, all: bool) -> Result<i32> {
    let mut view = View::new(home, all);
    view.refresh();
    let focus = task.map(|r| view.find(r)).transpose()?;
    if !std::io::stdout().is_terminal() {
        let mut out = std::io::stdout().lock();
        let lines = match &focus {
            Some(id) => view.task_frame(id, store::now_ms(), None, false),
            None => view.frame(store::now_ms(), None, None),
        };
        for line in lines {
            writeln!(out, "{line}")?;
        }
        return Ok(0);
    }
    // The signal handlers are installed on the first poll. Until then a signal ends the process
    // at once, which would leave the terminal as changed below.
    let mut stop = std::pin::pin!(stopped());
    tokio::select! {
        biased;
        () = &mut stop => return Ok(0),
        () = std::future::ready(()) => {}
    }
    // Without a terminal to read keys from, such as mintty without ConPTY, the view only
    // shows, and Ctrl-C is a signal as before.
    let mut keys = match std::io::stdin().is_terminal() {
        true => platform::Keys::enable(),
        false => None,
    };
    let (send, mut read) = tokio::sync::mpsc::unbounded_channel();
    if keys.is_some() {
        std::thread::spawn(move || read_keys(send));
    }
    let mut input = Input::default();
    let mut ui = Ui {
        open: focus.clone(),
        list_paused: focus.is_some(),
        chosen: focus,
        keys: keys.is_some(),
        ..Ui::default()
    };
    let _ansi = platform::Ansi::enable();
    // The alternate screen leaves the shell's scrollback as it was. Without autowrap, a line
    // wider than measured is clipped instead of pushing the frame down.
    show("\x1b[?1049h\x1b[?25l\x1b[?7l")?;
    let mut tick = tokio::time::interval(REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut previous = Vec::new();
    let mut last_size = None;
    let drawn = loop {
        let size = platform::terminal_size()
            .filter(|&(w, h)| w > 0 && h > 0)
            .or_else(env_size)
            .unwrap_or(FALLBACK_SIZE);
        // Synchronized output keeps the old and new selection from appearing mid-frame.
        let lines = ui.draw(&mut view, store::now_ms(), size);
        let output = redraw(&previous, &lines, last_size != Some(size), size.1);
        if !output.is_empty()
            && let Err(e) = show(&output)
        {
            break Err(e);
        }
        previous = lines;
        last_size = Some(size);
        // Keys are followed at once; the files are read again each second.
        let pressed = tokio::select! {
            () = &mut stop => break Ok(()),
            bytes = read.recv(), if ui.keys => match bytes {
                Some(bytes) => input.feed(&bytes),
                // Keys can no longer be read: the terminal is given back its own handling of
                // Ctrl-C, and the view only shows, with nothing chosen.
                None => {
                    keys = None;
                    ui.keys = false;
                    input = Input::default();
                    Vec::new()
                }
            },
            () = tokio::time::sleep(ESC_WAIT), if input.waiting() => input.flush(),
            _ = tick.tick() => {
                view.refresh();
                Vec::new()
            }
        };
        let now = store::now_ms();
        if !pressed.into_iter().all(|key| ui.press(key, &view, now)) {
            break Ok(());
        }
    };
    // Release synchronized output even if writing a frame failed partway through.
    show("\x1b[?2026l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l")?;
    drop(keys);
    drawn?;
    Ok(0)
}

/// Resolves when `top` is told to stop: by Ctrl-C as a signal, or on Unix by a request to
/// terminate, which would otherwise end it without giving the terminal back as it was. Its
/// handlers are installed on its first poll.
async fn stopped() {
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => drop(s.recv().await),
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
}

/// A key that does something in `top`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Open,
    Back,
    /// `q`: back from a task, or quit from the list.
    Q,
    Quit,
}

/// Keys from the bytes a terminal sends, which may split an escape sequence between reads.
#[derive(Default)]
struct Input {
    /// The start of an escape sequence whose end has not come yet.
    pending: Vec<u8>,
}

impl Input {
    fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut i = 0;
        while let Some((key, used)) = key_at(&self.pending[i..]) {
            out.extend(key);
            i += used;
        }
        self.pending.drain(..i);
        out
    }

    /// Whether an escape sequence waits for its end.
    fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    /// What is left once no more bytes came for `ESC_WAIT`: an escape alone is the Esc key,
    /// and the start of a longer sequence is dropped.
    fn flush(&mut self) -> Vec<Key> {
        let esc = self.pending == [0x1b];
        self.pending.clear();
        esc.then_some(Key::Back).into_iter().collect()
    }
}

/// The key at the start of `bytes`, if they are one, and how many bytes it takes; `None` when
/// there are none, or they start an escape sequence not yet whole.
fn key_at(bytes: &[u8]) -> Option<(Option<Key>, usize)> {
    Some(match bytes {
        [] | [0x1b] | [0x1b, b'[' | b'O'] => return None,
        // CSI: parameters, then a final byte. SS3: one byte. A byte that cannot end them, such
        // as Ctrl-C, ends what came before it and is read on its own.
        [0x1b, b'[', tail @ ..] => {
            let params = tail
                .iter()
                .take_while(|b| (0x20..0x40).contains(*b))
                .count();
            match *tail.get(params)? {
                end @ 0x40..=0x7e => {
                    let key = if end == b'~' {
                        match tail[..params].split(|b| *b == b';').next() {
                            Some(b"1" | b"7") => Some(Key::Home),
                            Some(b"4" | b"8") => Some(Key::End),
                            Some(b"5") => Some(Key::PageUp),
                            Some(b"6") => Some(Key::PageDown),
                            _ => None,
                        }
                    } else {
                        arrow(end)
                    };
                    (key, 2 + params + 1)
                }
                _ => (None, 2 + params),
            }
        }
        [0x1b, b'O', end @ 0x40..=0x7e, ..] => (arrow(*end), 3),
        [0x1b, b'O', ..] => (None, 2),
        [0x1b, ..] => (Some(Key::Back), 1),
        [b'\r' | b'\n', ..] => (Some(Key::Open), 1),
        [b'k', ..] => (Some(Key::Up), 1),
        [b'j', ..] => (Some(Key::Down), 1),
        [b'q', ..] => (Some(Key::Q), 1),
        [0x7f | 0x08, ..] => (Some(Key::Back), 1),
        [0x03, ..] => (Some(Key::Quit), 1),
        _ => (None, 1),
    })
}

/// The key a cursor sequence's last byte stands for: right opens, left goes back.
fn arrow(b: u8) -> Option<Key> {
    match b {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Open),
        b'D' => Some(Key::Back),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        _ => None,
    }
}

/// Reads stdin until `top` ends or it cannot be read. Blocks, so it runs on a thread of its
/// own.
fn read_keys(send: tokio::sync::mpsc::UnboundedSender<Vec<u8>>) {
    let mut stdin = std::io::stdin().lock();
    let mut bytes = [0; 64];
    loop {
        match stdin.read(&mut bytes) {
            // A Windows console reads Ctrl-Z as the end of input, and reads on.
            Ok(0) if cfg!(windows) => std::thread::sleep(Duration::from_millis(50)),
            // Elsewhere each byte is read as it comes: nothing read means the terminal is gone.
            Ok(0) => return,
            Ok(n) => {
                if send.send(bytes[..n].to_vec()).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// What a person looks at: the list or one task, and the task chosen in the list.
#[derive(Default)]
struct Ui {
    /// The task shown alone, if any.
    open: Option<String>,
    /// The task whose line is marked in the list, which Enter opens.
    chosen: Option<String>,
    /// Whether keys can be read: without them nothing is chosen.
    keys: bool,
    list_top: usize,
    /// Manual selection holds the reader's place until they return to the first task.
    list_paused: bool,
    /// Selected task and its screen row, retained across refreshes and group reordering.
    list_anchor: Option<(String, usize)>,
    page: usize,
    detail: Scroll,
}

impl Ui {
    fn draw(&mut self, view: &mut View, now: u64, size: (usize, usize)) -> Vec<String> {
        self.page = size.1.saturating_sub(3).max(1);
        if let Some(id) = &self.open {
            return view.task_view(
                id,
                now,
                Some(size),
                self.keys,
                self.keys.then_some(&mut self.detail),
            );
        }
        if !self.keys {
            return view.frame(now, Some(size), None);
        }
        view.load_list(now);
        // The first task when the chosen one is gone or none was.
        let rows = view.table(now).0;
        if !self.list_paused {
            self.list_top = 0;
            self.list_anchor = None;
            self.chosen = rows.iter().find_map(|r| r.id.clone());
        } else if !self
            .chosen
            .as_ref()
            .is_some_and(|c| rows.iter().any(|r| r.id.as_ref() == Some(c)))
        {
            self.chosen = rows.iter().find_map(|r| r.id.clone());
        }
        let at = rows
            .iter()
            .position(|r| r.id.is_some() && r.id == self.chosen);
        if let (Some(at), Some((id, offset))) = (at, &self.list_anchor)
            && self.chosen.as_ref() == Some(id)
        {
            self.list_top = at.saturating_sub(*offset);
        }
        let frame = view.list_frame(
            now,
            Some(size),
            self.chosen.as_deref(),
            Some(&mut self.list_top),
        );
        self.list_anchor =
            at.and_then(|at| Some((self.chosen.clone()?, at.saturating_sub(self.list_top))));
        frame
    }

    /// Follows a key. Returns false when it quits.
    fn press(&mut self, key: Key, view: &View, now: u64) -> bool {
        if self.open.is_none()
            && matches!(
                key,
                Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::Home | Key::End
            )
        {
            self.list_anchor = None;
            self.list_paused = true;
        }
        match (key, &self.open) {
            (Key::Quit, _) | (Key::Q, None) => return false,
            (Key::Back | Key::Q, Some(_)) => self.open = None,
            (Key::Open, None) => {
                self.open = self.chosen.clone();
                self.detail = Scroll::default();
            }
            (Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::Home | Key::End, Some(_)) => {
                self.detail.press(key);
            }
            (Key::Up | Key::Down, None) => {
                let ids = view.order(now);
                let at = self
                    .chosen
                    .as_ref()
                    .and_then(|c| ids.iter().position(|id| id == c));
                let next = match (key, at) {
                    (Key::Up, Some(i)) => i.saturating_sub(1),
                    (_, Some(i)) => (i + 1).min(ids.len().saturating_sub(1)),
                    _ => 0,
                };
                self.chosen = ids.into_iter().nth(next);
            }
            (Key::PageUp | Key::PageDown | Key::Home | Key::End, None) => {
                self.list_top = match key {
                    Key::Home => 0,
                    Key::End => usize::MAX,
                    Key::PageUp => self.list_top.saturating_sub(self.page),
                    _ => self.list_top.saturating_add(self.page),
                };
                let rows = view.table(now).0;
                let at = rows
                    .iter()
                    .position(|r| r.id.is_some() && r.id == self.chosen)
                    .unwrap_or(0);
                let target = match key {
                    Key::Home => 0,
                    Key::End => rows.len().saturating_sub(1),
                    Key::PageUp => at.saturating_sub(self.page),
                    _ => at
                        .saturating_add(self.page)
                        .min(rows.len().saturating_sub(1)),
                };
                // A session header is not selectable; cross it in the direction of travel.
                let next = if matches!(key, Key::PageUp | Key::End) {
                    rows.iter()
                        .take(target + 1)
                        .rev()
                        .find_map(|r| r.id.clone())
                        .or_else(|| rows.iter().find_map(|r| r.id.clone()))
                } else {
                    rows.iter().skip(target).find_map(|r| r.id.clone())
                };
                self.chosen = next;
            }
            _ => {}
        }
        if self.open.is_none()
            && matches!(key, Key::Up | Key::PageUp | Key::Home)
            && self.chosen == view.order(now).first().cloned()
        {
            self.list_paused = false;
            self.list_top = 0;
        }
        true
    }
}

/// A task follows new output until the reader moves up. Its offset is from the start so
/// appended output leaves the page in place.
#[derive(Default)]
struct Scroll {
    top: Option<usize>,
    end: usize,
    page: usize,
    /// Where each row of the last page drawn came from. Rows come and go above a paused page,
    /// as the oldest of the log are dropped for new ones: the page stays on what it showed.
    keys: Vec<RowKey>,
}

/// Where a row of a task's conversation comes from, and its place among the rows from there.
type RowKey = (Origin, usize);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Origin {
    /// What waits for someone, past what stays under the title, by a hash of its row: one
    /// before it may be resolved.
    Waiting(u64),
    /// The task text.
    Task,
    /// An entry of the log, by the sequence number of the event it came from. The latest
    /// result keeps that of its message once the message is dropped.
    Logged(u64),
    /// The line that begins a turn, by the sequence number of its event: a turn resumed
    /// after an interruption has the same number.
    Turn(u64),
    /// The latest result, by its turn, when the message it was is not known.
    Result(u32),
}

impl Scroll {
    fn press(&mut self, key: Key) {
        let at = self.top.unwrap_or(self.end);
        let step = if matches!(key, Key::PageUp | Key::PageDown) {
            self.page.max(1)
        } else {
            1
        };
        self.top = match key {
            Key::Home => Some(0),
            Key::End => None,
            Key::Up | Key::PageUp => Some(at.saturating_sub(step)),
            Key::Down | Key::PageDown => {
                let next = at.saturating_add(step);
                (next < self.end).then_some(next)
            }
            _ => self.top,
        };
    }

    fn rows(&mut self, rows: Vec<Vec<Seg>>, keys: Vec<RowKey>, height: usize) -> Vec<Vec<Seg>> {
        debug_assert_eq!(rows.len(), keys.len());
        let total = rows.len();
        // Leave one line for position and navigation; a one-line body still shows content.
        let footer = height > 1;
        let room = height.saturating_sub(usize::from(footer));
        self.page = room.max(1);
        self.end = total.saturating_sub(room);
        if let Some(top) = &mut self.top {
            // The first row it showed that is still there stays first. When none is, they
            // were dropped together, the oldest of the log: what follows the last row still
            // there before them comes first.
            let now: HashMap<&RowKey, usize> =
                keys.iter().enumerate().map(|(i, k)| (k, i)).collect();
            let (before, after) = self.keys.split_at((*top).min(self.keys.len()));
            *top = match after.iter().find_map(|k| now.get(k)) {
                Some(&at) => at,
                None => before
                    .iter()
                    .rev()
                    .find_map(|k| now.get(k))
                    .map_or(0, |at| at + 1),
            };
            *top = (*top).min(self.end);
        }
        self.keys = keys;
        let top = self.top.unwrap_or(self.end);
        let mut shown: Vec<_> = rows.into_iter().skip(top).take(room).collect();
        if footer {
            // Keep the footer at the bottom even when the conversation is short.
            shown.resize(room, Vec::new());
            let mode = if self.top.is_none() { "live" } else { "paused" };
            shown.push(vec![(
                format!(
                    "  {}–{}/{} {mode}  ↑↓ scroll  PgUp/PgDn page  Home/End",
                    (top + 1).min(total),
                    (top + room).min(total),
                    total
                ),
                DIM,
            )]);
        }
        shown
    }
}

fn show(s: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(s.as_bytes())?;
    out.flush()
}

/// Only changed rows are sent, including their styles. This also limits tearing in
/// terminal relays that do not preserve synchronized output boundaries.
fn redraw(previous: &[String], lines: &[String], resized: bool, height: usize) -> String {
    let mut changes = String::new();
    for (i, line) in lines.iter().enumerate() {
        if resized || previous.get(i) != Some(line) {
            changes.push_str(&format!("\x1b[{};1H{line}\x1b[0m\x1b[K", i + 1));
        }
    }
    if (resized || lines.len() < previous.len()) && lines.len() < height {
        changes.push_str(&format!("\x1b[{};1H\x1b[J", lines.len() + 1));
    }
    if changes.is_empty() {
        return changes;
    }
    format!("\x1b[?2026h\x1b[0m{changes}\x1b[?2026l")
}

/// `COLUMNS` and `LINES`, for terminals that are not consoles, such as mintty without ConPTY.
fn env_size() -> Option<(usize, usize)> {
    let get = |k: &str| -> Option<usize> {
        std::env::var(k)
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|&n| n > 0)
    };
    Some((get("COLUMNS")?, get("LINES").unwrap_or(FALLBACK_SIZE.1)))
}

/// Full timestamp precision matters for same-size writes within one refresh interval.
#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    /// Some Linux kernels give files written within the same few milliseconds the same
    /// timestamps; each save replaces the file, so its inode still tells the two apart.
    #[cfg(unix)]
    inode: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let m = fs::metadata(path).ok()?;
        Some(Self {
            len: m.len(),
            modified: m.modified().ok()?,
            created: m.created().ok(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&m),
        })
    }
}

/// What has been read of the data directory so far.
struct View {
    store: Store,
    root: PathBuf,
    task_stamps: HashMap<String, FileStamp>,
    detail: Option<(String, Tail)>,
    list_ready: bool,
    detail_ready: bool,
    all: bool,
    tasks: HashMap<String, Task>,
    tails: HashMap<String, Tail>,
    /// The widest name cell of the list seen since top started: the column widens once for a
    /// new task, when its line moves the others anyway, and does not narrow when one leaves,
    /// which would move every line.
    width: usize,
    /// Likewise the widest ID of a task with a name: its ID has a column of its own, for the
    /// commands its agent runs on it. A task without a name has its ID in the name's column.
    id_width: usize,
    /// Latest spawn in each session tree, retained when tasks are hidden or removed.
    last_spawned: HashMap<String, u64>,
    /// The project of each working directory of a task, found once.
    projects: HashMap<PathBuf, Option<String>>,
}

impl View {
    fn new(home: &Path, all: bool) -> View {
        View {
            store: Store::new(home),
            root: home.join("tasks"),
            task_stamps: HashMap::new(),
            detail: None,
            list_ready: false,
            detail_ready: false,
            all,
            tasks: HashMap::new(),
            tails: HashMap::new(),
            width: 0,
            id_width: 0,
            last_spawned: HashMap::new(),
            projects: HashMap::new(),
        }
    }

    /// Keep the task index complete; unchanged snapshots need no read or JSON parse.
    fn refresh(&mut self) {
        self.list_ready = false;
        self.detail_ready = false;
        let Ok(entries) = fs::read_dir(&self.root) else {
            if !self.root.exists() {
                self.tasks.clear();
                self.task_stamps.clear();
                self.tails.clear();
                self.detail = None;
            }
            return;
        };
        let mut changed = false;
        let mut present = HashSet::new();
        for entry in entries.flatten() {
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            present.insert(id.clone());
            let path = entry.path().join("task.json");
            let Some(stamp) = FileStamp::of(&path) else {
                continue;
            };
            if self.task_stamps.get(&id) == Some(&stamp) {
                continue;
            }
            // Retain the previous snapshot during replacement or a partial write; retry it.
            if let Some(t) = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Task>(&bytes).ok())
                .filter(|t| t.id == id)
            {
                changed = true;
                self.tasks.insert(id.clone(), t);
                self.task_stamps.insert(id, stamp);
            }
        }
        let previous = self.tasks.len();
        self.tasks
            .retain(|id, _| present.contains(id) || self.store.exists(id));
        if !changed && previous == self.tasks.len() {
            return;
        }
        self.task_stamps.retain(|id, _| self.tasks.contains_key(id));
        self.tails.retain(|id, _| self.tasks.contains_key(id));
        if self
            .detail
            .as_ref()
            .is_some_and(|(id, _)| !self.tasks.contains_key(id))
        {
            self.detail = None;
        }
        for t in self.tasks.values() {
            let mut depth = 1;
            let mut root = t;
            let mut up = self.parent(t);
            // A bound, should parents ever form a loop.
            while let Some(p) = up.filter(|_| depth <= self.tasks.len()) {
                depth += 1;
                root = p;
                up = self.parent(p);
            }
            let caller = root.parent.clone();
            let at = self.last_spawned.entry(caller).or_default();
            *at = (*at).max(t.created_ms);
            self.projects
                .entry(t.cwd.clone())
                .or_insert_with(|| project(&t.cwd));
            self.width = self.width.max(columns(&name_cell(depth, t)));
            if t.name.is_some() {
                self.id_width = self.id_width.max(columns(&t.id));
            }
        }
    }

    fn shown(&self, now: u64) -> HashSet<&str> {
        let mut shown: HashSet<&str> = self
            .tasks
            .values()
            .filter(|t| self.all || active(t) || now.saturating_sub(t.updated_ms) < RECENT_MS)
            .map(|t| t.id.as_str())
            .collect();
        for id in shown.clone() {
            let mut up = self.parent(&self.tasks[id]);
            while let Some(p) = up {
                if !shown.insert(&p.id) {
                    break;
                }
                up = self.parent(p);
            }
        }
        shown
    }

    fn load_list(&mut self, now: u64) {
        if self.list_ready {
            return;
        }
        self.list_ready = true;
        self.detail_ready = false;
        let shown: HashSet<String> = self.shown(now).into_iter().map(str::to_owned).collect();
        self.tails.retain(|id, _| shown.contains(id));
        for id in shown {
            self.tails
                .entry(id.clone())
                .or_default()
                .refresh(&self.store, &self.tasks[&id], false);
        }
    }

    fn load_detail(&mut self, id: &str) {
        let same = self.detail.as_ref().is_some_and(|(loaded, _)| loaded == id);
        if same && self.detail_ready {
            return;
        }
        self.detail_ready = true;
        self.list_ready = false;
        let Some(t) = self.tasks.get(id) else {
            return;
        };
        if !same {
            self.detail = Some((id.to_owned(), Tail::default()));
        }
        self.detail
            .as_mut()
            .unwrap()
            .1
            .refresh(&self.store, t, true);
    }

    /// A task by its ID, or by its name when no other task has it.
    fn find(&self, reference: &str) -> Result<String> {
        if self.tasks.contains_key(reference) {
            return Ok(reference.into());
        }
        let mut named: Vec<&str> = self
            .tasks
            .values()
            .filter(|t| t.name.as_deref() == Some(reference))
            .map(|t| t.id.as_str())
            .collect();
        named.sort();
        match named.as_slice() {
            [id] => Ok(id.to_string()),
            [] => bail!("no task {reference}"),
            ids => bail!(
                "{} tasks are named {reference}; give one of their IDs: {}",
                ids.len(),
                ids.join(", ")
            ),
        }
    }

    fn parent(&self, t: &Task) -> Option<&Task> {
        identity::task_of(&t.parent).and_then(|id| self.tasks.get(id))
    }

    fn tail(&self, id: &str) -> &Tail {
        static NONE: Tail = Tail::empty();
        self.tails.get(id).unwrap_or(&NONE)
    }

    /// A line for each task: fitted to `size` with colors, or whole and plain without it. The
    /// `chosen` task's line is marked and always shown.
    fn frame(
        &mut self,
        now: u64,
        size: Option<(usize, usize)>,
        chosen: Option<&str>,
    ) -> Vec<String> {
        self.load_list(now);
        self.list_frame(now, size, chosen, None)
    }

    fn list_frame(
        &self,
        now: u64,
        size: Option<(usize, usize)>,
        chosen: Option<&str>,
        scroll: Option<&mut usize>,
    ) -> Vec<String> {
        let (mut rows, hidden) = self.table(now);
        let count = |s: Status| self.tasks.values().filter(|t| t.status == s).count();
        let approvals: usize = self
            .tasks
            .values()
            .filter(|t| t.status == Status::Running)
            .map(|t| self.tail(&t.id).approvals.len())
            .sum();
        let counts: Vec<String> = [
            (count(Status::Running), "running"),
            (count(Status::Waiting), "waiting"),
            (count(Status::Queued), "queued"),
            (approvals, "approval(s)"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        let counts = match counts.is_empty() {
            true => "nothing running".to_string(),
            false => counts.join(", "),
        };
        let mut title: Vec<Seg> = vec![("axiopera top".into(), BOLD), (format!("  {counts}"), "")];
        if hidden > 0 {
            title.push((format!("  {hidden} older hidden (--all)"), DIM));
        }
        if chosen.is_some() {
            title.push(("  ↑↓ choose  Enter open  q quit".into(), DIM));
        }
        let mut lines = vec![title, vec![]];
        if rows.is_empty() {
            lines.push(vec![("no tasks".into(), DIM)]);
            return finish(&lines, size);
        }
        if let Some(row) = chosen.and_then(|c| rows.iter_mut().find(|r| r.id.as_deref() == Some(c)))
        {
            row.chosen = true;
            row.segs.insert(0, (String::new(), CHOSEN));
        }
        match size {
            None => lines.extend(rows.into_iter().map(|r| r.segs)),
            Some((_, height)) => {
                let room = height.saturating_sub(lines.len());
                if let Some(top) = scroll {
                    let total = rows.len();
                    let footer = total > room && room > 1;
                    let page = room.saturating_sub(usize::from(footer)).max(1);
                    *top = (*top).min(total.saturating_sub(page));
                    if let Some(at) = rows.iter().position(|r| r.chosen) {
                        *top = (*top).min(at).max(at.saturating_sub(page - 1));
                        // The first task brings its session heading into view.
                        if page > 1 && at > 0 && rows[at - 1].id.is_none() && *top == at {
                            *top = at - 1;
                        }
                    }
                    lines.extend(rows.into_iter().skip(*top).take(page).map(|r| r.segs));
                    if footer {
                        lines.push(vec![(
                            format!(
                                "  rows {}–{}/{}  PgUp/PgDn page  Home/End",
                                *top + 1,
                                (*top + page).min(total),
                                total
                            ),
                            DIM,
                        )]);
                    }
                } else {
                    lines.extend(choose(rows, room));
                }
            }
        }
        finish(&lines, size)
    }

    /// The tasks of the list in its order, for the keys that choose one.
    fn order(&self, now: u64) -> Vec<String> {
        self.table(now).0.into_iter().filter_map(|r| r.id).collect()
    }

    /// A line for each task, sub-tasks under their parent, and a session heading above its
    /// tasks. Also returns how many stopped tasks are left out.
    fn table(&self, now: u64) -> (Vec<Row>, usize) {
        let shown = self.shown(now);
        let hidden = self.tasks.len() - shown.len();
        let mut sorted: Vec<&Task> = shown.iter().map(|id| &self.tasks[*id]).collect();
        sorted.sort_by_key(|t| (Reverse(t.created_ms), t.id.as_str()));
        let mut groups: Vec<(&str, Vec<&Task>)> = Vec::new();
        let mut children: HashMap<&str, Vec<&Task>> = HashMap::new();
        for t in sorted {
            match self.parent(t) {
                Some(p) => children.entry(p.id.as_str()).or_default().push(t),
                None => match groups.iter_mut().find(|(c, _)| *c == t.parent) {
                    Some((_, roots)) => roots.push(t),
                    None => groups.push((t.parent.as_str(), vec![t])),
                },
            }
        }
        groups
            .sort_by_key(|(caller, _)| (Reverse(self.last_spawned.get(*caller).copied()), *caller));
        // Session IDs are cut unless that leaves two alike.
        let short: Vec<String> = groups
            .iter()
            .map(|(c, _)| caller_label(c, SESSION))
            .collect();
        let labels: HashMap<&str, String> = groups
            .iter()
            .zip(&short)
            .map(
                |((caller, _), label)| match short.iter().filter(|l| *l == label).count() {
                    1 => (*caller, label.clone()),
                    _ => (*caller, caller_label(caller, usize::MAX)),
                },
            )
            .collect();
        // Lines in order: `None` for a session's, else the task with its depth.
        let mut order: Vec<(&str, Option<(usize, &Task)>)> = Vec::new();
        for (caller, roots) in &groups {
            order.push((*caller, None));
            let mut stack: Vec<(usize, &Task)> = roots.iter().rev().map(|t| (1, *t)).collect();
            while let Some((depth, t)) = stack.pop() {
                order.push((*caller, Some((depth, t))));
                if let Some(kids) = children.get(t.id.as_str()) {
                    stack.extend(kids.iter().rev().map(|k| (depth + 1, *k)));
                }
            }
        }
        // The projects its listed tasks work in, sub-tasks' too, in the order they are listed.
        let mut projects: HashMap<&str, Vec<&str>> = HashMap::new();
        for (caller, row) in &order {
            let names = projects.entry(caller).or_default();
            let name = row.and_then(|(_, t)| self.projects.get(&t.cwd)?.as_deref());
            if let Some(name) = name.filter(|n| !names.contains(n)) {
                names.push(name);
            }
        }
        let mut rows = Vec::new();
        let mut lines: HashMap<&str, usize> = HashMap::new();
        let mut group = None;
        for (caller, row) in order {
            let Some((depth, t)) = row else {
                group = Some(rows.len());
                let mut segs = Vec::new();
                if let Some(names) = projects.get(caller).filter(|n| !n.is_empty()) {
                    segs.push((clean(&names.join(", ")), ""));
                    segs.push((" · ".into(), DIM));
                }
                segs.push((labels[caller].clone(), DIM));
                rows.push(Row {
                    rank: WITH_TASKS,
                    ..Row::new(segs)
                });
                continue;
            };
            // A task is shown with its session and its ancestors, so it is seen where it is.
            let mut with: Vec<usize> = group.into_iter().collect();
            let mut up = self.parent(t);
            while let Some(p) = up {
                with.extend(lines.get(p.id.as_str()));
                up = self.parent(p);
            }
            lines.insert(&t.id, rows.len());
            rows.push(Row {
                with,
                ..self.task_row(&name_cell(depth, t), t, self.width)
            });
        }
        (rows, hidden)
    }

    /// A task on one line: its name, indented by its depth, its ID when it has a name, its
    /// state, and what it last said.
    fn task_row(&self, cell: &str, t: &Task, width: usize) -> Row {
        let tail = self.tail(&t.id);
        let (state, color) = state(t, tail);
        let mut segs = vec![(format!("{}  ", pad(cell, width)), "")];
        if self.id_width > 0 {
            let id = t.name.as_ref().map_or("", |_| t.id.as_str());
            segs.push((format!("{}  ", pad(id, self.id_width)), DIM));
        }
        match words(t, tail) {
            Some(text) => {
                segs.push((pad(state, STATE), color));
                segs.push(("  ".into(), ""));
                segs.extend(markdown::inline(&text));
            }
            None => segs.push((state.into(), color)),
        }
        Row {
            rank: rank(t, tail),
            spawned: t.created_ms,
            id: Some(t.id.clone()),
            ..Row::new(segs)
        }
    }

    /// One task in detail: a title, what it waits for or how it ended badly, then what it was
    /// given and what its agent said and did since, laid out as Codex lays out its own, the
    /// latest last, as much as the window holds. With `keys`, its title says how to go back to
    /// the list.
    fn task_frame(
        &mut self,
        id: &str,
        now: u64,
        size: Option<(usize, usize)>,
        keys: bool,
    ) -> Vec<String> {
        self.task_view(id, now, size, keys, None)
    }

    fn task_view(
        &mut self,
        id: &str,
        now: u64,
        size: Option<(usize, usize)>,
        keys: bool,
        scroll: Option<&mut Scroll>,
    ) -> Vec<String> {
        self.load_detail(id);
        let width = size.map(|(w, _)| w);
        let hint = "  Esc back";
        let back = |title: Vec<Seg>| match keys {
            true => hinted(title, hint, width),
            false => title,
        };
        let Some(t) = self.tasks.get(id) else {
            let gone = format!("{id} is gone: it was removed, by gc or by hand");
            return finish(&[back(vec![(gone, DIM)])], size);
        };
        let tail = &self.detail.as_ref().unwrap().1;
        let (state, color) = detail_state(t, tail);
        let agent = format!(
            "{}/{}",
            render::agent_name(t.agent),
            render::tier_name(t.tier)
        );
        let (model, effort) = t.running_on();
        let runs_on: String = [model, effort]
            .into_iter()
            .flatten()
            .map(|part| format!(" {}", clean(part)))
            .collect();
        let about = |runs_on: &str| match &t.name {
            Some(_) => format!("  {id} {agent}{runs_on}  "),
            None => format!("  {agent}{runs_on}  "),
        };
        let mut name = clean(t.name.as_deref().unwrap_or(id));
        let room = width.map_or(usize::MAX, |w| w.saturating_sub(1));
        let separate_hint = keys && columns(state) + columns(hint) > room;
        let room = room.saturating_sub(if keys && !separate_hint {
            columns(hint)
        } else {
            0
        });
        let label_room = room.saturating_sub(columns(state));
        let extra = label_room.saturating_sub(columns(&name));
        let id_only = t.name.as_ref().map(|_| format!("  {id}  "));
        let shown = [Some(about(&runs_on)), Some(about("")), id_only]
            .into_iter()
            .flatten()
            .find(|label| columns(label) <= extra)
            .unwrap_or_else(|| {
                // A long task name can take the last of the space before the state.
                name = fit(&name, label_room.saturating_sub(2)).0;
                if name.is_empty() { "" } else { "  " }.into()
            });
        let title = vec![
            (name, BOLD),
            (shown, DIM),
            (state.into(), color),
            (format!("  {}", meta(t, tail, now)), ""),
        ];
        let mut head = if separate_hint {
            vec![title, vec![(hint.trim().into(), DIM)]]
        } else {
            vec![back(title)]
        };
        let title_lines = head.len();
        let mut waiting: Vec<Vec<Seg>> = details(t, tail).iter().map(Detail::row).collect();
        // Approvals and questions may be more than the window holds: as many as fit, and how
        // many more there are.
        if let Some((_, height)) = size
            && scroll.is_none()
            && waiting.len() > height.saturating_sub(head.len())
        {
            let kept = height.saturating_sub(head.len() + 1);
            let more = waiting.len() - kept;
            waiting.truncate(kept);
            waiting.push(vec![(format!("{:8}…and {more} more", ""), DIM)]);
        }
        head.extend(waiting);

        // What it was given first, then what its agent said and did, in that order.
        let mut blocks: Vec<(u64, Origin, Block)> = Vec::new();
        let prompt = || Some((tail.prompt.as_ref()?, self.store.prompt_path(id)));
        let first = tail.first.as_ref().map(|(t, f)| (t, f.clone()));
        match first.or_else(prompt) {
            Some((text, file)) => {
                blocks.push((0, Origin::Task, Block::task(text.shown(), Some(file))))
            }
            None if tail.log.is_empty() => blocks.push((
                0,
                Origin::Task,
                Block::task(
                    vec!["not recorded: spawned before axiopera kept it".into()],
                    None,
                ),
            )),
            None => {}
        }
        let given = blocks.len();
        let cwd = t.cwd.to_string_lossy();
        // A turn's last message is its result, whole in its file. The latest result whose
        // message is not among them, as of a task from before messages were kept, comes on its
        // own.
        let result = |turn: u32| {
            let (r, _) = tail.results.get(&turn)?;
            Some(r).filter(|r| !r.lines.is_empty())
        };
        let as_result =
            |turn: u32, r: &Text| Block::said(r.shown(), Some(self.store.turn_path(id, turn)));
        let mut result_shown = false;
        for l in &tail.log {
            let block = match &l.what {
                What::Said { text, turn } => match turn.and_then(|n| Some((n, result(n)?))) {
                    Some((n, r)) => {
                        result_shown |= n == t.turns;
                        as_result(n, r)
                    }
                    None => Block::said(
                        uncounted(text).split(" ↵ ").map(String::from).collect(),
                        None,
                    ),
                },
                What::Tool { name, detail, .. } => {
                    Block::Tools(vec![tool_call(name, detail, &cwd)])
                }
                What::Turn(n) => Block::Turn(format!(
                    "── turn {n}, {} ago",
                    age(now.saturating_sub(l.at))
                )),
                What::Given { text, file, .. } => Block::task(text.shown(), Some(file.clone())),
            };
            let origin = match l.what {
                What::Turn(_) => Origin::Turn(l.seq),
                _ => Origin::Logged(l.seq),
            };
            blocks.push((l.at, origin, block));
        }
        if let Some(r) = result(t.turns).filter(|_| !result_shown) {
            let at = match tail.ended_ms {
                0 => t.updated_ms,
                at => at,
            };
            let origin = match tail.result_seq {
                Some((n, seq)) if n == t.turns => Origin::Logged(seq),
                _ => Origin::Result(t.turns),
            };
            blocks.push((at, origin, as_result(t.turns, r)));
        }
        blocks[given..].sort_by_key(|(at, ..)| *at);
        // Tool calls in a row go together, each keeping where it came from.
        let mut merged: Vec<(Vec<Origin>, Block)> = Vec::new();
        for (_, origin, b) in blocks {
            match (merged.last_mut(), b) {
                (Some((origins, Block::Tools(rows))), Block::Tools(more)) => {
                    origins.push(origin);
                    rows.extend(more);
                }
                (_, b) => merged.push((vec![origin], b)),
            }
        }
        let mut lines = head;
        if let (Some((width, height)), Some(scroll)) = (size, scroll) {
            // What waits for someone stays under the title while the conversation scrolls:
            // following the latest output must not push it out of sight. Past half the window,
            // the rest of it opens the conversation, where paging reaches it.
            let mut waiting = lines.split_off(title_lines);
            let room = height.saturating_sub(title_lines) / 2;
            let pinned = match waiting.len() <= room {
                true => waiting.len(),
                false => room.saturating_sub(1),
            };
            let mut body = waiting.split_off(pinned);
            lines.extend(waiting);
            if !body.is_empty() && room > 0 {
                let more = format!("{:8}…and {} more above the conversation", "", body.len());
                lines.push(vec![(more, DIM)]);
            }
            let mut keys: Vec<RowKey> = body
                .iter()
                .map(|row| {
                    let mut hash = DefaultHasher::new();
                    row.iter().for_each(|(text, _)| text.hash(&mut hash));
                    (Origin::Waiting(hash.finish()), 0)
                })
                .collect();
            for (origins, b) in &merged {
                let rows = b.rows(Some(width), &cwd);
                match b {
                    // One row each.
                    Block::Tools(_) => keys.extend(origins.iter().map(|&o| (o, 0))),
                    _ => {
                        body.push(vec![]);
                        keys.extend((0..=rows.len()).map(|i| (origins[0], i)));
                    }
                }
                body.extend(rows);
            }
            lines.extend(scroll.rows(body, keys, height.saturating_sub(lines.len())));
            return finish(&lines, size);
        }
        let mut blocks: Vec<Block> = merged.into_iter().map(|(_, b)| b).collect();
        if size.is_none() {
            // The latest messages, with the tool calls and turns between them.
            let said: Vec<usize> = (given..blocks.len())
                .filter(|&i| matches!(blocks[i], Block::Text { .. }))
                .collect();
            if said.len() > PLAIN_MESSAGES {
                blocks.drain(given..said[said.len() - PLAIN_MESSAGES]);
            }
        }
        match size {
            None => {
                for b in &blocks {
                    if !matches!(b, Block::Tools(_)) {
                        lines.push(vec![]);
                    }
                    lines.extend(b.rows(None, &cwd));
                }
            }
            Some((width, height)) => {
                let room = height.saturating_sub(lines.len());
                let rows = transcript(&blocks, width, room, &cwd);
                // A blank line under the head when all fits with it.
                if rows.len() < room {
                    lines.push(vec![]);
                }
                lines.extend(rows);
            }
        }
        finish(&lines, size)
    }
}

/// How many lines of a message are left out, as `count` tells, and the file with all of it:
/// its path whole, after the count when it fits a window `width` wide, else on lines of its own.
fn left_out(count: &str, file: Option<&Path>, width: usize) -> Vec<Vec<Seg>> {
    let count = count.to_string();
    let Some(file) = file else {
        return vec![vec![(count, DIM)]];
    };
    let path = file.display().to_string();
    let one = format!("{count}; all in {path}");
    // The last column stays empty.
    if columns(&one) < width {
        return vec![vec![(one, DIM)]];
    }
    let pieces = chop(&path, width.saturating_sub(GUTTER + 1));
    std::iter::once(vec![(format!("{count}; all in:"), DIM)])
        .chain(
            pieces
                .into_iter()
                .map(|p| vec![(format!("{:GUTTER$}{p}", ""), DIM)]),
        )
        .collect()
}

/// Text in pieces of up to `room` columns, broken anywhere: a path must keep its spaces.
fn chop(text: &str, room: usize) -> Vec<String> {
    let room = room.max(2);
    let mut out = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = char_columns(c);
        if used + w > room {
            out.push(String::new());
            used = 0;
        }
        out.last_mut().unwrap().push(c);
        used += w;
    }
    out
}

/// A piece of a task's view, set apart from the one before by a blank line, except tool calls,
/// which go under what was said before them. Each of its rows with text starts with a gutter.
enum Block {
    /// Markdown: the task text or a message, after its mark, and the file all of it is in.
    Text {
        mark: (&'static str, &'static str),
        lines: Vec<String>,
        file: Option<PathBuf>,
    },
    /// Tool calls in a row, a row each: the tool and what it was called on.
    Tools(Vec<(String, String)>),
    /// The start of a turn after the first.
    Turn(String),
}

impl Block {
    fn task(lines: Vec<String>, file: Option<PathBuf>) -> Block {
        Block::Text {
            mark: TASK_MARK,
            lines,
            file,
        }
    }

    fn said(lines: Vec<String>, file: Option<PathBuf>) -> Block {
        Block::Text {
            mark: SAID_MARK,
            lines,
            file,
        }
    }

    /// Its rows, broken to fit a window `width` wide, or unbroken without it. Links to files in
    /// `cwd` show their paths from there.
    fn rows(&self, width: Option<usize>, cwd: &str) -> Vec<Vec<Seg>> {
        match self {
            Block::Text { mark, lines, .. } => {
                // The gutter's columns, and the last column stays empty.
                let room = width.map(|w| w.saturating_sub(GUTTER + 1));
                let mut rows = markdown::render(lines, room, cwd);
                if rows.is_empty() {
                    rows.push(Vec::new());
                }
                for (i, row) in rows.iter_mut().enumerate() {
                    match i {
                        0 => row.insert(0, (mark.0.to_string(), mark.1)),
                        _ if !row.is_empty() => row.insert(0, (" ".repeat(GUTTER), "")),
                        _ => {}
                    }
                }
                rows
            }
            // One row each, cut to the window when painted.
            Block::Tools(calls) => calls
                .iter()
                .enumerate()
                .map(|(i, (name, detail))| {
                    let gutter = if i == 0 { "  └ " } else { "    " };
                    let mut row = vec![(gutter.to_string(), DIM), (name.clone(), "")];
                    if !detail.is_empty() {
                        row.push((format!(" {detail}"), DIM));
                    }
                    row
                })
                .collect(),
            Block::Turn(text) => vec![vec![(text.clone(), DIM)]],
        }
    }

    fn file(&self) -> Option<&Path> {
        match self {
            Block::Text { file, .. } => file.as_deref(),
            _ => None,
        }
    }
}

/// A tool call as its row shows it: what the tool does, as a verb where agents name the same
/// tool differently, and what it was called on, without the shell it was run in and with paths
/// in the task's directory from there.
fn tool_call(name: &str, detail: &str, cwd: &str) -> (String, String) {
    let verb = match name.to_ascii_lowercase().as_str() {
        "bash" | "powershell" | "shell" | "execute" => "Run",
        "read" => "Read",
        "edit" | "multiedit" => "Edit",
        "write" => "Write",
        "grep" | "glob" | "search" => "Search",
        "webfetch" | "fetch" => "Fetch",
        _ => name,
    };
    let detail = from_dir(&one_line(&unshelled(uncounted(detail))), cwd);
    (verb.to_string(), detail)
}

/// Text with the paths in it that start at `cwd` written from there. Only where a path starts:
/// with `cwd` at `/work`, `/backup/work/a` stays.
fn from_dir(text: &str, cwd: &str) -> String {
    if cwd.is_empty() {
        return text.to_string();
    }
    let mut out = String::new();
    let mut kept = 0;
    for (i, _) in text.match_indices(cwd) {
        let end = i + cwd.len();
        // What a path starts after in a command or a sentence.
        let starts = text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || "\"'`=(<>,;|&".contains(c));
        if i >= kept && starts && text[end..].starts_with(['/', '\\']) {
            out.push_str(&text[kept..i]);
            kept = end + 1;
        }
    }
    out.push_str(&text[kept..]);
    out
}

/// Blocks in `room` lines of a window `width` wide, the latest last: whole while they fit, then
/// the end of the one before. When the latest alone does not fit, its start, and how much more
/// there is and where; or of tool calls, the latest.
fn transcript(blocks: &[Block], width: usize, room: usize, cwd: &str) -> Vec<Vec<Seg>> {
    let mut shown: Vec<Vec<Vec<Seg>>> = Vec::new();
    let mut left = room;
    for (i, b) in blocks.iter().enumerate().rev() {
        let mut rows = b.rows(Some(width), cwd);
        let whole = rows.len();
        // A blank line between it and the one after it, unless that is tool calls.
        let next = blocks.get(i + 1);
        let gap = usize::from(next.is_some_and(|n| !matches!(n, Block::Tools(_))));
        if gap > 0 {
            rows.push(Vec::new());
        }
        if rows.len() <= left {
            left -= rows.len();
            shown.push(rows);
            continue;
        }
        // Of the latest tool calls, the latest are what the agent is doing.
        if next.is_none() && !matches!(b, Block::Tools(_)) {
            // How much is left out, and where all of it is, before any of it.
            let lead = |keep: usize| match keep {
                0 => format!("{:GUTTER$}{whole} line(s)", ""),
                _ => format!("{:GUTTER$}…{} more line(s)", "", whole - keep),
            };
            let file = b.file();
            let keep = left.saturating_sub(left_out(&lead(1), file, width).len());
            let note = left_out(&lead(keep), file, width);
            rows.truncate(keep);
            rows.extend(note);
            rows.truncate(left);
            shown.push(rows);
        } else if left > gap {
            // Its end, the first row marked as following rows left out above it.
            let mut rows = rows.split_off(rows.len() - left);
            match rows[0].first_mut() {
                Some(gutter) => {
                    let w = columns(&gutter.0);
                    *gutter = (format!("{:w$}", "…"), DIM);
                }
                None => rows[0].push(("…".into(), DIM)),
            }
            shown.push(rows);
        }
        break;
    }
    shown.into_iter().rev().flatten().collect()
}

/// A title with `hint` at its end, cut so that the hint fits a window `width` wide.
fn hinted(title: Vec<Seg>, hint: &str, width: Option<usize>) -> Vec<Seg> {
    // The last column stays empty.
    let mut room = width.map_or(usize::MAX, |w| w.saturating_sub(1 + columns(hint)));
    let mut out = Vec::new();
    for (text, color) in title {
        let (piece, cut) = fit(&clean(&text), room);
        room -= columns(&piece);
        out.push((piece, color));
        if cut {
            break;
        }
    }
    out.push((hint.to_string(), DIM));
    out
}

/// The lines painted, and no more than the window holds; without a window, without the spaces
/// they end in.
fn finish(lines: &[Vec<Seg>], size: Option<(usize, usize)>) -> Vec<String> {
    let width = size.map(|(w, _)| w);
    let mut out: Vec<String> = lines.iter().map(|l| paint(l, width)).collect();
    match size {
        Some((_, height)) => out.truncate(height),
        None => {
            for line in &mut out {
                line.truncate(line.trim_end().len());
            }
        }
    }
    out
}

/// A line of a list, with what decides whether it is shown when the window is too short.
struct Row {
    segs: Vec<Seg>,
    /// Lines of lower rank are shown first: see `rank`.
    rank: u8,
    /// When its task was spawned: of lines with the same rank, the later are shown first.
    spawned: u64,
    /// The lines it is shown with: its session's and its ancestors'.
    with: Vec<usize>,
    /// Its task's, for a task's line.
    id: Option<String>,
    /// Whether it is the chosen task's line, which is always shown.
    chosen: bool,
}

impl Row {
    fn new(segs: Vec<Seg>) -> Row {
        Row {
            segs,
            rank: 0,
            spawned: 0,
            with: Vec::new(),
            id: None,
            chosen: false,
        }
    }
}

/// How much a task matters to someone watching: what waits for them, then what is at work,
/// then what went wrong, then the rest.
fn rank(t: &Task, tail: &Tail) -> u8 {
    if waits(t, tail) {
        0
    } else if matches!(t.status, Status::Running | Status::Queued) {
        1
    } else if matches!(t.status, Status::Failed | Status::Interrupted) || t.detached {
        2
    } else {
        3
    }
}

/// As many rows as fit in `room`, in their order; when not all fit, the last line says how
/// many are left out.
fn choose(rows: Vec<Row>, room: usize) -> Vec<Vec<Seg>> {
    if rows.len() <= room {
        return rows.into_iter().map(|r| r.segs).collect();
    }
    let (mut out, left) = pick(rows, room.saturating_sub(1));
    if out.len() < room {
        out.push(vec![(format!("  …and {left} more task(s)"), DIM)]);
    }
    out
}

/// No more than `budget` rows, in their order, and how many tasks are left out. The chosen
/// task's line comes first, shown even past the budget, then the lowest ranks, the later
/// spawned of the same rank first. Rows are not chosen by when they last changed: those shown
/// would change every second.
fn pick(rows: Vec<Row>, budget: usize) -> (Vec<Vec<Seg>>, usize) {
    let mut order: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i].rank != WITH_TASKS)
        .collect();
    order.sort_by_key(|&i| {
        let r = &rows[i];
        (!r.chosen, r.rank, Reverse(r.spawned), Reverse(i))
    });
    let mut kept = vec![false; rows.len()];
    let mut used = 0;
    for i in order {
        let cost = usize::from(!kept[i]) + rows[i].with.iter().filter(|&&w| !kept[w]).count();
        if used + cost <= budget {
            used += cost;
            kept[i] = true;
            for &w in &rows[i].with {
                kept[w] = true;
            }
        } else if rows[i].chosen {
            // Alone, when the lines it goes with do not fit.
            used += 1;
            kept[i] = true;
        }
    }
    let left = rows
        .iter()
        .zip(&kept)
        .filter(|(r, k)| !**k && r.rank != WITH_TASKS)
        .count();
    let out = rows
        .into_iter()
        .zip(kept)
        .filter(|(_, k)| *k)
        .map(|(r, _)| r.segs)
        .collect();
    (out, left)
}

/// A task's cell in a list: its name, or its ID without one, indented by its depth.
fn name_cell(depth: usize, t: &Task) -> String {
    let name = clean(t.name.as_deref().unwrap_or(&t.id));
    format!("{}{}", "  ".repeat(depth), fit(&name, NAME).0)
}

/// Where a task's turn stands, in a few words.
fn meta(t: &Task, tail: &Tail, now: u64) -> String {
    let ago = |ms: u64| age(now.saturating_sub(ms));
    match t.status {
        Status::Running if tail.in_turn => format!(
            "turn {}, {}, {} tool call(s)",
            t.turns + 1,
            ago(tail.started_ms),
            tail.tool_calls
        ),
        Status::Running if failed_background(t, tail) => format!(
            "turn {}, {} ago; background work still runs",
            t.turns,
            ago(tail.ended_ms)
        ),
        Status::Running if tail.ended_ms > 0 => format!(
            "turn {} ended {} ago; background work still runs",
            t.turns,
            ago(tail.ended_ms)
        ),
        Status::Running => "starting".to_string(),
        Status::Queued => "about to start".to_string(),
        _ => {
            let mut done = format!("{} turn(s), last change {} ago", t.turns, ago(t.updated_ms));
            if !t.changed_files.is_empty() {
                done.push_str(&format!(", {} file(s) changed", t.changed_files.len()));
            }
            done
        }
    }
}

/// A line under a task's title in its view: what it waits for, or how it ended badly. Its
/// label, in the color of the state it goes with, tells which.
struct Detail {
    label: &'static str,
    color: &'static str,
    text: String,
}

impl Detail {
    fn row(&self) -> Vec<Seg> {
        vec![
            (format!("{:>w$}  ", self.label, w = LABEL - 2), self.color),
            (one_line(&self.text), ""),
        ]
    }
}

/// What a task waits for, or how it ended badly.
fn details(t: &Task, tail: &Tail) -> Vec<Detail> {
    let mut out = Vec::new();
    let line = |label, color, text: String| Detail { label, color, text };
    if t.status == Status::Running {
        for (id, summary) in &tail.approvals {
            out.push(line("needs", YELLOW, format!("approval {id}: {summary}")));
        }
    }
    for q in t.open_questions() {
        out.push(line("asks", YELLOW, format!("{}: {}", q.id, q.text)));
    }
    if let Some((label, text)) = stop(t, tail) {
        out.push(line(label, RED, text.into()));
    }
    out
}

/// How a stopped task ended badly, or a failed turn whose background work still runs.
fn stop<'a>(t: &Task, tail: &'a Tail) -> Option<(&'static str, &'a str)> {
    let (label, text) = tail.stop.as_ref()?;
    let stopped = !matches!(t.status, Status::Running | Status::Queued | Status::Idle);
    (stopped || t.detached || failed_background(t, tail)).then_some((*label, text.as_str()))
}

/// A running task whose latest turn failed while background work keeps its process alive.
fn failed_background(t: &Task, tail: &Tail) -> bool {
    t.status == Status::Running
        && !tail.in_turn
        && tail.ended_ms > 0
        && matches!(tail.stop, Some(("error", _)))
}

/// Whether a task waits for someone: for an answer, or for an approval.
fn waits(t: &Task, tail: &Tail) -> bool {
    t.status == Status::Waiting
        || t.status == Status::Running && !tail.approvals.is_empty()
        || t.open_questions().next().is_some()
}

/// What a task last said, for its line, on one line: its latest message, or a question it asks
/// since. A task whose messages are no longer in its events has the first line of its latest
/// result.
fn words(t: &Task, tail: &Tail) -> Option<String> {
    let asked = t.open_questions().max_by_key(|q| q.asked_ms);
    let text = match (&tail.words, asked) {
        (Some((said, at)), Some(q)) if *at > q.asked_ms => said.clone(),
        (_, Some(q)) => q.text.clone(),
        (Some((said, _)), None) => said.clone(),
        (None, None) => tail.results.get(&t.turns)?.0.lines.first()?.clone(),
    };
    // Its lines are joined by spaces: the daemon's marks between them would only clutter one.
    Some(one_line(&uncounted(&text).replace(" ↵ ", " ")))
}

/// A command without the shell its agent ran it in, as Codex reports one:
/// `"C:\…\pwsh.exe" -NoProfile -Command 'git status'` is `git status`. A command cut short
/// keeps what it has.
fn unshelled(command: &str) -> String {
    let whole = command.trim();
    let (shell, mut rest) = match whole.strip_prefix('"') {
        Some(quoted) => match quoted.split_once('"') {
            Some(split) => split,
            None => return whole.into(),
        },
        None => whole.split_once(' ').unwrap_or((whole, "")),
    };
    let name = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    if !["pwsh", "powershell", "bash", "sh", "zsh", "cmd"].contains(&name) {
        return whole.into();
    }
    // Its options, up to the one the command follows.
    loop {
        let (option, after) = rest.trim_start().split_once(' ').unwrap_or((rest, ""));
        rest = after.trim_start();
        let option = option.to_ascii_lowercase();
        if ["-command", "-c", "-lc", "/c"].contains(&option.as_str()) {
            break;
        }
        if rest.is_empty() || !option.starts_with(['-', '/']) {
            return whole.into();
        }
    }
    // The command without the quotes around it, and what they escaped.
    for (quote, escaped) in [('\'', "''"), ('"', "\\\"")] {
        if let Some(inner) = rest.strip_prefix(quote) {
            let inner = inner.strip_suffix(quote).unwrap_or(inner);
            return inner.replace(escaped, &quote.to_string());
        }
    }
    rest.into()
}

/// Text the daemon cut short, ending in `…` alone where it was cut, as a row cut to the window
/// does, instead of with how much was left out.
fn uncounted(text: &str) -> &str {
    const MARK: &str = "…(+";
    match text.rfind(MARK) {
        Some(i)
            if text
                .strip_suffix(" chars)")
                .and_then(|t| t.get(i + MARK.len()..))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            &text[..i + '…'.len_utf8()]
        }
        _ => text,
    }
}

/// Text on one line: its lines and runs of spaces joined by single spaces.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Like the daemon's durations, with days for tasks left for long.
fn age(ms: u64) -> String {
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    if ms < 2 * DAY_MS {
        return render::duration(ms);
    }
    format!("{}d{:02}h", ms / DAY_MS, ms % DAY_MS / (60 * 60 * 1000))
}

fn active(t: &Task) -> bool {
    matches!(t.status, Status::Queued | Status::Running | Status::Waiting)
}

/// A task's state in a word and its color: the color goes to what waits for someone and what
/// went wrong, and what is at work, so that the rest can be passed over.
fn state(t: &Task, tail: &Tail) -> (&'static str, &'static str) {
    match t.status {
        _ if t.detached => ("detached", RED),
        Status::Running if !tail.approvals.is_empty() => ("approval", YELLOW),
        Status::Running if failed_background(t, tail) => ("failed (bg)", RED),
        // The daemon leaves the mark on a task that stops while stalled.
        Status::Running if t.stalled => ("stalled", RED),
        Status::Queued => ("queued", DIM),
        Status::Running => ("running", GREEN),
        Status::Idle => ("idle", DIM),
        Status::Waiting => ("waiting", YELLOW),
        Status::Failed => ("failed", RED),
        Status::Interrupted => ("interrupted", RED),
        Status::Cancelled => ("cancelled", DIM),
    }
}

/// Detail header state: spells out background work in `meta` instead of abbreviating `bg`.
fn detail_state(t: &Task, tail: &Tail) -> (&'static str, &'static str) {
    if failed_background(t, tail) {
        ("failed", RED)
    } else {
        state(t, tail)
    }
}

/// The project a task working in `cwd` is part of: the directory of its Git repository, the
/// main one for a worktree, or else `cwd` itself. Its name, if it has one.
fn project(cwd: &Path) -> Option<String> {
    let name = |dir: &Path| Some(dir.file_name()?.to_string_lossy().into_owned());
    for dir in cwd.ancestors() {
        let git = dir.join(".git");
        if git.is_dir() {
            return name(dir);
        }
        let Ok(text) = fs::read_to_string(&git) else {
            continue;
        };
        // A worktree's `.git` names `<repository>/.git/worktrees/<name>`, or
        // `<repository>.git/worktrees/<name>` for a bare repository. Others, as a
        // submodule's, are projects of their own.
        let gitdir = text.lines().next().and_then(|l| l.strip_prefix("gitdir:"));
        let main = gitdir
            .map(|g| dir.join(g.trim()))
            .and_then(|g| Some(g.parent()?.to_path_buf()))
            .filter(|w| w.file_name().is_some_and(|n| n == "worktrees"))
            .and_then(|w| Some(w.parent()?.to_path_buf()));
        return match main {
            Some(git) if git.file_name().is_some_and(|n| n == ".git") => name(git.parent()?),
            Some(bare) => name(&bare).map(|n| n.strip_suffix(".git").unwrap_or(&n).to_string()),
            None => name(dir),
        };
    }
    name(cwd)
}

/// Who spawned a group of tasks: a host session, `user` (the person at a terminal, and any
/// agent that does not name its session), or a task already removed. A session's ID is cut to
/// `session_chars` characters.
fn caller_label(caller: &str, session_chars: usize) -> String {
    match caller.split_once(':') {
        _ if caller == "user" => "user: you at a terminal".into(),
        Some((host, session)) if host != "task" => {
            let session: String = session.chars().take(session_chars).collect();
            format!("{host} session {session}")
        }
        _ => caller.into(),
    }
}

/// The lines of a task text or a result, from the first with text to the last.
struct Text {
    lines: Vec<String>,
    /// The file's size when read.
    len: u64,
    /// Whether `READ_BYTES` held all of it.
    whole: bool,
}

/// A file's lines, or `None` without the file.
fn read_text(path: &Path) -> Option<Text> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(READ_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let mut lines: Vec<String> = String::from_utf8_lossy(&bytes)
        .lines()
        .map(|l| l.trim_end().to_string())
        .collect();
    let first = lines
        .iter()
        .position(|l| !l.is_empty())
        .unwrap_or(lines.len());
    lines.drain(..first);
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    Some(Text {
        lines,
        len,
        whole: bytes.len() as u64 >= len,
    })
}

impl Text {
    /// Its lines, and a last one that says so when they are not all of the file.
    fn shown(&self) -> Vec<String> {
        let mut lines = self.lines.clone();
        if !self.whole {
            lines.push("…".into());
        }
        lines
    }
}

/// Where a line of `chars` is broken into pieces of up to `room` columns: the range of each
/// piece. The spaces where it breaks are left out.
fn breaks(chars: &[char], room: usize) -> Vec<Range<usize>> {
    let room = room.max(2);
    let mut out = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (i, &c) in chars.iter().enumerate() {
        let w = char_columns(c);
        if used + w > room {
            if c == ' ' {
                out.push(start..i);
                start = i + 1;
                used = 0;
                continue;
            }
            match break_at(&chars[start..i], c) {
                Some(k) => {
                    let mut end = start + k;
                    while end > start && chars[end - 1] == ' ' {
                        end -= 1;
                    }
                    out.push(start..end);
                    start += k;
                }
                None => {
                    out.push(start..i);
                    start = i;
                }
            }
            used = chars[start..i].iter().map(|c| char_columns(*c)).sum();
        }
        used += w;
    }
    out.push(start..chars.len());
    out
}

/// The latest place in `piece` where a line may end, with `next` to follow: after a space, or
/// next to a wide character, as between Chinese characters, though not before closing
/// punctuation nor after opening punctuation.
fn break_at(piece: &[char], next: char) -> Option<usize> {
    let mut after = next;
    for (i, &before) in piece.iter().enumerate().rev() {
        let wide = char_columns(before) == 2 || char_columns(after) == 2;
        let held =
            "，。、；：？！）」』】》,.;:?!)".contains(after) || "（「『【《(".contains(before);
        if before == ' ' || wide && !held {
            return Some(i + 1);
        }
        after = before;
    }
    None
}

/// What a task's files tell beyond its `task.json`.
#[derive(Default)]
struct Tail {
    /// Bytes of `events.jsonl` read, up to the end of the last whole line.
    offset: u64,
    stamp: Option<FileStamp>,
    in_turn: bool,
    started_ms: u64,
    ended_ms: u64,
    tool_calls: u64,
    /// The agent's latest message in any turn.
    words: Option<(String, u64)>,
    /// What the agent said and did lately, oldest first.
    log: VecDeque<Logged>,
    /// The turn whose last message was the latest to be known, and that message's event
    /// sequence number.
    result_seq: Option<(u32, u64)>,
    /// Approval requests of the current turn without a decision, with their summaries.
    approvals: Vec<(String, String)>,
    /// How the last turn or the task ended badly: a label and the text.
    stop: Option<(&'static str, String)>,
    /// `prompt.md`, read once.
    prompt: Option<Text>,
    /// The message that began the first turn, and its file: the task text, with what was
    /// given before the turn began.
    first: Option<(Text, PathBuf)>,
    /// Results by turn: the latest, and those of the turns whose last messages are kept; and
    /// whether each is whole, read after its turn ended.
    results: BTreeMap<u32, (Text, bool)>,
    /// The turns the events tell ended.
    ended_turns: BTreeSet<u32>,
}

impl Tail {
    const fn empty() -> Tail {
        Tail {
            offset: 0,
            stamp: None,
            in_turn: false,
            started_ms: 0,
            ended_ms: 0,
            tool_calls: 0,
            words: None,
            log: VecDeque::new(),
            result_seq: None,
            approvals: Vec::new(),
            stop: None,
            prompt: None,
            first: None,
            results: BTreeMap::new(),
            ended_turns: BTreeSet::new(),
        }
    }

    fn refresh(&mut self, store: &Store, t: &Task, detail: bool) {
        self.read(&store.events_path(&t.id), |e| {
            if !detail {
                return None;
            }
            let path = store.message_path(&t.id, e.seq);
            Some((read_text(&path)?, path))
        });
        if detail && self.prompt.is_none() {
            self.prompt = read_text(&store.prompt_path(&t.id));
        }
        // The results of the turns whose last messages are kept, and the latest.
        let mut wanted: Vec<u32> = self
            .log
            .iter()
            .filter_map(|l| match l.what {
                What::Said { turn, .. } => turn,
                _ => None,
            })
            .collect();
        if !detail {
            wanted.clear();
        }
        if t.turns > 0 && (detail || self.words.is_none()) {
            wanted.push(t.turns);
        }
        wanted.sort_unstable();
        wanted.dedup();
        self.results.retain(|n, _| wanted.contains(n));
        // The daemon counts a turn before writing its result, and says the turn ended after:
        // till then the result may be missing or being written, even once a later turn has
        // begun, and it is read again when its size changes. Without the turn's end in the
        // events, as of a task from before they told it, it is never known whole.
        for n in wanted {
            let path = store.turn_path(&t.id, n);
            let ended = self.ended_turns.contains(&n);
            match self.results.get_mut(&n) {
                Some((_, true)) => {}
                Some((r, whole)) if fs::metadata(&path).is_ok_and(|m| m.len() == r.len) => {
                    *whole = ended
                }
                _ => match read_text(&path) {
                    Some(r) => drop(self.results.insert(n, (r, ended))),
                    None => drop(self.results.remove(&n)),
                },
            }
        }
    }

    /// Consume one complete record at a time, bounded by the size observed at open.
    fn read(&mut self, path: &Path, message: impl Fn(&Event) -> Option<(Text, PathBuf)>) {
        let Some(stamp) = FileStamp::of(path) else {
            return;
        };
        if self.stamp.as_ref() == Some(&stamp) {
            return;
        }
        let Ok(mut file) = File::open(path) else {
            return;
        };
        if self.stamp.as_ref().is_some_and(|old| {
            stamp.len < self.offset || stamp.len <= old.len || stamp.created != old.created
        }) {
            *self = Self::default();
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut reader = BufReader::new(file.take(stamp.len.saturating_sub(self.offset)));
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) if line.last() != Some(&b'\n') => break,
                Ok(n) => {
                    self.offset += n as u64;
                    if let Ok(e) = serde_json::from_slice::<Event>(&line) {
                        self.absorb(&e, || message(&e));
                    }
                }
                Err(_) => return,
            }
        }
        self.stamp = Some(stamp);
    }

    /// Follows the daemon's own account of turns in `Daemon::emit`. `message` reads the message
    /// the event tells the agent was given, and the file it is in.
    fn absorb(&mut self, e: &Event, message: impl FnOnce() -> Option<(Text, PathBuf)>) {
        let text = |k: &str| e.data.get(k).and_then(Value::as_str).unwrap_or("");
        let turn = || e.data.get("turn").and_then(Value::as_u64).map(|n| n as u32);
        match e.kind.as_str() {
            "turn_started" => {
                // The messages that wait for a turn begin this one, so they come under its line.
                let (queued, log) = std::mem::take(&mut self.log)
                    .into_iter()
                    .partition(|l| matches!(l.what, What::Given { queued: true, .. }));
                self.log = log;
                self.start(e.ts);
                self.approvals.clear();
                self.stop = None;
                let n = turn();
                if let Some(n) = n.filter(|n| *n > 1) {
                    self.log(e.seq, e.ts, What::Turn(n));
                }
                for l in queued {
                    if let What::Given { text, file, .. } = l.what {
                        let queued = false;
                        self.log(l.seq, e.ts, What::Given { text, file, queued });
                    }
                }
                match n {
                    Some(1) => self.first = message().filter(|(t, _)| !t.lines.is_empty()),
                    Some(_) => self.given(e.seq, e.ts, false, message),
                    None => {}
                }
            }
            "steered" => {
                let queued = e.data.get("queued") == Some(&Value::Bool(true));
                self.given(e.seq, e.ts, queued, message);
            }
            "turn_ended" => {
                // A turn not seen to begin, as one an agent began by itself unreported and
                // ended before it said or did anything, began just now.
                if !self.in_turn {
                    self.start(e.ts);
                }
                self.in_turn = false;
                self.ended_ms = e.ts;
                self.ended_turns.extend(turn());
                // Its last message, if said in it, is its result. One that is already a result
                // was said in a turn before, in the same millisecond as this began.
                let since = self.started_ms;
                let mut last = self.log.iter_mut().rev().take_while(|l| l.at >= since);
                if let Some(l) = last.find(|l| matches!(l.what, What::Said { .. }))
                    && let What::Said {
                        turn: of @ None, ..
                    } = &mut l.what
                {
                    *of = turn();
                    self.result_seq = turn().map(|n| (n, l.seq));
                }
                if e.data.get("ok") == Some(&Value::Bool(false)) {
                    self.stop = Some(("error", text("error").into()));
                } else {
                    self.stop = None;
                }
            }
            // A turn the agent started by itself that its adapter did not report begins with
            // what it says or does.
            "said" => {
                if !self.in_turn && self.ended_ms > 0 {
                    self.start(e.ts);
                }
                self.words = Some((text("text").into(), e.ts));
                let text = text("text").into();
                self.log(e.seq, e.ts, What::Said { text, turn: None });
            }
            "tool" => {
                if !self.in_turn {
                    self.start(e.ts);
                }
                self.tool_calls += 1;
                let (name, detail) = (text("name").into(), text("detail").into());
                self.log(
                    e.seq,
                    e.ts,
                    What::Tool {
                        id: text("id").into(),
                        name,
                        detail,
                    },
                );
            }
            "tool_updated" => {
                if !text("id").is_empty() {
                    for logged in self.log.iter_mut().rev() {
                        if let What::Tool { id, name, detail } = &mut logged.what
                            && id == text("id")
                        {
                            *name = text("name").into();
                            *detail = text("detail").into();
                            break;
                        }
                    }
                }
            }
            "approval_request" => self
                .approvals
                .push((text("id").into(), text("summary").into())),
            "approved" | "denied" | "withdrawn" => {
                self.approvals.retain(|(id, _)| id != text("id"))
            }
            "failed" => self.stop = Some(("error", text("error").into())),
            "cancelled" | "interrupted" | "detached" => {
                self.stop = Some(("why", text("reason").into()));
            }
            _ => {}
        }
    }

    /// A turn begins. The messages that waited for one begin it, though it be one the agent
    /// began by itself unreported, and wait no more.
    fn start(&mut self, at: u64) {
        self.in_turn = true;
        self.started_ms = at;
        self.tool_calls = 0;
        self.stop = None;
        for l in &mut self.log {
            if let What::Given { queued, .. } = &mut l.what {
                *queued = false;
            }
        }
    }

    /// A message given to the agent, unless it is not kept: given before the daemon kept
    /// them.
    fn given(
        &mut self,
        seq: u64,
        at: u64,
        queued: bool,
        message: impl FnOnce() -> Option<(Text, PathBuf)>,
    ) {
        if let Some((text, file)) = message().filter(|(t, _)| !t.lines.is_empty()) {
            self.log(seq, at, What::Given { text, file, queued });
        }
    }

    /// `seq` is that of the event the entry came from.
    fn log(&mut self, seq: u64, at: u64, what: What) {
        if self.log.len() == LOGGED {
            self.log.pop_front();
        }
        self.log.push_back(Logged { seq, at, what });
    }
}

/// What a task's agent said or did, or a turn it began, as its events tell.
struct Logged {
    /// The sequence number of the event it came from: a message waiting for a turn keeps it
    /// when the turn begins.
    seq: u64,
    at: u64,
    what: What,
}

enum What {
    /// A message, as the daemon recorded it: lines joined by ` ↵ `, and cut when long. `turn`
    /// is the turn it ended, for the last message of a turn: its result.
    Said { text: String, turn: Option<u32> },
    /// A tool call: the tool's name, and what it was called on as the agent's adapter tells it.
    Tool {
        id: String,
        name: String,
        detail: String,
    },
    /// The start of a turn after the first.
    Turn(u32),
    /// A message given to the agent after its first turn began: one that began a turn, or one
    /// sent into a turn. `file` has all of it. `queued` while it waits for a turn to begin
    /// with, having been sent while none ran.
    Given {
        text: Text,
        file: PathBuf,
        queued: bool,
    },
}

/// One line from its pieces. Given a width, it is cut to fit and colored, and a line whose
/// first piece is empty with the color `CHOSEN` is shown in reverse across the window.
fn paint(segs: &[Seg], width: Option<usize>) -> String {
    // The last column stays empty: writing there makes some terminals wrap.
    let mut room = width.map_or(usize::MAX, |w| w.saturating_sub(1));
    let chosen = width.is_some()
        && segs
            .first()
            .is_some_and(|(t, c)| t.is_empty() && *c == CHOSEN);
    let sgr = |color: &str| match (chosen, color) {
        (false, "") => None,
        (false, c) => Some(c.to_string()),
        (true, "") => Some(CHOSEN.to_string()),
        (true, c) => Some(format!("{c};{CHOSEN}")),
    };
    let mut line = String::new();
    for (text, color) in segs {
        let (piece, cut) = fit(&clean(text), room);
        room -= columns(&piece);
        match sgr(color) {
            Some(sgr) if width.is_some() && !piece.is_empty() => {
                line.push_str(&format!("\x1b[{sgr}m{piece}\x1b[0m"));
            }
            _ => line.push_str(&piece),
        }
        if cut {
            break;
        }
    }
    if chosen && room > 0 {
        line.push_str(&format!("\x1b[{CHOSEN}m{}\x1b[0m", " ".repeat(room)));
    }
    line
}

/// Agent text on one line, without control characters that could move the cursor or change
/// the terminal.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => '↵',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

/// The text cut to `room` columns, ending in `…` when something was left out.
fn fit(text: &str, room: usize) -> (String, bool) {
    if columns(text) <= room {
        return (text.to_string(), false);
    }
    let mut used = 0;
    let mut kept = String::new();
    for c in text.chars() {
        let w = char_columns(c);
        if used + w + 1 > room {
            break;
        }
        used += w;
        kept.push(c);
    }
    if room > 0 {
        kept.push('…');
    }
    (kept, true)
}

fn pad(text: &str, width: usize) -> String {
    let (mut s, _) = fit(text, width);
    s.push_str(&" ".repeat(width.saturating_sub(columns(&s))));
    s
}

fn columns(s: &str) -> usize {
    s.chars().map(char_columns).sum()
}

/// Two columns for East Asian wide and fullwidth characters, and for emoji and symbol blocks
/// where most are: counting a narrow one as wide only leaves its line a column short.
fn char_columns(c: char) -> usize {
    match c as u32 {
        0x1100..=0x115F
        | 0x231A..=0x23FF
        | 0x25FD..=0x27BF
        | 0x2B1B..=0x2B55
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F000..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    const NOW: u64 = 100_000_000;
    /// A command as Codex reports it on Windows.
    const PWSH: &str = "\"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -NoProfile -Command \
                        'git status  --short; echo ''done'''";
    const HOUR: u64 = 60 * 60 * 1000;

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn home() -> Home {
        let path = std::env::temp_dir().join(format!("axiopera-top-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Home(path)
    }

    fn task(id: &str, parent: &str, status: &str, at: u64, more: Value) -> Task {
        // Use an unnamed root. In a linked worktree, "." inherits the main repository's name.
        let mut fields = json!({
            "id": id, "parent": parent, "agent": "codex", "tier": "work", "cwd": std::path::MAIN_SEPARATOR_STR,
            "status": status, "turns": 1, "delivered": 0, "changed_files": [],
            "stalled": false, "detached": false, "created_ms": at, "updated_ms": at,
        });
        fields
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        serde_json::from_value(fields).unwrap()
    }

    fn event(seq: u64, ago_ms: u64, task: &str, kind: &str, data: Value) -> Event {
        Event {
            seq,
            ts: NOW - ago_ms,
            task: task.into(),
            kind: kind.into(),
            data: data.as_object().unwrap().clone(),
        }
    }

    fn line_of<'a>(frame: &'a [String], start: &str) -> &'a str {
        frame
            .iter()
            .find(|l| l.trim_start().starts_with(start))
            .unwrap_or_else(|| panic!("no line starting {start:?} in {frame:#?}"))
    }

    /// A task's line split into its cells: its name, its state and what it last said.
    fn cells<'a>(frame: &'a [String], name: &str) -> Vec<&'a str> {
        line_of(frame, &format!("{name} "))
            .split("  ")
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect()
    }

    fn indent(line: &str) -> usize {
        line.len() - line.trim_start().len()
    }

    #[test]
    fn cancelled_questions_remain_visible_for_reply() {
        let t = task(
            "tc",
            "user",
            "cancelled",
            NOW,
            json!({"questions": [
                {"id": "q1", "text": "Which port?", "answer": null, "asked_ms": NOW}
            ]}),
        );
        let tail = Tail::default();
        assert!(waits(&t, &tail));
        assert_eq!(words(&t, &tail).as_deref(), Some("Which port?"));
        assert!(
            details(&t, &tail)
                .iter()
                .any(|d| d.label == "asks" && d.text == "q1: Which port?")
        );
    }

    #[test]
    fn each_task_is_one_line_of_its_name_id_state_and_words() {
        let h = home();
        let store = Store::new(&h.0);
        for (t, prompt) in [
            (
                task(
                    "t1",
                    "claude:s1234567890",
                    "running",
                    NOW - 600_000,
                    json!({"name": "审查"}),
                ),
                Some("\nReview the parser.\n\nReport findings."),
            ),
            (
                task("t2", "task:t1", "idle", NOW - 500_000, json!({})),
                Some("Run the tests."),
            ),
            // Spawned by a native sub-agent inside t1: still under t1.
            (
                task(
                    "t3",
                    "task:t1/claude:native",
                    "waiting",
                    NOW - 400_000,
                    json!({"questions": [
                        {"id": "q1", "text": "Which\nport?", "answer": null, "asked_ms": NOW - 9_000}
                    ]}),
                ),
                None,
            ),
            (task("t4", "user", "idle", NOW - 2 * HOUR, json!({})), None),
            // Old, but its sub-task is queued.
            (task("t5", "user", "idle", NOW - 3 * HOUR, json!({})), None),
            (
                task("t6", "task:t5", "queued", NOW - 1_000, json!({})),
                Some("Check the adapter.\nThen report."),
            ),
            (task("t7", "user", "failed", NOW - 1_000, json!({})), None),
        ] {
            if let Some(text) = prompt {
                store.save_prompt(&t.id, text).unwrap();
            }
            store.save(&t).unwrap();
        }
        store
            .save_turn("t2", 1, "\n\nAll tests pass.\nDetails.\n")
            .unwrap();
        for e in [
            event(1, 120_000, "t1", "turn_started", json!({"turn": 2})),
            event(
                2,
                61_000,
                "t1",
                "said",
                json!({"text": "Running\n\nthe  tests."}),
            ),
            event(
                3,
                60_000,
                "t1",
                "tool",
                json!({"name": "Bash", "detail": "cargo test"}),
            ),
            event(
                4,
                30_000,
                "t1",
                "approval_request",
                json!({"id": "r1", "summary": "push"}),
            ),
            event(
                5,
                5_000,
                "t1",
                "tool",
                json!({"name": "Read", "detail": "src/x.rs"}),
            ),
            event(
                6,
                2_000,
                "t7",
                "failed",
                json!({"error": "429 rate limited"}),
            ),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let frame = view.frame(NOW, None, None);
        let text = frame.join("\n");
        assert!(
            frame[0].starts_with(
                "axiopera top  1 running, 1 waiting, 1 queued, 1 approval(s)  1 older hidden (--all)"
            ),
            "{text}"
        );
        assert_eq!(frame[1..3], ["", "user: you at a terminal"]);
        // With tasks of two sessions, a line for each, its ID cut to tell them apart.
        assert!(text.contains("\nclaude session s1234567\n"), "{text}");
        assert!(text.contains("\nuser: you at a terminal\n"), "{text}");
        assert!(!text.contains("t4 "), "{text}");

        // Its ID beside its name, then what it last said, on one line, past the tool calls
        // after it; its state tells that it waits for an approval.
        assert_eq!(
            cells(&frame, "审查"),
            ["审查", "t1", "approval", "Running the tests."],
            "{text}"
        );
        for child in ["t2", "t3"] {
            assert_eq!(
                indent(line_of(&frame, &format!("{child} "))),
                indent(line_of(&frame, "审查 ")) + 2,
                "{text}"
            );
        }
        // Without a message in its events, the first line of its result.
        assert_eq!(cells(&frame, "t2"), ["t2", "idle", "All tests pass."]);
        // A question is what it said last.
        assert_eq!(cells(&frame, "t3"), ["t3", "waiting", "Which port?"]);
        assert_eq!(cells(&frame, "t5"), ["t5", "idle"]);
        assert!(indent(line_of(&frame, "t6 ")) > indent(line_of(&frame, "t5 ")));
        // Before it says anything, its state alone; how it failed is left to its view.
        assert_eq!(cells(&frame, "t6"), ["t6", "queued"]);
        assert_eq!(cells(&frame, "t7"), ["t7", "failed"]);

        // A line still being written is left for the next refresh.
        let more = serde_json::to_string(&event(
            7,
            1_000,
            "t1",
            "said",
            json!({"text": "Editing ↵  ↵ a.rs…(+12 chars)"}),
        ))
        .unwrap();
        let (head, rest) = more.split_at(20);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(store.events_path("t1"))
            .unwrap();
        f.write_all(head.as_bytes()).unwrap();
        view.refresh();
        assert_eq!(
            cells(&view.frame(NOW, None, None), "审查")[3],
            "Running the tests."
        );
        f.write_all(format!("{rest}\n").as_bytes()).unwrap();
        drop(f);
        store
            .append(&event(
                8,
                500,
                "t1",
                "approved",
                json!({"id": "r1", "by": "user"}),
            ))
            .unwrap();
        view.refresh();
        assert_eq!(
            cells(&view.frame(NOW, None, None), "审查")[2..],
            ["running", "Editing a.rs…"]
        );

        // Nothing the daemon delivers was changed.
        for t in store.load_all() {
            assert_eq!(t.delivered, 0);
        }
        assert!(!h.0.join("ledger.json").exists() && !h.0.join("daemon").exists());

        let mut everything = View::new(&h.0, true);
        everything.refresh();
        assert!(
            everything
                .frame(NOW, None, None)
                .iter()
                .any(|l| l.contains("t4 "))
        );
    }

    #[test]
    fn one_task_in_detail() {
        let h = home();
        let store = Store::new(&h.0);
        let mut t1 = task(
            "t1",
            "claude:s1",
            "idle",
            NOW - 600_000,
            json!({"name": "review", "cwd": "/w"}),
        );
        t1.turns = 2;
        store
            .save_prompt("t1", "Review the parser.\nReport findings.")
            .unwrap();
        store.save(&t1).unwrap();
        store
            .save_turn(
                "t1",
                2,
                "No bugs.\n\n- checked the reader\n- and the writer\n",
            )
            .unwrap();
        store
            .save(&task(
                "t2",
                "task:t1",
                "running",
                NOW - 60_000,
                json!({"name": "tests"}),
            ))
            .unwrap();
        store
            .save(&task("t3", "user", "idle", NOW, json!({"name": "tests"})))
            .unwrap();
        store.save_turn("t1", 1, "Read it.\nAll of it.").unwrap();
        for e in [
            event(
                0,
                55_000,
                "t1",
                "said",
                json!({"text": "Read it. ↵ All…(+6 chars)"}),
            ),
            event(
                0,
                55_000,
                "t1",
                "turn_ended",
                json!({"turn": 1, "ok": true}),
            ),
            event(1, 50_000, "t1", "turn_started", json!({"turn": 2})),
            event(
                2,
                40_000,
                "t1",
                "said",
                json!({"text": "Checking the reader."}),
            ),
            event(
                3,
                30_000,
                "t1",
                "tool",
                json!({"name": "Read", "detail": "/w/src/reader.rs"}),
            ),
            event(
                3,
                30_000,
                "t1",
                "tool",
                json!({"name": "shell", "detail": PWSH}),
            ),
            // The daemon keeps a message on one line, and cut when long.
            event(
                4,
                20_000,
                "t1",
                "said",
                json!({"text": "No bugs. ↵ - checked the reader…(+19 chars)"}),
            ),
            event(
                5,
                20_000,
                "t1",
                "turn_ended",
                json!({"turn": 2, "ok": true}),
            ),
            event(6, 10_000, "t2", "said", json!({"text": "Running them."})),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        assert_eq!(view.find("review").unwrap(), "t1");
        assert_eq!(view.find("t3").unwrap(), "t3");
        assert_eq!(view.find("nope").unwrap_err().to_string(), "no task nope");
        assert_eq!(
            view.find("tests").unwrap_err().to_string(),
            "2 tasks are named tests; give one of their IDs: t2, t3"
        );

        // A title, then what it was given and what its agent said and did, without its
        // sub-tasks': each turn's last message whole from its result, and its tool calls under
        // what was said before them, a command without its shell and a path from the task's
        // directory.
        let frame = view.task_frame("t1", NOW, None, false);
        let text = frame.join("\n");
        assert_eq!(
            frame,
            [
                "review  t1 codex/work  idle  2 turn(s), last change 10m00s ago",
                "",
                "› Review the parser.",
                "  Report findings.",
                "",
                "• Read it.",
                "  All of it.",
                "",
                "── turn 2, 50s ago",
                "",
                "• Checking the reader.",
                "  └ Read src/reader.rs",
                "    Run git status --short; echo 'done'",
                "",
                "• No bugs.",
                "",
                "  • checked the reader",
                "  • and the writer",
            ],
            "{text}"
        );
        // With keys, how to go back.
        assert!(view.task_frame("t1", NOW, None, true)[0].ends_with(" ago  Esc back"));

        // Fitted to the window, the latest messages whole, and the end of what came before,
        // marked as following what is left out.
        let fitted: Vec<String> = view
            .task_frame("t1", NOW, Some((60, 7)), false)
            .iter()
            .map(|l| strip_sgr(l))
            .collect();
        assert_eq!(fitted[2..], frame[13..], "{fitted:#?}");
        assert_eq!(fitted[1], "…   Run git status --short; echo 'done'");
        // With room for all, a blank line under the title.
        let roomy = view.task_frame("t1", NOW, Some((60, 20)), false);
        assert_eq!(roomy.len(), frame.len(), "{roomy:#?}");
        // When the latest alone does not fit, its start, and how much more there is and where.
        let short: Vec<String> = view
            .task_frame("t1", NOW, Some((60, 3)), false)
            .iter()
            .map(|l| strip_sgr(l))
            .collect();
        // With no room for both, where all of it is before any of it.
        let path = store.turn_path("t1", 2).display().to_string();
        assert_eq!(short[1], "  4 line(s); all in:", "{short:#?}");
        assert!(path.starts_with(short[2].trim_start()), "{short:#?}");
        assert!(short.iter().all(|l| columns(l) <= 59), "{short:#?}");

        std::fs::remove_dir_all(h.0.join("tasks").join("t1")).unwrap();
        view.refresh();
        assert_eq!(
            view.task_frame("t1", NOW, None, false),
            ["t1 is gone: it was removed, by gc or by hand"]
        );
        assert_eq!(
            view.task_frame("t1", NOW, None, true),
            ["t1 is gone: it was removed, by gc or by hand  Esc back"]
        );
    }

    #[test]
    fn a_task_title_drops_the_model_before_the_state() {
        let h = home();
        let more = json!({"name": "review", "actual_model": "gpt-6", "actual_effort": "high"});
        Store::new(&h.0)
            .save(&task("t1", "user", "idle", NOW, more))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut title = |width| strip_sgr(&view.task_frame("t1", NOW, Some((width, 5)), true)[0]);
        assert!(title(80).starts_with("review  t1 codex/work gpt-6 high  idle  1 turn(s)"));
        // "review  t1 codex/work gpt-6 high  idle" fills 38 columns; with the hint and the
        // empty last column, 49 hold it.
        assert!(title(49).starts_with("review  t1 codex/work gpt-6 high  idle  Esc back"));
        assert!(title(48).starts_with("review  t1 codex/work  idle"));
        assert!(title(30).starts_with("review  t1  idle"));
        assert_eq!(title(15), "idle  Esc back");
        let tiny = view.task_frame("t1", NOW, Some((13, 5)), true);
        assert!(strip_sgr(&tiny[0]).contains("idle"));
        assert_eq!(strip_sgr(&tiny[1]), "Esc back");
    }

    #[test]
    fn a_long_wide_name_leaves_room_for_approval() {
        let h = home();
        let store = Store::new(&h.0);
        let id = "t123456";
        let more =
            json!({"name":"检查任务名称很长的工作目录和配置", "agent":"opencode", "tier":"full"});
        store.save(&task(id, "user", "running", NOW, more)).unwrap();
        store
            .append(&event(
                1,
                0,
                id,
                "approval_request",
                json!({"id":"r1","summary":"write sample.txt"}),
            ))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let title = strip_sgr(&view.task_frame(id, NOW, Some((40, 6)), true)[0]);
        assert!(
            title.contains("…  approval") && title.ends_with("  Esc back"),
            "{title}"
        );
        assert!(columns(&title) < 40);
    }

    #[test]
    fn turns_follow_the_daemon_account() {
        let h = home();
        let store = Store::new(&h.0);
        let save = |turns: u32| {
            store
                .save(&task(
                    "t1",
                    "codex:s",
                    "running",
                    NOW,
                    json!({"turns": turns}),
                ))
                .unwrap()
        };
        save(0);
        let mut view = View::new(&h.0, false);
        let mut state = |e: Event| {
            store.append(&e).unwrap();
            view.refresh();
            view.load_list(NOW);
            let t = &view.tasks["t1"];
            let tail = view.tail("t1");
            let lines: Vec<String> = details(t, tail)
                .iter()
                .map(|d| format!("{} {}", d.label, d.text))
                .collect();
            (
                meta(t, tail, NOW),
                lines,
                words(t, tail).unwrap_or_default(),
            )
        };
        assert_eq!(
            state(event(1, 9_000, "t1", "turn_started", json!({"turn": 1}))),
            (
                "turn 1, 9s, 0 tool call(s)".to_string(),
                vec![],
                String::new()
            )
        );
        let waits = state(event(
            2,
            8_000,
            "t1",
            "approval_request",
            json!({"id": "r9", "summary": "push"}),
        ));
        assert_eq!(waits.1, ["needs approval r9: push"]);
        state(event(3, 7_000, "t1", "denied", json!({"id": "r9"})));
        assert_eq!(
            state(event(4, 7_000, "t1", "said", json!({"text": "Done."}))),
            (
                "turn 1, 9s, 0 tool call(s)".to_string(),
                vec![],
                "Done.".to_string()
            )
        );
        // The process stays for background work, which may start a turn of its own.
        save(1);
        assert_eq!(
            state(event(
                5,
                6_000,
                "t1",
                "turn_ended",
                json!({"turn": 1, "ok": true})
            ))
            .0,
            "turn 1 ended 6s ago; background work still runs"
        );
        // Words start it as well as a tool call, and are not lost to the call that follows.
        state(event(
            6,
            3_000,
            "t1",
            "said",
            json!({"text": "The build finished."}),
        ));
        assert_eq!(
            state(event(
                7,
                2_000,
                "t1",
                "tool",
                json!({"name": "monitor", "detail": ""})
            )),
            (
                "turn 2, 3s, 1 tool call(s)".to_string(),
                vec![],
                "The build finished.".to_string()
            )
        );
        // What it said stays over the tool calls after it.
        let next = state(event(
            8,
            1_500,
            "t1",
            "tool",
            json!({"name": "Read", "detail": "x"}),
        ));
        assert_eq!(next.2, "The build finished.");
        // A failed turn whose background work keeps the task running surfaces its failure until
        // the next turn begins.
        save(2);
        let failed = state(event(
            9,
            1_000,
            "t1",
            "turn_ended",
            json!({"turn": 2, "ok": false, "error": "boom"}),
        ));
        assert_eq!(failed.0, "turn 2, 1s ago; background work still runs");
        assert_eq!(failed.1, ["error boom"]);
        // Its line keeps what was said in the last turn until the agent says more, and the next
        // turn clears the previous failure.
        state(event(10, 900, "t1", "turn_started", json!({"turn": 3})));
        let (_, lines, text) = state(event(
            11,
            800,
            "t1",
            "tool",
            json!({"name": "Read", "detail": "y"}),
        ));
        assert_eq!((lines.len(), &text[..]), (0, "The build finished."));
        store
            .save(&task("t1", "codex:s", "failed", NOW, json!({"turns": 3})))
            .unwrap();
        store
            .append(&event(
                12,
                700,
                "t1",
                "turn_ended",
                json!({"turn": 3, "ok": false, "error": "boom"}),
            ))
            .unwrap();
        view.refresh();
        view.load_list(NOW);
        let t = &view.tasks["t1"];
        assert_eq!(details(t, view.tail("t1"))[0].text, "boom");
        // The last message of each turn, said in it, is its result.
        let turns: Vec<_> = view
            .tail("t1")
            .log
            .iter()
            .filter_map(|l| match &l.what {
                What::Said { text, turn } => Some((text.as_str(), *turn)),
                _ => None,
            })
            .collect();
        assert_eq!(
            turns,
            [("Done.", Some(1)), ("The build finished.", Some(2))]
        );
    }

    #[test]
    fn failed_turn_with_background_work_distinguishes_list_and_detail() {
        let h = home();
        let store = Store::new(&h.0);
        store
            .save(&task(
                "t1",
                "claude:s1",
                "running",
                NOW - 59_000,
                json!({"name": "web", "turns": 1, "stalled": true}),
            ))
            .unwrap();
        store.save_prompt("t1", "Run checks.").unwrap();
        for ev in [
            event(1, 70_000, "t1", "turn_started", json!({"turn": 1})),
            event(2, 59_000, "t1", "said", json!({"text": "API Error: 429"})),
            event(
                3,
                59_000,
                "t1",
                "turn_ended",
                json!({"turn": 1, "ok": false, "error": "API Error: 429"}),
            ),
        ] {
            store.append(&ev).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let list = view.frame(NOW, None, None).join("\n");
        assert!(list.contains("failed (bg)"), "{list}");
        let detail = view.task_frame("t1", NOW, None, false);
        assert!(
            detail[0].contains("failed  turn 1, 59s ago; background work still runs"),
            "{detail:?}"
        );
        assert!(!detail[0].contains("bg"), "{detail:?}");
        assert!(
            detail
                .iter()
                .any(|line| line.contains("error") && line.contains("API Error: 429")),
            "{detail:?}"
        );
        // Implicitly waking for a follow-up turn clears the previous failure.
        store
            .append(&event(
                4,
                10_000,
                "t1",
                "said",
                json!({"text": "Background finished."}),
            ))
            .unwrap();
        view.refresh();
        let list = view.frame(NOW, None, None).join("\n");
        assert!(!list.contains("failed (bg)"), "{list}");
    }

    #[test]
    fn a_fitted_frame_stays_inside_the_window() {
        let h = home();
        let store = Store::new(&h.0);
        for i in 0..30 {
            store
                .save(&task(
                    &format!("t{i:02}"),
                    "codex:s",
                    "running",
                    NOW,
                    json!({}),
                ))
                .unwrap();
        }
        // Agent text that would move the cursor and clear the screen.
        let detail = "printf '\x1b[2J\x1b[H'\r\nrm -rf build";
        store
            .append(&event(0, 2_000, "t00", "turn_started", json!({"turn": 1})))
            .unwrap();
        store
            .append(&event(1, 1_000, "t00", "said", json!({"text": detail})))
            .unwrap();
        // Tool calls after it are left to the task's view.
        for i in 2..10 {
            store
                .append(&event(
                    i,
                    1_000,
                    "t00",
                    "tool",
                    json!({"name": "Bash", "detail": "cargo build"}),
                ))
                .unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let frame = view.frame(NOW, Some((40, 12)), None);
        assert_eq!(frame.len(), 12, "{frame:#?}");
        let plain: Vec<String> = frame.iter().map(|l| strip_sgr(l)).collect();
        // A single session still has a heading. The latest tasks fill the window.
        assert_eq!(plain[2], "codex session s");
        assert!(plain[3].starts_with("  t22 "), "{plain:#?}");
        assert_eq!(plain[11], "  …and 22 more task(s)", "{plain:#?}");
        for (line, plain) in frame.iter().zip(&plain) {
            assert!(!plain.contains('\x1b'), "{line:?}");
            assert!(columns(plain) <= 39, "{plain:?}");
        }
        // What it said shows on one line, without its control characters.
        let all = view.frame(NOW, Some((100, 40)), None);
        let t00 = line_of(&all, "t00 ");
        assert!(
            t00.ends_with("\x1b[0m  printf ' [2J [H' rm -rf build"),
            "{t00:?}"
        );

        // A task's work does not change which tasks are shown.
        store
            .append(&event(10, 0, "t00", "said", json!({"text": "Building."})))
            .unwrap();
        view.refresh();
        assert_eq!(view.frame(NOW, Some((40, 12)), None), frame);
    }

    fn strip_sgr(line: &str) -> String {
        let mut out = String::new();
        let mut rest = line;
        while let Some(start) = rest.find("\x1b[") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            match after.find(|c: char| !c.is_ascii_digit() && c != ';') {
                Some(end) if after[end..].starts_with('m') => rest = &after[end + 1..],
                _ => {
                    out.push_str(&rest[start..]);
                    return out;
                }
            }
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(fit("审查任务", 5), ("审查…".to_string(), true));
        assert_eq!(fit("审查", 4), ("审查".to_string(), false));
        assert_eq!(pad("审", 4), "审  ");
        assert_eq!(fit("abc", 0), (String::new(), true));
        assert_eq!(columns("🚀⏳✅"), 6);
    }

    #[test]
    fn ages_past_two_days_count_days() {
        assert_eq!(age(47 * HOUR + 60_000), "47h01m");
        assert_eq!(age(435 * HOUR + 54 * 60_000), "18d03h");
    }

    #[test]
    fn the_daemon_can_write_while_top_holds_the_files_open() {
        let h = home();
        let store = Store::new(&h.0);
        let t = task("t1", "user", "running", NOW, json!({}));
        store.save_prompt("t1", "x").unwrap();
        store.save(&t).unwrap();
        store
            .append(&event(1, 0, "t1", "spawned", json!({})))
            .unwrap();
        let _task = File::open(h.0.join("tasks").join("t1").join("task.json")).unwrap();
        let _events = File::open(store.events_path("t1")).unwrap();
        let _prompt = File::open(store.prompt_path("t1")).unwrap();
        // Replacing task.json and appending events must not fail on Windows either.
        store.save(&t).unwrap();
        store
            .append(&event(2, 0, "t1", "turn_started", json!({"turn": 1})))
            .unwrap();
    }

    #[test]
    fn a_task_that_cannot_be_read_for_a_moment_keeps_its_line() {
        let h = home();
        let store = Store::new(&h.0);
        store
            .save(&task("t1", "user", "running", NOW, json!({})))
            .unwrap();
        store
            .save(&task("t2", "user", "idle", NOW, json!({})))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let before = view.frame(NOW, None, None);
        std::fs::write(h.0.join("tasks").join("t1").join("task.json"), "{").unwrap();
        view.refresh();
        assert_eq!(view.frame(NOW, None, None), before);
        store.remove("t1").unwrap();
        view.refresh();
        let after = view.frame(NOW, None, None).join("\n");
        assert!(!after.contains("t1 ") && after.contains("t2 "), "{after}");
    }

    #[test]
    fn a_short_window_keeps_what_waits_for_someone_and_what_works() {
        let h = home();
        let store = Store::new(&h.0);
        // Recent idle tasks follow the active task trees.
        for i in 0..8 {
            let id = format!("t{i}");
            store
                .save(&task(&id, "user", "idle", NOW - 50_000 + i, json!({})))
                .unwrap();
            store.save_turn(&id, 1, "Done.").unwrap();
        }
        store
            .save(&task("tp", "user", "idle", NOW - 40_000, json!({})))
            .unwrap();
        store
            .save(&task("tr", "task:tp", "running", NOW - 30_000, json!({})))
            .unwrap();
        store
            .save(&task(
                "tw",
                "codex:s",
                "waiting",
                NOW - 20_000,
                json!({"questions": [
                    {"id": "q1", "text": "Which port?", "answer": null, "asked_ms": NOW - 9_000}
                ]}),
            ))
            .unwrap();
        for e in [
            event(1, 9_000, "tr", "turn_started", json!({"turn": 1})),
            event(2, 8_000, "tr", "said", json!({"text": "Pushing."})),
            event(
                3,
                7_000,
                "tr",
                "approval_request",
                json!({"id": "r1", "summary": "push"}),
            ),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        // 8 lines for the 13 of the list.
        let frame = view.frame(NOW, Some((100, 10)), None);
        let plain: Vec<String> = frame.iter().map(|l| strip_sgr(l)).collect();
        let text = plain.join("\n");
        assert_eq!(plain.len(), 10, "{text}");
        assert_eq!(cells(&plain, "tw"), ["tw", "waiting", "Which port?"]);
        assert_eq!(cells(&plain, "tr"), ["tr", "approval", "Pushing."]);
        // A sub-task is shown under its parent, and its session's line with them.
        assert!(text.contains("\n  tp "), "{text}");
        assert!(text.contains("\ncodex session s\n"), "{text}");
        // The latest of the rest fill what is left.
        assert!(
            text.contains("\n  t6 ") && !text.contains("\n  t5 "),
            "{text}"
        );
        assert_eq!(plain[9], "  …and 6 more task(s)", "{text}");
        // Recent sessions and siblings come first; sub-tasks stay under parents.
        let at = |s: &str| text.find(s).unwrap();
        assert!(at("\n  tp ") < at("\n    tr ") && at("\n    tr ") < at("\n  t7 "));
        assert!(at("codex session s") < at("\n    tr "), "{text}");
        // Only the color tells what waits for someone and what works.
        assert!(line_of(&frame, "tw ").contains("\x1b[33mwaiting"));
        assert!(line_of(&frame, "tr ").contains("\x1b[33mapproval"));
        assert!(line_of(&frame, "t7 ").contains("\x1b[2midle"));

        // A hidden task that changes is not brought in for it, and a longer state of its own
        // does not move the cells of the others.
        store
            .append(&event(4, 0, "t0", "said", json!({"text": "Late words."})))
            .unwrap();
        view.refresh();
        assert_eq!(view.frame(NOW, Some((100, 10)), None), frame);
        store
            .save(&task(
                "t0",
                "user",
                "cancelled",
                NOW - 50_000,
                json!({"stalled": true}),
            ))
            .unwrap();
        view.refresh();
        assert_eq!(view.frame(NOW, Some((100, 10)), None), frame);
        // The daemon may leave the stalled mark on a task that stopped.
        view.load_list(NOW);
        assert_eq!(state(&view.tasks["t0"], view.tail("t0")).0, "cancelled");
    }

    #[test]
    fn messages_given_after_the_task_show_where_they_were_given() {
        let h = home();
        let store = Store::new(&h.0);
        let mut t1 = task(
            "t1",
            "claude:s1",
            "running",
            NOW - 600_000,
            json!({"name": "review"}),
        );
        t1.turns = 5;
        store.save_prompt("t1", "Review the parser.").unwrap();
        store.save(&t1).unwrap();
        store
            .save_turn("t1", 4, "Reader checked.\nAll fine.")
            .unwrap();
        // More was given before the first turn began. Turn 2 began before the daemon kept
        // messages. Turn 3 the agent began with a message sent while it was at work in the
        // background. Turns 4 and 5 it began likewise, unreported, as Claude does, and turn 5
        // failed before it said anything. Turn 6 began with a message of its own, and one was
        // sent into it.
        let given = [
            (0, "Review the parser.\n\nAlso the lexer."),
            (6, "Check the writer too."),
            (10, "Now the tests.\nAll of them."),
            (12, "Skip the fixtures."),
            (13, "And the reader."),
            (16, "Try once more."),
        ];
        for (seq, text) in given {
            store.save_message("t1", seq, text).unwrap();
        }
        for e in [
            event(
                0,
                95_000,
                "t1",
                "turn_started",
                json!({"turn": 1, "chars": 36}),
            ),
            event(1, 90_000, "t1", "said", json!({"text": "Read it."})),
            event(
                2,
                90_000,
                "t1",
                "turn_ended",
                json!({"turn": 1, "ok": true}),
            ),
            event(3, 55_000, "t1", "turn_started", json!({"turn": 2})),
            event(4, 50_000, "t1", "said", json!({"text": "Read it again."})),
            event(
                5,
                50_000,
                "t1",
                "turn_ended",
                json!({"turn": 2, "ok": true}),
            ),
            event(6, 45_000, "t1", "steered", json!({"queued": true})),
            event(7, 40_000, "t1", "turn_started", json!({"turn": 3})),
            event(8, 35_000, "t1", "said", json!({"text": "Writer checked."})),
            event(
                9,
                35_000,
                "t1",
                "turn_ended",
                json!({"turn": 3, "ok": true}),
            ),
            event(13, 34_000, "t1", "steered", json!({"queued": true})),
            event(14, 33_000, "t1", "said", json!({"text": "Reader checked."})),
            event(
                15,
                33_000,
                "t1",
                "turn_ended",
                json!({"turn": 4, "ok": true}),
            ),
            event(16, 32_000, "t1", "steered", json!({"queued": true})),
            event(
                17,
                31_000,
                "t1",
                "turn_ended",
                json!({"turn": 5, "ok": false, "error": "boom"}),
            ),
            event(
                10,
                30_000,
                "t1",
                "turn_started",
                json!({"turn": 6, "chars": 28}),
            ),
            event(
                11,
                20_000,
                "t1",
                "tool",
                json!({"name": "Read", "detail": "src/w.rs"}),
            ),
            event(12, 10_000, "t1", "steered", json!({"queued": false})),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let frame = view.task_frame("t1", NOW, None, false);
        assert_eq!(
            frame[2..],
            [
                "› Review the parser.",
                "",
                "  Also the lexer.",
                "",
                "• Read it.",
                "",
                "── turn 2, 55s ago",
                "",
                "• Read it again.",
                "",
                "── turn 3, 40s ago",
                "",
                "› Check the writer too.",
                "",
                "• Writer checked.",
                "",
                "› And the reader.",
                "",
                "• Reader checked.",
                "  All fine.",
                "",
                "› Try once more.",
                "",
                "── turn 6, 30s ago",
                "",
                "› Now the tests.",
                "  All of them.",
                "  └ Read src/w.rs",
                "",
                "› Skip the fixtures.",
            ],
            "{frame:#?}"
        );
    }

    #[test]
    fn a_turn_that_says_nothing_has_no_result_of_the_one_before() {
        let h = home();
        let store = Store::new(&h.0);
        let mut t1 = task("t1", "claude:s1", "idle", NOW - 600_000, json!({}));
        t1.turns = 3;
        store.save(&t1).unwrap();
        store.save_turn("t1", 1, "Done.\nFully.").unwrap();
        store.save_turn("t1", 3, "").unwrap();
        // Turn 2, unreported, and turn 3 end without a word, in the same millisecond as turn 1.
        for e in [
            event(0, 60_000, "t1", "turn_started", json!({"turn": 1})),
            event(1, 50_000, "t1", "said", json!({"text": "Done."})),
            event(
                2,
                50_000,
                "t1",
                "turn_ended",
                json!({"turn": 1, "ok": true}),
            ),
            event(
                3,
                50_000,
                "t1",
                "turn_ended",
                json!({"turn": 2, "ok": false}),
            ),
            event(4, 50_000, "t1", "turn_started", json!({"turn": 3})),
            event(
                5,
                40_000,
                "t1",
                "turn_ended",
                json!({"turn": 3, "ok": true}),
            ),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let frame = view.task_frame("t1", NOW, None, false);
        assert_eq!(
            frame[2..],
            ["• Done.", "  Fully.", "", "── turn 3, 50s ago"],
            "{frame:#?}"
        );
    }

    #[test]
    fn a_session_is_shown_with_the_projects_its_tasks_work_in() {
        let h = home();
        let store = Store::new(&h.0);
        let dir = |path: &str| {
            let dir = h.0.join(path);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let worktree_of = |dir: &Path, gitdir: &Path| {
            let text = format!("gitdir: {}\n", gitdir.display());
            std::fs::write(dir.join(".git"), text).unwrap();
        };
        // Repositories, a worktree of one, and a worktree of a bare repository.
        let src = dir("Axiopera/src");
        let worktree = dir("wt/x");
        worktree_of(&worktree, &dir("Axiopera/.git/worktrees/x"));
        let third = dir("Third");
        dir("Third/.git");
        let other = dir("Other");
        dir("Other/.git");
        let bare = dir("wt/y");
        worktree_of(&bare, &dir("Bare.git/worktrees/y"));
        for (id, caller, cwd) in [
            ("a1", "codex:a", &src),
            ("a2", "codex:a", &worktree),
            ("a3", "task:a1", &third),
            ("b1", "codex:b", &other),
            ("b2", "codex:b", &bare),
        ] {
            let more = json!({"cwd": cwd});
            store.save(&task(id, caller, "idle", NOW, more)).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let text = view.frame(NOW, None, None).join("\n");
        // A sub-task's project too, in the order the tasks are listed.
        assert!(
            text.contains("\nAxiopera, Third · codex session a\n"),
            "{text}"
        );
        assert!(text.contains("\nOther, Bare · codex session b\n"), "{text}");
    }

    #[test]
    fn sessions_follow_latest_spawns_and_can_be_told_apart() {
        let h = home();
        let store = Store::new(&h.0);
        let a = "codex:019a2b3c-1111";
        let b = "codex:019a2b3c-2222";
        // A spawned first, long ago, then B, then A again.
        store
            .save(&task("a1", a, "idle", NOW - 3 * HOUR, json!({})))
            .unwrap();
        store
            .save(&task("b1", b, "idle", NOW - 2_000, json!({})))
            .unwrap();
        store
            .save(&task("a2", a, "idle", NOW - 1_000, json!({})))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let text = view.frame(NOW, None, None).join("\n");
        // A is first because it spawned most recently; colliding short IDs stay whole.
        assert!(!text.contains("a1 "), "{text}");
        let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s} in {text}"));
        assert!(
            at("\ncodex session 019a2b3c-1111\n") < at("\ncodex session 019a2b3c-2222\n"),
            "{text}"
        );
        // With room for one of them, the later spawned.
        let frame: Vec<String> = view
            .frame(NOW, Some((100, 5)), None)
            .iter()
            .map(|l| strip_sgr(l))
            .collect();
        assert_eq!(
            frame[2..],
            [
                "codex session 019a2b3c-1111",
                line_of(&frame, "a2 "),
                "  …and 1 more task(s)"
            ],
            "{frame:#?}"
        );
        // A new descendant moves B first; column widths survive its later removal.
        let before = view.frame(NOW, None, None);
        store.remove("a1").unwrap();
        store
            .save(&task("b2", "task:b1", "idle", NOW, json!({})))
            .unwrap();
        store
            .save(&task(
                "b3",
                "task:b2",
                "idle",
                NOW,
                json!({"name": "a name longer than the column"}),
            ))
            .unwrap();
        view.refresh();
        let wide = view.frame(NOW, None, None);
        let b3 = cells(&wide, "a name");
        assert_eq!(b3[0], "a name longer than …", "{wide:#?}");
        // Chosen, it is shown however short the window: alone when the lines of its session
        // and parents do not fit.
        for (height, more) in [(4, Some("  …and 3 more task(s)")), (3, None)] {
            let short = view.frame(NOW, Some((100, height)), Some("b3"));
            assert!(
                short[2].starts_with("\x1b[7m      a name longer than …"),
                "{short:#?}"
            );
            assert_eq!(short.get(3).map(|l| strip_sgr(l)).as_deref(), more);
        }
        store.remove("b3").unwrap();
        store.remove("b2").unwrap();
        view.refresh();
        let after = view.frame(NOW, None, None);
        assert_eq!(after.len(), before.len());
        assert_eq!(line_of(&after, "a2 "), line_of(&wide, "a2 "));
        assert_ne!(line_of(&after, "a2 "), line_of(&before, "a2 "));
        assert!(after[2].ends_with("019a2b3c-2222"), "{after:#?}");
    }

    #[test]
    fn recent_spawns_order_sessions_and_siblings_without_detaching_children() {
        let h = home();
        let store = Store::new(&h.0);
        for (id, parent, at) in [
            ("a-old", "codex:a", NOW - 3 * HOUR),
            ("a-new", "codex:a", NOW - 100),
            ("b", "codex:b", NOW - 50),
            ("child-old", "task:a-old", NOW - 20),
            ("child-new", "task:a-old", NOW - 10),
            ("grandchild", "task:child-old", NOW),
        ] {
            store
                .save(&task(id, parent, "idle", at, json!({})))
                .unwrap();
        }
        let expected = [
            "a-new",
            "a-old",
            "child-new",
            "child-old",
            "grandchild",
            "b",
        ];
        for all in [false, true] {
            let mut view = View::new(&h.0, all);
            view.refresh();
            assert_eq!(view.order(NOW), expected);
            // Output and status changes do not move the older session above new spawns.
            store
                .append(&event(1, 0, "b", "said", json!({"text": "Working"})))
                .unwrap();
            let mut b = view.tasks["b"].clone();
            b.updated_ms = NOW + 1;
            b.status = Status::Running;
            store.save(&b).unwrap();
            view.refresh();
            assert_eq!(view.order(NOW), expected);
        }
    }

    #[test]
    fn list_follows_new_tasks_until_browsing_and_reveals_session_headers() {
        let h = home();
        let store = Store::new(&h.0);
        for i in 0..8 {
            store
                .save(&task(
                    &format!("t{i}"),
                    "codex:a",
                    "idle",
                    NOW - 100 - i,
                    json!({}),
                ))
                .unwrap();
        }
        let mut view = View::new(&h.0, true);
        view.refresh();
        let mut ui = Ui {
            keys: true,
            ..Ui::default()
        };
        let draw = |ui: &mut Ui, view: &mut View| {
            ui.draw(view, NOW, (80, 6))
                .iter()
                .map(|s| strip_sgr(s))
                .collect::<Vec<_>>()
        };
        assert!(draw(&mut ui, &mut view)[2].contains("codex session a"));
        store
            .save(&task("new", "codex:b", "idle", NOW, json!({})))
            .unwrap();
        view.refresh();
        let frame = draw(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("new"));
        assert!(frame[2].contains("codex session b"));
        ui.press(Key::Down, &view, NOW);
        draw(&mut ui, &mut view);
        ui.press(Key::Down, &view, NOW);
        draw(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("t1"));
        store
            .save(&task("newer", "codex:b", "idle", NOW + 1, json!({})))
            .unwrap();
        view.refresh();
        draw(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("t1"));
        ui.press(Key::Up, &view, NOW);
        let frame = draw(&mut ui, &mut view);
        assert!(frame[2].contains("codex session a"), "{frame:?}");
        ui.press(Key::Home, &view, NOW);
        draw(&mut ui, &mut view);
        assert!(!ui.list_paused);
        store
            .save(&task("latest", "codex:c", "idle", NOW + 2, json!({})))
            .unwrap();
        view.refresh();
        let frame = draw(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("latest"));
        assert!(frame[2].contains("codex session c"));
    }

    #[test]
    fn new_spawns_keep_the_selected_task_on_its_screen_row() {
        let h = home();
        let store = Store::new(&h.0);
        for i in 0..12 {
            store
                .save(&task(
                    &format!("t{i}"),
                    "user",
                    "idle",
                    NOW - 100 + i,
                    json!({}),
                ))
                .unwrap();
        }
        store
            .save(&task("old", "codex:old", "idle", NOW - 3 * HOUR, json!({})))
            .unwrap();
        let mut view = View::new(&h.0, true);
        view.refresh();
        let mut ui = Ui {
            keys: true,
            ..Ui::default()
        };
        let selected_row = |ui: &mut Ui, view: &mut View| {
            ui.draw(view, NOW, (80, 9))
                .iter()
                .position(|line| line.contains("\x1b[7m"))
                .unwrap()
        };
        selected_row(&mut ui, &mut view);
        for _ in 0..3 {
            ui.press(Key::Down, &view, NOW);
            selected_row(&mut ui, &mut view);
        }
        assert_eq!(ui.chosen.as_deref(), Some("t8"));
        let before = selected_row(&mut ui, &mut view);
        for (id, parent, at) in [("new", "user", NOW), ("revived", "codex:old", NOW + 1)] {
            store
                .save(&task(id, parent, "idle", at, json!({})))
                .unwrap();
            view.refresh();
            assert_eq!(selected_row(&mut ui, &mut view), before);
            assert_eq!(ui.chosen.as_deref(), Some("t8"));
        }
        assert_eq!(view.order(NOW)[0], "revived");
        ui.press(Key::Home, &view, NOW);
        selected_row(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("revived"));
        assert_eq!(ui.list_top, 0);
        store.remove("revived").unwrap();
        view.refresh();
        selected_row(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("old"));
    }

    #[test]
    fn a_result_being_written_is_read_again() {
        let h = home();
        let store = Store::new(&h.0);
        store
            .save(&task("t1", "user", "idle", NOW, json!({})))
            .unwrap();
        // The daemon counts the turn before writing its result.
        store.save_turn("t1", 1, "").unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        assert_eq!(cells(&view.frame(NOW, None, None), "t1"), ["t1", "idle"]);
        store.save_turn("t1", 1, "All tests pass.").unwrap();
        view.refresh();
        assert_eq!(
            cells(&view.frame(NOW, None, None), "t1"),
            ["t1", "idle", "All tests pass."]
        );

        // Read half written, for longer than a refresh, and the next turn over before it is
        // whole: it is read again.
        let said = |seq, turn| {
            store
                .append(&event(seq, 1_000, "t1", "said", json!({"text": "Part"})))
                .unwrap();
            let ended = json!({"turn": turn, "ok": true});
            store
                .append(&event(seq + 1, 1_000, "t1", "turn_ended", ended))
                .unwrap();
        };
        store.save_turn("t1", 1, "Part").unwrap();
        view.refresh();
        view.refresh();
        said(1, 1);
        said(3, 2);
        store
            .save(&task("t1", "user", "idle", NOW, json!({"turns": 2})))
            .unwrap();
        store.save_turn("t1", 1, "Part one.\nPart two.").unwrap();
        store.save_turn("t1", 2, "Done.").unwrap();
        view.refresh();
        let text = view.task_frame("t1", NOW, None, false).join("\n");
        assert!(
            text.contains("\n• Part one.\n  Part two.\n\n• Done."),
            "{text}"
        );
    }

    #[test]
    fn a_message_too_long_for_the_window_says_where_it_all_is() {
        let h = home();
        let store = Store::new(&h.0);
        let prompt: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        let mut long = "word ".repeat(20);
        long.push_str("end");
        store
            .save_prompt("t1", &format!("{long}\n{}", prompt.join("\n")))
            .unwrap();
        store
            .save(&task("t1", "user", "idle", NOW, json!({})))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();

        // Without a window, all of it.
        let plain = view.task_frame("t1", NOW, None, false).join("\n");
        assert!(
            plain.contains(&format!("\n› {long}\n  line 1\n")) && plain.ends_with("\n  line 30"),
            "{plain}"
        );

        // In a window, its start, broken between words, and how much more there is and where.
        let frame: Vec<String> = view
            .task_frame("t1", NOW, Some((40, 8)), false)
            .iter()
            .map(|l| strip_sgr(l))
            .collect();
        let text = frame.join("\n");
        assert_eq!(frame.len(), 8, "{text}");
        assert_eq!(frame[1], format!("› {}word", "word ".repeat(6)));
        assert!(frame[2].starts_with("  word "), "{text}");
        // The path whole, on lines of its own when it does not fit after the count.
        let path = store.prompt_path("t1").display().to_string();
        let pieces = path.chars().count().div_ceil(37);
        let note = frame.len() - 1 - pieces;
        assert_eq!(
            frame[note],
            format!("  …{} more line(s); all in:", 33 - (note - 1)),
            "{text}"
        );
        let shown: String = frame[note + 1..]
            .iter()
            .map(|l| l.strip_prefix("  ").unwrap())
            .collect();
        assert_eq!(shown, path, "{text}");
        assert!(frame.iter().all(|l| columns(l) <= 39), "{text}");
    }

    #[test]
    fn the_latest_messages_fill_the_window() {
        let h = home();
        let store = Store::new(&h.0);
        store.save_prompt("t1", "Fix the parser.").unwrap();
        store
            .save(&task("t1", "user", "running", NOW, json!({"turns": 0})))
            .unwrap();
        for e in [
            event(1, 60_000, "t1", "turn_started", json!({"turn": 1})),
            event(
                2,
                50_000,
                "t1",
                "said",
                json!({"text": "Reading. ↵ Then **fixing**."}),
            ),
            event(3, 40_000, "t1", "tool", json!({"name": "Read"})),
            event(
                4,
                30_000,
                "t1",
                "said",
                json!({"text": "Fixed the reader."}),
            ),
            event(
                5,
                10_000,
                "t1",
                "said",
                json!({"text": "**Done**: all tests pass."}),
            ),
            event(
                6,
                5_000,
                "t1",
                "approval_request",
                json!({"id": "r1", "summary": "push"}),
            ),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        // Its lines as the agent wrote them, markdown's marks shown as styles; what waits for
        // someone under the title, in its state's color.
        let frame = view.task_frame("t1", NOW, Some((60, 11)), false);
        let plain: Vec<String> = frame.iter().map(|l| strip_sgr(l)).collect();
        assert_eq!(
            plain[1..],
            [
                " needs  approval r1: push",
                "› Fix the parser.",
                "",
                "• Reading.",
                "  Then fixing.",
                "  └ Read",
                "",
                "• Fixed the reader.",
                "",
                "• Done: all tests pass.",
            ],
            "{plain:#?}"
        );
        assert!(
            frame[1].starts_with("\x1b[33m needs  \x1b[0m"),
            "{frame:#?}"
        );
        assert_eq!(frame[5], "  Then \x1b[1mfixing\x1b[0m.");
        assert_eq!(
            cells(&view.frame(NOW, None, None), "t1"),
            ["t1", "approval", "Done: all tests pass."]
        );
        // On a short window, the latest whole, and the end of what came before.
        let short: Vec<String> = view
            .task_frame("t1", NOW, Some((60, 8)), false)
            .iter()
            .map(|l| strip_sgr(l))
            .collect();
        assert_eq!(
            short[2..],
            [
                "… Then fixing.",
                "  └ Read",
                "",
                "• Fixed the reader.",
                "",
                "• Done: all tests pass.",
            ],
            "{short:#?}"
        );

        // A turn that ended with nothing to say keeps what was said in it.
        store.save_turn("t1", 1, "").unwrap();
        store
            .save(&task("t1", "user", "failed", NOW, json!({"turns": 1})))
            .unwrap();
        store
            .append(&event(
                7,
                1_000,
                "t1",
                "turn_ended",
                json!({"turn": 1, "ok": false, "error": "max turns"}),
            ))
            .unwrap();
        view.refresh();
        let ended = view.task_frame("t1", NOW, None, false).join("\n");
        assert!(ended.ends_with("\n• Done: all tests pass."), "{ended}");
        assert!(ended.contains("\n error  max turns\n"), "{ended}");
    }

    #[test]
    fn a_result_without_its_message_still_shows() {
        // A task from before messages were kept: its result, and no message.
        let h = home();
        let store = Store::new(&h.0);
        store
            .save(&task("t1", "user", "idle", NOW - 60_000, json!({})))
            .unwrap();
        store.save_turn("t1", 1, "All done.\nNo bugs.").unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        assert_eq!(
            view.task_frame("t1", NOW, None, false)[1..],
            [
                "",
                "› not recorded: spawned before axiopera kept it",
                "",
                "• All done.",
                "  No bugs.",
            ]
        );
    }

    #[test]
    fn a_task_view_counts_what_waits_past_the_window_and_skips_what_is_not_there() {
        let h = home();
        let store = Store::new(&h.0);
        let questions: Vec<Value> = (0..25)
            .map(|i| json!({"id": format!("q{i}"), "text": "Which?", "answer": null, "asked_ms": NOW}))
            .collect();
        store
            .save(&task(
                "t1",
                "user",
                "waiting",
                NOW,
                json!({"questions": questions}),
            ))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let frame: Vec<String> = view
            .task_frame("t1", NOW, Some((80, 24)), false)
            .iter()
            .map(|l| strip_sgr(l))
            .collect();
        assert_eq!(frame.len(), 24, "{frame:#?}");
        assert!(frame[22].contains("q21: Which?"), "{frame:#?}");
        assert_eq!(frame[23], "        …and 3 more");

        // Without a task text kept or anything said, it says so.
        let frame = view.task_frame("t1", NOW, None, false).join("\n");
        assert!(
            frame.ends_with("\n\n› not recorded: spawned before axiopera kept it"),
            "{frame}"
        );
    }

    #[test]
    fn redraw_keeps_selection_atomic_and_clears_rows_when_the_view_shrinks() {
        // A small VT screen checks visible states, not just the generated escape strings.
        fn apply(screen: &mut [Vec<(char, bool)>], output: &str) -> usize {
            let (mut row, mut col, mut reverse, mut synced) = (0, 0, false, false);
            let mut written = 0;
            let mut chars = output.chars();
            while let Some(c) = chars.next() {
                if c == '\x1b' {
                    assert_eq!(chars.next(), Some('['));
                    let mut params = String::new();
                    let end = loop {
                        let c = chars.next().unwrap();
                        if ('@'..='~').contains(&c) {
                            break c;
                        }
                        params.push(c);
                    };
                    match end {
                        'h' | 'l' if params == "?2026" => synced = end == 'h',
                        'H' => {
                            let mut pos = params.split(';').map(|s| s.parse::<usize>().unwrap());
                            row = pos.next().unwrap() - 1;
                            col = pos.next().unwrap() - 1;
                        }
                        'm' => {
                            for code in params.split(';') {
                                match code {
                                    "0" | "27" => reverse = false,
                                    "7" => reverse = true,
                                    _ => {}
                                }
                            }
                        }
                        'K' => screen[row][col..].fill((' ', reverse)),
                        'J' => {
                            screen[row][col..].fill((' ', reverse));
                            for line in &mut screen[row + 1..] {
                                line.fill((' ', reverse));
                            }
                        }
                        _ => panic!("unexpected sequence {params}{end}"),
                    }
                } else {
                    screen[row][col] = (c, reverse);
                    col += 1;
                    written += 1;
                }
                if !synced {
                    assert_eq!(
                        screen
                            .iter()
                            .filter(|line| line.iter().any(|(_, selected)| *selected))
                            .count(),
                        1,
                        "a partial frame became visible"
                    );
                }
            }
            assert!(!synced, "output left suspended");
            written
        }
        let frame = |chosen: usize, count: usize| {
            (0..count)
                .map(|i| {
                    let mut segs = vec![(format!("task-{i}"), "")];
                    if i == chosen {
                        segs.insert(0, (String::new(), CHOSEN));
                    }
                    paint(&segs, Some(30))
                })
                .collect::<Vec<_>>()
        };
        let mut screen = vec![vec![(' ', false); 30]; 8];
        let mut previous = Vec::new();
        for (chosen, count, resized, height) in [
            (0, 7, true, 8),
            (1, 7, false, 8),
            (0, 7, false, 8),
            (2, 3, false, 8),
            (1, 2, true, 2),
            (1, 2, true, 8),
        ] {
            let lines = frame(chosen, count);
            let written = apply(
                &mut screen[..height],
                &redraw(&previous, &lines, resized, height),
            );
            assert!(screen[chosen].iter().any(|(_, selected)| *selected));
            if !resized && previous.len() == lines.len() {
                assert!(written < 60, "unchanged rows were redrawn");
            }
            for (i, row) in screen.iter().enumerate().take(height).skip(count) {
                assert!(
                    row.iter().all(|cell| *cell == (' ', false)),
                    "stale row {i}"
                );
            }
            assert!(redraw(&lines, &lines, false, height).is_empty());
            previous = lines;
        }
    }

    #[test]
    fn keys_choose_a_task_open_it_and_go_back() {
        use Key::*;
        let mut input = Input::default();
        assert_eq!(
            input.feed(b"\x1b[A\x1b[B\x1bOC\x1b[1;5D\x1b[5~\rkjq\x1b\x03\x7fx"),
            [
                Up, Down, Open, Back, PageUp, Open, Up, Down, Q, Back, Quit, Back
            ]
        );
        assert_eq!(
            input.feed(b"\x1b[6~\x1b[H\x1b[F\x1bOH\x1bOF\x1b[1~\x1b[4~\x1b[7~\x1b[8~"),
            [PageDown, Home, End, Home, End, Home, End, Home, End]
        );
        assert!(input.feed(b"\x1b[6").is_empty());
        assert_eq!(input.feed(b"~"), [PageDown]);
        // An escape sequence split between reads is one key; an escape alone is Esc once no
        // more comes, and the start of a sequence that never ends is nothing.
        assert!(input.feed(b"\x1b").is_empty() && input.waiting());
        assert_eq!(input.feed(b"[B"), [Down]);
        assert_eq!(input.feed(b"j\x1b[1;"), [Down]);
        assert_eq!(input.feed(b"5A"), [Up]);
        assert!(!input.waiting());
        input.feed(b"\x1b");
        assert_eq!(input.flush(), [Back]);
        input.feed(b"\x1bO");
        assert!(input.flush().is_empty() && !input.waiting());
        // Ctrl-C is never taken into a sequence.
        for start in [&b"\x1b["[..], b"\x1b[1;", b"\x1bO"] {
            assert!(input.feed(start).is_empty());
            assert_eq!(input.feed(b"\x03"), [Quit]);
            assert!(!input.waiting());
        }

        let h = home();
        let store = Store::new(&h.0);
        // Newer idle tasks first, then an older task that waits.
        for i in 0..6 {
            store
                .save(&task(
                    &format!("t{i}"),
                    "user",
                    "idle",
                    NOW - 1_000 - i,
                    json!({}),
                ))
                .unwrap();
        }
        store
            .save(&task(
                "tw",
                "user",
                "waiting",
                NOW - 50_000,
                json!({"name": "ask"}),
            ))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut ui = Ui {
            open: None,
            chosen: None,
            keys: true,
            ..Ui::default()
        };
        let plain = |ui: &mut Ui, view: &mut View| -> Vec<String> {
            ui.draw(view, NOW, (80, 6))
                .iter()
                .map(|l| strip_sgr(l))
                .collect()
        };

        // The first task is chosen and marked; the visible rows stay contiguous.
        let frame = ui.draw(&mut view, NOW, (80, 6));
        assert_eq!(ui.chosen.as_deref(), Some("t0"));
        assert!(frame[3].starts_with("\x1b[7m  t0 "), "{frame:#?}");
        let shown = plain(&mut ui, &mut view);
        assert!(
            shown[0].ends_with("  ↑↓ choose  Enter open  q quit"),
            "{shown:#?}"
        );
        assert_eq!(columns(&shown[3]), 79, "{shown:#?}");
        assert_eq!(shown[2], "user: you at a terminal");
        assert!(shown[4].starts_with("  t1 "));
        assert!(shown[5].starts_with("  rows 1–3/8"));

        ui.press(PageDown, &view, NOW);
        let shown = plain(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("t3"));
        assert!(shown[2].starts_with("  t2 ") && shown[4].starts_with("  t4 "));
        ui.press(End, &view, NOW);
        let shown = plain(&mut ui, &mut view);
        assert!(shown[2].starts_with("  t4 ") && shown[4].starts_with("  ask "));
        ui.press(PageUp, &view, NOW);
        let shown = plain(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("t3"));
        assert!(shown[2].starts_with("  t1 ") && shown[4].starts_with("  t3 "));
        ui.press(Home, &view, NOW);
        plain(&mut ui, &mut view);

        // Up and down move through the list in its order, and stop at its ends.
        for (key, chosen) in [(Down, "t1"), (Up, "t0"), (Up, "t0")] {
            assert!(ui.press(key, &view, NOW));
            assert_eq!(ui.chosen.as_deref(), Some(chosen));
        }
        for _ in 0..10 {
            ui.press(Down, &view, NOW);
        }
        assert_eq!(ui.chosen.as_deref(), Some("tw"));

        // Enter opens it; scrolling keeps it open, and Esc returns to the selected task.
        ui.press(Open, &view, NOW);
        let one = plain(&mut ui, &mut view);
        assert!(
            one[0].starts_with("ask  tw codex/work  waiting") && one[0].ends_with("  Esc back")
        );
        ui.press(Down, &view, NOW);
        assert_eq!(ui.open.as_deref(), Some("tw"));
        ui.press(Back, &view, NOW);
        assert_eq!(
            (ui.open.as_deref(), ui.chosen.as_deref()),
            (None, Some("tw"))
        );
        // q goes back from a task, and quits from the list; Ctrl-C quits from both.
        ui.press(Open, &view, NOW);
        assert!(ui.press(Q, &view, NOW) && ui.open.is_none());
        assert!(!ui.press(Q, &view, NOW));
        ui.press(Open, &view, NOW);
        assert!(!ui.press(Quit, &view, NOW));

        // When the chosen task is removed, the first is chosen.
        ui.open = None;
        store.remove("tw").unwrap();
        view.refresh();
        plain(&mut ui, &mut view);
        assert_eq!(ui.chosen.as_deref(), Some("t0"));

        // Without keys, as when they can no longer be read, no line is marked and the title
        // tells of no keys.
        ui.keys = false;
        let frame = ui.draw(&mut view, NOW, (80, 6));
        assert!(!frame.iter().any(|l| l.contains("\x1b[7m")), "{frame:#?}");
        let shown = plain(&mut ui, &mut view);
        assert!(!shown[0].contains("choose"), "{shown:#?}");
        assert!(!shown.iter().any(|l| columns(l) == 79), "{shown:#?}");
    }

    #[test]
    fn list_pages_cross_session_headers_and_fit_after_resize() {
        let h = home();
        let store = Store::new(&h.0);
        for (i, id) in ["a0", "a1", "a2", "a3", "b0", "b1", "b2", "b3"]
            .into_iter()
            .enumerate()
        {
            store
                .save(&task(
                    id,
                    if i < 4 { "codex:a" } else { "codex:b" },
                    "idle",
                    NOW - 100 - i as u64,
                    json!({}),
                ))
                .unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut ui = Ui {
            keys: true,
            ..Ui::default()
        };
        ui.draw(&mut view, NOW, (80, 5));
        assert_eq!(ui.chosen.as_deref(), Some("a0"));
        ui.press(Key::PageDown, &view, NOW);
        ui.draw(&mut view, NOW, (80, 5));
        assert_eq!(ui.chosen.as_deref(), Some("a2"));
        ui.press(Key::PageDown, &view, NOW);
        ui.draw(&mut view, NOW, (80, 5));
        assert_eq!(ui.chosen.as_deref(), Some("b0"));
        ui.press(Key::Up, &view, NOW);
        assert_eq!(ui.chosen.as_deref(), Some("a3"));
        for height in [1, 2, 3, 4, 30] {
            let frame = ui.draw(&mut view, NOW, (40, height));
            assert!(frame.len() <= height);
            if height >= 3 {
                assert!(
                    frame.iter().any(|s| strip_sgr(s).starts_with("  a3 ")),
                    "{frame:?}"
                );
            }
        }
        for id in ["a0", "a1", "a2", "a3", "b0", "b1", "b2", "b3"] {
            store.remove(id).unwrap();
        }
        view.refresh();
        for key in [Key::PageUp, Key::PageDown, Key::Home, Key::End] {
            ui.press(key, &view, NOW);
            assert!(ui.chosen.is_none());
            assert!(
                ui.draw(&mut view, NOW, (80, 5))
                    .iter()
                    .any(|s| s.contains("no tasks"))
            );
        }
    }

    #[test]
    fn task_pages_pause_on_old_output_and_resume_at_the_end() {
        let h = home();
        let store = Store::new(&h.0);
        let prompt = format!(
            "```\n{}\n```",
            (0..40)
                .map(|i| format!("prompt-{i:02}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        store.save_prompt("t1", &prompt).unwrap();
        store
            .save(&task("t1", "user", "running", NOW, json!({"turns": 0})))
            .unwrap();
        store
            .append(&event(
                1,
                1000,
                "t1",
                "said",
                json!({"text": "latest before"}),
            ))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut ui = Ui {
            open: Some("t1".into()),
            chosen: Some("t1".into()),
            keys: true,
            ..Ui::default()
        };
        let draw = |ui: &mut Ui, view: &mut View| {
            ui.draw(view, NOW, (80, 8))
                .iter()
                .map(|s| strip_sgr(s))
                .collect::<Vec<_>>()
        };
        let live = draw(&mut ui, &mut view);
        assert!(live.iter().any(|s| s.contains("latest before")));
        assert!(live[7].contains("live"));

        ui.press(Key::PageUp, &view, NOW);
        let paused = draw(&mut ui, &mut view);
        assert!(!paused.iter().any(|s| s.contains("latest before")));
        assert!(paused[7].contains("paused"));
        store
            .append(&event(2, 0, "t1", "said", json!({"text": "latest after"})))
            .unwrap();
        view.refresh();
        let refreshed = draw(&mut ui, &mut view);
        assert_eq!(paused[1..7], refreshed[1..7]);

        // Every rendered line is reachable, including the middle of a single long message.
        ui.press(Key::Home, &view, NOW);
        let mut read = String::new();
        for _ in 0..10 {
            read.push_str(&draw(&mut ui, &mut view).join("\n"));
            ui.press(Key::PageDown, &view, NOW);
        }
        for i in 0..40 {
            assert!(read.contains(&format!("prompt-{i:02}")), "missing line {i}");
        }
        assert!(ui.detail.top.is_none());
        assert!(
            draw(&mut ui, &mut view)
                .iter()
                .any(|s| s.contains("latest after"))
        );
        ui.press(Key::Home, &view, NOW);
        for height in [1, 2, 3, 8, 80] {
            let frame = ui.draw(&mut view, NOW, (24, height));
            assert!(frame.len() <= height);
            assert!(frame.iter().all(|s| columns(&strip_sgr(s)) < 24));
            assert_eq!(ui.detail.top, Some(0));
        }
        ui.press(Key::End, &view, NOW);
        assert!(ui.detail.top.is_none());
        ui.press(Key::Home, &view, NOW);
        ui.press(Key::Back, &view, NOW);
        ui.press(Key::Open, &view, NOW);
        assert!(ui.detail.top.is_none());
        store.remove("t1").unwrap();
        view.refresh();
        assert!(draw(&mut ui, &mut view)[0].contains("is gone"));
        ui.press(Key::Back, &view, NOW);
        assert!(ui.open.is_none());
    }

    #[test]
    fn paused_task_pages_stay_put_while_the_oldest_entries_are_dropped() {
        let h = home();
        let store = Store::new(&h.0);
        store.save_prompt("t1", "Read the files.").unwrap();
        store
            .save(&task("t1", "user", "running", NOW, json!({})))
            .unwrap();
        let call = |seq: u64, name: String| {
            let detail = json!({"id": name, "name": "Read", "detail": name});
            event(seq, 100_000 - seq, "t1", "tool", detail)
        };
        let mut seq = 0;
        let mut add = |store: &Store, n: usize| {
            for _ in 0..n {
                store.append(&call(seq, format!("file-{seq:04}"))).unwrap();
                seq += 1;
            }
        };
        // More calls than are kept: each new one drops the oldest.
        add(&store, LOGGED + 20);
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut ui = Ui {
            open: Some("t1".into()),
            keys: true,
            ..Ui::default()
        };
        let draw = |ui: &mut Ui, view: &mut View| {
            ui.draw(view, NOW, (80, 8))
                .iter()
                .map(|s| strip_sgr(s))
                .collect::<Vec<_>>()
        };
        draw(&mut ui, &mut view);
        for _ in 0..5 {
            ui.press(Key::PageUp, &view, NOW);
        }
        let paused = draw(&mut ui, &mut view);
        assert!(paused[1].contains("file-0284"), "{paused:#?}");
        add(&store, 3);
        view.refresh();
        assert_eq!(paused[1..7], draw(&mut ui, &mut view)[1..7]);

        // All it showed is dropped at once: the oldest kept comes first, under the task text.
        add(&store, LOGGED);
        view.refresh();
        let frame = draw(&mut ui, &mut view);
        assert!(frame[1].contains("file-0323"), "{frame:#?}");
        assert!(frame[7].contains("3–8/302 paused"), "{frame:#?}");
        // Its first row is dropped: the next one kept comes first.
        add(&store, 2);
        view.refresh();
        let frame = draw(&mut ui, &mut view);
        assert!(frame[1].contains("file-0325"), "{frame:#?}");
    }

    #[test]
    fn paused_task_pages_keep_messages_that_move_or_outlive_their_entries() {
        let h = home();
        let store = Store::new(&h.0);
        let block = |name: &str| {
            let lines: Vec<String> = (0..10).map(|i| format!("{name}-{i:02}")).collect();
            format!("```\n{}\n```", lines.join("\n"))
        };
        store
            .save(&task("t1", "user", "running", NOW, json!({"turns": 1})))
            .unwrap();
        store.save_prompt("t1", "Read the files.").unwrap();
        store.save_turn("t1", 1, &block("result")).unwrap();
        store.save_message("t1", 3, &block("queued")).unwrap();
        for e in [
            event(0, 200_000, "t1", "turn_started", json!({"turn": 1})),
            event(1, 190_000, "t1", "said", json!({"text": "result-00"})),
            event(
                2,
                190_000,
                "t1",
                "turn_ended",
                json!({"turn": 1, "ok": true}),
            ),
            event(3, 180_000, "t1", "steered", json!({"queued": true})),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut ui = Ui {
            open: Some("t1".into()),
            keys: true,
            ..Ui::default()
        };
        let draw = |ui: &mut Ui, view: &mut View| {
            ui.draw(view, NOW, (80, 8))
                .iter()
                .map(|s| strip_sgr(s))
                .collect::<Vec<_>>()
        };
        draw(&mut ui, &mut view);
        ui.press(Key::Up, &view, NOW);
        ui.press(Key::Up, &view, NOW);
        let paused = draw(&mut ui, &mut view);
        assert!(paused[1].contains("queued-"), "{paused:#?}");
        // The next turn begins with the queued message: its line goes above it.
        store
            .append(&event(4, 170_000, "t1", "turn_started", json!({"turn": 2})))
            .unwrap();
        view.refresh();
        let frame = draw(&mut ui, &mut view);
        assert!(
            frame[1..7].iter().all(|s| !s.contains("turn 2")),
            "{frame:#?}"
        );
        assert_eq!(paused[1..7], frame[1..7]);

        // The result's message is dropped, and the result comes on its own in its place.
        ui.press(Key::Home, &view, NOW);
        for _ in 0..4 {
            ui.press(Key::Down, &view, NOW);
        }
        let paused = draw(&mut ui, &mut view);
        assert!(paused[1].contains("result-"), "{paused:#?}");
        for seq in 5..5 + LOGGED as u64 {
            let detail = json!({"id": seq.to_string(), "name": "Read", "detail": "file"});
            store
                .append(&event(seq, 160_000 - seq, "t1", "tool", detail))
                .unwrap();
        }
        view.refresh();
        assert_eq!(paused[1..7], draw(&mut ui, &mut view)[1..7]);
    }

    #[test]
    fn task_pages_include_all_waiting_requests() {
        let h = home();
        let store = Store::new(&h.0);
        let questions: Vec<_> = (0..20).map(|i| json!({"id": format!("q{i}"), "text": format!("question-{i:02}"), "answer": null, "asked_ms": NOW})).collect();
        store
            .save(&task(
                "t1",
                "user",
                "waiting",
                NOW,
                json!({"questions": questions}),
            ))
            .unwrap();
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut ui = Ui {
            open: Some("t1".into()),
            keys: true,
            ..Ui::default()
        };
        // Past half the window, the first stay under the title and the rest open the
        // conversation.
        let live: Vec<String> = ui
            .draw(&mut view, NOW, (80, 6))
            .iter()
            .map(|s| strip_sgr(s))
            .collect();
        assert!(live[1].contains("q0: question-00"), "{live:#?}");
        assert_eq!(
            live[2].trim_end(),
            "        …and 19 more above the conversation"
        );
        ui.press(Key::Home, &view, NOW);
        let mut read = String::new();
        for _ in 0..10 {
            read.push_str(&ui.draw(&mut view, NOW, (80, 6)).join("\n"));
            ui.press(Key::PageDown, &view, NOW);
        }
        for i in 0..20 {
            assert!(
                read.contains(&format!("question-{i:02}")),
                "missing question {i}"
            );
        }
    }

    #[test]
    fn a_pending_approval_stays_in_sight_while_the_conversation_scrolls() {
        let h = home();
        let store = Store::new(&h.0);
        let prompt: Vec<String> = (0..40).map(|i| format!("prompt-{i:02}")).collect();
        store.save_prompt("t1", &prompt.join("\n\n")).unwrap();
        store
            .save(&task("t1", "user", "running", NOW, json!({"turns": 0})))
            .unwrap();
        for e in [
            event(1, 60_000, "t1", "turn_started", json!({"turn": 1})),
            event(2, 30_000, "t1", "said", json!({"text": "Pushing now."})),
            event(
                3,
                5_000,
                "t1",
                "approval_request",
                json!({"id": "r1", "summary": "git push origin main"}),
            ),
        ] {
            store.append(&e).unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let mut ui = Ui {
            open: Some("t1".into()),
            keys: true,
            ..Ui::default()
        };
        let draw = |ui: &mut Ui, view: &mut View| {
            ui.draw(view, NOW, (80, 10))
                .iter()
                .map(|s| strip_sgr(s))
                .collect::<Vec<_>>()
        };
        // Following the latest output, and paged back to the task text.
        let live = draw(&mut ui, &mut view);
        assert!(live[0].contains("approval"), "{live:#?}");
        assert!(
            live[1].starts_with(" needs  approval r1: git push origin main"),
            "{live:#?}"
        );
        assert!(live.iter().any(|s| s.contains("Pushing now.")), "{live:#?}");
        assert!(live[9].contains("live"), "{live:#?}");
        ui.press(Key::Home, &view, NOW);
        let top = draw(&mut ui, &mut view);
        assert!(top[1].starts_with(" needs  approval r1"), "{top:#?}");
        assert!(top.iter().any(|s| s.contains("prompt-00")), "{top:#?}");

        // Decided, it leaves, and the conversation takes its row.
        store
            .append(&event(4, 0, "t1", "approved", json!({"id": "r1"})))
            .unwrap();
        view.refresh();
        ui.press(Key::End, &view, NOW);
        let decided = draw(&mut ui, &mut view);
        assert!(!decided.iter().any(|s| s.contains("needs")), "{decided:#?}");
        assert!(decided[0].contains("running"), "{decided:#?}");
        assert!(decided[9].contains("live"), "{decided:#?}");
    }

    #[test]
    fn metadata_refresh_retries_bad_snapshots_and_detects_same_size_changes() {
        let h = home();
        let store = Store::new(&h.0);
        let mut t = task("t1", "user", "idle", NOW, json!({"name": "old"}));
        store.save(&t).unwrap();
        let path = h.0.join("tasks/t1/task.json");
        let mut view = View::new(&h.0, false);
        view.refresh();
        let stamp = FileStamp::of(&path).unwrap();
        let allocation = view.tasks["t1"].id.as_ptr();
        view.refresh();
        assert_eq!(view.tasks["t1"].id.as_ptr(), allocation);
        t.name = Some("new".into());
        let bytes = serde_json::to_vec_pretty(&t).unwrap();
        assert_eq!(bytes.len() as u64, stamp.len);
        let changed = stamp.modified + Duration::from_secs(2);
        let write = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(changed))
                .unwrap();
        };
        write(&vec![b'!'; bytes.len()]);
        view.refresh();
        assert_eq!(view.tasks["t1"].name.as_deref(), Some("old"));
        assert_eq!(view.task_stamps["t1"], stamp);
        write(&bytes);
        view.refresh();
        assert_eq!(view.tasks["t1"].name.as_deref(), Some("new"));
        view.frame(NOW, None, None);
        view.task_frame("t1", NOW, None, false);
        store.remove("t1").unwrap();
        view.refresh();
        assert!(view.tasks.is_empty() && view.task_stamps.is_empty() && view.tails.is_empty());
        assert!(view.detail.is_none());
        store.save(&t).unwrap();
        view.refresh();
        assert_eq!(view.find("new").unwrap(), "t1");
    }

    #[test]
    fn filtered_logs_and_detail_files_load_when_needed_and_catch_up_on_return() {
        let h = home();
        let store = Store::new(&h.0);
        for (id, parent, status, at) in [
            ("old", "user", "idle", NOW - 2 * HOUR),
            ("ancestor", "user", "idle", NOW - 2 * HOUR),
            ("child", "task:ancestor", "running", NOW),
        ] {
            store
                .save(&task(id, parent, status, at, json!({})))
                .unwrap();
            store.save_prompt(id, &format!("prompt {id}")).unwrap();
            store
                .append(&event(
                    1,
                    0,
                    id,
                    "said",
                    json!({"text": format!("said {id}")}),
                ))
                .unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        assert_eq!(view.find("old").unwrap(), "old");
        assert!(view.tails.is_empty() && view.detail.is_none());
        let list = view.frame(NOW, None, None).join("\n");
        assert!(list.contains("said ancestor") && list.contains("said child"));
        assert!(!view.tails.contains_key("old"));
        assert!(
            view.tails
                .values()
                .all(|t| t.prompt.is_none() && t.first.is_none() && t.results.is_empty())
        );
        let old = view.task_frame("old", NOW, None, false).join("\n");
        assert!(old.contains("prompt old") && old.contains("said old"));
        assert_eq!(view.detail.as_ref().unwrap().0, "old");
        store
            .append(&event(
                2,
                0,
                "child",
                "approval_request",
                json!({"id": "r1", "summary": "push"}),
            ))
            .unwrap();
        view.refresh();
        view.task_frame("old", NOW, None, false);
        assert!(view.tail("child").approvals.is_empty());
        assert!(
            view.frame(NOW, None, None)
                .join("\n")
                .contains("1 approval(s)")
        );
        let child = view.task_frame("child", NOW, None, false).join("\n");
        assert!(child.contains("prompt child") && child.contains("approval r1: push"));
        assert_eq!(view.detail.as_ref().unwrap().0, "child");
        view.all = true;
        view.refresh();
        assert!(view.frame(NOW, None, None).join("\n").contains("said old"));
        view.all = false;
        view.refresh();
        view.frame(NOW, None, None);
        assert!(!view.tails.contains_key("old"));
        let mut child = view.tasks["child"].clone();
        child.status = Status::Idle;
        child.updated_ms = NOW - 2 * HOUR;
        store.save(&child).unwrap();
        view.refresh();
        assert!(view.frame(NOW, None, None).join("\n").contains("no tasks"));
        assert!(view.tails.is_empty());
    }

    #[test]
    fn keys_redraw_cached_files_until_refresh_or_a_view_switch() {
        let h = home();
        let store = Store::new(&h.0);
        store
            .save(&task("t1", "user", "running", NOW, json!({})))
            .unwrap();
        store
            .append(&event(1, 0, "t1", "said", json!({"text": "before"})))
            .unwrap();
        let mut view = View::new(&h.0, false);
        let mut ui = Ui {
            keys: true,
            ..Ui::default()
        };
        view.refresh();
        ui.draw(&mut view, NOW, (80, 20));
        store
            .append(&event(2, 0, "t1", "said", json!({"text": "after"})))
            .unwrap();
        for key in [Key::Down, Key::Up, Key::Home, Key::End] {
            ui.press(key, &view, NOW);
            assert!(
                !ui.draw(&mut view, NOW, (80, 20))
                    .join("\n")
                    .contains("after")
            );
        }
        ui.press(Key::Open, &view, NOW);
        assert!(
            ui.draw(&mut view, NOW, (80, 20))
                .join("\n")
                .contains("after")
        );
        store
            .append(&event(3, 0, "t1", "said", json!({"text": "latest"})))
            .unwrap();
        for key in [Key::PageUp, Key::PageDown, Key::Home, Key::End] {
            ui.press(key, &view, NOW);
            assert!(
                !ui.draw(&mut view, NOW, (80, 20))
                    .join("\n")
                    .contains("latest")
            );
        }
        view.refresh();
        assert!(
            ui.draw(&mut view, NOW, (80, 20))
                .join("\n")
                .contains("latest")
        );
        store
            .append(&event(4, 0, "t1", "said", json!({"text": "returned"})))
            .unwrap();
        ui.press(Key::Back, &view, NOW);
        assert!(
            ui.draw(&mut view, NOW, (80, 20))
                .join("\n")
                .contains("returned")
        );
    }

    #[test]
    fn streamed_events_retry_partial_lines_skip_bad_records_and_reset_after_rewrite() {
        let h = home();
        let path = h.0.join("events.jsonl");
        let first =
            serde_json::to_vec(&event(1, 0, "t1", "said", json!({"text": "first"}))).unwrap();
        let second =
            serde_json::to_vec(&event(2, 0, "t1", "said", json!({"text": "other"}))).unwrap();
        let mut bytes = first.clone();
        bytes.extend_from_slice(b"\ninvalid\n");
        bytes.extend_from_slice(&second[..second.len() / 2]);
        fs::write(&path, &bytes).unwrap();
        let mut tail = Tail::default();
        tail.read(&path, |_| None);
        assert_eq!(tail.words.as_ref().unwrap().0, "first");
        assert_eq!(tail.offset, first.len() as u64 + 9);
        tail.read(&path, |_| panic!("unchanged events must not be replayed"));
        assert_eq!(tail.log.len(), 1);
        let mut append = File::options().append(true).open(&path).unwrap();
        append.write_all(&second[second.len() / 2..]).unwrap();
        append.write_all(b"\n").unwrap();
        drop(append);
        tail.read(&path, |_| None);
        assert_eq!(tail.words.as_ref().unwrap().0, "other");
        assert_eq!(tail.log.len(), 2);
        fs::write(&path, [&first[..], b"\n"].concat()).unwrap();
        tail.read(&path, |_| None);
        assert_eq!(tail.words.as_ref().unwrap().0, "first");
        assert_eq!(tail.log.len(), 1);
        let changed = tail.stamp.as_ref().unwrap().modified + Duration::from_secs(2);
        fs::write(&path, [&second[..], b"\n"].concat()).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(changed))
            .unwrap();
        tail.read(&path, |_| None);
        assert_eq!(tail.words.as_ref().unwrap().0, "other");
        assert_eq!(tail.log.len(), 1);
    }

    // Run each measurement in a separate process with --release --ignored --nocapture.
    // Fixture creation is excluded from timing; no daemon or agent is started.
    fn measure_scale(tasks: usize, records: usize, recent: usize, detail: bool) {
        use std::hint::black_box;
        use std::io::BufWriter;
        use std::time::Instant;
        let h = home();
        let store = Store::new(&h.0);
        let record =
            serde_json::to_string(&event(1, 0, "t0", "said", json!({"text": "x".repeat(256)})))
                .unwrap();
        for i in 0..tasks {
            let id = format!("t{i}");
            store
                .save(&task(
                    &id,
                    "user",
                    "idle",
                    if i < recent { NOW } else { NOW - 2 * HOUR },
                    json!({}),
                ))
                .unwrap();
            store
                .save_prompt(&id, &"prompt paragraph\n\n".repeat(50))
                .unwrap();
            let mut file = BufWriter::new(File::create(store.events_path(&id)).unwrap());
            for _ in 0..records {
                writeln!(file, "{record}").unwrap();
            }
            file.flush().unwrap();
        }
        let mut view = View::new(&h.0, false);
        let draw = |view: &mut View| {
            if detail {
                black_box(view.task_view(
                    "t0",
                    NOW,
                    Some((100, 30)),
                    true,
                    Some(&mut Scroll::default()),
                ));
            } else {
                black_box(view.frame(NOW, Some((100, 30)), None));
            }
        };
        let started = Instant::now();
        view.refresh();
        draw(&mut view);
        let cold = started.elapsed();
        let started = Instant::now();
        for _ in 0..20 {
            view.refresh();
            draw(&mut view);
        }
        let warm = started.elapsed() / 20;
        let started = Instant::now();
        for _ in 0..20 {
            draw(&mut view);
        }
        let draw = started.elapsed() / 20;
        println!(
            "tasks={tasks} records/task={records} recent={recent} detail={detail} cold={cold:?} warm={warm:?} draw={draw:?}"
        );
    }

    #[test]
    #[ignore = "repeatable scale measurement"]
    fn scale_many_tasks() {
        measure_scale(1000, 1000, 10, false);
    }

    #[test]
    #[ignore = "repeatable scale measurement"]
    fn scale_large_log() {
        measure_scale(1, 200_000, 1, false);
    }

    #[test]
    #[ignore = "repeatable scale measurement"]
    fn scale_detail() {
        measure_scale(1000, 300, 1000, true);
    }

    /// A line broken into pieces of up to `room` columns, where `break_at` finds a place.
    fn wrap(line: &str, room: usize) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        breaks(&chars, room)
            .into_iter()
            .map(|r| chars[r].iter().collect())
            .collect()
    }

    #[test]
    fn a_command_is_shown_without_its_shell_and_what_was_cut_is_not_counted() {
        for (command, shown) in [
            (PWSH, "git status  --short; echo 'done'"),
            ("bash -lc 'cargo test'", "cargo test"),
            (r#"/bin/zsh -lc "echo \"hi\"""#, r#"echo "hi""#),
            ("cmd.exe /c dir", "dir"),
            // Cut short by the daemon: what it has.
            (
                r#""C:\pwsh.exe" -Command 'git log --oneline…(+20 chars)"#,
                "git log --oneline…",
            ),
            ("cargo test", "cargo test"),
            // What the daemon left out is not counted, as what the window cuts is not.
            ("git log…(+20 chars)", "git log…"),
            ("sh script.sh", "sh script.sh"),
            ("bash", "bash"),
        ] {
            assert_eq!(unshelled(uncounted(command)), shown, "{command}");
        }
    }

    #[test]
    fn paths_are_written_from_the_task_directory_only_where_they_start() {
        for (text, shown) in [
            ("/work/a.rs", "a.rs"),
            (r"D:\work\src\a.rs", r"src\a.rs"),
            (
                "cat /work/a /backup/work/b '/work/c'",
                "cat a /backup/work/b 'c'",
            ),
            ("--file=/work/x", "--file=x"),
            ("/workshop/a /work", "/workshop/a /work"),
            (
                "cat '/backup(2025)/work/a.rs'",
                "cat '/backup(2025)/work/a.rs'",
            ),
            ("see (/work/a.rs)", "see (a.rs)"),
        ] {
            let cwd = if text.starts_with('D') {
                r"D:\work"
            } else {
                "/work"
            };
            assert_eq!(from_dir(text, cwd), shown, "{text}");
        }
    }

    #[test]
    fn a_task_view_without_a_window_keeps_the_latest_messages_and_what_came_between() {
        let h = home();
        let store = Store::new(&h.0);
        store.save_prompt("t1", "Go.").unwrap();
        store
            .save(&task("t1", "user", "running", NOW, json!({"turns": 0})))
            .unwrap();
        for i in 1..=25 {
            let at = 100_000 - i * 1_000;
            let said = json!({"text": format!("m{i}")});
            store.append(&event(2 * i, at, "t1", "said", said)).unwrap();
            let tool = json!({"name": "Bash", "detail": format!("c{i}")});
            store
                .append(&event(2 * i + 1, at, "t1", "tool", tool))
                .unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let text = view.task_frame("t1", NOW, None, false).join("\n");
        assert!(
            text.contains("\n\n› Go.\n\n• m6\n  └ Run c6\n\n• m7\n"),
            "{text}"
        );
        assert!(text.ends_with("\n\n• m25\n  └ Run c25"), "{text}");
        assert!(!text.contains("c5"), "{text}");
    }

    #[test]
    fn powershell_tool_uses_the_shell_command_label() {
        assert_eq!(
            tool_call("PowerShell", "Get-ChildItem", ""),
            ("Run".into(), "Get-ChildItem".into())
        );
    }

    #[test]
    fn tool_updates_replace_the_matching_row_without_counting_again() {
        let mut tail = Tail::default();
        for (seq, kind, data) in [
            (
                1,
                "tool",
                json!({"id": "a", "name": "use_tool", "detail": ""}),
            ),
            (
                2,
                "tool",
                json!({"id": "b", "name": "read_file", "detail": "src/main.rs"}),
            ),
            (
                3,
                "tool_updated",
                json!({"id": "a", "name": "web__search", "detail": "pi rpc"}),
            ),
            (
                4,
                "tool_updated",
                json!({"id": "missing", "name": "ignored", "detail": ""}),
            ),
        ] {
            tail.absorb(&event(seq, seq, "t1", kind, data), || None);
        }
        assert_eq!(tail.tool_calls, 2);
        assert_eq!(tail.log.len(), 2);
        assert!(matches!(&tail.log[0].what, What::Tool { name, detail, .. }
            if name == "web__search" && detail == "pi rpc"));
        assert!(matches!(&tail.log[1].what, What::Tool { name, detail, .. }
            if name == "read_file" && detail == "src/main.rs"));
        assert_eq!(tail.log[0].at, event(1, 1, "t1", "tool", json!({})).ts);
    }

    #[test]
    fn the_latest_tool_calls_show_when_they_fill_the_window() {
        let h = home();
        let store = Store::new(&h.0);
        store
            .save(&task("t1", "user", "running", NOW, json!({"turns": 0})))
            .unwrap();
        let said = json!({"text": "Working."});
        store.append(&event(1, 20_000, "t1", "said", said)).unwrap();
        for i in 1..=10 {
            let tool = json!({"name": "Bash", "detail": format!("c{i}")});
            store
                .append(&event(i + 1, 10_000, "t1", "tool", tool))
                .unwrap();
        }
        let mut view = View::new(&h.0, false);
        view.refresh();
        let frame: Vec<String> = view
            .task_frame("t1", NOW, Some((60, 5)), false)
            .iter()
            .map(|l| strip_sgr(l))
            .collect();
        assert_eq!(
            frame[1..],
            ["…   Run c7", "    Run c8", "    Run c9", "    Run c10"],
            "{frame:#?}"
        );
    }

    #[test]
    fn wrapping_breaks_between_words_when_it_can() {
        assert_eq!(wrap("aaa bbb ccc", 7), ["aaa bbb", "ccc"]);
        assert_eq!(wrap("aaaaaaaaaa", 4), ["aaaa", "aaaa", "aa"]);
        assert_eq!(wrap("审查审查审查", 5), ["审查", "审查", "审查"]);
        // Chinese breaks between its characters, but not before closing punctuation.
        assert_eq!(wrap("审查 abc 审查审查", 6), ["审查", "abc 审", "查审查"]);
        assert_eq!(wrap("审查。审查", 4), ["审", "查。", "审查"]);
        assert_eq!(wrap("", 5), [""]);
    }
}
