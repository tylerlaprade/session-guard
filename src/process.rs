use crate::Tool;
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

pub fn capture_output(mut child: Child, timeout: Duration) -> io::Result<Option<Output>> {
    let output = read_output(&mut child, timeout);
    if !matches!(output, Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    output
}

fn read_output(child: &mut Child, timeout: Duration) -> io::Result<Option<Output>> {
    let start = Instant::now();
    let mut pipes = [
        child.stdout.take().map(OwnedFd::from).map(File::from),
        child.stderr.take().map(OwnedFd::from).map(File::from),
    ];
    let mut ready: [_; 2] = std::array::from_fn(|index| libc::pollfd {
        fd: pipes[index].as_ref().map_or(-1, AsRawFd::as_raw_fd),
        events: libc::POLLIN,
        revents: 0,
    });
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if let Some(status) = child.try_wait()?
            && ready.iter().all(|pipe| pipe.fd < 0)
        {
            return Ok(Some(Output {
                status,
                stdout,
                stderr,
            }));
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        let poll_ms = i32::try_from(remaining.as_millis())
            .unwrap_or(i32::MAX)
            .clamp(1, 50);
        if unsafe { libc::poll(ready.as_mut_ptr(), 2, poll_ms) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        for ((descriptor, pipe), output) in ready
            .iter_mut()
            .zip(&mut pipes)
            .zip([&mut stdout, &mut stderr])
        {
            let Some(pipe) = pipe.as_mut().filter(|_| descriptor.revents != 0) else {
                continue;
            };
            match pipe.read(&mut buffer) {
                Ok(0) => descriptor.fd = -1,
                Ok(read) => output.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub command: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProcessLaunch {
    pub executable: std::path::PathBuf,
    pub arguments: Vec<String>,
}

pub fn pid_is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }

    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        return true;
    }

    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn boot_identifier() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut buffer = [0_u8; 128];
        let mut length = buffer.len();
        if unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &raw mut length,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return None;
        }
        String::from_utf8(buffer.get(..length)?.to_vec())
            .ok()
            .map(|value| value.trim_end_matches('\0').to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|value| value.trim().to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessExit {
    pub status: std::process::ExitStatus,
    pub detail: u32,
}

impl ProcessExit {
    #[cfg(target_os = "macos")]
    fn from_event(data: isize) -> Self {
        use std::os::unix::process::ExitStatusExt;
        // XNU packs the wait status in the low 16 bits and the exit reasons above it.
        let bits = data as u32;
        Self {
            status: std::process::ExitStatus::from_raw((bits & 0xffff) as i32),
            detail: bits & !0xffff,
        }
    }

    pub fn kernel_caused(self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.detail & libc::NOTE_EXIT_DETAIL_MASK != 0
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    pub fn kernel_reason(self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            if self.detail & libc::NOTE_EXIT_MEMORY != 0 {
                return "memory kill";
            }
            if self.detail & libc::NOTE_EXIT_CSERROR != 0 {
                return "code signing";
            }
            if self.detail & libc::NOTE_EXIT_DECRYPTFAIL != 0 {
                return "executable decryption";
            }
        }
        "unclassified"
    }
}

/// Kernel notice of watched processes' exits, each with its wait status.
// Apple's kqueue(2) calls NOTE_EXITSTATUS valid only for children, but the
// kernel reports it for any process the user may signal; a test pins that.
#[cfg(target_os = "macos")]
pub struct ExitWatch {
    queue: std::os::fd::OwnedFd,
}

#[cfg(target_os = "macos")]
impl ExitWatch {
    pub fn new() -> std::io::Result<Self> {
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            queue: unsafe { std::os::fd::FromRawFd::from_raw_fd(queue) },
        })
    }

    /// Starts watching `pid`; false when it has already exited.
    pub fn watch(&self, pid: i32) -> bool {
        let Ok(ident) = usize::try_from(pid) else {
            return false;
        };
        let change = libc::kevent {
            ident,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS | libc::NOTE_EXIT_DETAIL,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        (unsafe {
            libc::kevent(
                std::os::fd::AsRawFd::as_raw_fd(&self.queue),
                &raw const change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        }) == 0
    }

    /// Watched processes that exited, as (pid, wait status), waiting up to
    /// `timeout` for the first.
    pub fn exits(&self, timeout: std::time::Duration) -> Vec<(i32, ProcessExit)> {
        let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
        let wait = libc::timespec {
            tv_sec: libc::time_t::try_from(timeout.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(timeout.subsec_nanos()),
        };
        let count = unsafe {
            libc::kevent(
                std::os::fd::AsRawFd::as_raw_fd(&self.queue),
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                libc::c_int::try_from(events.len()).unwrap_or(libc::c_int::MAX),
                &raw const wait,
            )
        };
        events
            .iter()
            .take(usize::try_from(count).unwrap_or(0))
            .filter(|event| event.fflags & libc::NOTE_EXIT != 0)
            .filter_map(|event| {
                Some((
                    i32::try_from(event.ident).ok()?,
                    ProcessExit::from_event(event.data),
                ))
            })
            .collect()
    }
}

#[cfg(not(target_os = "macos"))]
pub struct ExitWatch;

#[cfg(not(target_os = "macos"))]
impl ExitWatch {
    pub fn new() -> std::io::Result<Self> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    pub fn watch(&self, _pid: i32) -> bool {
        false
    }

    pub fn exits(&self, timeout: std::time::Duration) -> Vec<(i32, ProcessExit)> {
        std::thread::sleep(timeout);
        Vec::new()
    }
}

/// Whether the kernel reports critical memory pressure, the level at which it
/// kills processes to reclaim memory.
#[cfg(target_os = "macos")]
pub fn memory_pressure_is_critical() -> bool {
    const CRITICAL: libc::c_int = 4;
    let mut level: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>();
    (unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    }) == 0
        && level >= CRITICAL
}

#[cfg(not(target_os = "macos"))]
pub fn memory_pressure_is_critical() -> bool {
    false
}

/// The exact argument vector a process was started with, from the kernel:
/// `ps` joins arguments with spaces, which cannot be replayed faithfully.
#[cfg(target_os = "macos")]
pub fn process_arguments(pid: i32) -> Option<Vec<String>> {
    parse_process_arguments(&process_arguments_buffer(pid)?)
}

#[cfg(target_os = "macos")]
pub fn process_launch(pid: i32) -> Option<ProcessLaunch> {
    let started = process_start_identity(pid).ok()?;
    let buffer = process_arguments_buffer(pid)?;
    // proc_pidpath's maximum path buffer is 4096 bytes on macOS.
    let mut executable = [0_u8; 4096];
    let length = unsafe {
        libc::proc_pidpath(
            pid,
            executable.as_mut_ptr().cast(),
            u32::try_from(executable.len()).ok()?,
        )
    };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    let raw = executable.get(..length)?.split(|byte| *byte == 0).next()?;
    let launch = ProcessLaunch {
        executable: String::from_utf8(raw.to_vec()).ok()?.into(),
        arguments: parse_process_arguments(&buffer)?,
    };
    (process_start_identity(pid).ok() == Some(started)).then_some(launch)
}

#[cfg(not(target_os = "macos"))]
pub fn process_launch(pid: i32) -> Option<ProcessLaunch> {
    let started = process_start_identity(pid).ok()?;
    let launch = ProcessLaunch {
        executable: std::fs::read_link(format!("/proc/{pid}/exe")).ok()?,
        arguments: process_arguments(pid)?,
    };
    (process_start_identity(pid).ok() == Some(started)).then_some(launch)
}

/// Several variables from one read of a process's environment.
#[cfg(target_os = "macos")]
pub fn process_environment_variables<const N: usize>(
    pid: i32,
    names: [&str; N],
) -> [Option<String>; N] {
    let buffer = process_arguments_buffer(pid);
    names.map(|name| {
        buffer
            .as_deref()
            .and_then(|buffer| parse_process_environment_variable(buffer, name))
    })
}

#[cfg(not(target_os = "macos"))]
pub fn process_environment_variables<const N: usize>(
    pid: i32,
    names: [&str; N],
) -> [Option<String>; N] {
    let environment = std::fs::read(format!("/proc/{pid}/environ")).ok();
    names.map(|name| {
        environment.as_deref().and_then(|environment| {
            environment
                .split(|byte| *byte == 0)
                .find_map(|entry| environment_value(entry, name))
        })
    })
}

#[cfg(target_os = "macos")]
fn process_arguments_buffer(pid: i32) -> Option<Vec<u8>> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut length = 0;
    if unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut buffer = vec![0_u8; length];
    if unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buffer.truncate(length);
    Some(buffer)
}

#[cfg(not(target_os = "macos"))]
pub fn process_arguments(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    raw.strip_suffix(&[0])
        .unwrap_or(&raw)
        .split(|byte| *byte == 0)
        .map(|argument| String::from_utf8(argument.to_vec()).ok())
        .collect()
}

/// `KERN_PROCARGS2` lays out argc, the executable path, NUL padding, and then
/// argc NUL-terminated arguments followed by the environment.
fn parse_process_arguments(buffer: &[u8]) -> Option<Vec<String>> {
    let (argc, strings) = process_strings(buffer)?;
    let arguments: Vec<String> = strings
        .take(argc)
        .map(|argument| String::from_utf8(argument.to_vec()).ok())
        .collect::<Option<_>>()?;
    (arguments.len() == argc).then_some(arguments)
}

fn parse_process_environment_variable(buffer: &[u8], name: &str) -> Option<String> {
    let (argc, strings) = process_strings(buffer)?;
    strings
        .skip(argc)
        .take_while(|entry| !entry.is_empty())
        .find_map(|entry| environment_value(entry, name))
}

fn process_strings(buffer: &[u8]) -> Option<(usize, impl Iterator<Item = &[u8]>)> {
    let argc = usize::try_from(i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?)).ok()?;
    let rest = buffer.get(4..)?;
    let executable_end = rest.iter().position(|byte| *byte == 0)?;
    let arguments_start = executable_end
        + rest
            .get(executable_end..)?
            .iter()
            .position(|byte| *byte != 0)?;
    Some((argc, rest.get(arguments_start..)?.split(|byte| *byte == 0)))
}

fn environment_value(entry: &[u8], name: &str) -> Option<String> {
    let value = entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
    String::from_utf8(value.to_vec()).ok()
}

#[cfg(target_os = "macos")]
pub fn process_directory(pid: i32) -> Option<std::path::PathBuf> {
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = i32::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let path = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
    Some(std::path::PathBuf::from(path.to_str().ok()?)).filter(|path| path.is_absolute())
}

#[cfg(not(target_os = "macos"))]
pub fn process_directory(pid: i32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

pub fn process_start_identity(pid: i32) -> Result<String> {
    if pid <= 0 {
        anyhow::bail!("invalid process id {pid}");
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>())?;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("kernel could not inspect start time for pid {pid}"));
    }
    let info = unsafe { info.assume_init() };
    let timestamp = i64::try_from(info.pbi_start_tvsec)?;
    let started = jiff::Timestamp::from_second(timestamp)
        .with_context(|| format!("invalid kernel start time for pid {pid}"))?;
    Ok(started.strftime("%a %b %-d %H:%M:%S %Y").to_string())
}

#[cfg(test)]
fn query_process_start_identity(pid: i32, timezone: &str) -> Result<String> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        // `lstart` is textual and otherwise inherits the caller's locale and
        // timezone. Hooks and the LaunchAgent do not necessarily share either,
        // so force one stable representation before persisting/comparing it.
        .env("LC_ALL", "C")
        .env("TZ", timezone)
        .output()
        .with_context(|| format!("failed to inspect start time for pid {pid}"))?;

    if !output.status.success() {
        anyhow::bail!("ps could not inspect start time for pid {pid}");
    }

    let identity = normalize_identity(&String::from_utf8_lossy(&output.stdout));
    if identity.is_empty() {
        anyhow::bail!("ps returned no start time for pid {pid}");
    }
    Ok(identity)
}

