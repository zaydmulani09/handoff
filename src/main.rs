mod inject;
mod procfs;
mod ready;
mod spawn;
mod sys;
mod trace;

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::fd::{IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::{Duration, Instant};

static SHIM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libhandoff_shim.so"));

const USAGE: &str = "usage: handoff [options] <pid> -- <command> [args...]
       handoff list <pid>

Starts <command> on the listening sockets of running process <pid>, waits
until the new process is accepting, stops the old one from accepting, lets it
finish its open connections, then stops it.

options:
  --drain-timeout <dur>   how long the old process may keep serving open
                          connections (default 30s)
  --term-timeout <dur>    how long to wait after the stop signal before
                          SIGKILL (default 10s)
  --ready-timeout <dur>   give up if the new process is not accepting by
                          then; the old process is left untouched (default 30s)
  --stop-signal <sig>     sent to the old process once drained (default TERM)
  --drain-signal <sig>    sent to the old process right after cutover, for
                          servers with a graceful shutdown signal (default none)
  --via <mode>            auto, preload, ptrace or systemd (default auto)
  --ready <mode>          auto, listen or watch (default auto)
  --only <addr:port>      hand over only this listener (repeatable)
  --as-old                run the new process with the old one's working
                          directory, environment, user and group
  --no-systemd-env        do not set LISTEN_FDS and LISTEN_PID
  --log <file>            write the new process's stdout and stderr here
                          (default: wherever the old process writes them)
  --pid-file <file>       write the new process's pid here
  --wait                  stay in the foreground until the new process exits
  -q, --quiet             only print errors
";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Via {
    Auto,
    Preload,
    Ptrace,
    Systemd,
}

#[derive(Clone, Copy, PartialEq)]
enum ReadyMode {
    Auto,
    Listen,
    Watch,
}

struct Opts {
    pid: i32,
    cmd: Vec<String>,
    drain_timeout: Duration,
    term_timeout: Duration,
    ready_timeout: Duration,
    stop_signal: i32,
    drain_signal: Option<i32>,
    via: Via,
    ready: ReadyMode,
    only: Vec<SocketAddr>,
    as_old: bool,
    systemd_env: bool,
    log: Option<PathBuf>,
    pid_file: Option<PathBuf>,
    wait: bool,
    quiet: bool,
}

struct Listener {
    inode: u64,
    addr: SocketAddr,
    fd: i32,
}

static mut QUIET: bool = false;

fn say(msg: String) {
    if unsafe { !QUIET } {
        let _ = writeln!(io::stderr(), "handoff: {}", msg);
    }
}

fn die(msg: String) -> ! {
    let _ = writeln!(io::stderr(), "handoff: error: {}", msg);
    exit(1);
}

fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (num, mul) = if let Some(v) = s.strip_suffix("ms") {
        (v, 0.001)
    } else if let Some(v) = s.strip_suffix('s') {
        (v, 1.0)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 60.0)
    } else if let Some(v) = s.strip_suffix('h') {
        (v, 3600.0)
    } else {
        (s, 1.0)
    };
    let n: f64 = num.parse().ok()?;
    if n < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(n * mul))
}

fn parse_signal(s: &str) -> Option<i32> {
    if let Ok(n) = s.parse::<i32>() {
        return Some(n);
    }
    let u = s.to_uppercase();
    let name = u.strip_prefix("SIG").unwrap_or(&u);
    Some(match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "TERM" => libc::SIGTERM,
        "WINCH" => libc::SIGWINCH,
        _ => return None,
    })
}

fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGQUIT => "SIGQUIT".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGUSR1 => "SIGUSR1".into(),
        libc::SIGUSR2 => "SIGUSR2".into(),
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGWINCH => "SIGWINCH".into(),
        n => format!("signal {}", n),
    }
}

