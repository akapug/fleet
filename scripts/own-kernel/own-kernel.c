/* own-kernel [-n] [-r] [--] CMD ARG...
 * Runs CMD in a small virtual machine of its own: the same files, folder, environment and user as here, another kernel.
 * The machine gets the processors and memory this process may use (its cgroup), and it ends with this process.
 * CMD's output, exit status and signals pass through; ended by signal N, the status is 128+N as in a shell.
 * What CMD listens on stays in the machine (inside.patch, which build puts into libkrun); its calls out go as the job's.
 * A network namespace made in the machine does NOT cut those calls: its kernel hands them out below the namespace, so under
 *     bwrap --unshare-net the internet still answers. To test a network wall: -n, and what must not be reached runs in here too.
 * -n: no network but the guest's own loopback. -r: CMD is root of the guest; what it writes to the system folders is thrown away at the end.
 *     With -r two of this computer's mounts may show the same file numbers, and find -xdev crosses from one to the other.
 * Inside a machine of own-kernel, CMD already has its own kernel and there is no second one: it runs in place, and one line on
 * stderr says so. Where the outer machine gives less than asked (-r without its root, -n with its network), it ends with 125.
 * Needs /dev/kvm. No root, no setuid file, no namespace of the machine underneath. */
#define _GNU_SOURCE
#include <errno.h>
#include <getopt.h>
#include <limits.h>
#include <libkrun.h>
#include <libkrun_init.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#ifndef VERSION
#define VERSION "unnamed"
#endif
/* The mark of a machine, written by its root in its own /dev before CMD: "R N", the outer -r and -n. Root's own file, so no
 * job on a computer's own kernel can leave one. */
#define MARK "/dev/own-kernel-machine"
extern char **environ;
static bool put(void *u, KrunStr s) { (void)u; fwrite(s.data, 1, s.len, stderr); return true; }
static KrunPushStrVtable vt = KRUN_VTABLE(KrunPushStrVtable, .drop = NULL, .push = put);
static KrunInitPushStrVtable ivt = KRUN_VTABLE(KrunInitPushStrVtable, .drop = NULL, .push = put);
static KrunError e;
static void ok(const char *what) {
    if (!e) return;
    KrunVtableHandle w = KRUN_TEMP_OBJ(KRUN_PUSH_STR_TYPE_TAG, &vt, NULL);
    fprintf(stderr, "own-kernel: %s: ", what); krun_error_message(e, &w); fputc('\n', stderr); exit(125);
}
/* The least of one cgroup file over this process's group and every group above it, "max" and unread as LONG_MAX.
 * With part = 1 the file is cpu.max: its quota over its period, rounded up. */
static long least(const char *file, int part) {
    char line[PATH_MAX] = "", dir[PATH_MAX + 32], path[PATH_MAX + 64], *end;
    long low = LONG_MAX;
    FILE *f = fopen("/proc/self/cgroup", "r");
    while (f && fgets(line, sizeof line, f)) if (!strncmp(line, "0::", 3)) break;
    if (f) fclose(f);
    if (strncmp(line, "0::/", 4)) return low;
    line[strcspn(line, "\n")] = 0;
    snprintf(dir, sizeof dir, "/sys/fs/cgroup%s", line + 3);
    for (; strlen(dir) > strlen("/sys/fs/cgroup"); *strrchr(dir, '/') = 0) {
        long v, period = 1;
        snprintf(path, sizeof path, "%s/%s", dir, file);
        if (!(f = fopen(path, "r"))) continue;
        if (fgets(line, sizeof line, f) && (v = strtol(line, &end, 10), end != line)) {
            if (part) period = strtol(end, NULL, 10);
            v = (v + period - 1) / period;
            if (v < low) low = v;
        }
        fclose(f);
    }
    return low;
}
static long processors(void) {
    cpu_set_t set;
    long n = sched_getaffinity(0, sizeof set, &set) ? sysconf(_SC_NPROCESSORS_ONLN) : CPU_COUNT(&set), quota = least("cpu.max", 1);
    if (quota < n) n = quota;
    /* A job whose share is a weight has no quota: fab says its cores in the environment. */
    const char *granted = getenv("FAB_CORES_GRANTED");
    long g = granted ? atol(granted) : 0;
    if (g > 0 && g < n) n = g;
    return n < 1 ? 1 : n > 255 ? 255 : n;
}
/* The guest's memory lies in this process, and so does what serves it: a sixteenth and 64 MiB stay outside. */
static long mebibytes(void) {
    long max = least("memory.max", 0), high = least("memory.high", 0), b = max < high ? max : high, kib = 0;
    char line[128];
    FILE *f = fopen("/proc/meminfo", "r");
    while (f && fgets(line, sizeof line, f)) if (sscanf(line, "MemAvailable: %ld", &kib) == 1) break;
    if (f) fclose(f);
    if (b == LONG_MAX) b = kib * 512; /* no limit: half of what the box has free */
    if (b > kib * 1024) b = kib * 1024;
    return (b - b / 16) / 1048576 - 64;
}
/* Signals for this process go to CMD. This is the only place that takes them: they are blocked in every other thread. */
static char spot[] = "/tmp/own-kernel.XXXXXX", place[sizeof spot + 2];
static const char *door = place;
/* A child that does nothing but wait for this process to be gone, killed or not, and then takes its door away. */
static void tidy(void) {
    int gone[2];
    if (pipe(gone) || fork()) return;   /* this process keeps its end open, and never says a word */
    for (int fd = 0; fd < 3; fd++) close(fd);
    close(gone[1]);
    while (read(gone[0], &(char){0}, 1) < 0 && errno == EINTR);
    unlink(door); rmdir(spot); _exit(0);
}
static sigset_t carried;
static void *carry(void *none) {
    (void)none;
    KrunInitController guest = NULL;
    for (int s; !sigwait(&carried, &s);) {
        KrunInitError ie = NULL;
        if (!guest) guest = krun_init_controller_open(KRUN_PATH(door), 10000, &ie);
        if (!ie) krun_init_controller_signal_entrypoint(guest, s, &ie);
        /* No answer from the guest: end it here, as the signal asked. */
        if (ie && s != SIGUSR1 && s != SIGUSR2) _exit(128 + s);
    }
    return NULL;
}
/* In the guest, as CMD's user: CMD writes to pipes, and this copies them to the machine's own output. That output is a virtio
 * port, and Linux 7.3 loses what a program splices into one (the cat and head of Ubuntu 26.04 do), and says it was written.
 * one: CMD's output and errors go to one place outside, so they share a pipe and keep their order. */