// `lstart` pads single-digit days with a second space ("Wed Jul  2 ...").
// Identities are compared across ps invocations whose column layouts differ
// (per-pid vs the batched snapshot), so collapse runs of whitespace before
// persisting or comparing.
#[cfg(test)]
fn normalize_identity(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One `ps` pass over every process, replacing per-PID spawns wherever many
/// sessions are checked at once. The registry's exclusive file lock is held
/// across those checks; per-PID `ps` calls there stall hook-driven
/// register/deregister commands, and codex kills its `SessionEnd` hook after
/// one second.
pub struct ProcessSnapshot {
    /// pid -> (start identity, lowercased command name)
    processes: std::collections::HashMap<i32, (String, String)>,
    rex_servers: std::sync::OnceLock<Vec<i32>>,
    arguments: fn(i32) -> Option<Vec<String>>,
    /// pid -> controlling terminal device, for processes that have one.
    ttys: std::collections::HashMap<i32, libc::dev_t>,
    /// Processes in their terminal's foreground process group.
    foreground: std::collections::HashSet<i32>,
}

impl ProcessSnapshot {
    pub fn capture() -> Result<Self> {
        let output = Command::new("ps")
            .args(["-axww", "-o", "pid=,lstart=,stat=,tdev=,comm="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()
            .context("failed to snapshot processes")?;

        if !output.status.success() {
            anyhow::bail!("ps could not snapshot processes");
        }

        Ok(Self::from_listing(
            &String::from_utf8_lossy(&output.stdout),
            process_arguments,
        ))
    }

    pub(crate) fn from_listing(listing: &str, arguments: fn(i32) -> Option<Vec<String>>) -> Self {
        let mut processes = std::collections::HashMap::new();
        let mut ttys = std::collections::HashMap::new();
        let mut foreground = std::collections::HashSet::new();
        for line in listing.lines() {
            let mut parts = line.split_whitespace();
            let Some(pid) = parts.next().and_then(|pid| pid.parse::<i32>().ok()) else {
                continue;
            };
            // lstart is always five fields: "Wed Jul  2 09:03:01 2026".
            let start: Vec<&str> = parts.by_ref().take(5).collect();
            if start.len() < 5 {
                continue;
            }
            let Some(state) = parts.next() else {
                continue;
            };
            if state.starts_with('Z') {
                continue;
            }
            if state.contains('+') {
                foreground.insert(pid);
            }
            let Some(device) = parts.next() else {
                continue;
            };
            if let Some(tty) = terminal_device(device) {
                ttys.insert(pid, tty);
            }
            let comm = parts.collect::<Vec<_>>().join(" ").to_ascii_lowercase();
            processes.insert(pid, (start.join(" "), comm));
        }

        Self {
            processes,
            rex_servers: std::sync::OnceLock::new(),
            arguments,
            ttys,
            foreground,
        }
    }

    /// Whether the process is in its terminal's foreground: for a shell, that
    /// it sits at its prompt rather than running a command.
    pub fn in_foreground(&self, pid: i32) -> bool {
        self.foreground.contains(&pid)
    }

    pub fn tty_has_foreground_job(&self, shell: i32) -> bool {
        self.ttys.get(&shell).is_some_and(|tty| {
            self.foreground
                .iter()
                .any(|pid| *pid != shell && self.ttys.get(pid) == Some(tty))
        })
    }

    pub fn waits_at_prompt(&self, shell: i32) -> bool {
        self.in_foreground(shell) && !self.tty_has_foreground_job(shell)
    }

    pub fn login_shell_in_front(&self, tty: &str) -> Option<i32> {
        let tty = device_at(tty)?;
        self.foreground.iter().copied().find(|pid| {
            self.ttys.get(pid) == Some(&tty)
                && self
                    .processes
                    .get(pid)
                    .is_some_and(|(_, comm)| comm.starts_with('-'))
        })
    }

    pub fn tty(&self, pid: i32) -> Option<String> {
        device_path(*self.ttys.get(&pid)?)
    }

    pub fn is_alive(&self, pid: i32) -> bool {
        self.processes.contains_key(&pid)
    }

    pub fn is_tool(&self, pid: i32, tool: Tool) -> bool {
        self.processes
            .get(&pid)
            .is_some_and(|(_, comm)| comm.contains(tool.as_str()))
    }

    pub fn identity_matches(&self, pid: i32, expected_start: &str) -> bool {
        self.processes
            .get(&pid)
            .is_some_and(|(start, _)| start == expected_start)
    }

    fn instances(&self, executable: &str) -> impl Iterator<Item = (i32, &str)> {
        let servers = (executable == crate::TerminalKind::Rex.usual_process_name())
            .then(|| self.rex_servers.get_or_init(|| self.rex_server_pids()));
        self.processes
            .iter()
            .filter_map(move |(&pid, (start, comm))| {
                let matched = match servers {
                    Some(pids) => pids.contains(&pid),
                    None => runs_executable(comm, executable),
                };
                matched.then_some((pid, start.as_str()))
            })
    }

    fn rex_server_pids(&self) -> Vec<i32> {
        let rex = crate::TerminalKind::Rex.usual_process_name();
        self.processes
            .iter()
            .filter(|(_, (_, comm))| runs_executable(comm, rex))
            .filter_map(|(&pid, _)| {
                let args = (self.arguments)(pid)?;
                let [_, command, action, ..] = args.as_slice() else {
                    return None;
                };
                (command == "server" && action == "run").then_some(pid)
            })
            .collect()
    }

    /// Whether a process running `executable` (final path component,
    /// lowercase) that started no later than `started_by` is still up. Tells a
    /// tab closed under a living terminal from a terminal that went down with
    /// its tabs: a terminal relaunched after the shell started cannot have
    /// owned it. Without a comparable start, any instance counts.
    pub fn instance_running_since(&self, executable: &str, started_by: Option<&str>) -> bool {
        let deadline = started_by.and_then(parse_identity);
        self.instances(executable)
            .any(|(_, start)| match (deadline, parse_identity(start)) {
                (Some(deadline), Some(start)) => start <= deadline,
                _ => true,
            })
    }
}

impl ProcessSnapshot {
    /// The terminal instance of `executable`: its oldest running process.
    pub fn instance_pid(&self, executable: &str) -> Option<i32> {
        self.instances(executable)
            .min_by_key(|(_, start)| parse_identity(start))
            .map(|(pid, _)| pid)
    }

    /// Start times of the running processes of `executable`. The oldest is the
    /// terminal instance itself, with its per-surface helpers being younger.
    pub fn instance_starts(&self, executable: &str) -> std::collections::BTreeSet<jiff::Timestamp> {
        self.instances(executable)
            .filter_map(|(_, start)| parse_identity(start))
            .collect()
    }
}

fn terminal_device(device: &str) -> Option<libc::dev_t> {
    let (major, minor) = device.split_once('/')?;
    Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
}

fn device_at(path: &str) -> Option<libc::dev_t> {
    use std::os::unix::fs::MetadataExt;
    libc::dev_t::try_from(std::fs::metadata(path).ok()?.rdev()).ok()
}

fn device_path(device: libc::dev_t) -> Option<String> {
    let mut name = [0_u8; 64];
    let found = unsafe {
        devname_r(
            device,
            libc::S_IFCHR,
            name.as_mut_ptr().cast(),
            i32::try_from(name.len()).ok()?,
        )
    };
    if found.is_null() {
        return None;
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&name).ok()?;
    Some(format!("/dev/{}", name.to_str().ok()?))
}

unsafe extern "C" {
    fn devname_r(
        device: libc::dev_t,
        kind: libc::mode_t,
        name: *mut libc::c_char,
        length: libc::c_int,
    ) -> *mut libc::c_char;
}

fn runs_executable(comm: &str, executable: &str) -> bool {
    if executable.contains('/') {
        comm.contains(executable)
    } else {
        comm.rsplit('/').next() == Some(executable)
    }
}

pub(crate) fn parse_identity(identity: &str) -> Option<jiff::Timestamp> {
    crate::timestamps::birth(identity).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessIdentityStatus {
    Alive,
    Gone,
    Unknown,
}

pub fn process_identity_status(pid: i32, expected_start: &str) -> ProcessIdentityStatus {
    if !pid_is_alive(pid) {
        return ProcessIdentityStatus::Gone;
    }

    observed_identity(expected_start, process_start_identity(pid))
}

pub(crate) fn observed_identity(
    expected_start: &str,
    observation: Result<String>,
) -> ProcessIdentityStatus {
    match observation {
        Ok(actual_start) if actual_start == expected_start => ProcessIdentityStatus::Alive,
        // The PID exists but belongs to a process started at a different time.
        Ok(_) => ProcessIdentityStatus::Gone,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error)
                == Some(libc::ESRCH) =>
        {
            ProcessIdentityStatus::Gone
        }
        Err(_) => ProcessIdentityStatus::Unknown,
    }
}

pub fn list_processes() -> Result<Vec<ProcInfo>> {
    let output = Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .context("failed to list processes")?;

    if !output.status.success() {
        anyhow::bail!("ps could not list processes");
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut processes = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        let Some(pid_end) = line.find(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = line[..pid_end].parse::<i32>() else {
            continue;
        };

        let rest = line[pid_end..].trim_start();
        let Some(ppid_end) = rest.find(char::is_whitespace) else {
            continue;
        };
        let Ok(ppid) = rest[..ppid_end].parse::<i32>() else {
            continue;
        };

        processes.push(ProcInfo {
            pid,
            ppid,
            command: rest[ppid_end..].trim_start().to_string(),
        });
    }

    Ok(processes)
}

pub fn last_read(tty: &str) -> std::io::Result<std::time::SystemTime> {
    std::fs::metadata(tty)?.accessed()
}

pub fn parent_pid(pid: i32) -> Option<i32> {
    i32::try_from(kernel_info(pid)?.pbi_ppid).ok()
}

pub fn controlling_terminal(pid: i32) -> Option<String> {
    device_path(libc::dev_t::from_ne_bytes(
        kernel_info(pid)?.e_tdev.to_ne_bytes(),
    ))
}

fn kernel_info(pid: i32) -> Option<libc::proc_bsdinfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    (written == size).then(|| unsafe { info.assume_init() })
}

/// Whether `ancestor` started `pid`, directly or through its descendants.
pub fn is_ancestor(ancestor: i32, pid: i32) -> bool {
    std::iter::successors(parent_pid(pid), |&parent| {
        parent_pid(parent).filter(|_| parent > 1)
    })
    .any(|parent| parent == ancestor)
}

/// The leader of the session a process belongs to.
pub fn session_leader(pid: i32) -> Option<i32> {
    let leader = unsafe { libc::getsid(pid) };
    (leader > 0).then_some(leader)
}

pub fn child_pids(pid: i32) -> Vec<i32> {
    pid_list(|buffer, size| unsafe { libc::proc_listchildpids(pid, buffer, size) })
}

pub fn pids_named(name: &str) -> Vec<i32> {
    pids_whose_name(|found| found == name.as_bytes())
}

/// For names known lowercased, as `ps -o comm=` reports them here; the kernel
/// keeps the executable's own case (`iTerm2`).
pub fn pids_named_ignoring_case(name: &str) -> Vec<i32> {
    pids_whose_name(|found| found.eq_ignore_ascii_case(name.as_bytes()))
}

fn pids_whose_name(matches: impl Fn(&[u8]) -> bool) -> Vec<i32> {
    pid_list(|buffer, size| unsafe { libc::proc_listallpids(buffer, size) })
        .into_iter()
        .filter(|&pid| {
            let mut buffer = [0_u8; 64];
            let length = unsafe { libc::proc_name(pid, buffer.as_mut_ptr().cast(), 64) };
            usize::try_from(length).is_ok_and(|length| matches(&buffer[..length.min(buffer.len())]))
        })
        .collect()
}

pub fn socket_peer_pid(socket: &impl std::os::fd::AsRawFd) -> Option<i32> {
    let mut pid: libc::pid_t = 0;
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<libc::pid_t>()).ok()?;
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &raw mut length,
        )
    };
    (result == 0).then_some(pid)
}

