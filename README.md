# handoff

Replace a running server with a new version without dropping a connection, even if the server was never set up for it.

```
handoff <pid> -- ./server-v2 --port 8000
```

handoff takes the listening sockets out of the process that is already running, starts the new program on those same sockets, waits until it is accepting, tells the old process to stop accepting, lets it finish the requests it already has, and then stops it. The old server does not need a library, a wrapper, a supervisor or any config change. It only has to be running.

![demo](docs/demo.gif)

The recording above is real. The top pane is a load generator opening a new connection for every request. First the server is restarted the usual way (`kill` then start v2): 69 requests fail with connection refused or reset. Then `handoff` replaces v2 with v3 under the same load: 0 failures, and the responses move from v2 to v3 in about 100 ms. An mp4 version is in [docs/demo.mp4](docs/demo.mp4).

## Install

Linux on x86_64, kernel 5.6 or newer. You need a Rust toolchain and a C compiler (the preload library is compiled from `shim/handoff_shim.c` and embedded in the binary).

```
git clone https://github.com/zaydmulani09/handoff
cd handoff
cargo build --release
sudo install -m 755 target/release/handoff /usr/local/bin/
```

handoff reads other processes' file descriptors and briefly stops the old process with ptrace, so run it as root, or as the same user as the server with `kernel.yama.ptrace_scope=0`.

## Usage

```
usage: handoff [options] <pid> -- <command> [args...]
       handoff list <pid>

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
```

`handoff list` shows what would be handed over:

```
$ handoff list 8882
pid 8882 (nginx: master process nginx -p /tmp/ngx -c /tmp/ngx/v1.conf)
  0.0.0.0:18084            fd 4    inode 28121070   held by 8882 (nginx), 8884 (nginx), 8885 (nginx)
```

Swapping nginx for a copy started with a new config, while a load generator was running:

```
$ handoff 8882 -- nginx -p /tmp/ngx -c /tmp/ngx/v2.conf
handoff: pid 8882 (nginx) listens on 0.0.0.0:18084
handoff: started pid 8899: nginx -p /tmp/ngx -c /tmp/ngx/v2.conf (via preload)
handoff: pid 8899 is accepting on 0.0.0.0:18084 (65ms after start)
handoff: pid 8885 (nginx) stopped accepting: 1 fd swapped, 1 epoll entry removed, 1 thread paused 0.87ms
handoff: pid 8884 (nginx) stopped accepting: 1 fd swapped, 1 epoll entry removed, 1 thread paused 0.48ms
handoff: pid 8882 (nginx) stopped accepting: 1 fd swapped, 0 epoll entries removed, 1 thread paused 0.17ms
handoff: pid 8882 drained in 0.73ms
handoff: pid 8882 exited after SIGTERM
handoff: done in 70ms, new pid 8899
```

The load generator during that run: `total: 263423 requests in 4.0s, 263423 ok, 0 failed | v1 106639 v2 156784`.

A statically linked Go server, which ignores `LD_PRELOAD`, goes through the ptrace path instead:

```
$ handoff 8906 -- ./goserver v2 :18120
handoff: pid 8906 (goserver) listens on 0.0.0.0:18120
handoff: started pid 8914: ./goserver v2 :18120 (via ptrace)
handoff: pid 8914 is accepting on 0.0.0.0:18120 (174ms after start)
handoff: pid 8906 (goserver) stopped accepting: 1 fd swapped, 1 epoll entry removed, 5 threads paused 0.98ms
handoff: pid 8906 drained in 0.59ms
handoff: pid 8906 exited after SIGTERM
handoff: done in 178ms, new pid 8914
```

A few things worth knowing:

