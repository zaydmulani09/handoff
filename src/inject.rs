use crate::procfs;
use crate::sys;
use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const SYS_CLOSE: u64 = 3;
const SYS_MMAP: u64 = 9;
const SYS_MUNMAP: u64 = 11;
const SYS_SOCKET: u64 = 41;
const SYS_BIND: u64 = 49;
const SYS_LISTEN: u64 = 50;
const SYS_FCNTL: u64 = 72;
const SYS_EPOLL_CTL: u64 = 233;
const SYS_DUP3: u64 = 292;

pub struct FdPlan {
    pub fd: i32,
    pub addr: SocketAddr,
    pub flags: u32,
    pub epolls: Vec<i32>,
}

pub struct Report {
    pub threads: usize,
    pub paused: Duration,
    pub fds: usize,
    pub epoll_removed: usize,
}

pub fn plan(pid: i32, inodes: &[(u64, SocketAddr)]) -> Vec<FdPlan> {
    let socks = procfs::socket_fds(pid);
    let mut out = Vec::new();
    let mut epoll_regs: Vec<(i32, i32, Option<u64>)> = Vec::new();
    for ep in procfs::epoll_fds(pid) {
        for it in procfs::epoll_items(pid, ep) {
            epoll_regs.push((ep, it.tfd, it.ino));
        }
    }
    for (fd, ino) in socks {
        let addr = match inodes.iter().find(|(i, _)| *i == ino) {
            Some((_, a)) => *a,
            None => continue,
        };
        let epolls = epoll_regs
            .iter()
            .filter(|(_, tfd, i)| *tfd == fd && i.map(|x| x == ino).unwrap_or(true))
            .map(|(ep, _, _)| *ep)
            .collect();
        out.push(FdPlan {
            fd,
            addr,
            flags: procfs::fd_flags(pid, fd).unwrap_or(2),
            epolls,
        });
    }
    out
}

struct Tracee {
    pid: i32,
    tids: Vec<i32>,
    signals: Vec<(i32, i32)>,
}

impl Tracee {
    fn seize(pid: i32) -> io::Result<Tracee> {
        let mut t = Tracee {
            pid,
            tids: Vec::new(),
            signals: Vec::new(),
        };
        let mut seen: HashSet<i32> = HashSet::new();
        for _ in 0..5 {
            let mut fresh = false;
            for tid in procfs::tids(pid) {
                if seen.contains(&tid) {
                    continue;
                }
                seen.insert(tid);
                if sys::ptrace(libc::PTRACE_SEIZE, tid, 0, 0).is_err() {
                    continue;
                }
                if sys::ptrace(libc::PTRACE_INTERRUPT, tid, 0, 0).is_err() {
                    let _ = sys::ptrace(libc::PTRACE_DETACH, tid, 0, 0);
                    continue;
                }
                fresh = true;
                if t.wait_stop(tid)? {
                    t.tids.push(tid);
                }
            }
            if !fresh {
                break;
            }
        }
        if t.tids.is_empty() {
            return Err(io::Error::other(format!("could not attach to pid {}", pid)));
        }
        Ok(t)
    }

    fn wait_stop(&mut self, tid: i32) -> io::Result<bool> {
        loop {
            let (_, st) = sys::waitpid(tid, 0)?;
            if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
                return Ok(false);
            }
            if !libc::WIFSTOPPED(st) {
                continue;
            }
            let sig = libc::WSTOPSIG(st);
            let event = st >> 16;
            if event == libc::PTRACE_EVENT_STOP {
                return Ok(true);
            }
            if event != 0 {
                sys::ptrace(libc::PTRACE_CONT, tid, 0, 0)?;
                continue;
            }
            self.signals.push((tid, sig));
            sys::ptrace(libc::PTRACE_CONT, tid, 0, 0)?;
        }
    }

    fn step(&mut self, tid: i32, gadget: u64) -> io::Result<libc::user_regs_struct> {
        loop {
            sys::ptrace(libc::PTRACE_SINGLESTEP, tid, 0, 0)?;
            loop {
                let (_, st) = sys::waitpid(tid, 0)?;
                if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
                    return Err(io::Error::other("process exited during injection"));
                }
                if !libc::WIFSTOPPED(st) {
                    continue;
                }
                let sig = libc::WSTOPSIG(st);
                let event = st >> 16;
                if event == 0 && sig != libc::SIGTRAP {
                    self.signals.push((tid, sig));
                }
                break;
            }
            let r = sys::getregs(tid)?;
            if r.rip == gadget + 2 {
                return Ok(r);
            }
            if r.rip != gadget {
                return Err(io::Error::other(format!(
                    "unexpected rip {:#x} during injection",
                    r.rip
                )));
            }
        }
    }

    fn call(
        &mut self,
        tid: i32,
        base: &libc::user_regs_struct,
        gadget: u64,
        nr: u64,
        a: [u64; 6],
    ) -> io::Result<i64> {
        let mut r = *base;
        r.rax = nr;
        r.orig_rax = u64::MAX;
        r.rdi = a[0];
        r.rsi = a[1];
        r.rdx = a[2];
        r.r10 = a[3];
        r.r8 = a[4];
        r.r9 = a[5];
        r.rip = gadget;
        sys::setregs(tid, &r)?;
        let out = self.step(tid, gadget)?;
        Ok(out.rax as i64)
    }

    fn release(&mut self) {
        for tid in &self.tids {
            let _ = sys::ptrace(libc::PTRACE_DETACH, *tid, 0, 0);
        }
        for (tid, sig) in self.signals.drain(..) {
            sys::tgkill(self.pid, tid, sig);
        }
        self.tids.clear();
    }
}