pub fn loopback_listener(port: u16, candidates: &[i32]) -> Option<i32> {
    let mut matching = candidates.iter().copied().filter(|&pid| {
        socket_descriptors(pid)
            .into_iter()
            .any(|descriptor| listens_on_loopback(pid, descriptor, port))
    });
    let owner = matching.next()?;
    matching.all(|pid| pid == owner).then_some(owner)
}

fn socket_descriptors(pid: i32) -> Vec<i32> {
    let size =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let Ok(capacity) = usize::try_from(size) else {
        return Vec::new();
    };
    let mut descriptors = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        capacity / std::mem::size_of::<libc::proc_fdinfo>()
    ];
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            descriptors.as_mut_ptr().cast(),
            size,
        )
    };
    let Ok(written) = usize::try_from(written) else {
        return Vec::new();
    };
    descriptors.truncate(written / std::mem::size_of::<libc::proc_fdinfo>());
    descriptors
        .into_iter()
        .filter(|descriptor| u32::try_from(libc::PROX_FDTYPE_SOCKET) == Ok(descriptor.proc_fdtype))
        .map(|descriptor| descriptor.proc_fd)
        .collect()
}

const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
const SOCKINFO_TCP: libc::c_int = 2;
const TSI_S_LISTEN: libc::c_int = 1;