- The new command is not changed in any way. It is started with the same arguments it would get on a normal start and it calls `bind()` and `listen()` as usual.
- By default the new process writes its output wherever the old one did (handoff copies the old process's stdout and stderr), runs in its own session and keeps running after handoff exits. Use `--wait` to keep handoff in the foreground and forward signals to it.
- If the new command daemonizes (forks and exits, like nginx with `daemon on`), handoff follows the process that ends up holding the sockets. It marks itself as a child subreaper, so the daemon stays in its process tree while it waits, and `--pid-file` gets the daemon's pid. Some launchers only exit after the daemon is already accepting (the `Type=forking` convention). When a process that called `setsid()` holds the sockets while the process handoff started is still running, handoff waits up to 5 seconds for the launcher to exit before it decides which pid to report, and it writes the pid file only at the end.
- If the new process exits, or is not accepting within `--ready-timeout`, handoff kills it and leaves the old process exactly as it was. Nothing in the old process is touched until the new one is accepting.
- For nginx and other servers that close idle keep-alive connections on a graceful shutdown signal, pass `--drain-signal QUIT` (or whatever that server uses). Otherwise keep-alive clients stay on the old process until it closes them or `--drain-timeout` runs out.

## How it works

1. **Find the listeners.** handoff reads `/proc/PID/fd` for socket inodes and matches them against `/proc/PID/net/tcp` and `tcp6` (in the old process's network namespace) to find sockets in the LISTEN state. It also scans every process for those inodes, since forked workers like nginx's hold the same socket.

2. **Copy them.** `pidfd_open` and `pidfd_getfd` give handoff its own descriptors for the same sockets. These are not new sockets bound to the same port: they are the very same kernel socket, with the same accept queue.

3. **Start the new process on them.** The sockets are placed at fd 3, 4, ... in the child, and the new program is pointed at them in one of three ways:
   - **preload** (default for dynamic binaries and scripts): `LD_PRELOAD` loads a small C library that wraps `bind()` and `listen()`. When the program binds a TCP socket to an address that was handed over, the library `dup2`s the inherited socket onto the program's descriptor and returns success. A program binding `[::]:8000` is also matched to an inherited `0.0.0.0:8000`, which is how Go and Node bind by default. `listen()` on it just adjusts the backlog. The library reports each bind and listen back to handoff over a socketpair.
   - **ptrace** (default for static binaries and Go programs, which make raw syscalls): handoff starts the program under ptrace and watches its syscalls until every listener is claimed. A matching `bind(fd, addr)` is rewritten at syscall entry into `dup2(inherited, fd)` and its return value is set to 0 on exit. Then handoff detaches from every thread and the program runs untraced.
   - **systemd**: `LISTEN_FDS`, `LISTEN_PID` and `LISTEN_FDNAMES` are always set (unless `--no-systemd-env`), so a server that supports socket activation picks the sockets up on its own. `--via systemd` uses only this.

4. **Wait until it is accepting.** Probing the port tells you nothing here, because the old process answers on the same socket. Instead handoff looks at the new process tree directly: an epoll set containing the socket (`/proc/PID/fdinfo`), a thread blocked in `accept`, `poll` or `select` on it (`/proc/PID/task/TID/syscall`, reading the pollfd array or fd_set from the process's memory), or an accepted connection on the listening port. From this point both processes accept from the same queue, so nothing is lost while they overlap.

5. **Stop the old process from accepting.** handoff attaches to every thread of every old process with `PTRACE_SEIZE` and `PTRACE_INTERRUPT`, and runs a few syscalls inside it by pointing a stopped thread at an existing `syscall` instruction and single-stepping:
   - `epoll_ctl(EPOLL_CTL_DEL)` for each epoll set that watches the listener, so an event loop does not keep waking up for a socket it can no longer accept from;
   - `socket`, `bind` to `127.0.0.1:0` (or `[::1]:0`), `listen`, then `dup3` over the listener's descriptor number. The old process now holds an idle listening socket that nobody connects to, under the same fd number with the same flags, and its own reference to the real socket is gone. A thread blocked in `accept()` is restarted by the kernel on the idle socket and sleeps there.

   The real socket is never closed or shut down. `shutdown()` or `close()` on a listener drops every connection waiting in its accept queue, and that queue is shared with the new process. Because the new process keeps the socket open, connections that were queued but not yet accepted are simply accepted by the new process. Registers are restored and the threads are released, normally within 1 to 4 ms.

6. **Drain and stop.** handoff counts the old process tree's connections whose local port is a handed-over port (by duplicating each socket descriptor and checking `getpeername`). When that reaches zero or `--drain-timeout` passes, it sends `--stop-signal`, waits `--term-timeout` on a pidfd and then sends SIGKILL if needed.

## Measured results

Each row is 5 runs on a 4 vCPU VM (Linux 6.18). 8 client threads open a new connection for every request for 6 seconds; the swap starts at 2 seconds. "Plain restart" kills the old process and starts the new one right away. "Ready" is the time from handoff starting until the new process was seen accepting (it includes the new program's startup). "Pause" is the longest time any old process was stopped by ptrace. Raw numbers are in [docs/bench.txt](docs/bench.txt) and the script is [demo/bench.sh](demo/bench.sh).

| Server | Method | Requests | Failed | Ready | Pause |
|---|---|---:|---:|---|---|
| Python `ThreadingHTTPServer` | plain restart | 52,188 | 884 | | |
| Python `ThreadingHTTPServer` | handoff (preload) | 49,244 | **0** | 177 to 539 ms | 0.58 to 1.33 ms |
| Node 22 `http` | plain restart | 419,541 | 468 | | |
| Node 22 `http` | handoff (preload) | 416,271 | **0** | 253 to 380 ms | 0.69 to 1.26 ms |
| Go `net/http`, static binary | plain restart | 917,502 | 12,506 | | |
| Go `net/http`, static binary | handoff (ptrace) | 1,066,433 | **0** | 119 to 258 ms | 1.58 to 2.24 ms |
| C, static glibc, 4 threads in blocking `accept()` | plain restart | 2,304,371 | 23,296 | | |
| C, static glibc, 4 threads in blocking `accept()` | handoff (ptrace) | 2,434,690 | **0** | 107 to 180 ms | 0.94 to 2.28 ms |
| nginx 1.24, 2 workers, new config | plain restart | 2,262,732 | 31,021 | | |
| nginx 1.24, 2 workers, new config | handoff (preload) | 2,017,960 | **0** | 81 to 119 ms | 0.54 to 1.84 ms |

Other results from the integration tests on the same machine:

- nginx with keep-alive clients and `--drain-signal QUIT`: 906,506 requests, 0 failed. 8 idle keep-alive connections were closed by the old nginx and the client resent its request on a new connection, which is what HTTP clients do for idempotent requests.
- A 4 second streaming response that started on the old Python process finished completely on the old process, while new requests were already answered by the new one. handoff reported `drained in 3424ms` and only then stopped the old process.
- During that drain the old process sat at 0.0% CPU in `top` (checked for Python, Node and Go).
- The Python test server sets a listen backlog of 128. With the standard library default of 5, the same load causes occasional connect timeouts even with no restart at all (2 in 30 seconds when measured), which would hide what is being tested.

## Tests

```
sudo cargo test --release -- --test-threads=1
```

The tests in [tests/swap.rs](tests/swap.rs) run real servers under real load ([examples/loadgen.rs](examples/loadgen.rs), which counts every failed or truncated response and which version answered):

- Python `http.server` swapped under load: 0 failed requests, responses move from v1 to v2 and stay there.
- nginx with an old and a new config, same checks, plus a keep-alive variant with `--drain-signal QUIT` and a variant where both versions run with `daemon on`.
- Node `http` server, same checks.
- A plain restart baseline that must show connection refused errors, so the load test is known to catch failures.
- A long-lived connection that must finish on the old process while new requests already reach the new one, and a drain timeout that must cut a 30 second request off after 1 second.
- A static Go binary through the ptrace path, and a static C server whose threads sit in blocking `accept()`.
- Two listeners at once (IPv4 and IPv6; on a machine without IPv6 it uses two IPv4 addresses).
- A server with two `SO_REUSEPORT` sockets on the same port.
- A launcher that forks a `setsid()` daemon and exits only after the daemon is accepting: the pid file must name the daemon, not the launcher.
- Three versions in a row (v1 to v2 to v3).
- A new version that fails to start: handoff must exit with an error and the old server must keep serving with 0 failures.
- A server that uses systemd socket activation, with `--via systemd`.

Set `HANDOFF_TEST_STRICT=1` to make missing tools (nginx, node, go, IPv6) fail the run instead of skipping. CI runs the suite on `ubuntu-latest` as root.

## Limits

- **Linux on x86_64 only.** Syscall injection and the bind tracer use x86_64 registers and syscall numbers. `pidfd_getfd` needs kernel 5.6 or newer.
- **Permissions.** Root, or the same user as the server with `kernel.yama.ptrace_scope=0`. With `ptrace_scope` at 1 a non-root handoff cannot attach to the old process. ptrace is not allowed at all at `ptrace_scope` 3, and a seccomp filter in the old process that blocks the injected syscalls makes the cutover fail for that process: handoff warns, the old process keeps accepting next to the new one until it is stopped, and handoff exits with status 3.
- **Static binaries and raw syscalls.** `LD_PRELOAD` does nothing for static binaries or for programs that call `bind` without going through libc. `--via auto` sends static binaries and Go programs to the ptrace path. A dynamic binary that makes raw syscalls for networking (for example Rust code using rustix's raw backend) needs `--via ptrace`. Listeners created through io_uring are not intercepted by either path. The ptrace path follows threads but not forked children, so a static binary that forks before it binds is not supported.
- **Servers that bind in other ways.** The new process has to bind the same address and port as the old one, or a wildcard address on the same port. If it binds somewhere else, `bind` fails with EADDRINUSE as it would anyway, the new process usually exits, and handoff leaves the old one running. A server that opens several `SO_REUSEPORT` sockets on one port gets one inherited socket per bind, in order; if the new version opens fewer sockets than the old one, handoff waits for the missing ones and gives up after `--ready-timeout` (use `--only` to hand over fewer). Only TCP listeners are handed over; UDP and Unix sockets are not.
- **Readiness.** handoff sees epoll, blocking `accept`, `poll` and `select`. A server that accepts through io_uring is not seen waiting; after it has called `listen()` handoff waits 3 seconds and goes ahead.
- **State does not move.** Only the listening sockets move. Established connections stay with the old process until they finish. In-memory sessions, caches and websocket state are not transferred, and TLS session ticket keys are only shared if both versions load them from the same place, so some clients do a full handshake on their next connection.
- **Keep-alive.** Idle keep-alive connections belong to the old process. Without `--drain-signal` they are closed when the old process is stopped after `--drain-timeout`, and clients have to retry.
- **Supervisors.** If the old process was started by systemd, Docker, supervisord or similar, that supervisor will see its child exit. It may restart it (which will fail to bind) or mark the service as failed, and it will not know about the new process. handoff is meant for servers that are not under a supervisor that can do this job, or for moments when you cannot change how a server was started.
- **Pid files and the environment.** The new process has a new pid. Programs that delete their pid file on exit (nginx does) will delete the new one if both versions use the same path. `LD_PRELOAD` stays in the new process's environment; child programs it starts load the library too, which does nothing unless they bind one of the handed-over addresses.
- **The old process is paused briefly.** Every thread of the old process is stopped while the syscalls run, 0.17 to 2.28 ms in the runs shown here; the highest seen across all test runs was 5.4 ms. A thread interrupted in `epoll_wait` gets EINTR, which event loops already handle.

## Compared with existing tools

- **huptime** wraps a program with `LD_PRELOAD` so that it can re-exec itself on SIGHUP while keeping its sockets. The server has to be started under huptime in the first place.
- **tableflip** (Cloudflare) and **overseer** are Go libraries. The server has to be built with them and they only work for Go programs.
- **einhorn** (Stripe) is a launcher that opens the sockets and passes them to workers. The server has to be started under einhorn and accept inherited sockets.
- **systemd socket activation** keeps the socket in systemd so that the service can restart without closing it. The socket unit has to exist before the server starts, and the server has to accept `LISTEN_FDS`.
- **nginx's binary upgrade** (`kill -USR2`) does the same thing for nginx only.
- **SO_REUSEPORT** lets a second process bind the same port, but only if the first process set the option on its socket before binding, and connections still waiting in the old socket's queue are reset when the old process closes it.

All of these have to be in place before the server starts. handoff attaches to a server that is already running and was started without any of them. If you control how a server is started, use one of the tools above; they are simpler and do not need ptrace. handoff is for the server that is already running.

## License

MIT, see [LICENSE](LICENSE).
