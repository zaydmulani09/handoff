#include <arpa/inet.h>
#include <netinet/in.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static int lfd;
static const char *version;

static void *worker(void *arg)
{
    (void)arg;
    char buf[4096];
    char out[256];
    for (;;) {
        int c = accept(lfd, NULL, NULL);
        if (c < 0)
            continue;
        ssize_t n = read(c, buf, sizeof(buf));
        if (n > 0) {
            int len = snprintf(out, sizeof(out), "HTTP/1.0 200 OK\r\nContent-Length: %zu\r\n\r\n%s\n", strlen(version) + 1, version);
            ssize_t w = write(c, out, len);
            (void)w;
        }
        close(c);
    }
    return NULL;
}

int main(int argc, char **argv)
{
    if (argc < 3)
        return 2;
    version = argv[1];
    int port = atoi(argv[2]);
    int threads = argc > 3 ? atoi(argv[3]) : 4;
    lfd = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    setsockopt(lfd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in a;
    memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_port = htons(port);
    a.sin_addr.s_addr = htonl(INADDR_ANY);
    if (bind(lfd, (struct sockaddr *)&a, sizeof(a)) != 0 || listen(lfd, 128) != 0) {
        perror("listen");
        return 1;
    }
    printf("%s pid %d serving on 0.0.0.0:%d with %d threads\n", version, getpid(), port, threads);
    fflush(stdout);
    pthread_t t;
    for (int i = 1; i < threads; i++)
        pthread_create(&t, NULL, worker, NULL);
    worker(NULL);
    return 0;
}
