#include <windows.h>
#include <d3d12.h>
#include <d3d12sdklayers.h>
#include <dxgi1_6.h>
#include <wrl/client.h>
#include <cstdio>
#include <cstdint>
#include <utility>
#include <cstring>
#include <stdexcept>
#include <string>
#include <vector>

using Microsoft::WRL::ComPtr;
extern "C" {
__declspec(dllexport) extern const UINT D3D12SDKVersion = 620;
__declspec(dllexport) const char* D3D12SDKPath = ".\\D3D12\\";
}

static void check(HRESULT hr, const char* operation) {
    if (FAILED(hr)) {
        std::fprintf(stderr, "%s failed: 0x%08lx\n", operation, static_cast<unsigned long>(hr));
        throw std::runtime_error(operation);
    }
}

static void apply_policy(D3D12_TEXTURE_BARRIER& barrier, bool before) {
    static HMODULE module = LoadLibraryW(L"barrier_policy.dll");
    if (!module) throw std::runtime_error("load production barrier policy");
    using Policy = std::uint64_t (*)(std::uint32_t, std::uint32_t, std::uint32_t);
    static auto policy = reinterpret_cast<Policy>(GetProcAddress(module, "larp_texture_scope"));
    if (!policy) throw std::runtime_error("resolve production barrier policy");
    auto& layout = before ? barrier.LayoutBefore : barrier.LayoutAfter;
    auto& access = before ? barrier.AccessBefore : barrier.AccessAfter;
    auto& sync = before ? barrier.SyncBefore : barrier.SyncAfter;
    const auto result = policy(std::uint32_t(layout), std::uint32_t(access), std::uint32_t(sync));
    access = static_cast<D3D12_BARRIER_ACCESS>(result >> 32);
    sync = static_cast<D3D12_BARRIER_SYNC>(result & 0xffffffffu);
}

