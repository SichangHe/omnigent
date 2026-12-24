//! Run a command in an inner PTY, answering status queries before tmux can, and
//! record the status it reports. A port of `relay` in
//! `omnigent/terminals/program_status.py`, which replaces itself with this.
//!
//! It sleeps until input, output or a signal arrives; it never polls.

mod parser;

use std::{
    ffi::{CString, OsString},
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    os::unix::ffi::OsStringExt,
    path::PathBuf,
    process::exit,
    ptr,
    sync::atomic::{AtomicI32, AtomicU64, Ordering::SeqCst},
    time::Duration,
};

use parser::{Event, Parser, Status};

const REPLY: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";
/// A child that stops reading its input cannot queue query replies without bound.
const UNSENT_INPUT_LIMIT: usize = 1 << 20;
/// How long the child has to exit after a stop signal, and its output to drain.
const GRACE: Duration = Duration::from_secs(2);
const HANDLED: [i32; 5] = [
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGWINCH,
    libc::SIGCHLD,
];

static CHILD: AtomicI32 = AtomicI32::new(0);
static MASTER: AtomicI32 = AtomicI32::new(-1);
/// Monotonic nanoseconds of the first stop signal or the child's exit; 0: neither yet.
static STOPPING_AT: AtomicU64 = AtomicU64::new(0);

fn now() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is valid for writes; async-signal-safe.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// Time left of the grace period; `None` while nothing is stopping.
fn grace_left() -> Option<Duration> {
    let since = STOPPING_AT.load(SeqCst);
    let spent = Duration::from_nanos(now().saturating_sub(since));
    (since != 0).then(|| GRACE.saturating_sub(spent))
}

fn stop(signal: i32) {
    let _ = STOPPING_AT.compare_exchange(0, now(), SeqCst, SeqCst);
    // SAFETY: plain system call; the child leads its own process group.
    unsafe { libc::killpg(CHILD.load(SeqCst), signal) };
}

fn copy_window_size() {
    // SAFETY: `size` is valid for the kernel to write and read.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(0, libc::TIOCGWINSZ, &mut size) == 0 {
            libc::ioctl(MASTER.load(SeqCst), libc::TIOCSWINSZ, &size);
        }
    }
}

/// Acts at once, even while a write to the terminal blocks. Only async-signal-safe calls.
extern "C" fn on_signal(signal: i32) {
    #[cfg(not(target_os = "macos"))]
    use libc::__errno_location as errno;
    #[cfg(target_os = "macos")]
    use libc::__error as errno;
    // SAFETY: errno belongs to the interrupted code, so it is put back.
    let before = unsafe { *errno() };
    match signal {
        libc::SIGWINCH => copy_window_size(),
        libc::SIGCHLD => {}
        _ => stop(signal),
    }
    unsafe { *errno() = before };
}

