#include "repack.h"
#include <algorithm>
#include <array>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <random>
#include <vector>

using Kernel = void (*)(const float *, void *, int64_t);
#include <dlfcn.h>
static Kernel kernels[2];

static Kernel load_kernel(const char *lib) {
    auto handle = dlopen(lib, RTLD_NOW | RTLD_LOCAL);
    auto symbol = handle ? dlsym(handle, "ggml_quantize_mat_q8_K_4x8") : nullptr;
    if (!symbol) {
        std::fprintf(stderr, "%s\n", dlerror());
        std::exit(1);
    }
    return reinterpret_cast<Kernel>(symbol);
}
static constexpr int sizes[]{256, 512, 768, 4096, 6656, 19968, 33280};
static uint64_t checks, blocks;
static std::mt19937 rng(12345);

static void verify(const float *x, int n) {
    const int nb = n / QK_K;
    static std::vector<block_q8_Kx4> ref(132), out(132);
    std::memset(ref.data(), 0xAA, (nb + 2) * sizeof(ref[0]));
    kernels[0](x, ref.data() + 1, n);
    {
        constexpr int which = 1;
        std::memset(out.data(), 0xAA, (nb + 2) * sizeof(out[0]));
        kernels[which](x, out.data() + 1, n);
        if (std::memcmp(ref.data(), out.data(), (nb + 2) * sizeof(out[0])) != 0) {
            for (size_t j = 0; j < (nb + 2) * sizeof(out[0]); ++j) {
                unsigned char a = reinterpret_cast<unsigned char *>(ref.data())[j];
                unsigned char b = reinterpret_cast<unsigned char *>(out.data())[j];
                if (a != b) {
                    std::fprintf(stderr, "FAIL kernel %d check %llu n %d byte %zu expected %u observed %u\n",
                                 which, (unsigned long long)checks, n, j, a, b);
                    std::exit(2);
                }
            }
        }
    }
    for (int j = 1; j <= nb; ++j) {
        auto &b = out[j];
        for (int r = 0; r < 4; ++r)
            for (int g = 0; g < 16; ++g) {
                int sum = 0;
                for (int t = 0; t < 16; ++t)
                    sum += b.qs[g * 64 + (t / 8) * 32 + r * 8 + t % 8];
                if (sum != b.bsums[g / 4 * 16 + r * 4 + g % 4])
                    std::abort();
            }
    }
    ++checks;
    blocks += nb;
}

static void test() {
    std::vector<float> z(4 * 33280 + 8);
    float *x = z.data() + 1;
    constexpr float big = std::numeric_limits<float>::max(), tiny = std::numeric_limits<float>::min(),
                    denorm = std::numeric_limits<float>::denorm_min();
    for (float a : {0.f, -0.f, 1.f, -1.f, 127.f, -127.f, big, -big, tiny, -tiny, denorm, -denorm}) {
        std::fill_n(x, 1024, a);
        verify(x, 256);
        for (int i = 0; i < 1024; i += 2)
            x[i] = -a;
        verify(x, 256);
    }
    for (int i = 0; i < 256; ++i)
        for (int j = 0; j < 256; ++j) {
            std::fill_n(x, 1024, 0.f);
            x[i] = 1;
            x[j] = -1;
            x[256 + i] = -1;
            x[256 + j] = 1;
            x[512 + i] = -1000;
            x[768 + j] = 1000;
            verify(x, 256);
        }
    std::uniform_real_distribution<float> d(-20.f, 20.f);
    for (int n : sizes) {
        for (int rep = 0; rep < 128; ++rep) {
            x = z.data() + (rep % 8);
            for (int i = 0; i < 4 * n; ++i) {
                if (rep % 3 == 0)
                    x[i] = d(rng);
                if (rep % 3 == 1)
                    x[i] = int(rng() % 255) - 127;
                if (rep % 3 == 2) {
                    uint32_t bits = rng();
                    if ((bits & 0x7f800000u) == 0x7f800000u)
                        bits &= 0xfeffffffu;
                    std::memcpy(&x[i], &bits, sizeof(bits));
                }
            }
            verify(x, n);
        }
    }
    std::printf("PASS %llu inputs, %llu blocks, bitwise comparison (d, qs, bsums), canaries, scalar bsums\n",
                (unsigned long long)checks, (unsigned long long)blocks);
}

static double run(Kernel k, float *x, block_q8_Kx4 *out, int n, int iters) {
    auto t0 = std::chrono::steady_clock::now();
    for (int i = 0; i < iters; ++i)
        k(x, out, n);
    auto t1 = std::chrono::steady_clock::now();
    return std::chrono::duration<double, std::nano>(t1 - t0).count() / iters / (n / 256);
}

static void benchmark(int n) {
    std::vector<float> x(4 * n);
    std::vector<block_q8_Kx4> y(n / 256);
    std::uniform_real_distribution<float> d(-20.f, 20.f);
    for (auto &a : x)
        a = d(rng);
    int iters = 10000 / (n / 256);
    for (auto f : kernels)
        run(f, x.data(), y.data(), n, iters);
    std::vector<double> vals[2];
    for (int r = 0; r < 18; r++) {
        for (int j = 0; j < 2; ++j) {
            int k = (r + j) % 2;
            vals[k].push_back(run(kernels[k], x.data(), y.data(), n, iters));
        }
    }
    std::printf("%d", n);
    for (auto &v : vals) {
        std::sort(v.begin(), v.end());
        std::printf(" median=%.2f min=%.2f max=%.2f", (v[8] + v[9]) / 2, v.front(), v.back());
    }
    std::printf(" speedup=%.3fx\n", (vals[0][8] + vals[0][9]) / (vals[1][8] + vals[1][9]));
}

int main(int argc, char **argv) {
    if (argc != 3)
        return 1;
    kernels[0] = load_kernel(argv[1]);
    kernels[1] = load_kernel(argv[2]);
    if (kernels[0] == kernels[1])
        return 2;
    test();
    std::puts("18 rounds, ns per block of 4x256, original / candidate");
    for (int n : {256, 4096, 6656, 19968, 33280})
        benchmark(n);
}
