use std::io;
use std::os::fd::RawFd;

pub fn err<T>(what: &str) -> io::Result<T> {
    let e = io::Error::last_os_error();
    Err(io::Error::new(e.kind(), format!("{}: {}", what, e)))
}

pub fn pidfd_open(pid: i32) -> io::Result<RawFd> {
    let r = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if r < 0 {
        return err("pidfd_open");
    }
    Ok(r as RawFd)
}

pub fn pidfd_getfd(pidfd: RawFd, fd: i32) -> io::Result<RawFd> {
    let r = unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd, fd, 0) };
    if r < 0 {
        return err("pidfd_getfd");
    }
    Ok(r as RawFd)
}

pub fn fd_inode(fd: RawFd) -> Option<u64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return None;
    }
    Some(st.st_ino)
}

pub fn close(fd: RawFd) {
    unsafe {
        libc::close(fd);
    }
}

pub fn wait_exit(pidfd: RawFd, ms: u64) -> bool {
    let mut p = libc::pollfd {
        fd: pidfd,
        events: libc::POLLIN,
        revents: 0,
    };
    let t = if ms > i32::MAX as u64 {
        i32::MAX
    } else {
        ms as i32
    };
    let r = unsafe { libc::poll(&mut p, 1, t) };
    r > 0
}

pub fn kill(pid: i32, sig: i32) -> bool {
    unsafe { libc::kill(pid, sig) == 0 }
}

pub fn tgkill(pid: i32, tid: i32, sig: i32) {
    unsafe {
        libc::syscall(libc::SYS_tgkill, pid, tid, sig);
    }
}

pub fn getregs(tid: i32) -> io::Result<libc::user_regs_struct> {
    let mut r: libc::user_regs_struct = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::ptrace(
            libc::PTRACE_GETREGS,
            tid,
            0,
            &mut r as *mut _ as *mut libc::c_void,
        )
    };
    if rc < 0 {
        return err("PTRACE_GETREGS");
    }
    Ok(r)
}

pub fn setregs(tid: i32, r: &libc::user_regs_struct) -> io::Result<()> {
    let rc = unsafe {
        libc::ptrace(
            libc::PTRACE_SETREGS,
            tid,
            0,
            r as *const _ as *const libc::c_void,
        )
    };
    if rc < 0 {
        return err("PTRACE_SETREGS");
    }
    Ok(())
}

pub fn ptrace(req: libc::c_uint, tid: i32, addr: usize, data: usize) -> io::Result<()> {
    let rc = unsafe {
        libc::ptrace(
            req,
            tid,
            addr as *mut libc::c_void,
            data as *mut libc::c_void,
        )
    };
    if rc < 0 {
        return err("ptrace");
    }
    Ok(())
}

pub fn geteventmsg(tid: i32) -> u64 {
    let mut v: libc::c_ulong = 0;
    unsafe {
        libc::ptrace(
            libc::PTRACE_GETEVENTMSG,
            tid,
            0,
            &mut v as *mut _ as *mut libc::c_void,
        );
    }
    v as u64
}

pub fn waitpid(pid: i32, flags: i32) -> io::Result<(i32, i32)> {
    loop {
        let mut st = 0;
        let r = unsafe { libc::waitpid(pid, &mut st, flags | libc::__WALL) };
        if r < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return err("waitpid");
        }
        return Ok((r, st));
    }
}

pub fn write_mem(pid: i32, addr: u64, data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/proc/{}/mem", pid))?;
    f.write_all_at(data, addr)?;
    Ok(())
}

pub fn set_nonblock(fd: RawFd, on: bool) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 {
            return;
        }
        let nf = if on {
            fl | libc::O_NONBLOCK
        } else {
            fl & !libc::O_NONBLOCK
        };
        if nf != fl {
            libc::fcntl(fd, libc::F_SETFL, nf);
        }
    }
}