fn check(result: i32) -> io::Result<i32> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn read(fd: i32, buffer: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buffer` is valid for writes of its length.
    let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

fn write(fd: i32, data: &[u8]) -> io::Result<usize> {
    // SAFETY: `data` is valid for reads of its length.
    let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

fn write_all(fd: i32, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match write(fd, data) {
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Rare: another program made our terminal non-blocking.
            Err(e) if is_transient(&e) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

/// Sleep until one of `fds` is ready, a signal arrives or the time is up. `pselect`, as macOS
/// has no `ppoll`. Entries that are not ready become `None`.
fn wait_ready(
    readable: &mut [Option<i32>; 2],
    writable: &mut Option<i32>,
    timeout: Option<Duration>,
    sleep_mask: &libc::sigset_t,
) -> io::Result<()> {
    let timeout = timeout.map(|left| libc::timespec {
        tv_sec: left.as_secs() as _,
        tv_nsec: left.subsec_nanos() as _,
    });
    // SAFETY: the sets are initialized by `FD_ZERO`; our descriptors are among the first few,
    // far below `FD_SETSIZE`; everything outlives the call.
    unsafe {
        let (mut reads, mut writes) = (std::mem::zeroed(), std::mem::zeroed());
        libc::FD_ZERO(&mut reads);
        libc::FD_ZERO(&mut writes);
        let mut highest = 0;
        for &fd in readable.iter().flatten() {
            libc::FD_SET(fd, &mut reads);
            highest = highest.max(fd);
        }
        if let Some(fd) = *writable {
            libc::FD_SET(fd, &mut writes);
            highest = highest.max(fd);
        }
        check(libc::pselect(
            highest + 1,
            &mut reads,
            &mut writes,
            ptr::null_mut(),
            timeout.as_ref().map_or(ptr::null(), ptr::from_ref),
            sleep_mask,
        ))?;
        for entry in readable {
            *entry = entry.filter(|&fd| libc::FD_ISSET(fd, &reads));
        }
        *writable = writable.filter(|&fd| libc::FD_ISSET(fd, &writes));
    }
    Ok(())
}

/// The child's wait status once it has exited; exit code 1 if something else reaped it.
fn reap(child: i32) -> Option<i32> {
    let mut status = 0;
    // SAFETY: `status` is valid for writes.
    match check(unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) }) {
        Ok(0) => None,
        Ok(_) => Some(status),
        Err(error) => (error.raw_os_error() == Some(libc::ECHILD)).then_some(1 << 8),
    }
}

struct StateFile {
    path: PathBuf,
    app: String,
    status: Option<Status>,
}

impl StateFile {
    fn save(&self) {
        let temporary = self.path.with_extension("tmp");
        let written =
            fs::write(&temporary, self.to_json()).and_then(|()| fs::rename(&temporary, &self.path));
        if written.is_err() {
            // Observation failure must not terminate the interactive command.
            let _ = fs::remove_file(&self.path);
        }
    }

    fn to_json(&self) -> String {
        let mut json = format!(
            r#"{{"pid": {}, "relay_pid": {}, "status": "#,
            CHILD.load(SeqCst),
            std::process::id()
        );
        if let Some(status) = &self.status {
            let _ = write!(json, r#"{{"state": "{}""#, status.state);
            for (key, value) in [
                ("app", &status.app),
                ("id", &status.id),
                ("kind", &status.kind),
                ("message", &status.message),
            ] {
                let _ = write!(json, r#", "{key}": "#);
                push_json(&mut json, value.as_deref());
            }
            json.push('}');
        } else {
            json.push_str("null");
        }
        json.push('}');
        json
    }

    fn record(&mut self, report: Status) {
        let ours = report.app.as_ref() == Some(&self.app);
        if report.id.is_some() {
            return;
        }
        let status = if report.state == "clear" {
            if report.app.is_some() && !ours {
                return;
            }
            None
        } else if ours && self.status.as_ref() != Some(&report) {
            Some(report)
        } else {
            return;
        };
        self.status = status;
        self.save();
    }

    fn reset(&mut self, full: bool) {
        let ends_at_prompt = |s: &Status| ["working", "blocked", "idle"].contains(&&*s.state);
        if full || self.status.as_ref().is_some_and(ends_at_prompt) {
            self.status = None;
            self.save();
        }
    }
}

/// Values hold no control characters, so only quotes, backslashes and non-ASCII are escaped.
fn push_json(json: &mut String, value: Option<&str>) {
    let Some(value) = value else {
        return json.push_str("null");
    };
    json.push('"');
    for c in value.chars() {
        match c {
            '"' | '\\' => json.extend(['\\', c]),
            ' '..='~' => json.push(c),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(json, "\\u{unit:04x}");
                }
            }
        }
    }
    json.push('"');
}

/// Start the command in a new PTY; returns its process ID and the PTY's master side.
/// Unlike Python's, libc's `execvp` runs a script without a `#!` line with `/bin/sh`.
fn spawn(command: &[CString]) -> io::Result<(i32, i32)> {
    let mut arguments: Vec<_> = command.iter().map(|c| c.as_ptr()).collect();
    arguments.push(ptr::null());
    let mut master = -1;
    // SAFETY: all pointers are valid, `arguments` ends in null, and this process has 1 thread.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        check(libc::ioctl(0, libc::TIOCGWINSZ, &mut size))?;
        // If inherited as ignored, the kernel would reap the child and drop its status.
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        let child = check(libc::forkpty(
            &mut master,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::from_mut(&mut size).cast(),
        ))?;
        if child == 0 {
            libc::execvp(arguments[0], arguments.as_ptr());
            let error = io::Error::last_os_error();
            let name = command[0].to_string_lossy();
            let _ = write_all(
                2,
                format!("relay: cannot exec {name}: {error}\n").as_bytes(),
            );
            let missing = error.raw_os_error() == Some(libc::ENOENT);
            libc::_exit(if missing { 127 } else { 126 });
        }
        Ok((child, master))
    }
}

