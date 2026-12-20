use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default, Clone)]
struct Stats {
    ok: u64,
    failed: u64,
    retried: u64,
    errors: BTreeMap<String, u64>,
    bodies: BTreeMap<String, u64>,
    first: BTreeMap<String, u128>,
    last: BTreeMap<String, u128>,
}

impl Stats {
    fn merge(&mut self, o: &Stats) {
        self.ok += o.ok;
        self.failed += o.failed;
        self.retried += o.retried;
        for (k, v) in &o.errors {
            *self.errors.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &o.bodies {
            *self.bodies.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &o.first {
            let e = self.first.entry(k.clone()).or_insert(*v);
            if *v < *e {
                *e = *v;
            }
        }
        for (k, v) in &o.last {
            let e = self.last.entry(k.clone()).or_insert(*v);
            if *v > *e {
                *e = *v;
            }
        }
    }
}

fn classify(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        ConnectionRefused => "connection refused".into(),
        ConnectionReset => "connection reset".into(),
        ConnectionAborted => "connection aborted".into(),
        TimedOut | WouldBlock => "timeout".into(),
        UnexpectedEof => "unexpected eof".into(),
        BrokenPipe => "broken pipe".into(),
        _ => format!("{}", e),
    }
}

fn request(addr: &SocketAddr, path: &str) -> Result<String, String> {
    let mut s = TcpStream::connect_timeout(addr, Duration::from_secs(2))
        .map_err(|e| format!("connect: {}", classify(&e)))?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    s.set_write_timeout(Some(Duration::from_secs(5))).ok();
    s.set_nodelay(true).ok();
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        path, addr
    );
    s.write_all(req.as_bytes()).map_err(|e| classify(&e))?;
    let mut buf = Vec::with_capacity(512);
    s.read_to_end(&mut buf).map_err(|e| classify(&e))?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some(v) => v,
        None => {
            return Err(if buf.is_empty() {
                "empty response".into()
            } else {
                "bad response".into()
            })
        }
    };
    let status = head.split_whitespace().nth(1).unwrap_or("");
    if status != "200" {
        return Err(format!("status {}", status));
    }
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length")
                && v.trim().parse::<usize>().ok() != Some(body.len())
            {
                return Err("truncated response".into());
            }
        }
    }
    let label: String = body.trim().chars().take(24).collect();
    if label.is_empty() {
        return Ok("(empty)".into());
    }
    Ok(label)
}

fn connect(addr: &SocketAddr) -> Result<TcpStream, String> {
    let s = TcpStream::connect_timeout(addr, Duration::from_secs(2))
        .map_err(|e| format!("connect: {}", classify(&e)))?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    s.set_write_timeout(Some(Duration::from_secs(5))).ok();
    s.set_nodelay(true).ok();
    Ok(s)
}

