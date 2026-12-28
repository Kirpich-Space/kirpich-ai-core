#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cupti.h>
#include <mutex>
#include <new>
#include <vector>

namespace {
struct Interval {
    uint64_t start, end;
};
using Timeline = std::vector<Interval>;

std::mutex lock;
Timeline kernels, copies;
size_t dropped, invalid, errors, truncated;
size_t kernel_count, copy_count;
uint64_t h2d_bytes, d2h_bytes, h2d_ns, d2h_ns;

void CUPTIAPI allocate(uint8_t **buffer, size_t *size, size_t *limit) {
    *size = 1 << 20;
    *limit = 0;
    *buffer = static_cast<uint8_t *>(std::malloc(*size));
    if (!*buffer) *size = 0;
}

void append(Timeline &times, uint64_t start, uint64_t end) {
    if (!start || end < start) {
        ++invalid;
        return;
    }
    // At most 64 MiB per timeline. Keep counting bytes if the run exceeds this.
    if (times.size() >= (1 << 22)) {
        ++truncated;
        return;
    }
    try {
        times.push_back({start, end});
    } catch (const std::bad_alloc &) {
        ++truncated;
    }
}

void CUPTIAPI complete(CUcontext context, uint32_t stream, uint8_t *buffer, size_t, size_t used) {
    std::lock_guard guard(lock);
    CUpti_Activity *record = nullptr;
    while (used) {
        const auto status = cuptiActivityGetNextRecord(buffer, used, &record);
        if (status == CUPTI_ERROR_MAX_LIMIT_REACHED) break;
        if (status != CUPTI_SUCCESS) {
            ++errors;
            break;
        }
        if (record->kind == CUPTI_ACTIVITY_KIND_CONCURRENT_KERNEL) {
            const auto &k = *reinterpret_cast<const CUpti_ActivityKernel13 *>(record);
            if (k.deviceId != 0) continue;
            ++kernel_count;
            append(kernels, k.start, k.end);
        } else if (record->kind == CUPTI_ACTIVITY_KIND_MEMCPY) {
            const auto &c = *reinterpret_cast<const CUpti_ActivityMemcpy7 *>(record);
            if (c.deviceId != 0) continue;
            ++copy_count;
            append(copies, c.start, c.end);
            const uint64_t duration = c.start && c.end >= c.start ? c.end - c.start : 0;
            if (c.copyKind == CUPTI_ACTIVITY_MEMCPY_KIND_HTOD) {
                h2d_bytes += c.bytes;
                h2d_ns += duration;
            } else if (c.copyKind == CUPTI_ACTIVITY_MEMCPY_KIND_DTOH) {
                d2h_bytes += c.bytes;
                d2h_ns += duration;
            }
        }
    }
    size_t lost = 0;
    if (cuptiActivityGetNumDroppedRecords(context, stream, &lost) != CUPTI_SUCCESS) ++errors;
    dropped += lost;
    std::free(buffer);
}

// CUPTI can deliver records out of order. Merge streams before computing overlap.
uint64_t merge(Timeline &times) {
    std::sort(times.begin(), times.end(), [](auto a, auto b) { return a.start < b.start; });
    size_t n = 0;
    for (auto item : times) {
        if (n && item.start <= times[n - 1].end) {
            times[n - 1].end = std::max(times[n - 1].end, item.end);
        } else {
            times[n++] = item;
        }
    }
    times.resize(n);
    uint64_t total = 0;
    for (auto item : times) total += item.end - item.start;
    return total;
}

void finish() {
    const auto flushed = cuptiActivityFlushAll(CUPTI_ACTIVITY_FLAG_FLUSH_FORCED);
    std::lock_guard guard(lock);
    if (flushed != CUPTI_SUCCESS) ++errors;
    const uint64_t compute = merge(kernels);
    const uint64_t copy = merge(copies);
    uint64_t overlap = 0;
    for (size_t i = 0, j = 0; i < kernels.size() && j < copies.size();) {
        const auto a = kernels[i], b = copies[j];
        const auto start = std::max(a.start, b.start), end = std::min(a.end, b.end);
        if (end > start) overlap += end - start;
        if (a.end <= b.end) ++i;
        else ++j;
    }
    uint64_t first = UINT64_MAX, last = 0;
    for (auto *times : {&kernels, &copies}) {
        if (times->empty()) continue;
        first = std::min(first, times->front().start);
        last = std::max(last, times->back().end);
    }
    const uint64_t span = last ? last - first : 0;
    const uint64_t busy = compute + copy - overlap;
    std::fprintf(stderr,
        "cupti device=0 kernels=%zu copies=%zu h2d_bytes=%lu d2h_bytes=%lu h2d_sum_ms=%.6f d2h_sum_ms=%.6f "
        "kernel_ms=%.6f copy_ms=%.6f kernel_copy_overlap_ms=%.6f busy_ms=%.6f span_ms=%.6f "
        "dropped=%zu invalid=%zu truncated=%zu errors=%zu\n",
        kernel_count, copy_count, h2d_bytes, d2h_bytes, h2d_ns / 1e6, d2h_ns / 1e6,
        compute / 1e6, copy / 1e6, overlap / 1e6, busy / 1e6, span / 1e6,
        dropped, invalid, truncated, errors);
}

struct Tracer {
    Tracer() {
        auto status = cuptiActivityRegisterCallbacks(allocate, complete);
        if (status == CUPTI_SUCCESS) status = cuptiActivityEnable(CUPTI_ACTIVITY_KIND_CONCURRENT_KERNEL);
        if (status == CUPTI_SUCCESS) status = cuptiActivityEnable(CUPTI_ACTIVITY_KIND_MEMCPY);
        if (status == CUPTI_SUCCESS) std::atexit(finish);
        else std::fprintf(stderr, "cupti unavailable status=%d\n", int(status));
    }
} tracer;
} // namespace
