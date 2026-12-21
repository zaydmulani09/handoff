use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

static LOCK: Mutex<()> = Mutex::new(());

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn handoff() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_handoff"))
}

fn loadgen() -> PathBuf {
    let p = handoff().parent().unwrap().join("examples").join("loadgen");
    if !p.exists() {
        let st = Command::new(env!("CARGO"))
            .args(["build", "--example", "loadgen"])
            .current_dir(root())
            .status()
            .unwrap();
        assert!(st.success());
    }
    p
}

fn strict() -> bool {
    std::env::var("HANDOFF_TEST_STRICT").is_ok()
}

fn have(cmd: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {} >/dev/null", cmd))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn skip(why: &str) -> bool {
    if strict() {
        panic!("cannot run: {}", why);
    }
    eprintln!("skipped: {}", why);
    true
}

fn privileged() -> bool {
    if unsafe { libc::geteuid() } == 0 {
        return true;
    }
    let scope = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .unwrap_or_else(|_| "0".into());
    scope.trim() == "0"
}

fn ipv6() -> bool {
    std::net::TcpListener::bind("[::1]:0").is_ok()
}

struct Proc {
    child: Option<Child>,
    pid: i32,
}

impl Proc {
    fn spawn(cmd: &mut Command) -> Proc {
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn");
        let pid = child.id() as i32;
        Proc {
            child: Some(child),
            pid,
        }
    }

    fn exited(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => c.try_wait().map(|s| s.is_some()).unwrap_or(true),
            None => !alive(self.pid),
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
        if let Some(c) = self.child.as_mut() {
            let _ = c.wait();
        }
    }
}

struct Pidfile(PathBuf);