// These layouts match sys/proc_info.h; libc does not expose the socket bindings.
#[repr(C)]
struct SocketFdInfo {
    _pfi: [u64; 3],
    psi: SocketInfo,
}

#[repr(C)]
struct SocketInfo {
    _soi_stat: libc::vinfo_stat,
    _soi_so: u64,
    _soi_pcb: u64,
    _soi_type: libc::c_int,
    _soi_protocol: libc::c_int,
    soi_family: libc::c_int,
    _soi_options: libc::c_short,
    _soi_linger: libc::c_short,
    _soi_state: libc::c_short,
    _soi_qlen: libc::c_short,
    _soi_incqlen: libc::c_short,
    _soi_qlimit: libc::c_short,
    _soi_timeo: libc::c_short,
    _soi_error: libc::c_ushort,
    _soi_oobmark: u32,
    _soi_rcv: [u32; 6],
    _soi_snd: [u32; 6],
    soi_kind: libc::c_int,
    _rfu_1: u32,
    soi_proto: SocketProtocolInfo,
}

#[repr(C)]
union SocketProtocolInfo {
    pri_tcp: TcpSockInfo,
    _pri_un: [u64; 66],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TcpSockInfo {
    tcpsi_ini: InSockInfo,
    tcpsi_state: libc::c_int,
    _tcpsi_timer: [libc::c_int; 4],
    _tcpsi_mss: libc::c_int,
    _tcpsi_flags: u32,
    _rfu_1: u32,
    _tcpsi_tp: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InSockInfo {
    _insi_fport: libc::c_int,
    insi_lport: libc::c_int,
    _insi_gencnt: u64,
    _insi_flags: u32,
    _insi_flow: u32,
    _insi_vflag: u8,
    _insi_ip_ttl: u8,
    _rfu_1: u32,
    _insi_faddr: [u32; 4],
    insi_laddr: [u32; 4],
    _insi_v4: u8,
    _insi_v6: [u32; 3],
}

fn listens_on_loopback(pid: i32, descriptor: i32, port: u16) -> bool {
    let mut info = std::mem::MaybeUninit::<SocketFdInfo>::zeroed();
    let Ok(size) = libc::c_int::try_from(std::mem::size_of::<SocketFdInfo>()) else {
        return false;
    };
    let written = unsafe {
        libc::proc_pidfdinfo(
            pid,
            descriptor,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return false;
    }
    let socket = unsafe { info.assume_init() }.psi;
    if socket.soi_family != libc::AF_INET || socket.soi_kind != SOCKINFO_TCP {
        return false;
    }
    let tcp = unsafe { socket.soi_proto.pri_tcp };
    tcp.tcpsi_state == TSI_S_LISTEN
        && u16::try_from(tcp.tcpsi_ini.insi_lport).map(u16::from_be) == Ok(port)
        && std::net::Ipv4Addr::from(u32::from_be(tcp.tcpsi_ini.insi_laddr[3]))
            == std::net::Ipv4Addr::LOCALHOST
}

fn pid_list(list: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int) -> Vec<i32> {
    let mut capacity = 256;
    loop {
        let mut pids = vec![0_i32; capacity];
        let Ok(size) = libc::c_int::try_from(pids.len() * std::mem::size_of::<i32>()) else {
            return Vec::new();
        };
        let Ok(count) = usize::try_from(list(pids.as_mut_ptr().cast(), size)) else {
            return Vec::new();
        };
        if count < capacity {
            pids.truncate(count);
            return pids;
        }
        capacity *= 2;
    }
}

pub fn command_exists(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|path| is_executable(path.join(name)))
    })
}

