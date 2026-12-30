/* Temporary W111 proof only. This is not a kernel-wide process tracer.
 * Parent prepares all environment/FD context before fork. Child exec wrappers
 * use only inherited TLS, bounded stack formatting, getpid/write and real exec.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdlib.h>
#include <unistd.h>
#ifndef __APPLE__
#include <dlfcn.h>
#endif

#define BOUND 1024
static _Thread_local struct {
    int fd;
    pid_t owner;
    char phase[128];
} context = { .fd = -1 };
static _Thread_local unsigned spawn_depth, exec_depth;

#ifdef __APPLE__
/* Address relocations bind real entry points at load time, not lazily in the
 * post-fork child. dyld does not interpose an image's own original references. */
#define ORIGINAL(name) = name
#define WRAP(name) observed_##name
#define INTERPOSE(name) \
 __attribute__((used)) static struct { const void *replacement; const void *original; } \
 pair_##name __attribute__((section("__DATA,__interpose"))) = { (const void *)&WRAP(name), (const void *)&name };
#else
#define ORIGINAL(name)
#define WRAP(name) name
#define INTERPOSE(name)
#endif
#define REAL(name) real_##name
static pid_t (*real_fork)(void) ORIGINAL(fork);
static int (*real_posix_spawn)(pid_t *, const char *, const posix_spawn_file_actions_t *, const posix_spawnattr_t *, char *const[], char *const[]) ORIGINAL(posix_spawn);
static int (*real_posix_spawnp)(pid_t *, const char *, const posix_spawn_file_actions_t *, const posix_spawnattr_t *, char *const[], char *const[]) ORIGINAL(posix_spawnp);
static int (*real_execve)(const char *, char *const[], char *const[]) ORIGINAL(execve);
static int (*real_execv)(const char *, char *const[]) ORIGINAL(execv);
static int (*real_execvp)(const char *, char *const[]) ORIGINAL(execvp);
#ifndef __APPLE__
static int (*real_execvpe)(const char *, char *const[], char *const[]);
/* Resolve before any fork; NEVER resolve in an exec wrapper. */
__attribute__((constructor)) static void resolve(void) {
#define LOAD(name) do { *(void **)(&real_##name) = dlsym(RTLD_NEXT, #name); if (!real_##name) _exit(90); } while (0)
    LOAD(fork); LOAD(posix_spawn); LOAD(posix_spawnp);
    LOAD(execve); LOAD(execv); LOAD(execvp); LOAD(execvpe);
#undef LOAD
}
#endif

static void text(char *line, unsigned *n, const char *s, unsigned bound) {
    unsigned i = 0;
    for (; i < bound && s[i]; ++i) {
        if (*n >= BOUND - 1 || s[i] == '\t' || s[i] == '\n' || s[i] == '\r') _exit(91);
        line[(*n)++] = s[i];
    }
    if (i == bound) _exit(91);
}
static void number(char *line, unsigned *n, unsigned long value) {
    char digits[32]; unsigned count = 0;
    do { digits[count++] = (char)('0' + value % 10); value /= 10; } while (value);
    while (count) {
        if (*n >= BOUND - 1) _exit(91);
        line[(*n)++] = digits[--count];
    }
}
/* v1 kind owner phase child path errno; E is an attempt, NOT exec success.
 * One bounded O_APPEND write per record; partial writes fail the proof closed.
 */
static void record(char kind, pid_t child, const char *path, int error) {
    int saved = errno;
    if (context.fd >= 0) {
        char line[BOUND]; unsigned n = 0;
        text(line, &n, "v1", 3); line[n++] = '\t'; line[n++] = kind; line[n++] = '\t';
        number(line, &n, (unsigned long)context.owner); line[n++] = '\t';
        text(line, &n, context.phase, sizeof(context.phase)); line[n++] = '\t';
        number(line, &n, (unsigned long)child); line[n++] = '\t';
        text(line, &n, path, 768); line[n++] = '\t';
        number(line, &n, (unsigned long)error); line[n++] = '\n';
        ssize_t result;
        do { result = write(context.fd, line, n); } while (result < 0 && errno == EINTR);
        if (result != (ssize_t)n) _exit(92);
    }
    errno = saved;
}
/* Called ONLY in the owning parent, never after fork in a child. */
static int prepare(void) {
    int saved = errno;
    const char *owner = getenv("W111_PID");
    if (!owner || (pid_t)strtol(owner, NULL, 10) != getpid()) { errno = saved; return 0; }
    const char *phase = getenv("W111_PHASE"), *log = getenv("W111_LOG");
    if (!phase || !log || context.fd >= 0) _exit(93);
    unsigned i = 0;
    for (; i < sizeof(context.phase) - 1 && phase[i]; ++i) context.phase[i] = phase[i];
    if (phase[i]) _exit(91);
    context.phase[i] = 0;
    context.owner = getpid();
    context.fd = open(log, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0600);
    if (context.fd < 0) _exit(92);
    /* Resolve the write stub in the parent too, before child E can precede F. */
    if (write(context.fd, "", 0) != 0) _exit(92);
    errno = saved;
    return 1;
}
static void release(void) {
    int saved = errno;
    if (context.fd >= 0) close(context.fd);
    context.fd = -1;
    errno = saved;
}
pid_t WRAP(fork)(void) {
    if (spawn_depth) return REAL(fork)();
    int active = prepare();
    pid_t child = REAL(fork)();
    int saved = errno;
    if (active && child != 0) {
        if (child > 0) record('F', child, "-", 0);
        release();
    }
    errno = saved;
    return child;
}
#define SPAWN(name) \
int WRAP(name)(pid_t *pid, const char *path, const posix_spawn_file_actions_t *fa, \
 const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) { \
    int outer = spawn_depth++ == 0; \
    int active = outer && prepare(); \
    int result = REAL(name)(pid, path, fa, attr, argv, envp); \
    int saved = errno; --spawn_depth; \
    if (active) { if (result == 0) record('S', *pid, path, 0); release(); } \
    errno = saved; return result; \
}
SPAWN(posix_spawn)
SPAWN(posix_spawnp)
/* execvp may delegate to execve; only the outer entry gets an attempt/return.
 * Rust's Command uses execvp on the fork/pre_exec path. Include execv/execve
 * explicitly; unknown/hidden entry points are caught by missing E evidence.
 */
#define EXEC_BODY(call) \
    int outer = exec_depth++ == 0; \
    int active = outer && !spawn_depth && context.fd >= 0 && context.owner != getpid(); \
    if (active) record('E', getpid(), path, 0); \
    int result = (call); int saved = errno; \
    if (active) record('X', getpid(), path, saved); \
    --exec_depth; errno = saved; return result
int WRAP(execve)(const char *path, char *const argv[], char *const envp[]) { EXEC_BODY(REAL(execve)(path, argv, envp)); }
int WRAP(execv)(const char *path, char *const argv[]) { EXEC_BODY(REAL(execv)(path, argv)); }
int WRAP(execvp)(const char *path, char *const argv[]) { EXEC_BODY(REAL(execvp)(path, argv)); }
#ifndef __APPLE__
int WRAP(execvpe)(const char *path, char *const argv[], char *const envp[]) { EXEC_BODY(REAL(execvpe)(path, argv, envp)); }
#endif
INTERPOSE(fork)
INTERPOSE(posix_spawn)
INTERPOSE(posix_spawnp)
INTERPOSE(execve)
INTERPOSE(execv)
INTERPOSE(execvp)