/// Install the handlers; returns the signal mask to sleep with.
fn handle_signals() -> io::Result<libc::sigset_t> {
    // SAFETY: zeroed values are valid for these C structures, then initialized by libc.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal as *const () as usize;
        libc::sigfillset(&mut action.sa_mask);
        for signal in HANDLED {
            check(libc::sigaction(signal, &action, ptr::null_mut()))?;
        }
        let mut mask = std::mem::zeroed();
        check(libc::sigprocmask(libc::SIG_BLOCK, ptr::null(), &mut mask))?;
        // Inherited as blocked, they would not wake us.
        for signal in HANDLED {
            libc::sigdelset(&mut mask, signal);
        }
        Ok(mask)
    }
}

/// Block the handled signals, or allow them again.
fn block_signals(how: i32) {
    // SAFETY: `set` is initialized by `sigemptyset`.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in HANDLED {
            libc::sigaddset(&mut set, signal);
        }
        libc::sigprocmask(how, &set, ptr::null_mut());
    }
}

/// Forward both ways until the child's output ends; `exit_status` is set once it is reaped.
fn forward(
    child: i32,
    master: i32,
    state: &mut StateFile,
    exit_status: &mut Option<i32>,
) -> io::Result<()> {
    let sleep_mask = handle_signals()?;
    // SAFETY: plain system calls on our own descriptor.
    unsafe {
        let flags = check(libc::fcntl(master, libc::F_GETFL))?;
        check(libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    }
    copy_window_size();
    state.save();
    let mut parser = Parser::new();
    let mut buffer = [0; 8192];
    let mut output = Vec::new();
    let mut unsent: Vec<u8> = Vec::new();
    let mut stdin_open = true;
    loop {
        // Blocked from here until `pselect` sleeps, so that no signal is missed in between.
        block_signals(libc::SIG_BLOCK);
        if exit_status.is_none() {
            *exit_status = reap(child);
            if exit_status.is_some() {
                // Drain buffered output, bounding descendants holding the PTY open.
                STOPPING_AT.store(now(), SeqCst);
            }
        }
        let left = grace_left();
        if left == Some(Duration::ZERO) {
            block_signals(libc::SIG_UNBLOCK);
            break;
        }
        // Queue input the child has not read instead of blocking on it.
        let may_read = stdin_open && unsent.is_empty();
        let mut readable = [Some(master), may_read.then_some(0)];
        let mut writable = (!unsent.is_empty()).then_some(master);
        let woken = wait_ready(&mut readable, &mut writable, left, &sleep_mask);
        block_signals(libc::SIG_UNBLOCK);
        match woken {
            Err(e) if is_transient(&e) => continue,
            woken => woken?,
        }
        if readable[0].is_some() {
            match read(master, &mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    output.clear();
                    parser.feed(&buffer[..n], &mut output, &mut |event| match event {
                        Event::Report(report) => state.record(report),
                        Event::Reset(full) => state.reset(full),
                        Event::Query if unsent.len() < UNSENT_INPUT_LIMIT => {
                            unsent.extend_from_slice(REPLY);
                        }
                        Event::Query => {}
                    });
                    write_all(1, &output)?;
                }
                Err(e) if is_transient(&e) => {}
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => return Err(e),
            }
        }
        if readable[1].is_some() {
            match read(0, &mut buffer) {
                Err(e) if is_transient(&e) => {}
                Ok(n) if n > 0 => unsent.extend_from_slice(&buffer[..n]),
                // The terminal is gone.
                _ => {
                    stdin_open = false;
                    stop(libc::SIGHUP);
                }
            }
        }
        if !unsent.is_empty() {
            match write(master, &unsent) {
                Ok(n) if n == unsent.len() => unsent = keep_small(unsent),
                Ok(n) => drop(unsent.drain(..n)),
                Err(e) if is_transient(&e) => {}
                Err(e) if e.raw_os_error() == Some(libc::EIO) => unsent.clear(),
                Err(e) => return Err(e),
            }
        }
    }
    write_all(1, &parser.finish())
}

