use crate::sys;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const NR_CLOSE: u64 = 3;
const NR_DUP2: u64 = 33;
const NR_SOCKET: u64 = 41;
const NR_BIND: u64 = 49;
const NR_LISTEN: u64 = 50;
const NR_EXECVE: u64 = 59;

pub enum Note {
    Bound { index: usize, nonblock: bool },
    Listening { index: usize },
}

enum Pending {
    Socket { ty: u64 },
    Bind { fd: u64, index: usize },
    Listen { index: usize },
}

#[derive(Default)]
struct Thread {
    in_syscall: bool,
    pending: Option<Pending>,
    detaching: bool,
    started: bool,
    stop_seen: bool,
}

pub struct Tracer {
    root: i32,
    addrs: Vec<SocketAddr>,
    child_fds: Vec<i32>,
    threads: HashMap<i32, Thread>,
    sock_types: HashMap<u64, u64>,
    claimed: HashMap<u64, usize>,
    listening: HashSet<usize>,
    detaching: bool,
}

pub enum Outcome {
    Done,
    Exited(i32),
}

impl Tracer {
    pub fn new(root: i32, addrs: Vec<SocketAddr>, child_fds: Vec<i32>) -> Tracer {
        let mut threads = HashMap::new();
        threads.insert(
            root,
            Thread {
                started: true,
                ..Default::default()
            },
        );
        Tracer {
            root,
            addrs,
            child_fds,
            threads,
            sock_types: HashMap::new(),
            claimed: HashMap::new(),
            listening: HashSet::new(),
            detaching: false,
        }
    }

    pub fn start(&mut self) -> io::Result<()> {
        let (_, st) = sys::waitpid(self.root, 0)?;
        if !libc::WIFSTOPPED(st) {
            return Err(io::Error::other(
                "new process exited before it could be traced",
            ));
        }
        let opts =
            libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_TRACECLONE | libc::PTRACE_O_TRACEEXEC;
        sys::ptrace(libc::PTRACE_SETOPTIONS, self.root, 0, opts as usize)?;
        sys::ptrace(libc::PTRACE_SYSCALL, self.root, 0, 0)?;
        Ok(())
    }

    pub fn run(&mut self, deadline: Instant, notes: &mut Vec<Note>) -> io::Result<Outcome> {
        loop {
            if !self.detaching
                && !self.listening.is_empty()
                && self.listening.len() == self.addrs.len()
            {
                self.begin_detach();
            }
            if !self.detaching && Instant::now() > deadline {
                self.begin_detach();
            }
            if self.detaching && self.threads.is_empty() {
                return Ok(Outcome::Done);
            }
            let (tid, st) = match sys::waitpid(-1, libc::WNOHANG) {
                Ok(v) => v,
                Err(e) => {
                    if e.raw_os_error() == Some(libc::ECHILD) {
                        return Ok(Outcome::Exited(-1));
                    }
                    return Err(e);
                }
            };
            if tid == 0 {
                std::thread::sleep(Duration::from_micros(200));
                continue;
            }
            if libc::WIFEXITED(st) || libc::WIFSIGNALED(st) {
                self.threads.remove(&tid);
                if tid == self.root {
                    let code = if libc::WIFEXITED(st) {
                        libc::WEXITSTATUS(st)
                    } else {
                        128 + libc::WTERMSIG(st)
                    };
                    return Ok(Outcome::Exited(code));
                }
                continue;
            }
            if !libc::WIFSTOPPED(st) {
                continue;
            }
            self.handle(tid, st, notes)?;
        }
    }

    fn begin_detach(&mut self) {
        self.detaching = true;
        let tids: Vec<i32> = self.threads.keys().copied().collect();
        for t in tids {
            if let Some(th) = self.threads.get_mut(&t) {
                if th.started && !th.detaching {
                    th.detaching = true;
                    sys::tgkill(self.root, t, libc::SIGSTOP);
                }
            }
        }
    }

    fn resume(&mut self, tid: i32, sig: i32) -> io::Result<()> {
        let th = self.threads.entry(tid).or_default();
        if th.detaching && th.stop_seen && th.pending.is_none() {
            let _ = sys::ptrace(libc::PTRACE_DETACH, tid, 0, sig as usize);
            self.threads.remove(&tid);
            return Ok(());
        }
        let req = if th.detaching && th.pending.is_none() {
            libc::PTRACE_CONT
        } else {
            libc::PTRACE_SYSCALL
        };
        if sys::ptrace(req, tid, 0, sig as usize).is_err() {
            self.threads.remove(&tid);
        }
        Ok(())
    }