fn parse_args(args: Vec<String>) -> Opts {
    let mut o = Opts {
        pid: 0,
        cmd: Vec::new(),
        drain_timeout: Duration::from_secs(30),
        term_timeout: Duration::from_secs(10),
        ready_timeout: Duration::from_secs(30),
        stop_signal: libc::SIGTERM,
        drain_signal: None,
        via: Via::Auto,
        ready: ReadyMode::Auto,
        only: Vec::new(),
        as_old: false,
        systemd_env: true,
        log: None,
        pid_file: None,
        wait: false,
        quiet: false,
    };
    let mut i = 0;
    let mut pid = None;
    let need = |i: usize, args: &Vec<String>| -> String {
        match args.get(i + 1) {
            Some(v) => v.clone(),
            None => die(format!("{} needs a value", args[i])),
        }
    };
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--" => {
                o.cmd = args[i + 1..].to_vec();
                break;
            }
            "-h" | "--help" => {
                print!("{}", USAGE);
                exit(0);
            }
            "-V" | "--version" => {
                println!("handoff {}", env!("CARGO_PKG_VERSION"));
                exit(0);
            }
            "-q" | "--quiet" => o.quiet = true,
            "--as-old" => o.as_old = true,
            "--no-systemd-env" => o.systemd_env = false,
            "--wait" => o.wait = true,
            "--drain-timeout" | "--term-timeout" | "--ready-timeout" => {
                let v = need(i, &args);
                let d = parse_duration(&v).unwrap_or_else(|| die(format!("bad duration {}", v)));
                match a {
                    "--drain-timeout" => o.drain_timeout = d,
                    "--term-timeout" => o.term_timeout = d,
                    _ => o.ready_timeout = d,
                }
                i += 1;
            }
            "--stop-signal" | "--drain-signal" => {
                let v = need(i, &args);
                let s = parse_signal(&v).unwrap_or_else(|| die(format!("unknown signal {}", v)));
                if a == "--stop-signal" {
                    o.stop_signal = s;
                } else {
                    o.drain_signal = Some(s);
                }
                i += 1;
            }
            "--via" => {
                let v = need(i, &args);
                o.via = match v.as_str() {
                    "auto" => Via::Auto,
                    "preload" => Via::Preload,
                    "ptrace" => Via::Ptrace,
                    "systemd" => Via::Systemd,
                    _ => die(format!("unknown --via mode {}", v)),
                };
                i += 1;
            }
            "--ready" => {
                let v = need(i, &args);
                o.ready = match v.as_str() {
                    "auto" => ReadyMode::Auto,
                    "listen" => ReadyMode::Listen,
                    "watch" => ReadyMode::Watch,
                    _ => die(format!("unknown --ready mode {}", v)),
                };
                i += 1;
            }
            "--only" => {
                let v = need(i, &args);
                let addr = parse_addr(&v).unwrap_or_else(|| die(format!("bad address {}", v)));
                o.only.push(addr);
                i += 1;
            }
            "--log" => {
                o.log = Some(PathBuf::from(need(i, &args)));
                i += 1;
            }
            "--pid-file" => {
                o.pid_file = Some(PathBuf::from(need(i, &args)));
                i += 1;
            }
            _ => {
                if a.starts_with('-') {
                    die(format!("unknown option {}\n\n{}", a, USAGE));
                }
                if pid.is_some() {
                    die(format!(
                        "unexpected argument {} (put the command after --)",
                        a
                    ));
                }
                pid = Some(
                    a.parse::<i32>()
                        .unwrap_or_else(|_| die(format!("bad pid {}", a))),
                );
            }
        }
        i += 1;
    }
    o.pid = pid.unwrap_or_else(|| die(USAGE.to_string()));
    if o.cmd.is_empty() {
        die(format!("missing command after --\n\n{}", USAGE));
    }
    o
}

fn parse_addr(s: &str) -> Option<SocketAddr> {
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Some(a);
    }
    if let Some(p) = s.strip_prefix(':') {
        return format!("0.0.0.0:{}", p).parse().ok();
    }
    if let Ok(p) = s.parse::<u16>() {
        return format!("0.0.0.0:{}", p).parse().ok();
    }
    None
}

fn find_listeners(pid: i32) -> Vec<Listener> {
    let table = procfs::tcp_table(pid);
    let mut out: Vec<Listener> = Vec::new();
    for (fd, ino) in procfs::socket_fds(pid) {
        if let Some(e) = table.get(&ino) {
            if e.state == procfs::TCP_LISTEN && !out.iter().any(|l| l.inode == ino) {
                out.push(Listener {
                    inode: ino,
                    addr: e.local,
                    fd,
                });
            }
        }
    }
    out
}