pub fn sockaddr_bytes(a: &std::net::SocketAddr) -> Vec<u8> {
    match a {
        std::net::SocketAddr::V4(v) => {
            let mut s: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            s.sin_family = libc::AF_INET as u16;
            s.sin_port = v.port().to_be();
            s.sin_addr.s_addr = u32::from_ne_bytes(v.ip().octets());
            let p = &s as *const _ as *const u8;
            unsafe {
                std::slice::from_raw_parts(p, std::mem::size_of::<libc::sockaddr_in>()).to_vec()
            }
        }
        std::net::SocketAddr::V6(v) => {
            let mut s: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            s.sin6_family = libc::AF_INET6 as u16;
            s.sin6_port = v.port().to_be();
            s.sin6_addr.s6_addr = v.ip().octets();
            let p = &s as *const _ as *const u8;
            unsafe {
                std::slice::from_raw_parts(p, std::mem::size_of::<libc::sockaddr_in6>()).to_vec()
            }
        }
    }
}

pub fn parse_sockaddr(b: &[u8]) -> Option<std::net::SocketAddr> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    if b.len() < 2 {
        return None;
    }
    let fam = u16::from_ne_bytes([b[0], b[1]]) as i32;
    if fam == libc::AF_INET && b.len() >= 8 {
        let port = u16::from_be_bytes([b[2], b[3]]);
        let ip = Ipv4Addr::new(b[4], b[5], b[6], b[7]);
        return Some(SocketAddr::new(ip.into(), port));
    }
    if fam == libc::AF_INET6 && b.len() >= 24 {
        let port = u16::from_be_bytes([b[2], b[3]]);
        let mut o = [0u8; 16];
        o.copy_from_slice(&b[8..24]);
        return Some(SocketAddr::new(Ipv6Addr::from(o).into(), port));
    }
    None
}

pub fn addr_matches(want: &std::net::SocketAddr, have: &std::net::SocketAddr) -> bool {
    want == have
}

pub fn addr_matches_loose(want: &std::net::SocketAddr, have: &std::net::SocketAddr) -> bool {
    want.port() == have.port() && want.ip().is_unspecified() && have.ip().is_unspecified()
}

pub fn find_listener(
    want: &std::net::SocketAddr,
    list: &[std::net::SocketAddr],
    taken: &std::collections::HashSet<usize>,
) -> Option<usize> {
    let exact = |i: &usize| addr_matches(want, &list[*i]);
    let loose = |i: &usize| addr_matches_loose(want, &list[*i]);
    let all = 0..list.len();
    all.clone()
        .find(|i| !taken.contains(i) && exact(i))
        .or_else(|| all.clone().find(exact))
        .or_else(|| all.clone().find(|i| !taken.contains(i) && loose(i)))
        .or_else(|| all.clone().find(loose))
}

fn raw_name(fd: RawFd, peer: bool) -> Option<std::net::SocketAddr> {
    let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let p = &mut ss as *mut _ as *mut libc::sockaddr;
    let r = unsafe {
        if peer {
            libc::getpeername(fd, p, &mut len)
        } else {
            libc::getsockname(fd, p, &mut len)
        }
    };
    if r != 0 {
        return None;
    }
    let b = unsafe { std::slice::from_raw_parts(&ss as *const _ as *const u8, len as usize) };
    parse_sockaddr(b)
}

pub fn connections(
    pid: i32,
    skip: &std::collections::HashSet<u64>,
) -> Vec<(u64, std::net::SocketAddr)> {
    let mut out = Vec::new();
    let pidfd = match pidfd_open(pid) {
        Ok(f) => f,
        Err(_) => return out,
    };
    for (fd, ino) in crate::procfs::socket_fds(pid) {
        if skip.contains(&ino) {
            continue;
        }
        let dup = match pidfd_getfd(pidfd, fd) {
            Ok(d) => d,
            Err(_) => continue,
        };
        if fd_inode(dup) == Some(ino) {
            let mut ty: libc::c_int = 0;
            let mut tl = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let ok = unsafe {
                libc::getsockopt(
                    dup,
                    libc::SOL_SOCKET,
                    libc::SO_TYPE,
                    &mut ty as *mut _ as *mut libc::c_void,
                    &mut tl,
                )
            } == 0;
            if ok && ty == libc::SOCK_STREAM && raw_name(dup, true).is_some() {
                if let Some(local) = raw_name(dup, false) {
                    out.push((ino, local));
                }
            }
        }
        close(dup);
    }
    close(pidfd);
    out
}