    fn handle(&mut self, tid: i32, st: i32, notes: &mut Vec<Note>) -> io::Result<()> {
        let sig = libc::WSTOPSIG(st);
        let event = st >> 16;
        self.threads.entry(tid).or_default();
        if event == libc::PTRACE_EVENT_CLONE {
            let new = sys::geteventmsg(tid) as i32;
            self.threads.entry(new).or_default();
            return self.resume(tid, 0);
        }
        if event == libc::PTRACE_EVENT_EXEC {
            self.sock_types.clear();
            self.claimed.clear();
            return self.resume(tid, 0);
        }
        if event != 0 {
            return self.resume(tid, 0);
        }
        if sig == (libc::SIGTRAP | 0x80) {
            self.syscall_stop(tid, notes)?;
            return self.resume(tid, 0);
        }
        let th = self.threads.get_mut(&tid).unwrap();
        if sig == libc::SIGSTOP && !th.started {
            th.started = true;
            if self.detaching {
                th.detaching = true;
                let _ = sys::ptrace(libc::PTRACE_DETACH, tid, 0, 0);
                self.threads.remove(&tid);
                return Ok(());
            }
            return self.resume(tid, 0);
        }
        if sig == libc::SIGSTOP && th.detaching && !th.stop_seen {
            th.stop_seen = true;
            return self.resume(tid, 0);
        }
        if sig == libc::SIGTRAP && !th.started {
            th.started = true;
            return self.resume(tid, 0);
        }
        self.resume(tid, sig)
    }

    fn syscall_stop(&mut self, tid: i32, notes: &mut Vec<Note>) -> io::Result<()> {
        let mut regs = match sys::getregs(tid) {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        let th = self.threads.get_mut(&tid).unwrap();
        th.in_syscall = !th.in_syscall;
        if th.in_syscall {
            let nr = regs.orig_rax;
            if nr == NR_SOCKET {
                th.pending = Some(Pending::Socket { ty: regs.rsi });
            } else if nr == NR_CLOSE {
                self.sock_types.remove(&regs.rdi);
                self.claimed.remove(&regs.rdi);
            } else if nr == NR_BIND {
                let fd = regs.rdi;
                let len = (regs.rdx as usize).min(128);
                let ty = self.sock_types.get(&fd).copied();
                let stream = ty
                    .map(|t| t & 0xf == libc::SOCK_STREAM as u64)
                    .unwrap_or(true);
                if stream {
                    if let Some(addr) = crate::procfs::read_mem(tid, regs.rsi, len)
                        .and_then(|b| sys::parse_sockaddr(&b))
                    {
                        let taken: HashSet<usize> = self.claimed.values().copied().collect();
                        if let Some(index) = sys::find_listener(&addr, &self.addrs, &taken) {
                            regs.orig_rax = NR_DUP2;
                            regs.rdi = self.child_fds[index] as u64;
                            regs.rsi = fd;
                            sys::setregs(tid, &regs)?;
                            let nonblock = ty
                                .map(|t| t & libc::SOCK_NONBLOCK as u64 != 0)
                                .unwrap_or(false);
                            notes.push(Note::Bound { index, nonblock });
                            self.threads.get_mut(&tid).unwrap().pending =
                                Some(Pending::Bind { fd, index });
                        }
                    }
                }
            } else if nr == NR_LISTEN && self.claimed.contains_key(&regs.rdi) {
                th.pending = Some(Pending::Listen {
                    index: self.claimed[&regs.rdi],
                });
            } else if nr == NR_EXECVE {
                th.pending = None;
            }
            return Ok(());
        }
        let ret = regs.rax as i64;
        match th.pending.take() {
            Some(Pending::Socket { ty }) => {
                if ret >= 0 {
                    self.sock_types.insert(ret as u64, ty);
                }
            }
            Some(Pending::Bind { fd, index }) => {
                if ret == fd as i64 {
                    regs.rax = 0;
                    sys::setregs(tid, &regs)?;
                    self.claimed.insert(fd, index);
                }
            }
            Some(Pending::Listen { index }) => {
                if ret == 0 {
                    self.listening.insert(index);
                    notes.push(Note::Listening { index });
                }
            }
            None => {}
        }
        Ok(())
    }
}