static bool run(const char* name, bool separate, bool fixed, bool widen_only = false, bool before = false, bool common = false, bool same_list = false, bool alias = false) {
    ComPtr<IDXGIFactory4> factory;
    check(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)), "CreateDXGIFactory2");
    ComPtr<IDXGIAdapter> warp;
    check(factory->EnumWarpAdapter(IID_PPV_ARGS(&warp)), "EnumWarpAdapter");
    ComPtr<ID3D12Device> device;
    check(D3D12CreateDevice(warp.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&device)), "D3D12CreateDevice WARP");
    D3D12_FEATURE_DATA_D3D12_OPTIONS12 options{};
    check(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, &options, sizeof(options)), "CheckFeatureSupport OPTIONS12");
    if (!options.EnhancedBarriersSupported) throw std::runtime_error("WARP lacks EnhancedBarriersSupported");
    ComPtr<ID3D12InfoQueue> info;
    check(device.As(&info), "ID3D12InfoQueue");
    info->SetBreakOnSeverity(D3D12_MESSAGE_SEVERITY_ERROR, FALSE);
    info->SetBreakOnSeverity(D3D12_MESSAGE_SEVERITY_CORRUPTION, FALSE);

    D3D12_COMMAND_QUEUE_DESC qd{};
    qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
    ComPtr<ID3D12CommandQueue> queue;
    check(device->CreateCommandQueue(&qd, IID_PPV_ARGS(&queue)), "CreateCommandQueue");

    D3D12_HEAP_PROPERTIES gpu{};
    gpu.Type = D3D12_HEAP_TYPE_DEFAULT;
    gpu.CreationNodeMask = gpu.VisibleNodeMask = 1;
    D3D12_RESOURCE_DESC td{};
    td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    td.Width = 8;
    td.Height = 5;
    td.DepthOrArraySize = 1;
    td.MipLevels = 1;
    td.Format = DXGI_FORMAT_R8_UINT;
    td.SampleDesc.Count = 1;
    td.Layout = D3D12_TEXTURE_LAYOUT_UNKNOWN;
    ComPtr<ID3D12Device10> device10;
    check(device.As(&device10), "ID3D12Device10");
    D3D12_RESOURCE_DESC1 td1{};
    td1.Dimension = td.Dimension;
    td1.Width = td.Width;
    td1.Height = td.Height;
    td1.DepthOrArraySize = td.DepthOrArraySize;
    td1.MipLevels = td.MipLevels;
    td1.Format = td.Format;
    td1.SampleDesc = td.SampleDesc;
    td1.Layout = td.Layout;
    ComPtr<ID3D12Resource> texture;
    check(device10->CreateCommittedResource3(&gpu, D3D12_HEAP_FLAG_NONE, &td1,
        D3D12_BARRIER_LAYOUT_COPY_DEST, nullptr, nullptr, 0, nullptr, IID_PPV_ARGS(&texture)), "Create texture");
    texture->SetName(L"synthetic title texture 8x5 f62");

    D3D12_PLACED_SUBRESOURCE_FOOTPRINT footprint{};
    UINT64 bytes = 0;
    device->GetCopyableFootprints(&td, 0, 1, 0, &footprint, nullptr, nullptr, &bytes);
    D3D12_HEAP_PROPERTIES upload = gpu;
    upload.Type = D3D12_HEAP_TYPE_UPLOAD;
    D3D12_RESOURCE_DESC bd{};
    bd.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    bd.Width = bytes;
    bd.Height = 1;
    bd.DepthOrArraySize = bd.MipLevels = 1;
    bd.SampleDesc.Count = 1;
    bd.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    ComPtr<ID3D12Resource> source;
    check(device->CreateCommittedResource(&upload, D3D12_HEAP_FLAG_NONE, &bd,
        D3D12_RESOURCE_STATE_GENERIC_READ, nullptr, IID_PPV_ARGS(&source)), "Create upload");
    void* data = nullptr;
    D3D12_RANGE read{0, 0};
    check(source->Map(0, &read, &data), "Map upload");
    std::memset(data, 0x42, static_cast<size_t>(bytes));
    source->Unmap(0, nullptr);

    D3D12_TEXTURE_COPY_LOCATION src{};
    src.pResource = source.Get();
    src.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    src.PlacedFootprint = footprint;
    D3D12_TEXTURE_COPY_LOCATION dst{};
    dst.pResource = texture.Get();
    dst.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    dst.SubresourceIndex = 0;

    ComPtr<ID3D12CommandAllocator> alloc[2];
    ComPtr<ID3D12GraphicsCommandList7> lists[2];
    for (unsigned i = 0; i < 2; ++i) {
        check(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&alloc[i])), "CreateCommandAllocator");
        ComPtr<ID3D12GraphicsCommandList> base;
        check(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc[i].Get(), nullptr, IID_PPV_ARGS(&base)), "CreateCommandList");
        check(base.As(&lists[i]), "ID3D12GraphicsCommandList7");
    }

    info->ClearStoredMessages();
    lists[0]->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    D3D12_TEXTURE_BARRIER barrier{};
    barrier.SyncBefore = D3D12_BARRIER_SYNC_COPY;
    barrier.SyncAfter = fixed ? D3D12_BARRIER_SYNC_COPY : D3D12_BARRIER_SYNC_NONE;
    barrier.AccessBefore = D3D12_BARRIER_ACCESS_COPY_DEST;
    barrier.AccessAfter = fixed ? D3D12_BARRIER_ACCESS_COPY_DEST : D3D12_BARRIER_ACCESS_NO_ACCESS;
    barrier.LayoutBefore = barrier.LayoutAfter = D3D12_BARRIER_LAYOUT_COPY_DEST;
    if (widen_only) {
        barrier.SyncAfter = D3D12_BARRIER_SYNC_ALL;
        barrier.AccessAfter = D3D12_BARRIER_ACCESS_NO_ACCESS;
    }
    if (before) {
        barrier.SyncBefore = widen_only ? D3D12_BARRIER_SYNC_ALL : D3D12_BARRIER_SYNC_NONE;
        barrier.AccessBefore = D3D12_BARRIER_ACCESS_NO_ACCESS;
        barrier.SyncAfter = D3D12_BARRIER_SYNC_COPY;
        barrier.AccessAfter = D3D12_BARRIER_ACCESS_COPY_DEST;
    }
    if (alias) {
        barrier.SyncBefore = D3D12_BARRIER_SYNC_COPY;
        barrier.SyncAfter = D3D12_BARRIER_SYNC_NONE;
        barrier.AccessBefore = D3D12_BARRIER_ACCESS_COPY_DEST;
        barrier.AccessAfter = D3D12_BARRIER_ACCESS_NO_ACCESS;
        barrier.LayoutBefore = D3D12_BARRIER_LAYOUT_COPY_DEST;
        barrier.LayoutAfter = D3D12_BARRIER_LAYOUT_UNDEFINED;
    }
    if (common) apply_policy(barrier, before);
    barrier.pResource = texture.Get();
    barrier.Subresources.IndexOrFirstMipLevel = 0xffffffffu;
    D3D12_BARRIER_GROUP group{};
    group.Type = D3D12_BARRIER_TYPE_TEXTURE;
    group.NumBarriers = 1;
    group.pTextureBarriers = &barrier;
    auto* barrier_list = before && !same_list ? lists[1].Get() : lists[0].Get();
    barrier_list->Barrier(1, &group);
    auto* copy_list = same_list ? lists[0].Get() : lists[1].Get();
    if (alias) {
        std::swap(barrier.LayoutBefore, barrier.LayoutAfter);
        std::swap(barrier.SyncBefore, barrier.SyncAfter);
        std::swap(barrier.AccessBefore, barrier.AccessAfter);
        barrier.Flags = D3D12_TEXTURE_BARRIER_FLAG_DISCARD;
        if (common) apply_policy(barrier, true);
        copy_list->Barrier(1, &group);
    }
    copy_list->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
    for (auto& list : lists) {
        HRESULT closed = list->Close();
        if (FAILED(closed)) {
            bool expected_rejection = false;
            for (UINT64 i = 0; i < info->GetNumStoredMessages(); ++i) {
                SIZE_T size = 0;
                check(info->GetMessage(i, nullptr, &size), "GetMessage size");
                std::vector<unsigned char> message_bytes(size);
                auto* message = reinterpret_cast<D3D12_MESSAGE*>(message_bytes.data());
                check(info->GetMessage(i, message, &size), "GetMessage");
                if (unsigned(message->ID) == 1331) expected_rejection = true;
                std::printf("[%s] close id=%u severity=%u %s\n", name, unsigned(message->ID), unsigned(message->Severity), message->pDescription);
            }
            if (widen_only && !alias && expected_rejection) {
                std::printf("[%s] expected close rejection result=PASS\n", name);
                return true;
            }
            check(closed, "Close command list");
        }
    }

    ID3D12CommandList* submit[] = {lists[0].Get(), lists[1].Get()};
    if (separate) {
        queue->ExecuteCommandLists(1, submit);
        queue->ExecuteCommandLists(1, submit + 1);
    } else {
        queue->ExecuteCommandLists(2, submit);
    }

    ComPtr<ID3D12Fence> fence;
    check(device->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)), "CreateFence");
    HRESULT signal = queue->Signal(fence.Get(), 1);
    if (SUCCEEDED(signal)) {
        HANDLE event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        if (!event) throw std::runtime_error("CreateEventW");
        HRESULT result = fence->SetEventOnCompletion(1, event);
        DWORD wait = SUCCEEDED(result) ? WaitForSingleObject(event, 10000) : WAIT_FAILED;
        CloseHandle(event);
        if (wait != WAIT_OBJECT_0 && (separate || fixed || widen_only || common)) throw std::runtime_error("GPU fence timeout");
    } else if (separate || fixed || widen_only || common) {
        check(signal, "Signal");
    }

    bool matching = false;
    unsigned errors = 0;
    for (UINT64 i = 0; i < info->GetNumStoredMessages(); ++i) {
        SIZE_T size = 0;
        check(info->GetMessage(i, nullptr, &size), "GetMessage size");
        std::vector<unsigned char> message_bytes(size);
        auto* message = reinterpret_cast<D3D12_MESSAGE*>(message_bytes.data());
        check(info->GetMessage(i, message, &size), "GetMessage");
        std::printf("[%s] id=%u severity=%u %s\n", name, unsigned(message->ID), unsigned(message->Severity), message->pDescription);
        if (message->Severity <= D3D12_MESSAGE_SEVERITY_ERROR) {
            ++errors;
            std::string description(message->pDescription);
            if (description.find("SYNC_NONE") != std::string::npos &&
                description.find(before ? "SyncBefore" : "SyncAfter") != std::string::npos) matching = true;
        }
    }
    bool expected = separate || fixed || common ? errors == 0 : matching && errors >= 1;
    std::printf("[%s] errors=%u matching=%d result=%s\n", name, errors, matching, expected ? "PASS" : "FAIL");
    return expected;
}