static int relay(bool one, char **argv) {
    int out[2], err[2], state = 0;
    sigset_t all, old;
    char buf[32768];
    if (pipe(out) || pipe(err)) { perror("own-kernel: pipe"); return 125; }
    sigfillset(&all); sigprocmask(SIG_BLOCK, &all, &old);
    int told = signalfd(-1, &all, SFD_CLOEXEC);
    pid_t cmd = fork();
    if (!cmd) {
        dup2(out[1], 1); dup2(one ? out[1] : err[1], 2);
        for (int i = 0; i < 2; i++) { close(out[i]); close(err[i]); }
        sigprocmask(SIG_SETMASK, &old, NULL);
        execvp(argv[0], argv);
        fprintf(stderr, "own-kernel: %s: %s\n", argv[0], strerror(errno)); _exit(errno == ENOENT ? 127 : 126);
    }
    close(out[1]); close(err[1]);
    struct pollfd p[3] = {{out[0], POLLIN, 0}, {err[0], POLLIN, 0}, {told, POLLIN, 0}};
    for (bool ended = cmd < 0;;) {
        /* After CMD's end: what it wrote, and no wait for a child it left behind with its output open. */
        int n = poll(p, 3, ended ? 0 : -1);
        if (n < 0 && errno != EINTR) break;
        if (ended && !(p[0].revents & POLLIN) && !(p[1].revents & POLLIN)) break;
        for (int i = 0; i < 2; i++) if (p[i].revents) {
            ssize_t got = read(p[i].fd, buf, sizeof buf), at = 0, w;
            if (got <= 0) { p[i].fd = -1; p[i].revents = 0; }
            for (; at < got; at += w) if ((w = write(i + 1, buf + at, got - at)) <= 0) break;
        }
        struct signalfd_siginfo s;
        if (!ended && (p[2].revents & POLLIN) && read(told, &s, sizeof s) == sizeof s) {
            if (s.ssi_signo != SIGCHLD) kill(cmd, s.ssi_signo);
            else if (waitpid(cmd, &state, WNOHANG) == cmd) ended = true;
        }
    }
    return cmd < 0 ? 125 : WIFSIGNALED(state) ? 128 + WTERMSIG(state) : WEXITSTATUS(state);
}
/* In the guest, as its root: what the job's own box had, then the job's user. */
static const char *SETUP =
    "u=$1 g=$2 d=$3 r=$4 k=$5 o=$6 n=$7; shift 7\n[ $o = tty ] || set -- \"$k\" $o \"$@\"\n"
    "echo \"$r $n\" > " MARK " && chmod 644 " MARK " || exit 125\n"
    /* The box's mount is a setuid file of a user this job cannot see: without nnp it would drop root. */
    "mnt() { setpriv --nnp mount \"$@\"; }\n"
    "ip link set lo up 2>/dev/null\n"
    "mkdir -p /dev/shm /dev/pts; mountpoint -q /dev/shm || mnt -t tmpfs -o mode=1777 shm /dev/shm\n"
    "mountpoint -q /dev/pts || mnt -t devpts -o ptmxmode=666 pts /dev/pts\n"
    "[ -e /dev/fd ] || ln -s /proc/self/fd /dev/fd\n"
    "cd \"$d\" || exit 125\n"
    "if [ $r = 1 ]; then\n"
    /* Folder by folder: an overlay of / would refuse the places where the job's box has mounts of its own. */
    "  mnt -t tmpfs t /mnt || exit 125\n"
    /* Root's own files, which this job cannot read, start empty: in the upper layer, before the lower one is asked. */
    "  mkdir -p /mnt/usr/u /mnt/etc/u /mnt/opt/u /mnt/var/lib/u /mnt/var/cache/u\n"
    "  setpriv --reuid $u --regid $g --clear-groups find /etc /var/lib/dpkg /var/lib/apt /var/cache/apt /var/cache/debconf -type f ! -readable 2>/dev/null | while read -r f; do\n"
    "    case $f in /etc/*) t=/mnt/etc/u/${f#/etc/};; /var/lib/*) t=/mnt/var/lib/u/${f#/var/lib/};; *) t=/mnt/var/cache/u/${f#/var/cache/};; esac\n"
    "    mkdir -p \"${t%/*}\"; : > \"$t\"; chmod 600 \"$t\"\n"
    "  done\n"
    "  for o in /usr /etc /opt /var/lib /var/cache; do\n"
    "    mkdir -p /mnt$o/w && mnt -t overlay -o nosuid,metacopy=off,lowerdir=$o,upperdir=/mnt$o/u,workdir=/mnt$o/w o $o || exit 125\n"
    "  done\n"
    "  mnt -t tmpfs t /var/log && mkdir -p /var/log/apt || exit 125\n"
    "  pwconv && grpconv || exit 125\n"
    "  exec \"$@\"\n"
    "fi\n"
    "exec setpriv --reuid $u --regid $g --clear-groups --bounding-set -all --inh-caps -all -- \"$@\"\n";
