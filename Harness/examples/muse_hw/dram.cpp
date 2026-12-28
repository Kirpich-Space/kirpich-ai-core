#include "summary.hpp"

#include <barrier>
#include <cstdint>
#include <cstdlib>
#include <fstream>
#include <immintrin.h>
#include <memory>
#include <numeric>
#include <sched.h>
#include <set>
#include <string>
#include <thread>
#include <vector>

// Pick one allowed logical CPU from each physical core, even with a restricted CPU mask.
static std::vector<int> physical_cores() {
    cpu_set_t allowed;
    if (sched_getaffinity(0, sizeof(allowed), &allowed) != 0) {
        std::perror("sched_getaffinity");
        std::exit(1);
    }
    std::set<std::string> seen;
    std::vector<int> cores;
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (!CPU_ISSET(cpu, &allowed)) continue;
        std::ifstream topology("/sys/devices/system/cpu/cpu" + std::to_string(cpu)
                               + "/topology/thread_siblings_list");
        std::string siblings;
        if (!(topology >> siblings)) {
            std::fprintf(stderr, "Cannot read topology of CPU %d\n", cpu);
            std::exit(1);
        }
        if (seen.insert(siblings).second) cores.push_back(cpu);
    }
    return cores;
}

// Each block contains 16 uint64_t elements. No stores in the hot loop.
static uint64_t scan(const uint64_t *p, size_t blocks) {
    __m256i sums[4] = {};
    for (size_t block = 0; block < blocks; ++block, p += 16) {
        for (int j = 0; j < 4; ++j) {
            const auto v = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(p + 4 * j));
            sums[j] = _mm256_add_epi64(sums[j], v);
        }
    }
    const auto sum = _mm256_add_epi64(_mm256_add_epi64(sums[0], sums[1]),
                                      _mm256_add_epi64(sums[2], sums[3]));
    uint64_t lanes[4];
    _mm256_storeu_si256(reinterpret_cast<__m256i *>(lanes), sum);
    return lanes[0] + lanes[1] + lanes[2] + lanes[3];
}

int main() {
    constexpr size_t bytes = 1ULL << 30;
    constexpr size_t count = bytes / sizeof(uint64_t);
    constexpr size_t blocks = count / 16;
    const auto cores = physical_cores();
    if (cores.empty()) return 1;
    std::fprintf(stderr, "Physical core representatives:");
    for (int cpu : cores) std::fprintf(stderr, " %d", cpu);
    std::fprintf(stderr, "\n");
    auto data = std::make_unique_for_overwrite<uint64_t[]>(count);
    std::iota(data.get(), data.get() + count, uint64_t{1});
    header();
    for (int n : {1, 2, 4, 6, 8}) {
        if (size_t(n) > cores.size()) break;
        Samples samples;
        std::vector<uint64_t> checks(n);
        Clock::time_point start, stop;
        std::barrier ready(n + 1, [&]() noexcept { start = Clock::now(); });
        std::barrier done(n + 1, [&]() noexcept { stop = Clock::now(); });
        std::vector<std::jthread> workers;
        for (int i = 0; i < n; ++i) {
            workers.emplace_back([&, i] {
                cpu_set_t mask;
                CPU_ZERO(&mask);
                CPU_SET(cores[i], &mask);
                if (sched_setaffinity(0, sizeof(mask), &mask) != 0) {
                    std::perror("sched_setaffinity");
                    std::exit(1);
                }
                const size_t first = blocks * i / n;
                const size_t last = blocks * (i + 1) / n;
                for (size_t r = 0; r <= samples.size(); ++r) {
                    ready.arrive_and_wait();
                    checks[i] = scan(data.get() + 16 * first, last - first);
                    done.arrive_and_wait();
                }
            });
        }
        for (size_t r = 0; r <= samples.size(); ++r) {
            ready.arrive_and_wait();
            done.arrive_and_wait();
            if (std::accumulate(checks.begin(), checks.end(), uint64_t{}) != count * (count + 1) / 2) {
                std::fprintf(stderr, "Invalid AVX2 checksum\n");
                std::exit(1);
            }
            if (r) samples[r - 1] = std::chrono::duration<double, std::micro>(stop - start).count();
        }
        report("DRAM", n, bytes, 1, samples);
    }
}