fn is_executable(path: impl AsRef<std::path::Path>) -> bool {
    let path = path.as_ref();
    if !path.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }

    #[cfg(not(unix))]
    {
        true
    }
}

pub fn app_is_running(app_name: &str) -> bool {
    Command::new("osascript")
        .args(["-e", include_str!("app_is_running.applescript"), app_name])
        .output()
        .ok()
        .and_then(|output| {
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim() == "true")
        })
        .unwrap_or(false)
}

pub fn cli_process_is_running(process_name: &str) -> bool {
    !pids_named_ignoring_case(process_name).is_empty()
}

#[cfg(test)]
mod tests {
    #[test]
    fn birth_identity_parser_keeps_the_existing_english_utc_grammar() {
        for wire in [
            "Sat Dec 5 12:34:56 2026",
            "Sat Dec 05 12:34:56 2026",
            "Sat Dec  5 12:34:56 2026",
        ] {
            let parsed = super::parse_identity(wire).unwrap();
            assert_eq!(
                parsed.strftime("%a %b %-d %H:%M:%S %Y").to_string(),
                "Sat Dec 5 12:34:56 2026"
            );
        }
        for wire in [
            "2026-12-10T12:34:56Z",
            "Fri Dec 10 12:34:56 2026",
            "Thu Dec 10 12:34:56 2026 +0000",
            "Thu Dec 10 12:34:56",
        ] {
            assert!(
                super::parse_identity(wire).is_none(),
                "accepted broader birth identity: {wire}"
            );
        }
    }