impl Drop for Tracee {
    fn drop(&mut self) {
        self.release();
    }
}

fn find_gadget(pid: i32, regs: &libc::user_regs_struct) -> Option<u64> {
    if regs.rip >= 2 {
        if let Some(b) = procfs::read_mem(pid, regs.rip - 2, 2) {
            if b == [0x0f, 0x05] {
                return Some(regs.rip - 2);
            }
        }
    }
    let maps = std::fs::read_to_string(format!("/proc/{}/maps", pid)).ok()?;
    let mut regions: Vec<(u64, u64, bool)> = Vec::new();
    for line in maps.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 2 || !f[1].contains('x') {
            continue;
        }
        let (a, b) = f[0].split_once('-')?;
        let a = u64::from_str_radix(a, 16).ok()?;
        let b = u64::from_str_radix(b, 16).ok()?;
        let vdso = f.get(5).map(|n| *n == "[vdso]").unwrap_or(false);
        regions.push((a, b, vdso));
    }
    regions.sort_by_key(|r| r.2);
    for (a, b, _) in regions {
        let mut off = a;
        while off < b {
            let len = std::cmp::min(65536, (b - off) as usize);
            if let Some(buf) = procfs::read_mem(pid, off, len) {
                if let Some(i) = buf.windows(2).position(|w| w == [0x0f, 0x05]) {
                    return Some(off + i as u64);
                }
            }
            off += len as u64 - 1;
            if len < 2 {
                break;
            }
        }
    }
    None
}

pub fn detach_listeners(pid: i32, fds: &[FdPlan]) -> io::Result<Report> {
    let start = Instant::now();
    let mut t = Tracee::seize(pid)?;
    let tid = if t.tids.contains(&pid) {
        pid
    } else {
        t.tids[0]
    };
    let base = sys::getregs(tid)?;
    let gadget = find_gadget(pid, &base)
        .ok_or_else(|| io::Error::other("no syscall instruction found in target"))?;
    let threads = t.tids.len();
    let result = run(&mut t, tid, &base, gadget, pid, fds);
    let restore = sys::setregs(tid, &base);
    t.release();
    let paused = start.elapsed();
    let removed = result?;
    restore?;
    Ok(Report {
        threads,
        paused,
        fds: fds.len(),
        epoll_removed: removed,
    })
}

fn run(
    t: &mut Tracee,
    tid: i32,
    base: &libc::user_regs_struct,
    gadget: u64,
    pid: i32,
    fds: &[FdPlan],
) -> io::Result<usize> {
    let neg = |v: i64| v < 0 && v > -4096;
    let page = t.call(tid, base, gadget, SYS_MMAP, [0, 4096, 3, 0x22, u64::MAX, 0])?;
    if neg(page) {
        return Err(io::Error::other(format!(
            "mmap in target failed: {}",
            -page
        )));
    }
    let page = page as u64;
    let mut removed = 0;
    let mut failure = None;
    for p in fds {
        for ep in &p.epolls {
            let r = t.call(
                tid,
                base,
                gadget,
                SYS_EPOLL_CTL,
                [*ep as u64, 2, p.fd as u64, 0, 0, 0],
            )?;
            if r == 0 {
                removed += 1;
            }
        }
        let (family, local): (u64, SocketAddr) = match p.addr {
            SocketAddr::V4(_) => (libc::AF_INET as u64, "127.0.0.1:0".parse().unwrap()),
            SocketAddr::V6(_) => (libc::AF_INET6 as u64, "[::1]:0".parse().unwrap()),
        };
        let s = t.call(
            tid,
            base,
            gadget,
            SYS_SOCKET,
            [family, libc::SOCK_STREAM as u64, 0, 0, 0, 0],
        )?;
        if neg(s) {
            let r = t.call(tid, base, gadget, SYS_CLOSE, [p.fd as u64, 0, 0, 0, 0, 0])?;
            if neg(r) {
                failure = Some(format!("could not replace fd {} in pid {}", p.fd, pid));
            }
            continue;
        }
        let s = s as u64;
        let sa = sys::sockaddr_bytes(&local);
        sys::write_mem(pid, page, &sa)?;
        t.call(
            tid,
            base,
            gadget,
            SYS_BIND,
            [s, page, sa.len() as u64, 0, 0, 0],
        )?;
        t.call(tid, base, gadget, SYS_LISTEN, [s, 1, 0, 0, 0, 0])?;
        let nb = (p.flags & libc::O_NONBLOCK as u32) as u64;
        t.call(
            tid,
            base,
            gadget,
            SYS_FCNTL,
            [s, libc::F_SETFL as u64, nb, 0, 0, 0],
        )?;
        let cloexec = if p.flags & libc::O_CLOEXEC as u32 != 0 {
            libc::O_CLOEXEC as u64
        } else {
            0
        };
        let r = t.call(
            tid,
            base,
            gadget,
            SYS_DUP3,
            [s, p.fd as u64, cloexec, 0, 0, 0],
        )?;
        t.call(tid, base, gadget, SYS_CLOSE, [s, 0, 0, 0, 0, 0])?;
        if neg(r) {
            failure = Some(format!(
                "dup3 into fd {} of pid {} failed: errno {}",
                p.fd, pid, -r
            ));
        }
    }
    t.call(tid, base, gadget, SYS_MUNMAP, [page, 4096, 0, 0, 0, 0])?;
    if let Some(f) = failure {
        return Err(io::Error::other(f));
    }
    Ok(removed)
}