fn holders(inodes: &HashSet<u64>) -> HashMap<i32, Vec<(i32, u64)>> {
    let me = std::process::id() as i32;
    let mut out = HashMap::new();
    for p in procfs::pids() {
        if p == me {
            continue;
        }
        let hits: Vec<(i32, u64)> = procfs::socket_fds(p)
            .into_iter()
            .filter(|(_, i)| inodes.contains(i))
            .collect();
        if !hits.is_empty() {
            out.insert(p, hits);
        }
    }
    out
}

fn list(pid: i32) {
    if !procfs::exists(pid) {
        die(format!("no process {}", pid));
    }
    let ls = find_listeners(pid);
    println!("pid {} ({})", pid, procfs::cmdline(pid));
    if ls.is_empty() {
        println!("  no listening TCP sockets");
        return;
    }
    let inodes: HashSet<u64> = ls.iter().map(|l| l.inode).collect();
    let h = holders(&inodes);
    for l in &ls {
        let mut who: Vec<String> = h
            .iter()
            .filter(|(_, v)| v.iter().any(|(_, i)| *i == l.inode))
            .map(|(p, _)| format!("{} ({})", p, procfs::comm(*p)))
            .collect();
        who.sort();
        println!(
            "  {:<24} fd {:<4} inode {:<10} held by {}",
            l.addr.to_string(),
            l.fd,
            l.inode,
            who.join(", ")
        );
    }
}

fn resolve(cmd: &str, path_env: Option<&[u8]>) -> Option<PathBuf> {
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        let p = if p.is_absolute() {
            p
        } else {
            std::env::current_dir().ok()?.join(p)
        };
        return Some(p);
    }
    let path = path_env
        .map(|b| String::from_utf8_lossy(b).to_string())
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    for dir in path.split(':') {
        let c = Path::new(if dir.is_empty() { "." } else { dir }).join(cmd);
        if let Ok(m) = std::fs::metadata(&c) {
            use std::os::unix::fs::PermissionsExt;
            if m.is_file() && m.permissions().mode() & 0o111 != 0 {
                return Some(c);
            }
        }
    }
    None
}

fn wants_ptrace(path: &Path) -> (bool, &'static str) {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(_) => return (false, "unreadable"),
    };
    if data.starts_with(b"#!") {
        return (false, "script");
    }
    if data.len() < 64 || &data[0..4] != b"\x7fELF" || data[4] != 2 {
        return (false, "unknown format");
    }
    if data.windows(14).any(|w| w == b"\xff Go buildinf:") {
        return (true, "Go binary");
    }
    let phoff = u64::from_le_bytes(data[32..40].try_into().unwrap()) as usize;
    let phentsize = u16::from_le_bytes([data[54], data[55]]) as usize;
    let phnum = u16::from_le_bytes([data[56], data[57]]) as usize;
    for i in 0..phnum {
        let off = phoff + i * phentsize;
        if off + 4 > data.len() {
            break;
        }
        let ty = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
        if ty == 3 {
            return (false, "dynamic binary");
        }
    }
    (true, "static binary")
}

fn fnv(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn shim_path() -> io::Result<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let uid = unsafe { libc::geteuid() };
    let dir = if uid == 0 && Path::new("/run").is_dir() {
        PathBuf::from("/run/handoff")
    } else if let Ok(x) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(x).join("handoff")
    } else {
        PathBuf::from(format!("/tmp/handoff-{}", uid))
    };
    if std::fs::create_dir(&dir).is_ok() {
        let mode = if uid == 0 { 0o755 } else { 0o700 };
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode))?;
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a private directory",
            dir.display()
        )));
    }
    let file = dir.join(format!("libhandoff-{:016x}.so", fnv(SHIM)));
    if let Ok(existing) = std::fs::read(&file) {
        if existing == SHIM {
            return Ok(file);
        }
    }
    let tmp = dir.join(format!(".libhandoff-{}.tmp", std::process::id()));
    std::fs::write(&tmp, SHIM)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&tmp, &file)?;
    Ok(file)
}

