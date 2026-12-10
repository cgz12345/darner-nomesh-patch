#include <algorithm>
#include <array>
#include <bit>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <iostream>
#include <random>
#include <string>
#include <vector>
#include <immintrin.h>

using Byte = uint8_t;
using Find = size_t (*)(const Byte*, const Byte*, size_t);
constexpr auto none = size_t(-1);

[[gnu::noinline]] size_t first_old(const Byte* a, const Byte* b, size_t n) {
    size_t i = 0;
    for (; i + 32 <= n && std::memcmp(a+i, b+i, 32) == 0; i += 32) {}
    for (; i < n; ++i) if (a[i] != b[i]) return i;
    return none;
}

[[gnu::noinline]] size_t last_old(const Byte* a, const Byte* b, size_t n) {
    size_t i = n;
    while (i % 32) { --i; if (a[i] != b[i]) return i; }
    while (i >= 32) {
        i -= 32;
        if (std::memcmp(a+i, b+i, 32) != 0)
            for (size_t j = 32; j-- > 0;) if (a[i+j] != b[i+j]) return i+j;
    }
    return none;
}

[[gnu::target("avx2"),gnu::noinline]] size_t first_new(const Byte* a, const Byte* b, size_t n) {
    if (n && a[0]!=b[0]) return 0;
    size_t i = 0;
    for (; i + 32 <= n; i += 32) {
        auto x = _mm256_loadu_si256(reinterpret_cast<const __m256i*>(a+i));
        auto y = _mm256_loadu_si256(reinterpret_cast<const __m256i*>(b+i));
        uint32_t m = ~uint32_t(_mm256_movemask_epi8(_mm256_cmpeq_epi8(x,y)));
        if (m) return i + std::countr_zero(m);
    }
    for (; i < n; ++i) if (a[i] != b[i]) return i;
    return none;
}

[[gnu::target("avx2"),gnu::noinline]] size_t last_new(const Byte* a, const Byte* b, size_t n) {
    if (n && a[n-1]!=b[n-1]) return n-1;
    size_t i = n;
    while (i >= 32) {
        i -= 32;
        auto x = _mm256_loadu_si256(reinterpret_cast<const __m256i*>(a+i));
        auto y = _mm256_loadu_si256(reinterpret_cast<const __m256i*>(b+i));
        uint32_t m = ~uint32_t(_mm256_movemask_epi8(_mm256_cmpeq_epi8(x,y)));
        if (m) return i + 31 - std::countl_zero(m);
    }
    while (i) { --i; if (a[i] != b[i]) return i; }
    return none;
}

volatile uint64_t sink = 0;

double trial(Find first, Find last, const std::vector<Byte>& a, const std::vector<Byte>& b, size_t n, size_t pages, size_t reps) {
    uint64_t sum = 0;
    auto begin = std::chrono::steady_clock::now();
    for (size_t r = 0; r < reps; ++r)
        for (size_t p = 0; p < pages; ++p) {
            const auto x = a.data()+p*n, y = b.data()+p*n;
            auto f = first(x,y,n);
            sum += f;
            if (f != none) sum += last(x,y,n);
        }
    auto end = std::chrono::steady_clock::now();
    sink = sum;
    return std::chrono::duration<double,std::nano>(end-begin).count()/(pages*reps);
}

int main() {
    if (!__builtin_cpu_supports("avx2")) return 77;
    std::mt19937 rng(5321);
    size_t checks = 0;
    for (size_t n = 0; n <= 257; ++n) {
        std::vector<Byte> a(n+33), b = a;
        for (size_t j = 0; j < 32; ++j) {
            auto check = [&] {
                size_t f = none, l = none;
                for (size_t i = 0; i < n; ++i) if (a[j+i] != b[j+i]) { if(f==none) f=i; l=i; }
                if (first_old(a.data()+j,b.data()+j,n)!=f || first_new(a.data()+j,b.data()+j,n)!=f ||
                    last_old(a.data()+j,b.data()+j,n)!=l || last_new(a.data()+j,b.data()+j,n)!=l) std::abort();
                ++checks;
            };
            check();
            for (size_t i=0;i<n;++i) { b[j+i]^=1; check(); b[j+i]^=1; }
        }
    }
    std::cout << "correctness cases: " << checks << "\n";
    constexpr size_t n=65536, pages=64, reps=300;
    std::vector<Byte> a(n*pages), b;
    for (auto& x:a) x=Byte(rng());
    std::cout << "case,old_ns_per_page,new_ns_per_page,speedup\n";
    for (std::string scenario : {"equal","single-middle","sparse","dense","edge"}) {
        b=a;
        for(size_t p=0;p<pages;++p) {
            auto *x=b.data()+p*n;
            if(scenario=="single-middle") x[n/2]^=1;
            if(scenario=="sparse") for(int i=0;i<8;++i) x[n/4+rng()%(n/2)]^=1;
            if(scenario=="dense") for(size_t i=0;i<n;++i) x[i]^=1;
            if(scenario=="edge") { x[0]^=1; x[n-1]^=1; }
        }
        for(size_t p=0;p<pages;++p) {
            auto x=a.data()+p*n, y=b.data()+p*n;
            if(first_old(x,y,n)!=first_new(x,y,n) || last_old(x,y,n)!=last_new(x,y,n)) std::abort();
        }
        std::array<double,9> old{}, opt{};
        for(size_t r=0;r<old.size();++r) {
            if(r%2==0) { old[r]=trial(first_old,last_old,a,b,n,pages,reps); opt[r]=trial(first_new,last_new,a,b,n,pages,reps); }
            else { opt[r]=trial(first_new,last_new,a,b,n,pages,reps); old[r]=trial(first_old,last_old,a,b,n,pages,reps); }
        }
        std::sort(old.begin(),old.end()); std::sort(opt.begin(),opt.end());
        std::cout<<scenario<<","<<old[4]<<","<<opt[4]<<","<<old[4]/opt[4]<<"\n";
    }
}