fn keepalive_once(
    s: &mut TcpStream,
    addr: &SocketAddr,
    path: &str,
    got_any: &mut bool,
) -> Result<(String, bool), String> {
    let req = format!("GET {} HTTP/1.1\r\nHost: {}\r\n\r\n", path, addr);
    s.write_all(req.as_bytes()).map_err(|e| classify(&e))?;
    let mut buf: Vec<u8> = Vec::with_capacity(512);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = i + 4;
            break;
        }
        let n = s.read(&mut tmp).map_err(|e| classify(&e))?;
        if n == 0 {
            return Err(if buf.is_empty() {
                "closed before response".into()
            } else {
                "truncated response".into()
            });
        }
        *got_any = true;
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status = head.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut len = None;
    let mut close = false;
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse::<usize>().ok();
            }
            if k.eq_ignore_ascii_case("connection") && v.trim().eq_ignore_ascii_case("close") {
                close = true;
            }
        }
    }
    let len = len.ok_or_else(|| "no content-length".to_string())?;
    while buf.len() < header_end + len {
        let n = s.read(&mut tmp).map_err(|e| classify(&e))?;
        if n == 0 {
            return Err("truncated response".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    if status != "200" {
        return Err(format!("status {}", status));
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + len]).to_string();
    let label: String = body.trim().chars().take(24).collect();
    Ok((
        if label.is_empty() {
            "(empty)".into()
        } else {
            label
        },
        close,
    ))
}

fn request_keepalive(
    addr: &SocketAddr,
    path: &str,
    conn: &mut Option<TcpStream>,
    retries: &mut u64,
) -> Result<String, String> {
    let reused = conn.is_some();
    let mut s = match conn.take() {
        Some(s) => s,
        None => connect(addr)?,
    };
    let mut got_any = false;
    match keepalive_once(&mut s, addr, path, &mut got_any) {
        Ok((label, close)) => {
            if !close {
                *conn = Some(s);
            }
            Ok(label)
        }
        Err(e) => {
            if reused && !got_any {
                *retries += 1;
                let mut s = connect(addr)?;
                let mut g = false;
                let (label, close) = keepalive_once(&mut s, addr, path, &mut g)?;
                if !close {
                    *conn = Some(s);
                }
                return Ok(label);
            }
            Err(e)
        }
    }
}

fn main() {
    let mut addrs: Vec<SocketAddr> = Vec::new();
    let mut conc = 8usize;
    let mut dur = 10.0f64;
    let mut every = 1.0f64;
    let mut path = "/".to_string();
    let mut kv = false;
    let mut quiet = false;
    let mut keepalive = false;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "-a" | "--addr" => {
                addrs.extend(v.to_socket_addrs().expect("bad address"));
                i += 1;
            }
            "-c" => {
                conc = v.parse().unwrap();
                i += 1;
            }
            "-d" => {
                dur = v.parse().unwrap();
                i += 1;
            }
            "-i" => {
                every = v.parse().unwrap();
                i += 1;
            }
            "-p" => {
                path = v;
                i += 1;
            }
            "--kv" => kv = true,
            "-q" => quiet = true,
            "-k" => keepalive = true,
            other => panic!("unknown argument {}", other),
        }
        i += 1;
    }
    if addrs.is_empty() {
        addrs.push("127.0.0.1:8000".parse().unwrap());
    }
    let start = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let shared: Arc<Vec<Mutex<Stats>>> =
        Arc::new((0..conc).map(|_| Mutex::new(Stats::default())).collect());
    let mut hs = Vec::new();
    for w in 0..conc {
        let stop = stop.clone();
        let shared = shared.clone();
        let addrs = addrs.clone();
        let path = path.clone();
        hs.push(thread::spawn(move || {
            let mut n = w;
            let mut conn: Option<TcpStream> = None;
            let mut retries = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let addr = addrs[(if keepalive { w } else { n }) % addrs.len()];
                n += 1;
                let before = retries;
                let r = if keepalive {
                    request_keepalive(&addr, &path, &mut conn, &mut retries)
                } else {
                    request(&addr, &path)
                };
                let t = start.elapsed().as_millis();
                let mut s = shared[w].lock().unwrap();
                s.retried += retries - before;
                match r {
                    Ok(label) => {
                        s.ok += 1;
                        *s.bodies.entry(label.clone()).or_default() += 1;
                        s.first.entry(label.clone()).or_insert(t);
                        s.last.insert(label, t);
                    }
                    Err(e) => {
                        s.failed += 1;
                        *s.errors.entry(e).or_default() += 1;
                    }
                }
            }
        }));
    }
    let total_of = || {
        let mut t = Stats::default();
        for m in shared.iter() {
            t.merge(&m.lock().unwrap());
        }
        t
    };
    let mut prev = Stats::default();
    let mut tick = 1u64;
    while start.elapsed().as_secs_f64() < dur {
        let next = Duration::from_secs_f64(every * tick as f64);
        let el = start.elapsed();
        if next > el {
            thread::sleep(
                (next - el).min(Duration::from_secs_f64((dur - el.as_secs_f64()).max(0.0))),
            );
        }
        if start.elapsed().as_secs_f64() > dur + 0.001 && next.as_secs_f64() > dur {
            break;
        }
        let cur = total_of();
        if !quiet {
            let mut parts = Vec::new();
            for (k, v) in &cur.bodies {
                let d = v - prev.bodies.get(k).copied().unwrap_or(0);
                parts.push(format!("{} {:>5}", k, d));
            }
            let failed = cur.failed - prev.failed;
            let mut errs = String::new();
            if failed > 0 {
                let kinds: Vec<String> = cur
                    .errors
                    .iter()
                    .filter(|(k, v)| **v > prev.errors.get(*k).copied().unwrap_or(0))
                    .map(|(k, _)| k.clone())
                    .collect();
                errs = format!("  ({})", kinds.join(", "));
            }
            println!(
                "[{:>5.1}s] ok {:>5}  failed {:>4}  | {}{}",
                start.elapsed().as_secs_f64(),
                cur.ok - prev.ok,
                failed,
                parts.join("  "),
                errs
            );
        }
        prev = cur;
        tick += 1;
    }
    stop.store(true, Ordering::Relaxed);
    for h in hs {
        h.join().unwrap();
    }
    let t = total_of();
    let elapsed = start.elapsed().as_secs_f64();
    if kv {
        println!("ok {}", t.ok);
        println!("failed {}", t.failed);
        println!("retried {}", t.retried);
        println!("seconds {:.3}", elapsed);
        for (k, v) in &t.bodies {
            println!(
                "body {} {} {} {}",
                k.replace(' ', "_"),
                v,
                t.first[k],
                t.last[k]
            );
        }
        for (k, v) in &t.errors {
            println!("error {} {}", v, k);
        }
    } else {
        let bodies: Vec<String> = t
            .bodies
            .iter()
            .map(|(k, v)| format!("{} {}", k, v))
            .collect();
        println!(
            "total: {} requests in {:.1}s, {} ok, {} failed  | {}",
            t.ok + t.failed,
            elapsed,
            t.ok,
            t.failed,
            bodies.join("  ")
        );
        if keepalive {
            println!(
                "  idle keep-alive connections closed by the server and retried: {}",
                t.retried
            );
        }
        for (k, v) in &t.errors {
            println!("  {}: {}", k, v);
        }
    }
}