int main(int argc, char** argv) {
    try {
        ComPtr<ID3D12Debug> debug;
        check(D3D12GetDebugInterface(IID_PPV_ARGS(&debug)), "D3D12GetDebugInterface");
        debug->EnableDebugLayer();
        if (argc != 2) throw std::runtime_error("usage: barrier_scope grouped|separate|fixed");
        std::string mode(argv[1]);
        if (mode == "grouped") return run("grouped-invalid", false, false) ? 0 : 1;
        if (mode == "separate") return run("separate-valid", true, false) ? 0 : 1;
        if (mode == "fixed") {
            bool normal = run("grouped-fixed", false, true);
            bool alias_original = run("alias-original", false, false, false, false, false, false, true);
            bool alias_fixed = run("alias-fixed", false, false, false, false, true, false, true);
            return normal && alias_original && alias_fixed ? 0 : 1;
        }
        if (mode == "widen-only") return run("widen-only", false, false, true) ? 0 : 1;
        if (mode == "common") return run("common", false, false, false, false, true) ? 0 : 1;
        if (mode == "before") return run("before-invalid", false, false, false, true) ? 0 : 1;
        if (mode == "before-widen") return run("before-widen", false, false, true, true) ? 0 : 1;
        if (mode == "before-common") return run("before-common", false, false, false, true, true) ? 0 : 1;
        if (mode == "same-list-common") return run("same-list-common", false, false, false, false, true, true) ? 0 : 1;
        if (mode == "alias-original") return run("alias-original", false, false, false, false, false, false, true) ? 0 : 1;
        if (mode == "alias-fixed") return run("alias-fixed", false, false, false, false, true, false, true) ? 0 : 1;
        throw std::runtime_error("invalid mode");
    } catch (const std::exception& ex) {
        std::fprintf(stderr, "%s\n", ex.what());
        return 2;
    }
}