impl Drop for Pidfile {
    fn drop(&mut self) {
        if let Ok(s) = std::fs::read_to_string(&self.0) {
            if let Ok(p) = s.trim().parse::<i32>() {
                unsafe {
                    libc::kill(-p, libc::SIGKILL);
                    libc::kill(p, libc::SIGKILL);
                }
            }
        }
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Pidfile {
    fn pid(&self) -> i32 {
        std::fs::read_to_string(&self.0)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
}

fn alive(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{}/stat", pid)) {
        Ok(s) => !s
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => false,
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("handoff-test-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

fn get(addr: &str, path: &str) -> Option<String> {
    let mut s = TcpStream::connect_timeout(&addr.parse().ok()?, Duration::from_millis(500)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    write!(
        s,
        "GET {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        path
    )
    .ok()?;
    let mut buf = String::new();
    s.read_to_string(&mut buf).ok()?;
    Some(buf.split_once("\r\n\r\n")?.1.trim().to_string())
}

fn wait_body(addr: &str, want: &str) {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        if get(addr, "/").as_deref() == Some(want) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("{} never answered {}", addr, want);
}

#[derive(Debug, Default)]
struct Load {
    ok: u64,
    failed: u64,
    retried: u64,
    seconds: f64,
    bodies: HashMap<String, (u64, u64, u64)>,
    errors: Vec<String>,
}

impl Load {
    fn count(&self, b: &str) -> u64 {
        self.bodies.get(b).map(|v| v.0).unwrap_or(0)
    }
    fn last(&self, b: &str) -> u64 {
        self.bodies.get(b).map(|v| v.2).unwrap_or(0)
    }
}

fn start_load(addrs: &[&str], secs: f64, conc: usize) -> Child {
    start_load_opts(addrs, secs, conc, false)
}

fn start_load_opts(addrs: &[&str], secs: f64, conc: usize, keepalive: bool) -> Child {
    let mut c = Command::new(loadgen());
    if keepalive {
        c.arg("-k");
    }
    for a in addrs {
        c.args(["-a", a]);
    }
    c.args([
        "-c",
        &conc.to_string(),
        "-d",
        &secs.to_string(),
        "--kv",
        "-q",
    ]);
    c.stdout(Stdio::piped()).spawn().expect("loadgen")
}

fn finish_load(c: Child) -> Load {
    let out = c.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let mut l = Load::default();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        match f.first().copied() {
            Some("ok") => l.ok = f[1].parse().unwrap(),
            Some("failed") => l.failed = f[1].parse().unwrap(),
            Some("retried") => l.retried = f[1].parse().unwrap(),
            Some("seconds") => l.seconds = f[1].parse().unwrap(),
            Some("body") => {
                l.bodies.insert(
                    f[1].to_string(),
                    (
                        f[2].parse().unwrap(),
                        f[3].parse().unwrap(),
                        f[4].parse().unwrap(),
                    ),
                );
            }
            Some("error") => l.errors.push(f[1..].join(" ")),
            _ => {}
        }
    }
    eprintln!("load: {:?}", l);
    l
}

fn run_handoff(args: &[&str], cmd: &[&str]) -> Output {
    let out = Command::new(handoff())
        .args(args)
        .arg("--")
        .args(cmd)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    eprintln!("handoff stderr:\n{}", String::from_utf8_lossy(&out.stderr));
    out
}

fn assert_clean_switch(l: &Load, from: &str, to: &str) {
    assert_eq!(
        l.failed, 0,
        "requests failed during handoff: {:?}",
        l.errors
    );
    assert!(l.count(from) > 0, "no {} responses", from);
    assert!(l.count(to) > 0, "no {} responses", to);
    let end_ms = (l.seconds * 1000.0) as u64;
    assert!(
        l.last(from) + 500 < end_ms,
        "{} still answering near the end",
        from
    );
    assert!(
        l.last(to) + 500 >= end_ms,
        "{} not answering at the end",
        to
    );
    let others: Vec<&String> = l
        .bodies
        .keys()
        .filter(|k| k.as_str() != from && k.as_str() != to)
        .collect();
    assert!(others.is_empty(), "unexpected bodies {:?}", others);
}

fn py(version: &str, addrs: &[&str]) -> Command {
    let mut c = Command::new("python3");
    c.arg(root().join("tests/servers/py_server.py"))
        .arg(version)
        .args(addrs);
    c
}

fn py_cmd(version: &str, addrs: &[&str]) -> Vec<String> {
    let mut v = vec![
        "python3".to_string(),
        root()
            .join("tests/servers/py_server.py")
            .to_string_lossy()
            .to_string(),
        version.to_string(),
    ];
    v.extend(addrs.iter().map(|s| s.to_string()));
    v
}

fn swap_under_load(
    addrs: &[&str],
    old: &mut Proc,
    cmd: &[String],
    extra: &[&str],
    from: &str,
    secs: f64,
) -> (Load, Pidfile) {
    for a in addrs {
        wait_body(a, from);
    }
    let pf = Pidfile(tmp(&format!("new-{}.pid", old.pid)));
    let log = tmp(&format!("new-{}.log", old.pid));
    let load = start_load(addrs, secs, 8);
    thread::sleep(Duration::from_millis(1500));
    let mut args: Vec<String> = vec![
        "--pid-file".into(),
        pf.0.to_string_lossy().into(),
        "--log".into(),
        log.to_string_lossy().into(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    args.push(old.pid.to_string());
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let c: Vec<&str> = cmd.iter().map(|s| s.as_str()).collect();
    let out = run_handoff(&a, &c);
    assert!(out.status.success(), "handoff failed");
    let l = finish_load(load);
    let end = Instant::now() + Duration::from_secs(5);
    while !old.exited() && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(old.exited(), "old process still running");
    assert!(alive(pf.pid()), "new process not running");
    (l, pf)
}

fn guard() -> Option<std::sync::MutexGuard<'static, ()>> {
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !privileged() && skip("needs root or kernel.yama.ptrace_scope=0") {
        return None;
    }
    Some(g)
}

#[test]
fn python_http_server_under_load() {
    let Some(_g) = guard() else { return };
    let addr = "127.0.0.1:21001";
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21001"]));
    let (l, _pf) = swap_under_load(
        &[addr],
        &mut old,
        &py_cmd("v2", &["0.0.0.0:21001"]),
        &[],
        "v1",
        10.0,
    );
    assert_clean_switch(&l, "v1", "v2");
}

fn nginx_dir(name: &str, port: u16) -> String {
    nginx_dir_mode(name, port, false)
}

fn nginx_dir_mode(name: &str, port: u16, daemon: bool) -> String {
    let dir = tmp(name);
    std::fs::create_dir_all(&dir).unwrap();
    for v in ["v1", "v2"] {
        let conf = format!(
            "daemon {dm};\nmaster_process on;\nworker_processes 2;\npid {d}/{v}.pid;\nerror_log {d}/{v}.err info;\nevents {{ worker_connections 1024; }}\nhttp {{\n  access_log off;\n  keepalive_requests 1000000;\n  client_body_temp_path {d}/t{v};\n  proxy_temp_path {d}/t{v};\n  fastcgi_temp_path {d}/t{v};\n  uwsgi_temp_path {d}/t{v};\n  scgi_temp_path {d}/t{v};\n  server {{\n    listen {p};\n    location / {{ return 200 \"{v}\\n\"; }}\n  }}\n}}\n",
            d = dir.display(),
            v = v,
            p = port,
            dm = if daemon { "on" } else { "off" }
        );
        std::fs::write(dir.join(format!("{}.conf", v)), conf).unwrap();
    }
    dir.to_string_lossy().to_string()
}

#[test]
fn nginx_old_and_new_config_under_load() {
    let Some(_g) = guard() else { return };
    if !have("nginx") && skip("nginx not installed") {
        return;
    }
    let d = nginx_dir("nginx", 21002);
    let mut old =
        Proc::spawn(Command::new("nginx").args(["-p", &d, "-c", &format!("{}/v1.conf", d)]));
    let cmd: Vec<String> = vec![
        "nginx".into(),
        "-p".into(),
        d.clone(),
        "-c".into(),
        format!("{}/v2.conf", d),
    ];
    let (l, _pf) = swap_under_load(&["127.0.0.1:21002"], &mut old, &cmd, &[], "v1", 6.0);
    assert_clean_switch(&l, "v1", "v2");
}

#[test]
fn nginx_keepalive_clients_with_drain_signal() {
    let Some(_g) = guard() else { return };
    if !have("nginx") && skip("nginx not installed") {
        return;
    }
    let d = nginx_dir("nginx-ka", 21014);
    let addr = "127.0.0.1:21014";
    let mut old =
        Proc::spawn(Command::new("nginx").args(["-p", &d, "-c", &format!("{}/v1.conf", d)]));
    wait_body(addr, "v1");
    let load = start_load_opts(&[addr], 6.0, 8, true);
    thread::sleep(Duration::from_millis(1500));
    let pf = Pidfile(tmp("nginx-ka.pid"));
    let c = [
        "nginx".to_string(),
        "-p".into(),
        d.clone(),
        "-c".into(),
        format!("{}/v2.conf", d),
    ];
    let c: Vec<&str> = c.iter().map(|s| s.as_str()).collect();
    let out = run_handoff(
        &[
            "--drain-signal",
            "QUIT",
            "--pid-file",
            &pf.0.to_string_lossy(),
            &old.pid.to_string(),
        ],
        &c,
    );
    assert!(out.status.success());
    let l = finish_load(load);
    assert_clean_switch(&l, "v1", "v2");
    assert!(
        l.retried <= 8,
        "more retries than keep-alive connections: {}",
        l.retried
    );
    assert!(old.exited());
}

#[test]
fn node_http_server_under_load() {
    let Some(_g) = guard() else { return };
    if !have("node") && skip("node not installed") {
        return;
    }
    let js = root()
        .join("tests/servers/node_server.js")
        .to_string_lossy()
        .to_string();
    let mut old = Proc::spawn(Command::new("node").args([&js, "v1", "21003"]));
    let cmd: Vec<String> = vec!["node".into(), js.clone(), "v2".into(), "21003".into()];
    let (l, _pf) = swap_under_load(&["127.0.0.1:21003"], &mut old, &cmd, &[], "v1", 6.0);
    assert_clean_switch(&l, "v1", "v2");
}

#[test]
fn plain_restart_shows_failures() {
    let Some(_g) = guard() else { return };
    let addr = "127.0.0.1:21004";
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21004"]));
    wait_body(addr, "v1");
    let load = start_load(&[addr], 4.0, 8);
    thread::sleep(Duration::from_millis(1200));
    unsafe {
        libc::kill(old.pid, libc::SIGTERM);
    }
    while !old.exited() {
        thread::sleep(Duration::from_millis(5));
    }
    let _new = Proc::spawn(&mut py("v2", &["0.0.0.0:21004"]));
    let l = finish_load(load);
    assert!(
        l.failed > 0,
        "a plain restart should drop requests, the test cannot detect failures"
    );
    assert!(
        l.errors.iter().any(|e| e.contains("connection refused")),
        "expected connection refused errors: {:?}",
        l.errors
    );
    assert!(l.count("v2") > 0);
}

#[test]
fn long_lived_connection_is_drained() {
    let Some(_g) = guard() else { return };
    let addr = "127.0.0.1:21005";
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21005"]));
    wait_body(addr, "v1");
    let slow = thread::spawn(move || get(addr, "/slow?s=4"));
    thread::sleep(Duration::from_millis(500));
    let pf = Pidfile(tmp("drain.pid"));
    let started = Instant::now();
    let pfs = pf.0.to_string_lossy().to_string();
    let cmd = py_cmd("v2", &["0.0.0.0:21005"]);
    let old_pid = old.pid.to_string();
    let h = thread::spawn(move || {
        let c: Vec<&str> = cmd.iter().map(|s| s.as_str()).collect();
        run_handoff(
            &["--drain-timeout", "20s", "--pid-file", &pfs, &old_pid],
            &c,
        )
    });
    let mut saw_v2 = false;
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        if get(addr, "/").as_deref() == Some("v2") {
            saw_v2 = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        saw_v2,
        "new requests did not reach v2 while the old connection was open"
    );
    assert!(
        !old.exited(),
        "old process exited while it still had an open connection"
    );
    let body = slow.join().unwrap().expect("slow request failed");
    assert!(body.starts_with("v1 slow start"), "slow body: {}", body);
    assert!(
        body.ends_with("v1 slow done"),
        "slow request was cut off: {}",
        body
    );
    let out = h.join().unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("drained in"), "{}", err);
    assert!(started.elapsed() >= Duration::from_secs(3));
    thread::sleep(Duration::from_millis(200));
    assert!(old.exited());
    assert_eq!(get(addr, "/").as_deref(), Some("v2"));
}

#[test]
fn drain_timeout_stops_old_process() {
    let Some(_g) = guard() else { return };
    let addr = "127.0.0.1:21006";
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21006"]));
    wait_body(addr, "v1");
    let slow = thread::spawn(move || get(addr, "/slow?s=30"));
    thread::sleep(Duration::from_millis(300));
    let pf = Pidfile(tmp("timeout.pid"));
    let started = Instant::now();
    let c = py_cmd("v2", &["0.0.0.0:21006"]);
    let c: Vec<&str> = c.iter().map(|s| s.as_str()).collect();
    let out = run_handoff(
        &[
            "--drain-timeout",
            "1s",
            "--pid-file",
            &pf.0.to_string_lossy(),
            &old.pid.to_string(),
        ],
        &c,
    );
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("drain timeout"));
    assert!(started.elapsed() < Duration::from_secs(8));
    thread::sleep(Duration::from_millis(200));
    assert!(old.exited());
    let body = slow.join().unwrap().unwrap_or_default();
    assert!(!body.ends_with("slow done"));
    assert_eq!(get(addr, "/").as_deref(), Some("v2"));
}

#[test]
fn static_go_binary_via_ptrace() {
    let Some(_g) = guard() else { return };
    if !have("go") && skip("go not installed") {
        return;
    }
    let bin = tmp("goserver");
    let st = Command::new("go")
        .args(["build", "-o"])
        .arg(&bin)
        .current_dir(root().join("tests/servers/go_server"))
        .env("CGO_ENABLED", "0")
        .status()
        .unwrap();
    assert!(st.success());
    let b = bin.to_string_lossy().to_string();
    let mut old = Proc::spawn(Command::new(&b).args(["v1", ":21007"]));
    let cmd: Vec<String> = vec![b.clone(), "v2".into(), ":21007".into()];
    let (l, _pf) = swap_under_load(&["127.0.0.1:21007"], &mut old, &cmd, &[], "v1", 6.0);
    assert_clean_switch(&l, "v1", "v2");
}

#[test]
fn multiple_listeners_ipv4_and_ipv6() {
    let Some(_g) = guard() else { return };
    let (listen, targets): (Vec<&str>, Vec<&str>) = if ipv6() {
        (
            vec!["127.0.0.1:21008", "[::1]:21009"],
            vec!["127.0.0.1:21008", "[::1]:21009"],
        )
    } else {
        if strict() {
            panic!("ipv6 not available");
        }
        eprintln!("ipv6 not available here, testing two ipv4 listeners");
        (
            vec!["127.0.0.1:21008", "127.0.0.2:21009"],
            vec!["127.0.0.1:21008", "127.0.0.2:21009"],
        )
    };
    let mut old = Proc::spawn(&mut py("v1", &listen));
    let (l, _pf) = swap_under_load(&targets, &mut old, &py_cmd("v2", &listen), &[], "v1", 10.0);
    assert_clean_switch(&l, "v1", "v2");
}

#[test]
fn chained_handoffs() {
    let Some(_g) = guard() else { return };
    let addr = "127.0.0.1:21010";
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21010"]));
    wait_body(addr, "v1");
    let load = start_load(&[addr], 14.0, 8);
    thread::sleep(Duration::from_millis(1500));
    let pf2 = Pidfile(tmp("chain2.pid"));
    let c = py_cmd("v2", &["0.0.0.0:21010"]);
    let c: Vec<&str> = c.iter().map(|s| s.as_str()).collect();
    assert!(run_handoff(
        &["--pid-file", &pf2.0.to_string_lossy(), &old.pid.to_string()],
        &c
    )
    .status
    .success());
    thread::sleep(Duration::from_millis(2000));
    let pf3 = Pidfile(tmp("chain3.pid"));
    let c = py_cmd("v3", &["0.0.0.0:21010"]);
    let c: Vec<&str> = c.iter().map(|s| s.as_str()).collect();
    assert!(run_handoff(
        &[
            "--pid-file",
            &pf3.0.to_string_lossy(),
            &pf2.pid().to_string()
        ],
        &c
    )
    .status
    .success());
    let l = finish_load(load);
    assert_eq!(l.failed, 0, "{:?}", l.errors);
    assert!(l.count("v1") > 0 && l.count("v2") > 0 && l.count("v3") > 0);
    assert!(old.exited());
    assert!(!alive(pf2.pid()));
    assert!(alive(pf3.pid()));
}

#[test]
fn failed_start_leaves_old_untouched() {
    let Some(_g) = guard() else { return };
    let addr = "127.0.0.1:21011";
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21011"]));
    wait_body(addr, "v1");
    let load = start_load(&[addr], 3.0, 8);
    thread::sleep(Duration::from_millis(800));
    let out = run_handoff(
        &[&old.pid.to_string()],
        &["python3", "-c", "raise SystemExit(3)"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("old one was not touched"));
    let l = finish_load(load);
    assert_eq!(l.failed, 0, "{:?}", l.errors);
    assert!(l.count("v1") > 0);
    assert!(!old.exited());
    assert_eq!(get(addr, "/").as_deref(), Some("v1"));
}

#[test]
fn systemd_socket_activation() {
    let Some(_g) = guard() else { return };
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21012"]));
    let mut cmd = py_cmd("v2", &[]);
    cmd.push("--systemd".into());
    let (l, _pf) = swap_under_load(
        &["127.0.0.1:21012"],
        &mut old,
        &cmd,
        &["--via", "systemd"],
        "v1",
        10.0,
    );
    assert_clean_switch(&l, "v1", "v2");
}

#[test]
fn list_shows_listeners() {
    let Some(_g) = guard() else { return };
    let old = Proc::spawn(&mut py("v1", &["127.0.0.1:21013"]));
    wait_body("127.0.0.1:21013", "v1");
    let out = Command::new(handoff())
        .args(["list", &old.pid.to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("127.0.0.1:21013"), "{}", text);
}

#[test]
fn reuseport_socket_group() {
    let Some(_g) = guard() else { return };
    let script = root()
        .join("tests/servers/reuseport_server.py")
        .to_string_lossy()
        .to_string();
    let mut old = Proc::spawn(Command::new("python3").args([&script, "v1", "21015"]));
    let cmd: Vec<String> = vec![
        "python3".into(),
        script.clone(),
        "v2".into(),
        "21015".into(),
    ];
    let (l, _pf) = swap_under_load(&["127.0.0.1:21015"], &mut old, &cmd, &[], "v1", 6.0);
    assert_clean_switch(&l, "v1", "v2");
}

#[test]
fn nginx_daemon_mode_both_sides() {
    let Some(_g) = guard() else { return };
    if !have("nginx") && skip("nginx not installed") {
        return;
    }
    let d = nginx_dir_mode("nginx-daemon", 21016, true);
    let st = Command::new("nginx")
        .args(["-p", &d, "-c", &format!("{}/v1.conf", d)])
        .status()
        .unwrap();
    assert!(st.success());
    thread::sleep(Duration::from_millis(300));
    let pid: i32 = std::fs::read_to_string(format!("{}/v1.pid", d))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut old = Proc { child: None, pid };
    let cmd: Vec<String> = vec![
        "nginx".into(),
        "-p".into(),
        d.clone(),
        "-c".into(),
        format!("{}/v2.conf", d),
    ];
    let (l, pf) = swap_under_load(&["127.0.0.1:21016"], &mut old, &cmd, &[], "v1", 6.0);
    assert_clean_switch(&l, "v1", "v2");
    let v2: i32 = std::fs::read_to_string(format!("{}/v2.pid", d))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        pf.pid(),
        v2,
        "pid file should name the daemonized nginx master"
    );
}

#[test]
fn launcher_exits_after_daemon_is_accepting() {
    let Some(_g) = guard() else { return };
    let addr = "127.0.0.1:21018";
    let mut old = Proc::spawn(&mut py("v1", &["0.0.0.0:21018"]));
    let daemon_pid = tmp("forking-daemon.pid");
    let _daemon = Pidfile(daemon_pid.clone());
    let cmd: Vec<String> = vec![
        "python3".into(),
        root()
            .join("tests/servers/forking_server.py")
            .to_string_lossy()
            .into(),
        "v2".into(),
        "0.0.0.0:21018".into(),
        daemon_pid.to_string_lossy().into(),
        "1.0".into(),
    ];
    let (l, pf) = swap_under_load(&[addr], &mut old, &cmd, &[], "v1", 6.0);
    assert_clean_switch(&l, "v1", "v2");
    let d: i32 = std::fs::read_to_string(&daemon_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        pf.pid(),
        d,
        "pid file should name the daemon, not the launcher"
    );
}

#[test]
fn static_c_server_with_threads_blocked_in_accept() {
    let Some(_g) = guard() else { return };
    let bin = tmp("cserver");
    let st = Command::new("cc")
        .args(["-static", "-O2", "-pthread", "-o"])
        .arg(&bin)
        .arg(root().join("tests/servers/c_server.c"))
        .status()
        .unwrap();
    if !st.success() && skip("cannot build a static C binary") {
        return;
    }
    let b = bin.to_string_lossy().to_string();
    let mut old = Proc::spawn(Command::new(&b).args(["v1", "21017", "4"]));
    let cmd: Vec<String> = vec![b.clone(), "v2".into(), "21017".into(), "4".into()];
    let (l, _pf) = swap_under_load(&["127.0.0.1:21017"], &mut old, &cmd, &[], "v1", 6.0);
    assert_clean_switch(&l, "v1", "v2");
}
