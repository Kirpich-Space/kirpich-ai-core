#pragma once

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdio>

using Clock = std::chrono::steady_clock;
using Samples = std::array<double, 9>;

inline void header() {
    std::puts("path,threads,bytes,operations_per_sample,median_us,worst_us,median_GB_s,samples_us");
}

// Each sample is a wall-clock duration in microseconds per operation.
inline void report(const char *path, int threads, size_t bytes, int operations, Samples samples) {
    auto sorted = samples;
    std::sort(sorted.begin(), sorted.end());
    const double median = sorted[sorted.size() / 2];
    std::printf("%s,%d,%zu,%d,%.3f,%.3f,%.3f,", path, threads, bytes, operations,
                median, sorted.back(), bytes / median / 1000.0);
    for (double us : samples) {
        std::printf("%.3f ", us);
    }
    std::puts("");
}
