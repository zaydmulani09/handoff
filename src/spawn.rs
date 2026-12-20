use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;

pub struct Spec {
    pub path: CString,
    pub argv: Vec<CString>,
    pub env: Vec<Vec<u8>>,
    pub fds: Vec<RawFd>,
    pub notify: Option<RawFd>,
    pub cwd: Option<CString>,
    pub ids: Option<(u32, u32, Vec<u32>)>,
    pub setsid: bool,
    pub stdout: Option<RawFd>,
    pub stderr: Option<RawFd>,
    pub trace: bool,
}

pub fn first_child_fd(n: usize) -> i32 {
    3 + n as i32
}

pub fn spawn(spec: &Spec) -> io::Result<i32> {
    let argv_ptrs: Vec<*const libc::c_char> = spec
        .argv
        .iter()
        .map(|a| a.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let mut env_bufs: Vec<Vec<u8>> = Vec::new();
    let mut pid_slot: Option<usize> = None;
    for e in &spec.env {
        let mut b = e.clone();
        b.push(0);
        env_bufs.push(b);
    }
    if spec.env.iter().any(|e| e.starts_with(b"LISTEN_FDS=")) {
        let mut slot = b"LISTEN_PID=".to_vec();
        slot.extend_from_slice(&[0u8; 24]);
        env_bufs.push(slot);
        pid_slot = Some(env_bufs.len() - 1);
    }
    let env_ptrs: Vec<*const libc::c_char> = env_bufs
        .iter()
        .map(|b| b.as_ptr() as *const libc::c_char)
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let pid_ptr = match pid_slot {
        Some(i) => env_bufs[i].as_ptr() as *mut u8,
        None => std::ptr::null_mut(),
    };
    let groups: Vec<libc::gid_t> = spec.ids.as_ref().map(|i| i.2.clone()).unwrap_or_default();
    let devnull = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    let mut pipe = [0i32; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return crate::sys::err("pipe2");
    }
    let mut sources: Vec<RawFd> = spec.fds.clone();
    if let Some(n) = spec.notify {
        sources.push(n);
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return crate::sys::err("fork");
    }
    if pid == 0 {
        unsafe {
            child(
                spec, &argv_ptrs, &env_ptrs, pid_ptr, &groups, devnull, pipe[1], &sources,
            );
        }
    }
    unsafe {
        libc::close(pipe[1]);
        if devnull >= 0 {
            libc::close(devnull);
        }
    }
    let mut buf = [0u8; 4];
    let n = unsafe { libc::read(pipe[0], buf.as_mut_ptr() as *mut libc::c_void, 4) };
    unsafe {
        libc::close(pipe[0]);
    }
    if n == 4 {
        let code = i32::from_ne_bytes(buf);
        let mut st = 0;
        unsafe {
            libc::waitpid(pid, &mut st, 0);
        }
        return Err(io::Error::from_raw_os_error(code));
    }
    Ok(pid)
}

unsafe fn fail(fd: RawFd) -> ! {
    let e = *libc::__errno_location();
    let b = e.to_ne_bytes();
    libc::write(fd, b.as_ptr() as *const libc::c_void, 4);
    libc::_exit(127);
}

#[allow(clippy::too_many_arguments)]
unsafe fn child(
    spec: &Spec,
    argv: &[*const libc::c_char],
    envp: &[*const libc::c_char],
    pid_ptr: *mut u8,
    groups: &[libc::gid_t],
    devnull: RawFd,
    errpipe: RawFd,
    sources: &[RawFd],
) -> ! {
    let errfd = libc::fcntl(errpipe, libc::F_DUPFD_CLOEXEC, 200);
    let errfd = if errfd < 0 { errpipe } else { errfd };
    if spec.setsid {
        libc::setsid();
    }
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
    for sig in 1..32 {
        if sig != libc::SIGKILL && sig != libc::SIGSTOP {
            libc::signal(sig, libc::SIG_DFL);
        }
    }
    if spec.setsid && devnull >= 0 {
        libc::dup2(devnull, 0);
    }
    if let Some(o) = spec.stdout {
        libc::dup2(o, 1);
    }
    if let Some(e) = spec.stderr {
        libc::dup2(e, 2);
    }
    let mut tmp = [0i32; 128];
    let n = sources.len().min(128);
    for (slot, src) in tmp.iter_mut().zip(sources.iter()).take(n) {
        *slot = libc::fcntl(*src, libc::F_DUPFD_CLOEXEC, 300);
        if *slot < 0 {
            fail(errfd);
        }
    }
    for i in 0..n {
        if libc::dup2(tmp[i], 3 + i as i32) < 0 {
            fail(errfd);
        }
    }
    let mut v = libc::getpid() as u64;
    let mut digits = [0u8; 24];
    let mut len = 0;
    loop {
        digits[len] = b'0' + (v % 10) as u8;
        len += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if !pid_ptr.is_null() {
        let base = b"LISTEN_PID=".len();
        for i in 0..len {
            *pid_ptr.add(base + i) = digits[len - 1 - i];
        }
        *pid_ptr.add(base + len) = 0;
    }
    if let Some(c) = &spec.cwd {
        if libc::chdir(c.as_ptr()) != 0 {
            fail(errfd);
        }
    }
    if let Some((uid, gid, _)) = &spec.ids {
        if libc::setgroups(groups.len(), groups.as_ptr()) != 0 && libc::getuid() == 0 {
            fail(errfd);
        }
        if libc::setgid(*gid) != 0 {
            fail(errfd);
        }
        if libc::setuid(*uid) != 0 {
            fail(errfd);
        }
    }
    if spec.trace && libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) != 0 {
        fail(errfd);
    }
    libc::execve(spec.path.as_ptr(), argv.as_ptr(), envp.as_ptr());
    fail(errfd);
}
