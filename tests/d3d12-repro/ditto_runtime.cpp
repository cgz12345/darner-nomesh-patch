#include <windows.h>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <wrl/client.h>
#include <cstdint>
#include <cstdio>
#include <cwchar>
#include <cstring>
#include <filesystem>

using Microsoft::WRL::ComPtr;
struct Header { uint64_t type; Header* next; };
struct Backend { Header header; ID3D12Device* device; };
struct Versions {
    Header header; uint64_t type; void* device; uint64_t* count;
    uint64_t* ids; const char** names;
};
struct CreateUpscale {
    Header header; uint32_t flags, render[2], output[2]; void* message;
};
struct CreateFg {
    Header header; uint32_t flags, display[2], render[2], format;
};
struct Provider { Header header; uint64_t id; const char* name; };
static_assert(sizeof(Header) == 16);
static_assert(sizeof(Backend) == 24);
static_assert(sizeof(Versions) == 56);
static_assert(sizeof(CreateUpscale) == 48);
static_assert(sizeof(CreateFg) == 40);
static_assert(sizeof(Provider) == 32);

using Create = uint32_t(*)(void**, Header*, const void*);
using Destroy = uint32_t(*)(void**, const void*);
using Query = uint32_t(*)(void**, Header*);

int wmain(int argc, wchar_t** argv) {
    if (argc != 2) return 1;
    auto path = std::filesystem::absolute(argv[1]);
    HMODULE lib = LoadLibraryExW(path.c_str(), nullptr, LOAD_WITH_ALTERED_SEARCH_PATH);
    if (!lib) { std::printf("LoadLibrary failed: %lu\n", GetLastError()); return 2; }
    auto create = reinterpret_cast<Create>(GetProcAddress(lib, "ffxCreateContext"));
    auto destroy = reinterpret_cast<Destroy>(GetProcAddress(lib, "ffxDestroyContext"));
    auto query = reinterpret_cast<Query>(GetProcAddress(lib, "ffxQuery"));
    if (!create || !destroy || !query || !GetProcAddress(lib, "ffxConfigure") ||
        !GetProcAddress(lib, "ffxDispatch")) return 3;
    ComPtr<IDXGIFactory4> factory;
    ComPtr<IDXGIAdapter> adapter;
    ComPtr<ID3D12Device> device;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory))) ||
        FAILED(factory->EnumWarpAdapter(IID_PPV_ARGS(&adapter))) ||
        FAILED(D3D12CreateDevice(adapter.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&device)))) return 4;
    uint64_t count = 0;
    Versions versions{{4, nullptr}, 0x10000, device.Get(), &count, nullptr, nullptr};
    if (query(nullptr, &versions.header) != 0 || count != 1) return 5;
    uint64_t id = 0;
    const char* name = nullptr;
    versions.ids = &id;
    versions.names = &name;
    if (query(nullptr, &versions.header) != 0 || count != 1 || !name ||
        !std::strstr(name, "DittoSR")) return 6;
    std::printf("DittoSR provider: %s\n", name);
    Backend backend{{2, nullptr}, device.Get()};
    CreateUpscale upscale{{0x10000, &backend.header}, 0, {640, 360}, {1280, 720}, nullptr};
    void* context = nullptr;
    auto rc = create(&context, &upscale.header, nullptr);
    if (rc || !context) { std::printf("SR create failed: %u\n", rc); return 7; }
    Provider provider{{6, nullptr}, 0, nullptr};
    bool sr = query(&context, &provider.header) == 0 && provider.name &&
              std::strstr(provider.name, "DittoSR");
    if (destroy(&context, nullptr) != 0 || !sr) return 8;
    CreateFg fg{{0x20001, &backend.header}, 0, {1280, 720}, {640, 360}, 10};
    context = nullptr;
    rc = create(&context, &fg.header, nullptr);
    if (rc || !context) { std::printf("FG create failed: %u\n", rc); return 9; }
    if (destroy(&context, nullptr) != 0) return 10;
    std::printf("DittoSR WARP super resolution and frame generation contexts created and destroyed\n");
    device.Reset();
    adapter.Reset();
    factory.Reset();
    FreeLibrary(lib);
    return 0;
}
