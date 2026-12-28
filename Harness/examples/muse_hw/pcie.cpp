#include "summary.hpp"

#include <cstdlib>
#include <cstring>
#include <cuda_runtime_api.h>

static void check(cudaError_t result) {
    if (result != cudaSuccess) {
        std::fprintf(stderr, "CUDA: %s\n", cudaGetErrorString(result));
        std::exit(1);
    }
}

int main() {
    constexpr size_t capacity = 64ULL << 20;
    unsigned char *host;
    void *device;
    cudaStream_t stream;
    cudaDeviceProp props{};
    check(cudaGetDeviceProperties(&props, 0));
    std::fprintf(stderr, "CUDA device 0: %s\n", props.name);
    check(cudaSetDevice(0));
    check(cudaStreamCreateWithFlags(&stream, cudaStreamNonBlocking));
    check(cudaMallocHost(reinterpret_cast<void **>(&host), capacity));
    check(cudaMalloc(&device, capacity));
    header();
    for (size_t bytes : {size_t(4096), size_t(65536), capacity}) {
        const int copies = bytes == capacity ? 4 : 128;
        for (bool upload : {true, false}) {
            const auto kind = upload ? cudaMemcpyHostToDevice : cudaMemcpyDeviceToHost;
            void *src = upload ? host : device;
            void *dst = upload ? device : host;
            Samples samples;
            for (size_t r = 0; r <= samples.size(); ++r) {
                const int value = 0xa0 + int(r);
                std::memset(host, upload ? value : 0, bytes);
                check(cudaMemsetAsync(device, upload ? 0 : value, bytes, stream));
                check(cudaStreamSynchronize(stream));
                const auto start = Clock::now();
                for (int j = 0; j < copies; ++j) {
                    check(cudaMemcpyAsync(dst, src, bytes, kind, stream));
                    check(cudaStreamSynchronize(stream));
                }
                const auto elapsed = Clock::now() - start;
                if (upload) {
                    std::memset(host, 0, bytes);
                    check(cudaMemcpyAsync(host, device, bytes, cudaMemcpyDeviceToHost, stream));
                    check(cudaStreamSynchronize(stream));
                }
                if (!std::all_of(host, host + bytes, [value](unsigned char x) { return x == value; })) {
                    std::fprintf(stderr, "Invalid CUDA transfer\n");
                    return 1;
                }
                if (r) samples[r - 1] = std::chrono::duration<double, std::micro>(elapsed).count() / copies;
            }
            report(upload ? "H2D" : "D2H", 1, bytes, copies, samples);
        }
    }
    check(cudaFree(device));
    check(cudaFreeHost(host));
    check(cudaStreamDestroy(stream));
}
