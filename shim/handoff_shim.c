#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

#define MAXL 64

struct inherited {
    int fd;
    unsigned long ino;
    struct sockaddr_storage addr;
    socklen_t len;
};

static struct inherited lst[MAXL];
static int claimed[MAXL];
static int nlst;
static int notify_fd = -1;
static int ready;
static int (*real_bind)(int, const struct sockaddr *, socklen_t);
static int (*real_listen)(int, int);

static int is_any(const struct sockaddr *a)
{
    if (a->sa_family == AF_INET) {
        const struct sockaddr_in *s = (const struct sockaddr_in *)a;
        return s->sin_addr.s_addr == htonl(INADDR_ANY);
    }
    if (a->sa_family == AF_INET6) {
        const struct sockaddr_in6 *s = (const struct sockaddr_in6 *)a;
        return memcmp(&s->sin6_addr, &in6addr_any, sizeof(in6addr_any)) == 0;
    }
    return 0;
}

static int port_of(const struct sockaddr *a)
{
    if (a->sa_family == AF_INET)
        return ntohs(((const struct sockaddr_in *)a)->sin_port);
    if (a->sa_family == AF_INET6)
        return ntohs(((const struct sockaddr_in6 *)a)->sin6_port);
    return -1;
}

static int same_addr(const struct sockaddr *a, const struct sockaddr *b)
{
    if (a->sa_family != b->sa_family)
        return 0;
    if (a->sa_family == AF_INET)
        return ((const struct sockaddr_in *)a)->sin_addr.s_addr == ((const struct sockaddr_in *)b)->sin_addr.s_addr;
    if (a->sa_family == AF_INET6)
        return memcmp(&((const struct sockaddr_in6 *)a)->sin6_addr, &((const struct sockaddr_in6 *)b)->sin6_addr, sizeof(struct in6_addr)) == 0;
    return 0;
}

static void send_note(const char *msg)
{
    if (notify_fd < 0)
        return;
    int saved = errno;
    send(notify_fd, msg, strlen(msg), MSG_DONTWAIT | MSG_NOSIGNAL);
    errno = saved;
}

static int fd_ino(int fd, unsigned long *ino)
{
    struct stat st;
    if (fstat(fd, &st) != 0)
        return -1;
    *ino = (unsigned long)st.st_ino;
    return S_ISSOCK(st.st_mode) ? 0 : -1;
}

static void load(void)
{
    if (ready)
        return;
    ready = 1;
    real_bind = (int (*)(int, const struct sockaddr *, socklen_t))dlsym(RTLD_NEXT, "bind");
    real_listen = (int (*)(int, int))dlsym(RTLD_NEXT, "listen");
    const char *n = getenv("HANDOFF_NOTIFY");
    if (n) {
        int fd;
        unsigned long ino, got;
        if (sscanf(n, "%d:%lu", &fd, &ino) == 2 && fd_ino(fd, &got) == 0 && got == ino)
            notify_fd = fd;
    }
    const char *s = getenv("HANDOFF_FDS");
    while (s && *s && nlst < MAXL) {
        int fd;
        unsigned long ino, got;
        int used = 0;
        if (sscanf(s, "%d:%lu%n", &fd, &ino, &used) != 2)
            break;
        s += used;
        if (*s == ',')
            s++;
        if (fd_ino(fd, &got) != 0 || got != ino)
            continue;
        struct inherited *l = &lst[nlst];
        l->fd = fd;
        l->ino = ino;
        l->len = sizeof(l->addr);
        if (getsockname(fd, (struct sockaddr *)&l->addr, &l->len) != 0)
            continue;
        nlst++;
    }
}

__attribute__((constructor)) static void handoff_init(void)
{
    load();
}

static int find(const struct sockaddr *a, socklen_t len)
{
    if (!a || len < sizeof(sa_family_t))
        return -1;
    if (a->sa_family != AF_INET && a->sa_family != AF_INET6)
        return -1;
    int port = port_of(a);
    for (int pass = 0; pass < 4; pass++) {
        for (int i = 0; i < nlst; i++) {
            const struct sockaddr *b = (const struct sockaddr *)&lst[i].addr;
            if (port_of(b) != port)
                continue;
            if ((pass & 1) == 0 && claimed[i])
                continue;
            int ok = pass < 2 ? same_addr(a, b) : (is_any(a) && is_any(b));
            if (ok)
                return i;
        }
    }
    return -1;
}

int bind(int fd, const struct sockaddr *a, socklen_t len)
{
    load();
    if (!real_bind) {
        errno = ENOSYS;
        return -1;
    }
    int i = find(a, len);
    if (i < 0)
        return real_bind(fd, a, len);
    int type = 0;
    socklen_t tl = sizeof(type);
    if (getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &tl) != 0 || type != SOCK_STREAM)
        return real_bind(fd, a, len);
    unsigned long got;
    if (fd_ino(lst[i].fd, &got) != 0 || got != lst[i].ino)
        return real_bind(fd, a, len);
    int fl = fcntl(fd, F_GETFL);
    int fdfl = fcntl(fd, F_GETFD);
    if (dup2(lst[i].fd, fd) < 0)
        return real_bind(fd, a, len);
    if (fdfl >= 0 && (fdfl & FD_CLOEXEC))
        fcntl(fd, F_SETFD, FD_CLOEXEC);
    claimed[i] = 1;
    char msg[96];
    snprintf(msg, sizeof(msg), "B %lu %d %d", lst[i].ino, fl >= 0 && (fl & O_NONBLOCK) ? 1 : 0, (int)getpid());
    send_note(msg);
    return 0;
}

int listen(int fd, int backlog)
{
    load();
    if (!real_listen) {
        errno = ENOSYS;
        return -1;
    }
    int r = real_listen(fd, backlog);
    if (r != 0)
        return r;
    unsigned long ino;
    if (fd_ino(fd, &ino) != 0)
        return r;
    for (int i = 0; i < nlst; i++) {
        if (lst[i].ino == ino) {
            char msg[96];
            snprintf(msg, sizeof(msg), "L %lu %d", ino, (int)getpid());
            send_note(msg);
            break;
        }
    }
    return r;
}