fn clean_env(env: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for e in env {
        let key = e.split(|b| *b == b'=').next().unwrap_or(&[]).to_vec();
        match key.as_slice() {
            b"LISTEN_FDS" | b"LISTEN_PID" | b"LISTEN_FDNAMES" | b"HANDOFF_FDS"
            | b"HANDOFF_NOTIFY" => continue,
            b"LD_PRELOAD" => {
                let val = String::from_utf8_lossy(&e[11..]).to_string();
                let kept: Vec<&str> = val
                    .split([':', ' '])
                    .filter(|p| !p.is_empty() && !p.contains("libhandoff-"))
                    .collect();
                if !kept.is_empty() {
                    out.push(format!("LD_PRELOAD={}", kept.join(":")).into_bytes());
                }
            }
            _ => out.push(e),
        }
    }
    out
}

fn env_get<'a>(env: &'a [Vec<u8>], key: &str) -> Option<&'a [u8]> {
    let k = format!("{}=", key);
    env.iter()
        .find(|e| e.starts_with(k.as_bytes()))
        .map(|e| &e[k.len()..])
}

fn env_set(env: &mut Vec<Vec<u8>>, key: &str, val: &str) {
    let k = format!("{}=", key);
    env.retain(|e| !e.starts_with(k.as_bytes()));
    env.push(format!("{}{}", k, val).into_bytes());
}

fn ms(d: Duration) -> String {
    let m = d.as_secs_f64() * 1000.0;
    if m < 10.0 {
        format!("{:.2}ms", m)
    } else if m < 10000.0 {
        format!("{:.0}ms", m)
    } else {
        format!("{:.1}s", m / 1000.0)
    }
}

fn open_conns(roots: &[i32], ports: &HashSet<u16>) -> usize {
    let mut seen = HashSet::new();
    let none = HashSet::new();
    for p in procfs::tree(roots) {
        for (ino, local) in sys::connections(p, &none) {
            if ports.contains(&local.port()) {
                seen.insert(ino);
            }
        }
    }
    seen.len()
}

fn reap(pid: i32) -> Option<i32> {
    let mut st = 0;
    let r = unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG | libc::__WALL) };
    if r == pid {
        if libc::WIFEXITED(st) {
            return Some(libc::WEXITSTATUS(st));
        }
        if libc::WIFSIGNALED(st) {
            return Some(128 + libc::WTERMSIG(st));
        }
    }
    None
}

fn descendants() -> Vec<i32> {
    let me = std::process::id() as i32;
    procfs::tree(&[me])
        .into_iter()
        .filter(|p| *p != me)
        .collect()
}

fn reap_all(child: i32, status: &mut Option<i32>) {
    loop {
        let mut st = 0;
        let r = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG | libc::__WALL) };
        if r <= 0 {
            return;
        }
        if r == child && (libc::WIFEXITED(st) || libc::WIFSIGNALED(st)) {
            *status = Some(if libc::WIFEXITED(st) {
                libc::WEXITSTATUS(st)
            } else {
                128 + libc::WTERMSIG(st)
            });
        }
    }
}

fn holding(pids: &[i32], inodes: &HashSet<u64>) -> Vec<i32> {
    pids.iter()
        .copied()
        .filter(|p| {
            procfs::socket_fds(*p)
                .iter()
                .any(|(_, i)| inodes.contains(i))
        })
        .collect()
}

fn pick_main(child: i32, root_status: Option<i32>, list: &[i32], inodes: &HashSet<u64>) -> i32 {
    if root_status.is_none() {
        return child;
    }
    let me = std::process::id() as i32;
    let h = holding(list, inodes);
    h.iter()
        .copied()
        .find(|p| procfs::ppid(*p) == Some(me))
        .or_else(|| h.first().copied())
        .unwrap_or(child)
}

fn settle_main(child: i32, root_status: &mut Option<i32>, inodes: &HashSet<u64>) -> i32 {
    reap_all(child, root_status);
    if root_status.is_none() {
        let sid = procfs::session(child);
        let daemons: Vec<i32> = holding(&descendants(), inodes)
            .into_iter()
            .filter(|p| *p != child && procfs::session(*p) == Some(*p) && Some(*p) != sid)
            .collect();
        if !daemons.is_empty() {
            let end = Instant::now() + Duration::from_secs(5);
            while root_status.is_none() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
                reap_all(child, root_status);
            }
        }
    }
    pick_main(child, *root_status, &descendants(), inodes)
}

