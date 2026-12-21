use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const TCP_LISTEN: u8 = 0x0A;

#[derive(Clone, Debug)]
pub struct TcpEntry {
    pub local: SocketAddr,
    pub state: u8,
}

pub fn pids() -> Vec<i32> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            if let Some(p) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) {
                out.push(p);
            }
        }
    }
    out
}

pub fn tids(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(format!("/proc/{}/task", pid)) {
        for e in rd.flatten() {
            if let Some(t) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) {
                out.push(t);
            }
        }
    }
    out.sort();
    out
}

pub fn exists(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{}/stat", pid)) {
        Ok(s) => stat_state(&s) != Some('Z'),
        Err(_) => false,
    }
}

fn stat_state(s: &str) -> Option<char> {
    let r = s.rfind(')')?;
    s[r + 1..].trim_start().chars().next()
}

pub fn ppid(pid: i32) -> Option<i32> {
    let s = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let r = s.rfind(')')?;
    let mut it = s[r + 1..].split_whitespace();
    it.next()?;
    it.next()?.parse().ok()
}

pub fn session(pid: i32) -> Option<i32> {
    let s = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let r = s.rfind(')')?;
    s[r + 1..].split_whitespace().nth(3)?.parse().ok()
}

pub fn comm(pid: i32) -> String {
    fs::read_to_string(format!("/proc/{}/comm", pid))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "?".to_string())
}

pub fn cmdline(pid: i32) -> String {
    let raw = fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
    raw.split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn children_map() -> HashMap<i32, Vec<i32>> {
    let mut m: HashMap<i32, Vec<i32>> = HashMap::new();
    for p in pids() {
        if let Some(pp) = ppid(p) {
            m.entry(pp).or_default().push(p);
        }
    }
    m
}

pub fn tree(roots: &[i32]) -> Vec<i32> {
    let m = children_map();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut stack: Vec<i32> = roots.to_vec();
    while let Some(p) = stack.pop() {
        if !seen.insert(p) {
            continue;
        }
        if exists(p) {
            out.push(p);
        }
        if let Some(c) = m.get(&p) {
            stack.extend(c.iter().copied());
        }
    }
    out
}

pub fn socket_fds(pid: i32) -> Vec<(i32, u64)> {
    let mut out = Vec::new();
    let rd = match fs::read_dir(format!("/proc/{}/fd", pid)) {
        Ok(r) => r,
        Err(_) => return out,
    };
    for e in rd.flatten() {
        let fd = match e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) {
            Some(f) => f,
            None => continue,
        };
        if let Ok(target) = fs::read_link(e.path()) {
            let t = target.to_string_lossy();
            if let Some(rest) = t.strip_prefix("socket:[") {
                if let Ok(ino) = rest.trim_end_matches(']').parse::<u64>() {
                    out.push((fd, ino));
                }
            }
        }
    }
    out.sort();
    out
}

pub fn epoll_fds(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let rd = match fs::read_dir(format!("/proc/{}/fd", pid)) {
        Ok(r) => r,
        Err(_) => return out,
    };
    for e in rd.flatten() {
        let fd = match e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) {
            Some(f) => f,
            None => continue,
        };
        if let Ok(target) = fs::read_link(e.path()) {
            if target.to_string_lossy() == "anon_inode:[eventpoll]" {
                out.push(fd);
            }
        }
    }
    out.sort();
    out
}

pub struct EpollItem {
    pub tfd: i32,
    pub ino: Option<u64>,
}

pub fn epoll_items(pid: i32, epfd: i32) -> Vec<EpollItem> {
    let mut out = Vec::new();
    let s = match fs::read_to_string(format!("/proc/{}/fdinfo/{}", pid, epfd)) {
        Ok(s) => s,
        Err(_) => return out,
    };
    for line in s.lines() {
        if !line.starts_with("tfd:") {
            continue;
        }
        let mut words = line.split_whitespace();
        let mut tfd = None;
        let mut ino = None;
        while let Some(w) = words.next() {
            if w == "tfd:" {
                tfd = words.next().and_then(|v| v.parse::<i32>().ok());
            } else if let Some(v) = w.strip_prefix("ino:") {
                ino = u64::from_str_radix(v, 16).ok();
            }
        }
        if let Some(t) = tfd {
            out.push(EpollItem { tfd: t, ino });
        }
    }
    out
}

