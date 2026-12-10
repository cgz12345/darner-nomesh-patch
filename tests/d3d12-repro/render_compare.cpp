#include <windows.h>
#include <d3d12.h>
#include <d3dcompiler.h>
#include <algorithm>
#include <random>
#include <d3d12sdklayers.h>
#include <dxgi1_6.h>
#include <wrl/client.h>
#include <array>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <iterator>
#include <stdexcept>
#include <vector>
#include <utility>
#include <climits>

using Microsoft::WRL::ComPtr;
extern "C" {
__declspec(dllexport) extern const UINT D3D12SDKVersion = 620;
__declspec(dllexport) const char* D3D12SDKPath = ".\\D3D12\\";
}
static UINT W = 64, H = 64;
static void check(HRESULT hr, const char* what) {
    if (FAILED(hr)) {
        std::fprintf(stderr, "%s: 0x%08lx\n", what, static_cast<unsigned long>(hr));
        throw std::runtime_error(what);
    }
}
static std::vector<char> read(const char* path) {
    std::ifstream stream(path, std::ios::binary);
    if (!stream) throw std::runtime_error(path);
    return {std::istreambuf_iterator<char>(stream), std::istreambuf_iterator<char>()};
}
static D3D12_RESOURCE_DESC buffer(UINT64 size) {
    D3D12_RESOURCE_DESC d{};
    d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    d.Width = size;
    d.Height = d.DepthOrArraySize = d.MipLevels = 1;
    d.SampleDesc.Count = 1;
    d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    return d;
}
static ComPtr<ID3D12Resource> make(ID3D12Device* dev, D3D12_HEAP_TYPE heap, D3D12_RESOURCE_DESC d, D3D12_RESOURCE_STATES state) {
    D3D12_HEAP_PROPERTIES hp{};
    hp.Type = heap;
    hp.CreationNodeMask = hp.VisibleNodeMask = 1;
    ComPtr<ID3D12Resource> r;
    check(dev->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, state, nullptr, IID_PPV_ARGS(&r)), "resource");
    return r;
}
static std::array<UINT, 56> packed(UINT frame) {
    std::array<UINT, 56> data{};
    const float x[] = {-0.8f, -0.1f, -0.45f};
    const float y[] = {-0.7f, -0.6f, 0.7f};
    const float w[] = {1.f, 2.f, 0.5f};
    for (UINT group = 0; group < 2; ++group) {
        UINT* p = data.data() + group * 28;
        p[0] = (1u << 10) | (2u << 20);
        p[1] = group == 0 ? 0x80000000u : 511u;
        for (UINT i = 0; i < 3; ++i) {
            const float values[] = {
                (x[i] + group * .8f + frame * .125f) * w[i],
                y[i] * w[i], (.2f + group * .4f) * w[i], w[i],
                float(i == 0), float(i == 1), float(i == 2), i * .25f
            };
            std::memcpy(p + 2 + i * 8, values, sizeof(values));
        }
        p[26] = group + 1;
        p[27] = 99;
    }
    if (frame == 3) {
        data[2 + 8] = 0x7fc00000u;
        data[28 + 2 + 16 + 3] = 0x7f800000u;
    }
    return data;
}
static int compact_test(ID3D12Device* dev, ID3D12InfoQueue* info) {
    const auto source = read("compact.hlsl");
    ComPtr<ID3DBlob> code, errors, sig;
    HRESULT compiled = D3DCompile(source.data(), source.size(), "compact", nullptr, nullptr,
                                  "main", "cs_5_1", 0, 0, &code, &errors);
    if (errors) std::fprintf(stderr, "%s", static_cast<const char*>(errors->GetBufferPointer()));
    check(compiled, "production compaction cs_5_1");
    D3D12_ROOT_PARAMETER params[3]{};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants = {0, 0, 4};
    params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    params[1].Descriptor = {0, 0};
    params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    params[2].Descriptor = {0, 0};
    D3D12_ROOT_SIGNATURE_DESC rs{3, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE};
    check(D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1, &sig, &errors), "compact root");
    ComPtr<ID3D12RootSignature> root;
    check(dev->CreateRootSignature(0, sig->GetBufferPointer(), sig->GetBufferSize(), IID_PPV_ARGS(&root)), "compact signature");
    D3D12_COMPUTE_PIPELINE_STATE_DESC desc{};
    desc.pRootSignature = root.Get();
    desc.CS = {code->GetBufferPointer(), code->GetBufferSize()};
    ComPtr<ID3D12PipelineState> pso;
    check(dev->CreateComputePipelineState(&desc, IID_PPV_ARGS(&pso)), "compact PSO");
    D3D12_COMMAND_QUEUE_DESC qd{};
    ComPtr<ID3D12CommandQueue> queue;
    check(dev->CreateCommandQueue(&qd, IID_PPV_ARGS(&queue)), "compact queue");
    ComPtr<ID3D12Fence> fence;
    check(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)), "compact fence");
    HANDLE event = CreateEvent(nullptr, FALSE, FALSE, nullptr);
    if (!event) throw std::runtime_error("CreateEvent");
    std::mt19937 rng(128);
    for (UINT test = 0; test < 12; ++test) {
        const UINT total = test == 0 ? 1 : test == 1 ? 127 : test == 2 ? 128 : test == 3 ? 129 : test == 4 ? 391 : test == 11 ? 128 : 257;
        const UINT limit = test == 11 ? 17 : total * 3;
        const UINT capacity = limit / 3 * 3;
        const UINT max_prims = 17, group_words = 23;
        std::vector<UINT> mesh(((total + max_prims - 1) / max_prims) * group_words, 0x80000000u);
        std::vector<UINT> expected;
        for (UINT i = 0; i < total; ++i) {
            bool live = test == 0 || test == 2 || test == 11 || (test != 1 && rng() % 100 < test * 9);
            if (live) {
                mesh[(i / max_prims) * group_words + i % max_prims] = 0u;
                expected.push_back(i);
            }
        }
        if (expected.size() * 3 > capacity) expected.resize(capacity / 3);
        std::vector<UINT> initial(8 + limit, 0xcdcdcdcdu);
        initial[0] = 0; initial[1] = 1; initial[2] = initial[3] = initial[4] = 0; initial[5] = total;
        const UINT64 bytes = initial.size() * sizeof(UINT);
        auto input = make(dev, D3D12_HEAP_TYPE_UPLOAD, buffer(mesh.size() * sizeof(UINT)), D3D12_RESOURCE_STATE_GENERIC_READ);
        auto upload = make(dev, D3D12_HEAP_TYPE_UPLOAD, buffer(bytes), D3D12_RESOURCE_STATE_GENERIC_READ);
        auto storage = buffer(bytes);
        storage.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        auto output = make(dev, D3D12_HEAP_TYPE_DEFAULT, storage, D3D12_RESOURCE_STATE_COPY_DEST);
        auto readback = make(dev, D3D12_HEAP_TYPE_READBACK, buffer(bytes), D3D12_RESOURCE_STATE_COPY_DEST);
        void* data = nullptr;
        check(input->Map(0, nullptr, &data), "mesh map");
        std::memcpy(data, mesh.data(), mesh.size() * sizeof(UINT)); input->Unmap(0, nullptr);
        check(upload->Map(0, nullptr, &data), "compact upload map");
        std::memcpy(data, initial.data(), static_cast<size_t>(bytes)); upload->Unmap(0, nullptr);
        ComPtr<ID3D12CommandAllocator> alloc;
        check(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&alloc)), "compact alloc");
        ComPtr<ID3D12GraphicsCommandList> list;
        check(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, alloc.Get(), pso.Get(), IID_PPV_ARGS(&list)), "compact list");
        auto transition = [&](D3D12_RESOURCE_STATES before, D3D12_RESOURCE_STATES after) {
            D3D12_RESOURCE_BARRIER barrier{};
            barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
            barrier.Transition = {output.Get(), D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, before, after};
            list->ResourceBarrier(1, &barrier);
        };
        list->CopyBufferRegion(output.Get(), 0, upload.Get(), 0, bytes);
        transition(D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        const UINT constants[4] = {max_prims, group_words * 4, limit, 0};
        list->SetComputeRootSignature(root.Get());
        list->SetComputeRoot32BitConstants(0, 4, constants, 0);
        list->SetComputeRootShaderResourceView(1, input->GetGPUVirtualAddress());
        list->SetComputeRootUnorderedAccessView(2, output->GetGPUVirtualAddress());
        list->Dispatch((total + 127) / 128, 1, 1);
        transition(D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list->CopyBufferRegion(readback.Get(), 0, output.Get(), 0, bytes);
        check(list->Close(), "compact close");
        ID3D12CommandList* lists[] = {list.Get()};
        queue->ExecuteCommandLists(1, lists);
        check(queue->Signal(fence.Get(), test + 1), "compact signal");
        check(fence->SetEventOnCompletion(test + 1, event), "compact completion");
        if (WaitForSingleObject(event, 30000) != WAIT_OBJECT_0) throw std::runtime_error("compaction timeout");
        check(readback->Map(0, nullptr, &data), "compact readback");
        const UINT* result = static_cast<const UINT*>(data);
        if (result[0] != expected.size() * 3 || result[1] != 1 || result[5] != total) throw std::runtime_error("compaction counter");
        std::vector<UINT> actual;
        for (UINT i = 0; i < result[0]; i += 3) {
            const UINT* v = result + 8 + i;
            if (v[0] % 3 || v[1] != v[0] + 1 || v[2] != v[0] + 2) throw std::runtime_error("compaction triangle");
            actual.push_back(v[0] / 3);
        }
        for (UINT i = result[0]; i < limit; ++i) if (result[8 + i] != 0xcdcdcdcdu) throw std::runtime_error("compaction overwrite");
        readback->Unmap(0, nullptr);
        std::sort(actual.begin(), actual.end());
        if (actual != expected) throw std::runtime_error("compaction output");
        std::printf("WARP compaction case %u: %zu triangles match\n", test, actual.size());
    }
    CloseHandle(event);
    for (UINT64 i = 0; i < info->GetNumStoredMessages(); ++i) {
        SIZE_T len = 0;
        info->GetMessage(i, nullptr, &len);
        std::vector<char> raw(len);
        auto* msg = reinterpret_cast<D3D12_MESSAGE*>(raw.data());
        check(info->GetMessage(i, msg, &len), "debug message");
        if (msg->Severity == D3D12_MESSAGE_SEVERITY_ERROR || msg->Severity == D3D12_MESSAGE_SEVERITY_CORRUPTION) {
            std::fprintf(stderr, "%s\n", msg->pDescription);
            return 1;
        }
    }
    return 0;
}
int main(int argc, char** argv) {
    try {
        ComPtr<ID3D12Debug> debug;
        check(D3D12GetDebugInterface(IID_PPV_ARGS(&debug)), "debug layer");
        debug->EnableDebugLayer();
        ComPtr<IDXGIFactory4> factory;
        check(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)), "factory");
        ComPtr<IDXGIAdapter> warp;
        check(factory->EnumWarpAdapter(IID_PPV_ARGS(&warp)), "WARP adapter");
        ComPtr<ID3D12Device> dev;
        check(D3D12CreateDevice(warp.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&dev)), "WARP device");
        ComPtr<ID3D12InfoQueue> info;
        check(dev.As(&info), "info queue");
        if (argc == 2 && std::strcmp(argv[1], "--compact") == 0) return compact_test(dev.Get(), info.Get());
        const bool scene = argc == 2 && (std::strcmp(argv[1], "--scene") == 0 || std::strcmp(argv[1], "--scene-amd") == 0);
        const bool guarded = argc == 2 && (std::strcmp(argv[1], "--amd") == 0 || std::strcmp(argv[1], "--scene-amd") == 0);
        if (scene) { W = 256; H = 192; }
        D3D12_ROOT_PARAMETER params[3]{};
        params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
        params[0].Descriptor = {0, 3};
        params[0].ShaderVisibility = D3D12_SHADER_VISIBILITY_VERTEX;
        params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
        params[1].Constants = {0, 0, 1};
        params[1].ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
        params[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
        params[2].Descriptor = {1, 3};
        params[2].ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
        D3D12_ROOT_SIGNATURE_DESC rs{scene ? 3u : 2u, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE};
        ComPtr<ID3DBlob> blob, errors;
        check(D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1, &blob, &errors), "serialize root");
        ComPtr<ID3D12RootSignature> root;
        check(dev->CreateRootSignature(0, blob->GetBufferPointer(), blob->GetBufferSize(), IID_PPV_ARGS(&root)), "root signature");
        const auto reference = read(scene ? "room_reference.dxil" : "reference_vs.dxil");
        const auto generated = read(scene ? (guarded ? "room_unpack_amd.dxil" : "room_unpack.dxil") : (guarded ? "unpack_vs_amd.dxil" : "unpack_vs.dxil"));
        const auto ps = read(scene ? "room_pixel.dxil" : "pixel.dxil");
        auto pipeline = [&](const std::vector<char>& vs) {
            D3D12_GRAPHICS_PIPELINE_STATE_DESC p{};
            p.pRootSignature = root.Get();
            p.VS = {vs.data(), vs.size()};
            p.PS = {ps.data(), ps.size()};
            p.BlendState.RenderTarget[0].SrcBlend = D3D12_BLEND_ONE;
            p.BlendState.RenderTarget[0].DestBlend = D3D12_BLEND_ZERO;
            p.BlendState.RenderTarget[0].BlendOp = D3D12_BLEND_OP_ADD;
            p.BlendState.RenderTarget[0].SrcBlendAlpha = D3D12_BLEND_ONE;
            p.BlendState.RenderTarget[0].DestBlendAlpha = D3D12_BLEND_ZERO;
            p.BlendState.RenderTarget[0].BlendOpAlpha = D3D12_BLEND_OP_ADD;
            p.BlendState.RenderTarget[0].LogicOp = D3D12_LOGIC_OP_NOOP;
            p.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL;
            p.SampleMask = UINT_MAX;
            p.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
            p.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
            p.RasterizerState.DepthClipEnable = TRUE;
            p.DepthStencilState.DepthEnable = scene;
            p.DepthStencilState.DepthWriteMask = scene ? D3D12_DEPTH_WRITE_MASK_ALL : D3D12_DEPTH_WRITE_MASK_ZERO;
            p.DepthStencilState.DepthFunc = scene ? D3D12_COMPARISON_FUNC_LESS : D3D12_COMPARISON_FUNC_ALWAYS;
            p.DSVFormat = scene ? DXGI_FORMAT_D32_FLOAT : DXGI_FORMAT_UNKNOWN;
            p.DepthStencilState.StencilEnable = FALSE;
            p.DepthStencilState.StencilReadMask = D3D12_DEFAULT_STENCIL_READ_MASK;
            p.DepthStencilState.StencilWriteMask = D3D12_DEFAULT_STENCIL_WRITE_MASK;
            p.DepthStencilState.FrontFace = {D3D12_STENCIL_OP_KEEP, D3D12_STENCIL_OP_KEEP, D3D12_STENCIL_OP_KEEP, D3D12_COMPARISON_FUNC_ALWAYS};
            p.DepthStencilState.BackFace = p.DepthStencilState.FrontFace;
            p.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
            p.NumRenderTargets = 1;
            p.RTVFormats[0] = DXGI_FORMAT_R32G32B32A32_FLOAT;
            p.SampleDesc.Count = 1;
            ComPtr<ID3D12PipelineState> state;
            check(dev->CreateGraphicsPipelineState(&p, IID_PPV_ARGS(&state)), "graphics PSO");
            return state;
        };
        auto a = pipeline(reference), b = pipeline(generated);
        D3D12_COMMAND_QUEUE_DESC qd{};
        qd.Type = D3D12_COMMAND_LIST_TYPE_DIRECT;
        ComPtr<ID3D12CommandQueue> queue;
        check(dev->CreateCommandQueue(&qd, IID_PPV_ARGS(&queue)), "queue");
        ComPtr<ID3D12Fence> fence;
        check(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)), "fence");
        HANDLE event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        if (!event) throw std::runtime_error("event");
        UINT64 tick = 0;
        D3D12_RESOURCE_DESC td{};
        td.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
        td.Width = W; td.Height = H; td.DepthOrArraySize = td.MipLevels = 1;
        td.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
        td.SampleDesc.Count = 1;
        td.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
        auto target = make(dev.Get(), D3D12_HEAP_TYPE_DEFAULT, td, D3D12_RESOURCE_STATE_RENDER_TARGET);
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT footprint{};
        UINT64 bytes = 0;
        dev->GetCopyableFootprints(&td, 0, 1, 0, &footprint, nullptr, nullptr, &bytes);
        auto result = make(dev.Get(), D3D12_HEAP_TYPE_READBACK, buffer(bytes), D3D12_RESOURCE_STATE_COPY_DEST);
        const auto initial = scene ? read("room/packed-00.bin") : std::vector<char>(224);
        const auto initial_ref = scene ? read("room/ref-00.bin") : std::vector<char>(224);
        const UINT vertices = scene ? UINT(initial.size() / 112 * 6) : 12;
        auto input = make(dev.Get(), D3D12_HEAP_TYPE_UPLOAD, buffer(initial.size()), D3D12_RESOURCE_STATE_GENERIC_READ);
        auto ref_input = make(dev.Get(), D3D12_HEAP_TYPE_UPLOAD, buffer(initial_ref.size()), D3D12_RESOURCE_STATE_GENERIC_READ);
        ComPtr<ID3D12Resource> texture, depth;
        ComPtr<ID3D12DescriptorHeap> depth_heap;
        D3D12_CPU_DESCRIPTOR_HANDLE dsv{};
        auto upload = [&](ID3D12Resource* resource, const void* data, size_t size) {
            void* map = nullptr;
            D3D12_RANGE none{0, 0};
            check(resource->Map(0, &none, &map), "input map");
            std::memcpy(map, data, size);
            resource->Unmap(0, nullptr);
        };
        if (scene) {
            auto tex = read("room/texture.bin");
            texture = make(dev.Get(), D3D12_HEAP_TYPE_UPLOAD, buffer(tex.size()), D3D12_RESOURCE_STATE_GENERIC_READ);
            upload(texture.Get(), tex.data(), tex.size());
            auto dd = td;
            dd.Format = DXGI_FORMAT_D32_FLOAT;
            dd.Flags = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
            depth = make(dev.Get(), D3D12_HEAP_TYPE_DEFAULT, dd, D3D12_RESOURCE_STATE_DEPTH_WRITE);
            D3D12_DESCRIPTOR_HEAP_DESC dh{};
            dh.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV;
            dh.NumDescriptors = 1;
            check(dev->CreateDescriptorHeap(&dh, IID_PPV_ARGS(&depth_heap)), "depth heap");
            dsv = depth_heap->GetCPUDescriptorHandleForHeapStart();
            dev->CreateDepthStencilView(depth.Get(), nullptr, dsv);
        }
        D3D12_DESCRIPTOR_HEAP_DESC hd{};
        hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
        hd.NumDescriptors = 1;
        ComPtr<ID3D12DescriptorHeap> heap;
        check(dev->CreateDescriptorHeap(&hd, IID_PPV_ARGS(&heap)), "RTV heap");
        auto rtv = heap->GetCPUDescriptorHandleForHeapStart();
        dev->CreateRenderTargetView(target.Get(), nullptr, rtv);
        auto render = [&](ID3D12PipelineState* pso, UINT frame, ID3D12Resource* source) {
            ComPtr<ID3D12CommandAllocator> allocator;
            check(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&allocator)), "allocator");
            ComPtr<ID3D12GraphicsCommandList> cmd;
            check(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, allocator.Get(), pso, IID_PPV_ARGS(&cmd)), "command list");
            const float clear[] = {0, 0, 0, 0};
            cmd->ClearRenderTargetView(rtv, clear, 0, nullptr);
            if (scene) cmd->ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, 1.0f, 0, 0, nullptr);
            cmd->OMSetRenderTargets(1, &rtv, FALSE, scene ? &dsv : nullptr);
            D3D12_VIEWPORT vp{0, 0, float(W), float(H), 0, 1};
            D3D12_RECT sc{0, 0, LONG(W), LONG(H)};
            cmd->RSSetViewports(1, &vp);
            cmd->RSSetScissorRects(1, &sc);
            cmd->SetGraphicsRootSignature(root.Get());
            cmd->SetGraphicsRootShaderResourceView(0, source->GetGPUVirtualAddress());
            if (scene) cmd->SetGraphicsRootShaderResourceView(2, texture->GetGPUVirtualAddress());
            cmd->SetGraphicsRoot32BitConstant(1, frame, 0);
            cmd->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cmd->DrawInstanced(vertices, 1, 0, 0);
            D3D12_RESOURCE_BARRIER barrier{};
            barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
            barrier.Transition = {target.Get(), D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE};
            cmd->ResourceBarrier(1, &barrier);
            D3D12_TEXTURE_COPY_LOCATION src{}, dst{};
            src.pResource = target.Get();
            src.Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
            dst.pResource = result.Get();
            dst.Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
            dst.PlacedFootprint = footprint;
            cmd->CopyTextureRegion(&dst, 0, 0, 0, &src, nullptr);
            std::swap(barrier.Transition.StateBefore, barrier.Transition.StateAfter);
            cmd->ResourceBarrier(1, &barrier);
            check(cmd->Close(), "close");
            ID3D12CommandList* lists[] = {cmd.Get()};
            queue->ExecuteCommandLists(1, lists);
            check(queue->Signal(fence.Get(), ++tick), "signal");
            check(fence->SetEventOnCompletion(tick, event), "set event");
            if (WaitForSingleObject(event, 20000) != WAIT_OBJECT_0) throw std::runtime_error("GPU timeout");
            check(dev->GetDeviceRemovedReason(), "device removed");
            void* map = nullptr;
            check(result->Map(0, nullptr, &map), "readback map");
            std::vector<float> pixels(W * H * 4);
            for (UINT row = 0; row < H; ++row) {
                std::memcpy(pixels.data() + row * W * 4, static_cast<char*>(map) + footprint.Offset + row * footprint.Footprint.RowPitch, W * 16);
            }
            D3D12_RANGE written{0, 0};
            result->Unmap(0, &written);
            return pixels;
        };
        std::vector<float> previous;
        UINT changed_frames = 0;
        for (UINT frame = 0; frame < (scene ? 16u : guarded ? 4u : 3u); ++frame) {
            if (scene) {
                char filename[64];
                std::snprintf(filename, sizeof(filename), "room/packed-%02u.bin", frame);
                const auto data = read(filename);
                std::snprintf(filename, sizeof(filename), "room/ref-%02u.bin", frame);
                const auto ref = read(filename);
                if (data.size() != initial.size() || ref.size() != initial_ref.size()) throw std::runtime_error("inconsistent room geometry");
                upload(input.Get(), data.data(), data.size());
                upload(ref_input.Get(), ref.data(), ref.size());
            } else {
                const auto data = packed(frame);
                upload(input.Get(), data.data(), sizeof(data));
            }
            const auto expected = render(a.Get(), frame, scene ? ref_input.Get() : input.Get());
            const auto actual = render(b.Get(), frame, input.Get());
            UINT lit = 0, bad = 0, changed = 0;
            for (size_t i = 0; i < expected.size(); i += 4) {
                lit += expected[i + 3] > 0;
                bool different = false;
                for (UINT c = 0; c < 4; ++c) {
                    different |= !std::isfinite(actual[i + c]) || std::abs(expected[i + c] - actual[i + c]) > 0.0002f;
                }
                bad += different;
                if (!previous.empty()) changed += std::abs(actual[i] - previous[i]) > .01f;
            }
            changed_frames += changed > (W * H / 50);
            std::printf("frame %u: lit=%u, mismatched=%u / %u, changed=%u\n", frame, lit, bad, W * H, changed);
            if ((scene ? lit < W * H / 2 : frame == 3 ? lit != 0 : lit < 100) || bad) throw std::runtime_error("render mismatch");
            if (scene) {
                char filename[64];
                std::snprintf(filename, sizeof(filename), "room/%s-%02u.ppm", guarded ? "amd" : "normal", frame);
                std::ofstream image(filename, std::ios::binary);
                image << "P6\n" << W << ' ' << H << "\n255\n";
                for (size_t i = 0; i < actual.size(); i += 4) {
                    for (UINT c = 0; c < 3; ++c) {
                        float value = std::fmax(0.f, std::fmin(1.f, actual[i+c]));
                        image.put(char(std::lround(std::pow(value, 1.f/2.2f) * 255)));
                    }
                }
                if (!image) throw std::runtime_error("write room image");
            }
            previous = actual;
        }
        if (scene && changed_frames < 12) throw std::runtime_error("room not changing across frames");
        CloseHandle(event);
        for (UINT64 i = 0; i < info->GetNumStoredMessages(); ++i) {
            SIZE_T n = 0;
            check(info->GetMessage(i, nullptr, &n), "debug message size");
            std::vector<char> data(n);
            auto* message = reinterpret_cast<D3D12_MESSAGE*>(data.data());
            check(info->GetMessage(i, message, &n), "debug message");
            if (message->Severity <= D3D12_MESSAGE_SEVERITY_ERROR) {
                std::fprintf(stderr, "D3D12 %d: %s\n", message->ID, message->pDescription);
                throw std::runtime_error("debug layer error");
            }
        }
        return 0;
    } catch (const std::exception& e) {
        std::fprintf(stderr, "%s\n", e.what());
        return 1;
    }
}