    #[test]
    fn arguments_keep_spaces_and_empty_strings_apart() {
        let mut buffer = 3_i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(b"/usr/local/bin/hx\0\0\0hx\0my notes.txt\0\0PATH=/bin\0");
        assert_eq!(
            parse_process_arguments(&buffer),
            Some(vec!["hx".into(), "my notes.txt".into(), String::new()])
        );
        assert_eq!(parse_process_arguments(&buffer[..10]), None);
    }

    #[test]
    fn arguments_keep_the_invoked_launcher_separate_from_argv_zero() {
        let mut buffer = 2_i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(
            b"/home/test/.local/bin/grok\0\0grok\0--no-leader\0HOME=/home/test\0",
        );
        assert_eq!(
            parse_process_arguments(&buffer),
            Some(vec!["grok".to_string(), "--no-leader".to_string()])
        );
        assert!(parse_process_arguments(&buffer[..10]).is_none());
    }

    #[test]
    fn environment_follows_the_arguments_up_to_the_first_empty_string() {
        let mut buffer = 2_i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(
            b"/bin/codex\0\0codex\0LAUNCHER_PID=7\0PATH=/bin\0SESSION_GUARD=no\0\0ptr_munge=\0",
        );
        assert_eq!(
            parse_process_environment_variable(&buffer, "PATH"),
            Some("/bin".into())
        );
        assert_eq!(
            parse_process_environment_variable(&buffer, "SESSION_GUARD"),
            Some("no".into())
        );
        assert_eq!(
            parse_process_environment_variable(&buffer, "LAUNCHER_PID=7"),
            None
        );
        assert_eq!(parse_process_environment_variable(&buffer, "codex"), None);
        assert_eq!(
            parse_process_environment_variable(&buffer, "ptr_munge"),
            None
        );
    }

