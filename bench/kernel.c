// Kernel path micro-benchmarks. Prints "name nanoseconds-per-operation", best of 5 rounds.
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e9 + t.tv_nsec; }
static int zero, a[2], b[2]; static char buf[4096]; static char *self;
static void getppid_(int n) { while (n--) syscall(SYS_getppid); }
static void read64(int n) { while (n--) if (read(zero, buf, 64) != 64) abort(); }
static void openclose(int n) { while (n--) { int f = open("/proc/self/../../etc/passwd", O_RDONLY); if (f < 0) abort(); close(f); } }
static void fault(int n) {
  while (n > 0) { int k = n < 1024 ? n : 1024; char *p = mmap(0, k * 4096L, 3, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) abort();
    for (int i = 0; i < k; i++) p[i * 4096L] = 1; munmap(p, k * 4096L); n -= k; } }
static void pingpong(int n) {
  if (pipe(a) || pipe(b)) abort();
  pid_t p = fork(); if (!p) { close(a[1]); close(b[0]); while (read(a[0], buf, 1) == 1) if (write(b[1], buf, 1) != 1) break; _exit(0); }
  close(a[0]); close(b[1]);
  while (n--) if (write(a[1], buf, 1) != 1 || read(b[0], buf, 1) != 1) abort();
  close(a[1]); close(b[0]); waitpid(p, 0, 0); }
static void fork_(int n) { while (n--) { pid_t p = fork(); if (!p) _exit(0); waitpid(p, 0, 0); } }
static void exec_(int n) { while (n--) { pid_t p = fork(); if (!p) { execl(self, self, "exit", (char *)0); _exit(1); } waitpid(p, 0, 0); } }
int main(int c, char **v) { // kernel [exit | NAME [TIMES AS MANY]]
  if (c > 1 && !strcmp(v[1], "exit")) return 0;
  self = "/proc/self/exe"; zero = open("/dev/zero", O_RDONLY);
  struct { const char *name; void (*f)(int); int n; } t[] = { {"getppid", getppid_, 200000}, {"read64", read64, 200000}, {"open+close", openclose, 20000},
    {"page-fault", fault, 20480}, {"pipe-pingpong", pingpong, 5000}, {"fork+wait", fork_, 500}, {"fork+exec+wait", exec_, 200} };
  for (int i = 0; i < 7; i++) { double best = 1e18; if (c > 1 && strcmp(v[1], t[i].name)) continue; if (c > 2) t[i].n *= atoi(v[2]);
    for (int r = 0; r < 5; r++) { double s = now(); t[i].f(t[i].n); s = (now() - s) / t[i].n; if (s < best) best = s; }
    printf("%s %.0f\n", t[i].name, best); fflush(stdout); } }