int main(int argc, char **argv) {
    int c, net = 1, root = 0;
    if (argc > 2 && !strncmp(argv[1], "--relay-", 8)) return relay(!strcmp(argv[1], "--relay-one"), argv + 2);
    if (argc == 2 && !strcmp(argv[1], "--version")) { puts("own-kernel " VERSION); return 0; }
    while ((c = getopt(argc, argv, "+nr")) != -1) switch (c) {
        case 'n': net = 0; break;
        case 'r': root = 1; break;
        default: return 125;
    }
    if (optind >= argc) { fprintf(stderr, "own-kernel: no command\n"); return 125; }
    struct stat mark;
    FILE *m = fopen(MARK, "r");
    int was_root = 0, was_cut = 0;
    if (m && !fstat(fileno(m), &mark) && mark.st_uid == 0 && fscanf(m, "%d %d", &was_root, &was_cut) == 2) {
        fclose(m);
        if (root && !(was_root && !geteuid())) { fprintf(stderr, "own-kernel: -r: this is already a machine of own-kernel, whose CMD is not its root, and a machine holds no second one: make own-kernel -r the job's first word and build inside it\n"); return 125; }
        if (!net && !was_cut) { fprintf(stderr, "own-kernel: -n: this is already a machine of own-kernel, which has the job's network, and a machine holds no second one: make own-kernel -n the job's first word\n"); return 125; }
        fprintf(stderr, "own-kernel: already in a machine of own-kernel: the command runs here\n");
        execvp(argv[optind], argv + optind);
        fprintf(stderr, "own-kernel: %s: %s\n", argv[optind], strerror(errno)); return errno == ENOENT ? 127 : 126;
    }
    if (m) fclose(m);
    if (access("/dev/kvm", R_OK | W_OK)) { fprintf(stderr, "own-kernel: /dev/kvm: %s: ask for a box that has it\n", strerror(errno)); return 125; }
    long cpus = processors(), mib = mebibytes();
    if (mib < 256) { fprintf(stderr, "own-kernel: %ld MiB of memory are left for the machine, and it needs 256: ask for more\n", mib < 0 ? 0 : mib); return 125; }
    if (!mkdtemp(spot)) { fprintf(stderr, "own-kernel: %s: %s\n", spot, strerror(errno)); return 125; }
    snprintf(place, sizeof place, "%s/s", spot);
    sigemptyset(&carried);
    for (const int *s = (const int[]){SIGTERM, SIGINT, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2, 0}; *s; s++) sigaddset(&carried, *s);
    pthread_sigmask(SIG_BLOCK, &carried, NULL);
    tidy();
    pthread_t hand; pthread_create(&hand, NULL, carry, NULL);
    char *cwd = getcwd(NULL, 0), u[16], g[16], self[PATH_MAX] = "";
    if (!cwd || readlink("/proc/self/exe", self, sizeof self - 1) < 0) { fprintf(stderr, "own-kernel: no folder to run in: %s\n", strerror(errno)); return 125; }
    struct stat so = {0}, se = {0};
    fstat(1, &so); fstat(2, &se);
    const char *how = isatty(1) ? "tty" : so.st_dev == se.st_dev && so.st_ino == se.st_ino ? "--relay-one" : "--relay-two";
    snprintf(u, sizeof u, "%d", getuid()); snprintf(g, sizeof g, "%d", getgid());
    krun_init_log(2, KRUN_LOG_LEVEL_ERROR, KRUN_LOG_STYLE_NEVER, 0, &e); ok("log");
    KrunFsOverlay over = krun_fs_overlay_new();
    KrunPayload kernel = krun_payload_load_krunfw(&e); ok("kernel");
    KrunInitBuilder b = krun_init_config_builder();
    const char *pre[] = {"/bin/sh", "-c", SETUP, "own-kernel", u, g, cwd, root ? "1" : "0", self, how, net ? "0" : "1"};
    for (size_t i = 0; i < sizeof pre / sizeof *pre; i++) krun_init_builder_arg(b, KRUN_STR(pre[i]));
    for (int i = optind; i < argc; i++) krun_init_builder_arg(b, KRUN_STR(argv[i]));
    for (char **p = environ; *p; p++) krun_init_builder_env_var(b, KRUN_STR(*p));
    krun_init_builder_workdir(b, KRUN_PATH("/"));
    krun_init_builder_control_socket(b, KRUN_PATH(door));
    KrunInitError ie = NULL;
    KrunInitConfig conf = krun_init_builder_build(b);
    KrunVsockDevice vs = krun_vsock_device_new(3, net ? KRUN_TSI_FLAGS_HIJACK_INET : 0, &e); ok("network");
    krun_init_config_apply_with_vsock(conf, over, kernel, vs, &ie);
    if (ie) { KrunVtableHandle w = KRUN_TEMP_OBJ(KRUN_INIT_PUSH_STR_TYPE_TAG, &ivt, NULL); krun_init_error_message(ie, &w); return 125; }
    KrunDeviceManager dm = krun_mmio_device_manager_new();
    KrunConsoleBuilder cb = krun_console_device_builder();
    krun_console_builder_add_default_console(cb, 0, 1, 2, &e); ok("console");
    KrunConsoleDevice con = krun_console_builder_build(cb, &e); ok("console");
    krun_device_manager_add(dm, con);
    struct rlimit rl; getrlimit(RLIMIT_NOFILE, &rl); rl.rlim_cur = rl.rlim_max; setrlimit(RLIMIT_NOFILE, &rl);
    /* -r puts overlays on the guest's folders, and those take none of the host's mounts (inside.patch). Set after CMD's
     * environment is read, so CMD never sees it. */
    if (root) setenv("OWN_KERNEL_ONE_FS", "1", 1); else unsetenv("OWN_KERNEL_ONE_FS");
    KrunFsDevice fs = krun_fs_device_new(KRUN_STR("/dev/root"), KRUN_PATH("/"), &e); ok("files");
    krun_fs_device_set_overlay(fs, over); krun_device_manager_add(dm, fs);
    krun_device_manager_add(dm, vs);
    KrunRngDevice rng = krun_rng_device_new(&e); ok("random"); krun_device_manager_add(dm, rng);
    KrunBalloonDevice bal = krun_balloon_device_new(&e); ok("memory"); krun_device_manager_add(dm, bal);
    KrunVmmBuilder vb = krun_vmm_builder_new();
    krun_vmm_builder_vcpus(vb, cpus, &e); ok("cpus");
    krun_vmm_builder_ram_mib(vb, mib, &e); ok("memory");
    krun_vmm_builder_nested_virt(vb, false);
    krun_vmm_builder_payload(vb, kernel); krun_vmm_builder_devices(vb, dm);
    KrunVmm vm = krun_vmm_builder_build(vb, &e); ok("machine");
    krun_vmm_run_and_exit(vm, &e); ok("run");
    return 125;
}
