use crate::procfs;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;

const NR_POLL: i64 = 7;
const NR_SELECT: i64 = 23;
const NR_ACCEPT: i64 = 43;
const NR_PSELECT6: i64 = 270;
const NR_PPOLL: i64 = 271;
const NR_ACCEPT4: i64 = 288;

pub fn watched(roots: &[i32], listeners: &HashMap<u64, SocketAddr>) -> HashSet<u64> {
    let wanted: HashSet<u64> = listeners.keys().copied().collect();
    let mut out = HashSet::new();
    for pid in procfs::tree(roots) {
        let fds: HashMap<i32, u64> = procfs::socket_fds(pid).into_iter().collect();
        if !fds.values().any(|i| wanted.contains(i)) {
            continue;
        }
        for (_, local) in crate::sys::connections(pid, &wanted) {
            for (lino, la) in listeners {
                if la.port() == local.port()
                    && (la.ip().is_unspecified() || la.ip() == local.ip() || mapped(la, &local))
                {
                    out.insert(*lino);
                }
            }
        }
        for ep in procfs::epoll_fds(pid) {
            for it in procfs::epoll_items(pid, ep) {
                let ino = it.ino.or_else(|| fds.get(&it.tfd).copied());
                if let Some(i) = ino {
                    if wanted.contains(&i) {
                        out.insert(i);
                    }
                }
            }
        }
        for tid in procfs::tids(pid) {
            let (nr, args) = match procfs::syscall_info(pid, tid) {
                Some(v) => v,
                None => continue,
            };
            if args.len() < 2 {
                continue;
            }
            let mut check: Vec<i32> = Vec::new();
            match nr {
                NR_ACCEPT | NR_ACCEPT4 => check.push(args[0] as i32),
                NR_POLL | NR_PPOLL => {
                    let n = (args[1] as usize).min(4096);
                    if let Some(buf) = procfs::read_mem(pid, args[0], n * 8) {
                        for c in buf.chunks(8) {
                            let fd = i32::from_ne_bytes([c[0], c[1], c[2], c[3]]);
                            let ev = i16::from_ne_bytes([c[4], c[5]]);
                            if ev & libc::POLLIN != 0 {
                                check.push(fd);
                            }
                        }
                    }
                }
                NR_SELECT | NR_PSELECT6 => {
                    let n = (args[0] as usize).min(65536);
                    if args[1] != 0 && n > 0 {
                        let words = n.div_ceil(64);
                        if let Some(buf) = procfs::read_mem(pid, args[1], words * 8) {
                            for fd in 0..n {
                                if buf[fd / 8] & (1 << (fd % 8)) != 0 {
                                    check.push(fd as i32);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            for fd in check {
                if let Some(i) = fds.get(&fd) {
                    if wanted.contains(i) {
                        out.insert(*i);
                    }
                }
            }
        }
    }
    out
}

fn mapped(la: &SocketAddr, local: &SocketAddr) -> bool {
    match (la, local) {
        (SocketAddr::V4(a), SocketAddr::V6(b)) => b.ip().to_ipv4_mapped() == Some(*a.ip()),
        _ => false,
    }
}
