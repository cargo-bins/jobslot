// Does dup2 over the fd of a blocked pipe read end that read, and never lose a byte?
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#define CHECK(c) do { if (!(c)) { printf("FAILED line %d: %s errno=%s\n", __LINE__, #c, strerror(errno)); fflush(stdout); _exit(1); } } while (0)
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e6 + t.tv_nsec / 1e3; }
static void spin(unsigned n) { for (volatile unsigned i = 0; i < n; i++) ; }
static int avail(int fd) { int n = -1; CHECK(ioctl(fd, FIONREAD, &n) == 0); return n; }
struct r { int fd; ssize_t n; int err; double done; };
static void *reader(void *p) { struct r *r = p; char c; r->n = read(r->fd, &c, 1); r->err = errno; r->done = now(); return 0; }

int main(void) {
	setvbuf(stdout, 0, _IOLBF, 0);
	alarm(300);
	int p[2], null = open("/dev/null", O_RDONLY);
	CHECK(pipe(p) == 0 && null >= 0);
	// another process with the same open file description, blocked in read
	int back[2]; CHECK(pipe(back) == 0);
	pid_t other = fork();
	if (other == 0) { char c; ssize_t n = read(p[0], &c, 1); dprintf(back[1], "%zd", n); _exit(0); }
	usleep(200000);

	// 1. blocked read
	double worst = 0, sum = 0; int N = 2000;
	for (int i = 0; i < N; i++) {
		struct r r = { .fd = dup(p[0]) }; pthread_t t;
		CHECK(r.fd >= 0 && pthread_create(&t, 0, reader, &r) == 0);
		usleep(i < 20 ? 20000 : 200);
		double start = now();
		CHECK(dup2(null, r.fd) == r.fd);
		CHECK(pthread_join(t, 0) == 0);
		if (i == 0) printf("read returned %zd\n", r.n);
		CHECK(r.n == 0 || (r.n == -1 && r.err == EBADF));
		double d = r.done - start; if (d > worst) worst = d; sum += d;
		close(r.fd);
	}
	printf("RESULT 1: %d blocked reads ended, avg %.1f us, worst %.1f us\n", N, sum / N, worst);

	// 2. the other process never noticed, and gets the next byte
	fcntl(back[0], F_SETFL, O_NONBLOCK);
	char b[8]; CHECK(read(back[0], b, 8) == -1 && errno == EAGAIN);
	CHECK(write(p[1], "+", 1) == 1);
	CHECK(waitpid(other, 0, 0) == other);
	CHECK(read(back[0], b, 8) == 1 && b[0] == '1');
	CHECK(!(fcntl(p[0], F_GETFL) & O_NONBLOCK));
	printf("RESULT 2: other process unaffected\n");

	// 3. a write that races with the cancel, from another process
	int go[2], ack[2]; CHECK(pipe(go) == 0 && pipe(ack) == 0);
	if (fork() == 0) {
		unsigned n;
		close(go[1]);
		while (read(go[0], &n, sizeof n) == sizeof n) { spin(n); if (write(p[1], "+", 1) != 1 || write(ack[1], "a", 1) != 1) _exit(1); }
		_exit(0);
	}
	int got = 0, cancelled = 0, M = 200000;
	for (int i = 0; i < M; i++) {
		struct r r = { .fd = dup(p[0]) }; pthread_t t;
		CHECK(pthread_create(&t, 0, reader, &r) == 0);
		unsigned n = random() % 6000; char c;
		CHECK(write(go[1], &n, sizeof n) == sizeof n);
		spin(random() % 20000);
		CHECK(dup2(null, r.fd) == r.fd);
		CHECK(pthread_join(t, 0) == 0);
		CHECK(read(ack[0], &c, 1) == 1);
		close(r.fd);
		if (r.n == 1) { got++; CHECK(avail(p[0]) == 0); }
		else { cancelled++; CHECK(avail(p[0]) == 1); CHECK(read(p[0], &c, 1) == 1); }
	}
	printf("RESULT 3: %d got the byte, %d cancelled, none lost\n", got, cancelled);
	close(go[1]);
	return 0;
}