    #[test]
    fn a_live_process_reports_the_environment_it_started_with() {
        let pid = std::process::id() as i32;
        assert_eq!(
            process_environment_variables(pid, ["HOME", "SESSION_GUARD_NO_SUCH_VARIABLE"]),
            [std::env::var("HOME").ok(), None]
        );
    }

    #[test]
    fn the_kernel_names_the_loopback_listener_and_the_socket_peer() {
        let own = std::process::id() as i32;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(loopback_listener(port, &[own]), Some(own));
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let client_port = client.local_addr().unwrap().port();
        assert_eq!(loopback_listener(client_port, &[own]), None);
        drop(listener);
        assert_eq!(loopback_listener(port, &[own]), None);

        let (left, _right) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(socket_peer_pid(&left), Some(own));
    }

    #[test]
    fn a_live_process_reports_its_own_arguments_and_directory() {
        let pid = std::process::id() as i32;
        assert_eq!(
            process_arguments(pid),
            Some(std::env::args().collect::<Vec<_>>())
        );
        assert_eq!(
            process_directory(pid),
            Some(std::env::current_dir().unwrap())
        );
        let launch = process_launch(pid).unwrap();
        assert_eq!(launch.executable, std::env::current_exe().unwrap());
        assert_eq!(launch.arguments, std::env::args().collect::<Vec<_>>());
    }

    use super::*;

    #[test]
    fn process_start_identity_is_normalized_to_utc() {
        let pid = std::process::id() as i32;
        let normalized = process_start_identity(pid).unwrap();
        let utc = query_process_start_identity(pid, "UTC").unwrap();
        let new_york = query_process_start_identity(pid, "America/New_York").unwrap();

        assert_eq!(normalized, utc);
        assert_ne!(utc, new_york, "test requires distinct timezone renderings");
    }

    #[test]
    fn a_process_that_exited_is_gone_before_its_parent_collects_it() {
        let mut child = Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let started = process_start_identity(pid).unwrap();
        assert_eq!(
            process_identity_status(pid, &started),
            ProcessIdentityStatus::Alive
        );
        drop(child.stdin.take());
        let mut exited = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id(),
                    exited.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        assert!(pid_is_alive(pid));
        assert_eq!(
            process_identity_status(pid, &started),
            ProcessIdentityStatus::Gone
        );
        child.wait().unwrap();
    }

    #[test]
    fn snapshot_agrees_with_per_pid_identity() {
        let pid = std::process::id() as i32;
        let snapshot = ProcessSnapshot::capture().unwrap();
        let identity = process_start_identity(pid).unwrap();

        assert!(snapshot.is_alive(pid));
        assert!(snapshot.identity_matches(pid, &identity));
        assert!(!snapshot.identity_matches(pid, "Wed Jan 1 00:00:00 2020"));
        assert!(!snapshot.is_alive(-1));
    }

