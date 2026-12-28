#include <cerrno>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <linux/perf_event.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

struct Event {
    const char *name;
    uint32_t type;
    uint64_t config;
    int fd = -1;
};

int main(int argc, char **argv) {
    if (argc < 2) {
        std::fprintf(stderr, "Usage: count COMMAND [ARGS...]\n");
        return 2;
    }
    // Keep the child blocked until the parent has attached all available events.
    int gate[2];
    sigset_t watched, saved;
    sigemptyset(&watched);
    sigaddset(&watched, SIGINT);
    sigaddset(&watched, SIGTERM);
    sigaddset(&watched, SIGCHLD);
    signal(SIGCHLD, SIG_DFL);
    if (pipe(gate) || sigprocmask(SIG_BLOCK, &watched, &saved)) {
        std::perror("count setup");
        return 1;
    }
    const pid_t child = fork();
    if (child < 0) {
        std::perror("fork");
        return 1;
    }
    if (!child) {
        close(gate[1]);
        char unused;
        if (read(gate[0], &unused, 1) != 0) _exit(126);
        close(gate[0]);
        if (sigprocmask(SIG_SETMASK, &saved, nullptr)) _exit(126);
        execvp(argv[1], argv + 1);
        std::perror("execvp");
        _exit(127);
    }

    close(gate[0]);
    Event events[] = {
        {"cycles", PERF_TYPE_HARDWARE, PERF_COUNT_HW_CPU_CYCLES},
        {"instructions", PERF_TYPE_HARDWARE, PERF_COUNT_HW_INSTRUCTIONS},
        {"cache_references", PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_REFERENCES},
        {"cache_misses", PERF_TYPE_HARDWARE, PERF_COUNT_HW_CACHE_MISSES},
        {"context_switches", PERF_TYPE_SOFTWARE, PERF_COUNT_SW_CONTEXT_SWITCHES},
        {"minor_faults", PERF_TYPE_SOFTWARE, PERF_COUNT_SW_PAGE_FAULTS_MIN},
        {"major_faults", PERF_TYPE_SOFTWARE, PERF_COUNT_SW_PAGE_FAULTS_MAJ},
    };
    for (auto &event : events) {
        perf_event_attr attr{};
        attr.size = sizeof(attr);
        attr.type = event.type;
        attr.config = event.config;
        attr.disabled = attr.enable_on_exec = attr.inherit = 1;
        // Context switches are emitted in kernel mode. If access is denied use wait4 below.
        attr.exclude_kernel = !(event.type == PERF_TYPE_SOFTWARE && event.config == PERF_COUNT_SW_CONTEXT_SWITCHES);
        attr.exclude_hv = 1;
        attr.read_format = PERF_FORMAT_TOTAL_TIME_ENABLED | PERF_FORMAT_TOTAL_TIME_RUNNING;
        event.fd = syscall(SYS_perf_event_open, &attr, child, -1, -1, PERF_FLAG_FD_CLOEXEC);
        if (event.fd < 0) std::fprintf(stderr, "perf %s unavailable errno=%d\n", event.name, errno);
    }
    close(gate[1]);

    int status;
    rusage usage{};
    for (;;) {
        int sig;
        if (sigwait(&watched, &sig)) return 1;
        if (sig != SIGCHLD) {
            kill(child, sig);
            continue;
        }
        const auto pid = wait4(child, &status, WNOHANG, &usage);
        if (pid == child) break;
        if (pid < 0) {
            std::perror("wait4");
            return 1;
        }
    }
    for (const auto &event : events) {
        if (event.fd < 0) continue;
        struct { uint64_t value, enabled, running; } data{};
        if (read(event.fd, &data, sizeof(data)) == sizeof(data) && data.running && data.enabled) {
            const double fraction = double(data.running) / data.enabled;
            std::fprintf(stderr, "perf %s=%.0f running=%.4f\n", event.name, data.value / fraction, fraction);
        } else {
            std::fprintf(stderr, "perf %s unavailable\n", event.name);
        }
        close(event.fd);
    }
    std::fprintf(stderr, "rusage context_switches=%ld voluntary=%ld involuntary=%ld minor_faults=%ld major_faults=%ld max_rss_kib=%ld\n",
                 usage.ru_nvcsw + usage.ru_nivcsw, usage.ru_nvcsw, usage.ru_nivcsw,
                 usage.ru_minflt, usage.ru_majflt, usage.ru_maxrss);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
}