fn abort_new(child: i32, why: String) -> ! {
    sys::kill(-child, libc::SIGKILL);
    for p in descendants() {
        sys::kill(p, libc::SIGKILL);
    }
    let mut st = 0;
    unsafe { while libc::waitpid(-1, &mut st, libc::__WALL) > 0 {} }
    die(format!(
        "{}; stopped the new process, the old one was not touched",
        why
    ));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("list") {
        let pid = args
            .get(1)
            .and_then(|p| p.parse::<i32>().ok())
            .unwrap_or_else(|| die("usage: handoff list <pid>".into()));
        list(pid);
        return;
    }
    if args.is_empty() {
        eprint!("{}", USAGE);
        exit(2);
    }
    let o = parse_args(args);
    unsafe {
        QUIET = o.quiet;
    }
    run(o);
}

fn run(o: Opts) {
    let t0 = Instant::now();
    if !procfs::exists(o.pid) {
        die(format!("no process {}", o.pid));
    }
    let mut ls = find_listeners(o.pid);
    if ls.is_empty() {
        die(format!(
            "pid {} ({}) has no listening TCP sockets",
            o.pid,
            procfs::comm(o.pid)
        ));
    }
    if !o.only.is_empty() {
        ls.retain(|l| {
            o.only.iter().any(|w| {
                *w == l.addr
                    || (w.port() == l.addr.port()
                        && w.ip().is_unspecified()
                        && l.addr.ip().is_unspecified())
            })
        });
        if ls.is_empty() {
            die("none of the --only addresses match a listener".into());
        }
    }
    let names: Vec<String> = ls.iter().map(|l| l.addr.to_string()).collect();
    say(format!(
        "pid {} ({}) listens on {}",
        o.pid,
        procfs::comm(o.pid),
        names.join(", ")
    ));

    let inodes: HashSet<u64> = ls.iter().map(|l| l.inode).collect();
    let initial: Vec<i32> = {
        let mut v: Vec<i32> = holders(&inodes).keys().copied().collect();
        v.sort();
        v
    };

    let pidfd = sys::pidfd_open(o.pid).unwrap_or_else(|e| {
        die(format!(
            "{} (are you root, or is kernel.yama.ptrace_scope 0?)",
            e
        ))
    });
    let mut ours: Vec<RawFd> = Vec::new();
    for l in &ls {
        let fd = sys::pidfd_getfd(pidfd, l.fd).unwrap_or_else(|e| {
            die(format!(
                "{} on fd {} of pid {} (needs root or the same user with ptrace allowed)",
                e, l.fd, o.pid
            ))
        });
        if sys::fd_inode(fd) != Some(l.inode) {
            die(format!(
                "fd {} of pid {} changed while reading it",
                l.fd, o.pid
            ));
        }
        ours.push(fd);
    }

    let base_env: Vec<Vec<u8>> = if o.as_old {
        procfs::environ(o.pid)
            .unwrap_or_else(|| die(format!("cannot read environment of pid {}", o.pid)))
    } else {
        std::env::vars_os()
            .map(|(k, v)| {
                let mut b = k.as_bytes().to_vec();
                b.push(b'=');
                b.extend_from_slice(v.as_bytes());
                b
            })
            .collect()
    };
    let mut env = clean_env(base_env);
    let path = resolve(&o.cmd[0], env_get(&env, "PATH"))
        .unwrap_or_else(|| die(format!("{}: command not found", o.cmd[0])));

    let via = match o.via {
        Via::Auto => {
            let (p, _) = wants_ptrace(&path);
            if p {
                Via::Ptrace
            } else {
                Via::Preload
            }
        }
        v => v,
    };

    let mut pair = [0i32; 2];
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            0,
            pair.as_mut_ptr(),
        )
    } != 0
    {
        die(format!("socketpair: {}", io::Error::last_os_error()));
    }
    sys::set_nonblock(pair[0], true);
    let notify_ino = sys::fd_inode(pair[1]).unwrap_or(0);

    let n = ours.len();
    let fdlist: Vec<String> = ls
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}:{}", spawn::first_child_fd(0) + i as i32, l.inode))
        .collect();
    env_set(&mut env, "HANDOFF_FDS", &fdlist.join(","));
    env_set(
        &mut env,
        "HANDOFF_NOTIFY",
        &format!("{}:{}", spawn::first_child_fd(n), notify_ino),
    );
    if o.systemd_env || via == Via::Systemd {
        env_set(&mut env, "LISTEN_FDS", &n.to_string());
        let fdnames: Vec<String> = (0..n).map(|i| format!("handoff{}", i)).collect();
        env_set(&mut env, "LISTEN_FDNAMES", &fdnames.join(":"));
    }
    if via == Via::Preload {
        let shim =
            shim_path().unwrap_or_else(|e| die(format!("cannot write preload library: {}", e)));
        let mut v = shim.to_string_lossy().to_string();
        if let Some(old) = env_get(&env, "LD_PRELOAD") {
            v.push(':');
            v.push_str(&String::from_utf8_lossy(old));
        }
        env_set(&mut env, "LD_PRELOAD", &v);
    }

    let cwd = if o.as_old {
        let c = std::fs::read_link(format!("/proc/{}/cwd", o.pid))
            .unwrap_or_else(|e| die(format!("cannot read cwd of pid {}: {}", o.pid, e)));
        Some(CString::new(c.as_os_str().as_bytes()).unwrap())
    } else {
        None
    };
    let ids = if o.as_old {
        procfs::ids(o.pid).map(|i| (i.uid, i.gid, i.groups))
    } else {
        None
    };
    let log_fd = o.log.as_ref().map(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .unwrap_or_else(|e| die(format!("cannot open {}: {}", p.display(), e)))
            .into_raw_fd()
    });
    let (out_fd, err_fd) = match log_fd {
        Some(f) => (Some(f), Some(f)),
        None if !o.wait => (
            sys::pidfd_getfd(pidfd, 1).ok(),
            sys::pidfd_getfd(pidfd, 2).ok(),
        ),
        None => (None, None),
    };

    let spec = spawn::Spec {
        path: CString::new(path.as_os_str().as_bytes()).unwrap(),
        argv: o
            .cmd
            .iter()
            .map(|a| {
                CString::new(a.as_bytes())
                    .unwrap_or_else(|_| die("argument contains a NUL byte".into()))
            })
            .collect(),
        env: env.clone(),
        fds: ours.clone(),
        notify: Some(pair[1]),
        cwd,
        ids,
        setsid: !o.wait,
        stdout: out_fd,
        stderr: err_fd,
        trace: via == Via::Ptrace,
    };
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
    let child =
        spawn::spawn(&spec).unwrap_or_else(|e| die(format!("cannot start {}: {}", o.cmd[0], e)));
    sys::close(pair[1]);
    let mut closing: Vec<RawFd> = [out_fd, err_fd].into_iter().flatten().collect();
    closing.dedup();
    for fd in closing {
        sys::close(fd);
    }
    let mode_name = match via {
        Via::Preload => "preload",
        Via::Ptrace => "ptrace",
        Via::Systemd => "systemd",
        Via::Auto => "auto",
    };
    say(format!(
        "started pid {}: {} (via {})",
        child,
        o.cmd.join(" "),
        mode_name
    ));

    let deadline = Instant::now() + o.ready_timeout;
    let addrs: Vec<SocketAddr> = ls.iter().map(|l| l.addr).collect();
    let mut nonblock: Vec<Option<bool>> = vec![None; n];
    let mut listening: HashSet<usize> = HashSet::new();
    let mut all_listening_at: Option<Instant> = None;

    if via == Via::Ptrace {
        let child_fds: Vec<i32> = (0..n)
            .map(|i| spawn::first_child_fd(0) + i as i32)
            .collect();
        let mut tr = trace::Tracer::new(child, addrs.clone(), child_fds);
        if let Err(e) = tr.start() {
            abort_new(child, format!("tracing the new process failed: {}", e));
        }
        let mut notes = Vec::new();
        match tr.run(deadline, &mut notes) {
            Ok(trace::Outcome::Done) => {}
            Ok(trace::Outcome::Exited(code)) => abort_new(
                child,
                format!("new process exited with status {} before accepting", code),
            ),
            Err(e) => abort_new(child, format!("tracing the new process failed: {}", e)),
        }
        for note in notes {
            match note {
                trace::Note::Bound {
                    index,
                    nonblock: nb,
                } => nonblock[index] = Some(nb),
                trace::Note::Listening { index } => {
                    listening.insert(index);
                }
            }
        }
        if listening.len() == n {
            all_listening_at = Some(Instant::now());
        }
    }

    let listener_map: HashMap<u64, SocketAddr> = ls.iter().map(|l| (l.inode, l.addr)).collect();
    let mut root_status: Option<i32> = None;
    let ino_index: HashMap<u64, usize> = ls.iter().enumerate().map(|(i, l)| (l.inode, i)).collect();
    let mut last_watch = Instant::now() - Duration::from_secs(1);
    let grace = Duration::from_secs(3);
    loop {
        let mut buf = [0u8; 256];
        loop {
            let r = unsafe {
                libc::recv(
                    pair[0],
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if r <= 0 {
                break;
            }
            let msg = String::from_utf8_lossy(&buf[..r as usize]).to_string();
            let f: Vec<&str> = msg.split_whitespace().collect();
            let idx = f
                .get(1)
                .and_then(|v| v.parse::<u64>().ok())
                .and_then(|i| ino_index.get(&i).copied());
            match (f.first().copied(), idx) {
                (Some("B"), Some(i)) => nonblock[i] = Some(f.get(2) == Some(&"1")),
                (Some("L"), Some(i)) => {
                    listening.insert(i);
                    if listening.len() == n && all_listening_at.is_none() {
                        all_listening_at = Some(Instant::now());
                    }
                }
                _ => {}
            }
        }
        reap_all(child, &mut root_status);
        if let Some(code) = root_status {
            let left = holding(&descendants(), &inodes);
            if code != 0 || left.is_empty() {
                abort_new(
                    child,
                    format!("new process exited with status {} before accepting", code),
                );
            }
        }
        let mut ready = false;
        if o.ready == ReadyMode::Listen && listening.len() == n {
            ready = true;
        }
        if !ready
            && last_watch.elapsed() >= Duration::from_millis(10)
            && o.ready != ReadyMode::Listen
        {
            last_watch = Instant::now();
            let w = ready::watched(&descendants(), &listener_map);
            if w.len() == inodes.len() {
                ready = true;
            } else if o.ready == ReadyMode::Auto {
                if let Some(at) = all_listening_at {
                    if at.elapsed() > grace {
                        say("new process called listen() but is not seen waiting on the socket; going ahead".into());
                        ready = true;
                    }
                }
            }
        }
        if ready {
            break;
        }
        if Instant::now() > deadline {
            abort_new(
                child,
                format!(
                    "new process was not accepting after {}",
                    ms(o.ready_timeout)
                ),
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    sys::close(pair[0]);
    let inode_addrs: Vec<(u64, SocketAddr)> = ls.iter().map(|l| (l.inode, l.addr)).collect();
    let new_list = descendants();
    let new_tree: HashSet<i32> = new_list.iter().copied().collect();
    reap_all(child, &mut root_status);
    let mut main_pid = pick_main(child, root_status, &new_list, &inodes);
    if main_pid != child {
        say(format!(
            "pid {} exited after starting pid {} ({}), which owns the sockets now",
            child,
            main_pid,
            procfs::comm(main_pid)
        ));
    }
    let t_ready = t0.elapsed();
    say(format!(
        "pid {} is accepting on {} ({} after start)",
        main_pid,
        names.join(", "),
        ms(t_ready)
    ));

    let mut old_set: Vec<i32> = Vec::new();
    for p in procfs::tree(&initial) {
        if new_tree.contains(&p) || p == std::process::id() as i32 {
            continue;
        }
        old_set.push(p);
    }
    let mut cut_ok = true;
    for p in &old_set {
        let plan = inject::plan(*p, &inode_addrs);
        if plan.is_empty() {
            continue;
        }
        match inject::detach_listeners(*p, &plan) {
            Ok(r) => say(format!(
                "pid {} ({}) stopped accepting: {} fd{} swapped, {} epoll entr{} removed, {} thread{} paused {}",
                p,
                procfs::comm(*p),
                r.fds,
                if r.fds == 1 { "" } else { "s" },
                r.epoll_removed,
                if r.epoll_removed == 1 { "y" } else { "ies" },
                r.threads,
                if r.threads == 1 { "" } else { "s" },
                ms(r.paused)
            )),
            Err(e) => {
                cut_ok = false;
                say(format!("warning: could not stop pid {} from accepting: {}", p, e));
            }
        }
    }
    for (i, fd) in ours.iter().enumerate() {
        if let Some(nb) = nonblock[i] {
            sys::set_nonblock(*fd, nb);
        }
        sys::close(*fd);
    }

    let roots: Vec<i32> = initial
        .iter()
        .copied()
        .filter(|p| !new_tree.contains(p))
        .collect();
    if let Some(sig) = o.drain_signal {
        sys::kill(o.pid, sig);
        say(format!("sent {} to pid {}", signal_name(sig), o.pid));
    }
    let ports: HashSet<u16> = ls.iter().map(|l| l.addr.port()).collect();
    let drain_start = Instant::now();
    let mut last = usize::MAX;
    let mut last_print = Instant::now() - Duration::from_secs(10);
    let mut drained = false;
    loop {
        let c = open_conns(&roots, &ports);
        if c == 0 {
            drained = true;
            break;
        }
        if c != last && last_print.elapsed() >= Duration::from_secs(1) {
            say(format!(
                "pid {} still has {} open connection{}",
                o.pid,
                c,
                if c == 1 { "" } else { "s" }
            ));
            last = c;
            last_print = Instant::now();
        }
        if drain_start.elapsed() >= o.drain_timeout {
            say(format!(
                "drain timeout: pid {} still has {} open connection{}",
                o.pid,
                c,
                if c == 1 { "" } else { "s" }
            ));
            break;
        }
        if !procfs::exists(o.pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if drained {
        say(format!(
            "pid {} drained in {}",
            o.pid,
            ms(drain_start.elapsed())
        ));
    }

    if procfs::exists(o.pid) {
        sys::kill(o.pid, o.stop_signal);
        if sys::wait_exit(pidfd, o.term_timeout.as_millis() as u64) {
            say(format!(
                "pid {} exited after {}",
                o.pid,
                signal_name(o.stop_signal)
            ));
        } else {
            sys::kill(o.pid, libc::SIGKILL);
            sys::wait_exit(pidfd, 2000);
            say(format!(
                "pid {} did not exit after {} in {}, sent SIGKILL",
                o.pid,
                signal_name(o.stop_signal),
                ms(o.term_timeout)
            ));
        }
    } else {
        say(format!("pid {} already exited", o.pid));
    }
    for p in &roots {
        if *p != o.pid && procfs::exists(*p) && !procfs::tree(&[o.pid]).contains(p) {
            let mut anc = procfs::ppid(*p);
            let mut ours_child = false;
            while let Some(a) = anc {
                if a <= 1 {
                    break;
                }
                if a == o.pid {
                    ours_child = true;
                    break;
                }
                anc = procfs::ppid(a);
            }
            if !ours_child {
                say(format!(
                    "note: pid {} ({}) also held the socket and is still running",
                    p,
                    procfs::comm(*p)
                ));
            }
        }
    }
    sys::close(pidfd);
    if main_pid == child {
        let settled = settle_main(child, &mut root_status, &inodes);
        if settled != child {
            say(format!(
                "pid {} exited after starting pid {} ({}), which owns the sockets now",
                child,
                settled,
                procfs::comm(settled)
            ));
            main_pid = settled;
        }
    }
    if let Some(p) = &o.pid_file {
        if let Err(e) = std::fs::write(p, format!("{}\n", main_pid)) {
            say(format!(
                "warning: cannot write pid file {}: {}",
                p.display(),
                e
            ));
        }
    }
    say(format!(
        "done in {}, new pid {}",
        ms(t0.elapsed()),
        main_pid
    ));
    if !cut_ok {
        exit(3);
    }
    if o.wait {
        wait_foreground(main_pid);
    }
}

fn wait_foreground(child: i32) -> ! {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGUSR1,
            libc::SIGUSR2,
        ] {
            libc::sigaddset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        loop {
            if let Some(code) = reap(child) {
                exit(code);
            }
            let ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
            };
            let s = libc::sigtimedwait(&set, std::ptr::null_mut(), &ts);
            if s > 0 {
                libc::kill(child, s);
            }
        }
    }
}