    #[test]
    fn terminals_are_named_as_ps_names_them() {
        let output = Command::new("ps")
            .args(["-axww", "-o", "pid=,lstart=,tty="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()
            .unwrap();
        let snapshot = ProcessSnapshot::capture().unwrap();
        let listed = String::from_utf8(output.stdout).unwrap();
        let mut named = std::collections::HashSet::new();
        for line in listed.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [pid, start @ .., tty] = fields.as_slice() else {
                panic!("not a process: {line}");
            };
            let pid = pid.parse().unwrap();
            if !snapshot.identity_matches(pid, &start.join(" ")) {
                continue;
            }
            let expected = (*tty != "??").then(|| format!("/dev/{tty}"));
            let name = (!named.contains(tty)).then(|| snapshot.tty(pid));
            let device = expected.as_deref().and_then(device_at);
            let closed_since = expected.is_some() && device.is_none();
            if closed_since {
                continue;
            }
            assert_eq!(snapshot.ttys.get(&pid).copied(), device, "{line}");
            if let Some(name) = name {
                assert_eq!(name, expected, "{line}");
                named.insert(*tty);
            }
        }
        assert!(!named.is_empty());
    }

    #[test]
    fn a_listener_shared_by_two_processes_has_no_unique_owner() {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let own = i32::try_from(std::process::id()).unwrap();
        let descriptor = listener.as_raw_fd();
        let mut command = Command::new("/bin/sleep");
        command.arg("3600");
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(descriptor, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = crate::parked::Parked(command.spawn().unwrap());
        let child_pid = i32::try_from(child.0.id()).unwrap();
        assert_eq!(loopback_listener(port, &[own, own]), Some(own));
        assert_eq!(loopback_listener(port, &[own, child_pid]), None);
        drop(child);
        assert_eq!(loopback_listener(port, &[own, child_pid]), Some(own));
    }

    #[test]
    fn identities_parse_with_unpadded_days() {
        let early = parse_identity("Thu Jul 2 09:03:01 2026").unwrap();
        let late = parse_identity("Sat Jul 11 09:03:01 2026").unwrap();
        assert!(early < late);
        assert!(parse_identity("not a start time").is_none());
    }

    #[test]
    fn the_kernel_names_this_process_and_its_parent_and_children() {
        let own = std::process::id() as i32;
        let parent = parent_pid(own).unwrap();
        assert_eq!(parent, unsafe { libc::getppid() });
        assert!(child_pids(parent).contains(&own));
        let executable = std::env::current_exe().unwrap();
        let name = executable.file_name().unwrap().to_str().unwrap();
        let kernel_name: String = name.chars().take(2 * libc::MAXCOMLEN).collect();
        assert!(pids_named(&kernel_name).contains(&own));
        assert_eq!(pids_named("no-such-process-xyz"), Vec::<i32>::new());
    }

    #[test]
    fn the_rex_server_counts_as_the_terminal_and_its_app_does_not() {
        let server = crate::TerminalKind::Rex.usual_process_name();
        for bundled in [
            "/applications/rex beta.app/contents/helpers/rex server.rex/contents/macos/rex",
            "/users/me/library/application support/com.superlogical.rex/rexserver/versions/1853/rex server.app/contents/macos/rex",
        ] {
            assert!(runs_executable(bundled, server));
        }
        assert!(!runs_executable(
            "/applications/rex beta.app/contents/macos/rex",
            server
        ));
        assert!(runs_executable(
            "/applications/ghostty.app/contents/macos/ghostty",
            "ghostty"
        ));
        assert!(!runs_executable("/usr/bin/not-ghostty", "ghostty"));
    }

    #[test]
    fn instance_running_since_counts_only_processes_older_than_the_shell() {
        let snapshot = ProcessSnapshot::capture().unwrap();
        let executable = std::env::current_exe().unwrap();
        let executable = executable
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        let own_start = process_start_identity(std::process::id() as i32).unwrap();

        assert!(snapshot.instance_running_since(&executable, Some(&own_start)));
        assert!(snapshot.instance_running_since(&executable, None));
        assert!(snapshot.instance_running_since(&executable, Some("Fri Jan 1 00:00:00 2100")));
        assert!(!snapshot.instance_running_since(&executable, Some("Wed Jan 1 00:00:00 2020")));
        assert!(!snapshot.instance_running_since("no-such-terminal-xyz", None));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_kernel_exit_reason_preserves_the_wait_status() {
        use std::os::unix::process::ExitStatusExt;
        for (detail, reason) in [
            (libc::NOTE_EXIT_MEMORY | 0x8000_0000, "memory kill"),
            (libc::NOTE_EXIT_CSERROR, "code signing"),
            (libc::NOTE_EXIT_DECRYPTFAIL, "executable decryption"),
            (0, "unclassified"),
        ] {
            let exit = ProcessExit::from_event((detail | libc::SIGKILL as u32) as isize);
            assert_eq!(exit.status.signal(), Some(libc::SIGKILL));
            assert_eq!(exit.detail, detail);
            assert_eq!(exit.kernel_reason(), reason);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_exit_watch_reads_the_status_of_a_process_it_did_not_start() {
        use std::os::unix::process::ExitStatusExt;
        // The subshell exits at once, so launchd adopts the sleeper: the
        // process this test watches is not its child.
        let orphan = |script: &str| {
            let output = Command::new("/bin/sh")
                .args(["-c", &format!("({script}) >/dev/null 2>&1 & echo $!")])
                .output()
                .unwrap();
            String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap()
        };
        let watch = ExitWatch::new().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let go = folder.path().join("go");
        let exits = orphan(&format!(
            "while [ -d '{}' ] && [ ! -e '{}' ]; do sleep 0.05; done; exit 3",
            folder.path().display(),
            go.display()
        ));
        let killed = orphan("exec sleep 600");
        assert_ne!(parent_pid(exits), Some(std::process::id() as i32));
        assert!(watch.watch(exits));
        assert!(watch.watch(killed));
        std::fs::write(go, "").unwrap();
        assert_eq!(unsafe { libc::kill(killed, libc::SIGKILL) }, 0);
        let mut statuses = std::collections::HashMap::new();
        for _ in 0..10 {
            if statuses.len() < 2 {
                statuses.extend(watch.exits(std::time::Duration::from_secs(1)));
            }
        }
        assert_eq!(statuses[&exits].status.code(), Some(3));
        assert_eq!(statuses[&killed].status.signal(), Some(libc::SIGKILL));
        assert_eq!(statuses[&killed].kernel_reason(), "unclassified");
        assert!(!watch.watch(exits));
    }
}