/// Empty the queue, giving a large one's memory back.
fn keep_small(mut queue: Vec<u8>) -> Vec<u8> {
    queue.clear();
    queue.shrink_to(8192);
    queue
}

/// Wait for the child for the rest of the grace period, then kill it.
fn wait_or_kill(child: i32) -> i32 {
    let _ = STOPPING_AT.compare_exchange(0, now(), SeqCst, SeqCst);
    loop {
        if let Some(status) = reap(child) {
            return status;
        }
        if grace_left() == Some(Duration::ZERO) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut status = 0;
    // SAFETY: plain system calls; the child is ours and not reaped yet.
    unsafe {
        libc::killpg(child, libc::SIGKILL);
        libc::kill(child, libc::SIGKILL);
        while let Err(error) = check(libc::waitpid(child, &mut status, 0)) {
            if error.kind() != io::ErrorKind::Interrupted {
                return 1 << 8;
            }
        }
    }
    status
}

fn relay(path: PathBuf, app: String, command: &[CString]) -> io::Result<i32> {
    // SAFETY: a zeroed `termios` is valid and only used once `tcgetattr` has filled it.
    let mut original: libc::termios = unsafe { std::mem::zeroed() };
    check(unsafe { libc::tcgetattr(0, &mut original) })?;
    let (child, master) = spawn(command)?;
    CHILD.store(child, SeqCst);
    MASTER.store(master, SeqCst);
    let mut raw = original;
    // SAFETY: both structures are initialized.
    unsafe {
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSAFLUSH, &raw);
    }
    let mut state = StateFile {
        path,
        app,
        status: None,
    };
    let mut exit_status = None;
    let result = forward(child, master, &mut state, &mut exit_status);
    let exit_status = exit_status.unwrap_or_else(|| wait_or_kill(child));
    // SAFETY: `original` is initialized and `master` is ours.
    unsafe {
        libc::close(master);
        libc::tcsetattr(0, libc::TCSANOW, &original);
    }
    let _ = fs::remove_file(&state.path);
    result.map(|()| exit_status)
}

fn usage() -> ! {
    eprintln!("usage: omnigent-status-relay --state-file FILE --app NAME -- COMMAND [ARG...]");
    exit(2)
}

fn main() {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let [state_flag, path, app_flag, app, dashes, command @ ..] = &arguments[..] else {
        usage()
    };
    if state_flag != "--state-file" || app_flag != "--app" || dashes != "--" || command.is_empty() {
        usage()
    }
    let command: Vec<_> = command
        .iter()
        .map(|a| CString::new(a.clone().into_vec()).expect("arguments hold no zero byte"))
        .collect();
    let app = app.to_string_lossy().into_owned();
    match relay(PathBuf::from(path), app, &command) {
        Ok(status) if libc::WIFSIGNALED(status) => {
            let signal = libc::WTERMSIG(status);
            // SAFETY: plain system calls; end the way the child did.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
            exit(128 + signal)
        }
        Ok(status) => exit(libc::WEXITSTATUS(status)),
        Err(error) => {
            // `eprintln` would panic: often it is the terminal that has gone away.
            let _ = writeln!(io::stderr(), "relay: {error}");
            exit(1)
        }
    }
}
