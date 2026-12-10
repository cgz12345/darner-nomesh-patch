#include <windows.h>
#include <d3d12.h>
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
static constexpr UINT W = 64, H = 64;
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
        D3D12_ROOT_PARAMETER params[2]{};
        params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
        params[0].Descriptor = {0, 3};
        params[0].ShaderVisibility = D3D12_SHADER_VISIBILITY_VERTEX;
        params[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
        params[1].Constants = {0, 0, 1};
        params[1].ShaderVisibility = D3D12_SHADER_VISIBILITY_VERTEX;
        D3D12_ROOT_SIGNATURE_DESC rs{2, params, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE};
        ComPtr<ID3DBlob> blob, errors;
        check(D3D12SerializeRootSignature(&rs, D3D_ROOT_SIGNATURE_VERSION_1, &blob, &errors), "serialize root");
        ComPtr<ID3D12RootSignature> root;
        check(dev->CreateRootSignature(0, blob->GetBufferPointer(), blob->GetBufferSize(), IID_PPV_ARGS(&root)), "root signature");
        const bool guarded = argc == 2 && std::strcmp(argv[1], "--amd") == 0;
        const auto reference = read("reference_vs.dxil"), generated = read(guarded ? "unpack_vs_amd.dxil" : "unpack_vs.dxil"), ps = read("pixel.dxil");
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
            p.DepthStencilState.DepthEnable = FALSE;
            p.DepthStencilState.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ZERO;
            p.DepthStencilState.DepthFunc = D3D12_COMPARISON_FUNC_ALWAYS;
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
        auto input = make(dev.Get(), D3D12_HEAP_TYPE_UPLOAD, buffer(224), D3D12_RESOURCE_STATE_GENERIC_READ);
        D3D12_DESCRIPTOR_HEAP_DESC hd{};
        hd.Type = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
        hd.NumDescriptors = 1;
        ComPtr<ID3D12DescriptorHeap> heap;
        check(dev->CreateDescriptorHeap(&hd, IID_PPV_ARGS(&heap)), "RTV heap");
        auto rtv = heap->GetCPUDescriptorHandleForHeapStart();
        dev->CreateRenderTargetView(target.Get(), nullptr, rtv);
        auto render = [&](ID3D12PipelineState* pso, UINT frame) {
            ComPtr<ID3D12CommandAllocator> allocator;
            check(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&allocator)), "allocator");
            ComPtr<ID3D12GraphicsCommandList> cmd;
            check(dev->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, allocator.Get(), pso, IID_PPV_ARGS(&cmd)), "command list");
            const float clear[] = {0, 0, 0, 0};
            cmd->ClearRenderTargetView(rtv, clear, 0, nullptr);
            cmd->OMSetRenderTargets(1, &rtv, FALSE, nullptr);
            D3D12_VIEWPORT vp{0, 0, float(W), float(H), 0, 1};
            D3D12_RECT sc{0, 0, LONG(W), LONG(H)};
            cmd->RSSetViewports(1, &vp);
            cmd->RSSetScissorRects(1, &sc);
            cmd->SetGraphicsRootSignature(root.Get());
            cmd->SetGraphicsRootShaderResourceView(0, input->GetGPUVirtualAddress());
            cmd->SetGraphicsRoot32BitConstant(1, frame, 0);
            cmd->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cmd->DrawInstanced(12, 1, 0, 0);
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
        for (UINT frame = 0; frame < (guarded ? 4u : 3u); ++frame) {
            const auto data = packed(frame);
            void* map = nullptr;
            D3D12_RANGE none{0, 0};
            check(input->Map(0, &none, &map), "input map");
            std::memcpy(map, data.data(), sizeof(data));
            input->Unmap(0, nullptr);
            const auto expected = render(a.Get(), frame), actual = render(b.Get(), frame);
            UINT lit = 0, bad = 0;
            for (size_t i = 0; i < expected.size(); i += 4) {
                lit += expected[i + 3] > 0;
                bool different = false;
                for (UINT c = 0; c < 4; ++c) {
                    different |= !std::isfinite(actual[i + c]) || std::abs(expected[i + c] - actual[i + c]) > 0.0002f;
                }
                bad += different;
            }
            std::printf("frame %u: lit=%u, mismatched=%u / %u\n", frame, lit, bad, W * H);
            if ((frame == 3 ? lit != 0 : lit < 100) || bad) throw std::runtime_error("render mismatch");
        }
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