pub fn fd_flags(pid: i32, fd: i32) -> Option<u32> {
    let s = fs::read_to_string(format!("/proc/{}/fdinfo/{}", pid, fd)).ok()?;
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("flags:") {
            return u32::from_str_radix(v.trim(), 8).ok();
        }
    }
    None
}

fn parse_v4(h: &str) -> Option<Ipv4Addr> {
    let v = u32::from_str_radix(h, 16).ok()?;
    let b = v.to_le_bytes();
    Some(Ipv4Addr::new(b[0], b[1], b[2], b[3]))
}

fn parse_v6(h: &str) -> Option<Ipv6Addr> {
    if h.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for i in 0..4 {
        let w = u32::from_str_radix(&h[i * 8..i * 8 + 8], 16).ok()?;
        bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    Some(Ipv6Addr::from(bytes))
}

fn parse_addr(s: &str, v6: bool) -> Option<SocketAddr> {
    let (h, p) = s.split_once(':')?;
    let port = u16::from_str_radix(p, 16).ok()?;
    let ip = if v6 {
        IpAddr::V6(parse_v6(h)?)
    } else {
        IpAddr::V4(parse_v4(h)?)
    };
    Some(SocketAddr::new(ip, port))
}

pub fn tcp_table(pid: i32) -> HashMap<u64, TcpEntry> {
    let mut out = HashMap::new();
    for (file, v6) in [("tcp", false), ("tcp6", true)] {
        let s = match fs::read_to_string(format!("/proc/{}/net/{}", pid, file)) {
            Ok(s) => s,
            Err(_) => continue,
        };
        for line in s.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 {
                continue;
            }
            let local = match parse_addr(f[1], v6) {
                Some(a) => a,
                None => continue,
            };
            let state = u8::from_str_radix(f[3], 16).unwrap_or(0);
            let inode = f[9].parse::<u64>().unwrap_or(0);
            if inode == 0 {
                continue;
            }
            out.insert(inode, TcpEntry { local, state });
        }
    }
    out
}

pub fn read_mem(pid: i32, addr: u64, len: usize) -> Option<Vec<u8>> {
    let mut f = fs::File::open(format!("/proc/{}/mem", pid)).ok()?;
    f.seek(SeekFrom::Start(addr)).ok()?;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

pub fn syscall_info(pid: i32, tid: i32) -> Option<(i64, Vec<u64>)> {
    let s = fs::read_to_string(format!("/proc/{}/task/{}/syscall", pid, tid)).ok()?;
    let mut it = s.split_whitespace();
    let nr = it.next()?.parse::<i64>().ok()?;
    let args = it
        .take(6)
        .filter_map(|w| u64::from_str_radix(w.trim_start_matches("0x"), 16).ok())
        .collect();
    Some((nr, args))
}

pub struct Ids {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
}

pub fn ids(pid: i32) -> Option<Ids> {
    let s = fs::read_to_string(format!("/proc/{}/status", pid)).ok()?;
    let mut uid = None;
    let mut gid = None;
    let mut groups = Vec::new();
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("Uid:") {
            uid = v.split_whitespace().nth(1).and_then(|x| x.parse().ok());
        } else if let Some(v) = line.strip_prefix("Gid:") {
            gid = v.split_whitespace().nth(1).and_then(|x| x.parse().ok());
        } else if let Some(v) = line.strip_prefix("Groups:") {
            groups = v
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
        }
    }
    Some(Ids {
        uid: uid?,
        gid: gid?,
        groups,
    })
}

pub fn environ(pid: i32) -> Option<Vec<Vec<u8>>> {
    let raw = fs::read(format!("/proc/{}/environ", pid)).ok()?;
    Some(
        raw.split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| p.to_vec())
            .collect(),
    )
}
