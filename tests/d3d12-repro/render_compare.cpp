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
#include <string>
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
static int ambient_history_test(ID3D12Device* dev, ID3D12InfoQueue* info) {
    constexpr UINT cx = 64, cy = 36, hx = 320, hy = 180, tx = 80, ty = 45;
    constexpr UINT cs = cx * cy, snap = 2*cs+1+25*cs, hist = snap+6, sd = hist+6,
                   hd = sd+hx*hy, traced = hd+hx*hy, count = traced+tx*ty+4, ready = 160*90*3;
    constexpr UINT64 bytes = UINT64(count)*16, pbytes = UINT64(ready+1)*16;
    auto raw = read("ambient_source.hlsl");
    std::string body(raw.begin(), raw.end());
    ComPtr<ID3D12RootSignature> root;
    auto compile = [&](const char* define, const char* entry) {
        std::string src = "#define " + std::string(define) + "\n#define HOLD 0.45\n#define FLOOR 0.15\n" + body;
        ComPtr<ID3DBlob> code, errors, sig;
        HRESULT hr = D3DCompile(src.data(), src.size(), entry, nullptr, nullptr, entry, "cs_5_1", 0, 0, &code, &errors);
        if (errors) std::fprintf(stderr,"%s",static_cast<const char*>(errors->GetBufferPointer()));
        check(hr,entry);
        if (!root) {
            check(D3DGetBlobPart(code->GetBufferPointer(), code->GetBufferSize(), D3D_BLOB_ROOT_SIGNATURE, 0, &sig), "ambient root blob");
            check(dev->CreateRootSignature(0, sig->GetBufferPointer(),sig->GetBufferSize(),IID_PPV_ARGS(&root)),"ambient root");
        }
        D3D12_COMPUTE_PIPELINE_STATE_DESC d{};
        d.pRootSignature = root.Get();
        d.CS = {code->GetBufferPointer(),code->GetBufferSize()};
        ComPtr<ID3D12PipelineState> pso;
        check(dev->CreateComputePipelineState(&d,IID_PPV_ARGS(&pso)), entry);
        return pso;
    };
    auto snapshot = compile("SNAPSHOT","snapshot"), link = compile("LINK_HISTORY","link_history");
    auto trace = compile("TRACE_DIFFUSE","trace_diffuse"), place = compile("PLACE","place"), gather = compile("GATHER","gather");
    auto raise = compile("RAISE","raise");
    auto mean = compile("KEEP","mean");
    body += R"(
#ifdef TRACE_BLEND_TEST
[RootSignature(RS)]
[numthreads(1,1,1)]
void trace_blend_test() {
    float scale = 0.72 * 0.55;
    float3 base = float3(0.8, 0.4, 0.2) * scale;
    cells[TRACE] = float4(blend_trace(base, float4(0.8, 0.4, 0.2, 1.0), scale), 1);
    cells[TRACE + 1] = float4(blend_trace(base, float4(10, 10, 10, 0), scale), 1);
    cells[TRACE + 2] = float4(blend_trace(0, float4(0.8, 0.4, 0.2, 1), 0), 1);
    cells[TRACE + 3] = float4(blend_trace(base, float4(asfloat(0x7fc00000u), 1, 1, 1), scale), 1);
    cells[TRACE + 4] = float4(blend_trace(base, float4(80,40,20,1), scale), 1);
    cells[TRACE + 5] = float4(blend_trace(base, float4(0,0,100,1), scale), 1);
    cells[TRACE + 6] = float4(mix_specular(base, float3(0,0,100), 0.12), 1);
    cells[TRACE + 7] = float4(mix_specular(base, base, 0.12), 1);
    cells[TRACE + 8] = float4(limit_probe_light(float3(0,0,100), base, 4, 1), 1);
    cells[TRACE + 9] = float4(limit_probe_light(float3(100,100,100), base, 4, 1), 1);
    cells[TRACE + 10] = float4(limit_probe_light(base, base, 4, 1), 1);
    cells[TRACE + 11] = float4(limit_probe_light(float3(0,0,100), base, 4, 0), 1);
    cells[TRACE + 12] = float4(stable_miss(float4(4,4,4,1),float4(.1,.1,.1,1),.75),1);
    cells[TRACE + 13] = float4(stable_miss(float4(1,1,100,1),float4(.1,.1,.1,1),.75),1);
    cells[TRACE + 14] = float4(stable_miss(float4(4,4,4,1),0,.75),1);
    cells[TRACE + 15] = float4(turn_hold(0, .5, .1, .1, .98, .05, true),
        turn_hold(0, .5, .1, .1, 1, .05, true),
        turn_hold(.04, .1, .1, .25, .98, .05, true),
        turn_hold(.04, .5, .1, .1, .98, 2, true));
    cells[TRACE + 16] = float4(turn_hold(.04, .5, .1, .6, .98, .05, true),
        turn_hold(.04, .5, .1, .1, .2, .05, true),
        turn_hold(.04, .5, .1, .1, .98, .05, false),
        turn_hold(0, .1, .5, .1, .98, .05, true));
}
#endif
)";
    auto blend = compile("TRACE_BLEND_TEST","trace_blend_test");
    auto uav = [](UINT64 n) { auto x = buffer(n); x.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS; return x; };
    auto cells = make(dev,D3D12_HEAP_TYPE_DEFAULT,uav(bytes),D3D12_RESOURCE_STATE_COPY_DEST);
    auto points = make(dev,D3D12_HEAP_TYPE_DEFAULT,uav(pbytes),D3D12_RESOURCE_STATE_COPY_DEST);
    auto input = make(dev,D3D12_HEAP_TYPE_UPLOAD,buffer(bytes+pbytes+16),D3D12_RESOURCE_STATE_GENERIC_READ);
    auto output = make(dev,D3D12_HEAP_TYPE_READBACK,buffer(2*bytes+2*pbytes),D3D12_RESOURCE_STATE_COPY_DEST);
    auto mean_output = make(dev,D3D12_HEAP_TYPE_READBACK,buffer(4*32),D3D12_RESOURCE_STATE_COPY_DEST);
    auto blend_output = make(dev,D3D12_HEAP_TYPE_READBACK,buffer(272),D3D12_RESOURCE_STATE_COPY_DEST);
    void* mapped = nullptr;
    check(input->Map(0,nullptr,&mapped),"ambient input");
    std::memset(mapped,0,size_t(bytes+pbytes));
    auto* initial = static_cast<float*>(mapped);
    for (UINT i=0;i<=cs;++i) { initial[4*i]=.4f; initial[4*i+1]=.3f; initial[4*i+2]=.2f; initial[4*i+3]=1.f; }
    float bright[4]={4.f,3.f,2.f,1.f};
    std::memcpy(static_cast<char*>(mapped)+bytes+pbytes,bright,16);
    input->Unmap(0,nullptr);
    D3D12_RESOURCE_DESC texture{};
    texture.Dimension=D3D12_RESOURCE_DIMENSION_TEXTURE2D; texture.Width=64; texture.Height=36;
    texture.DepthOrArraySize=texture.MipLevels=1; texture.Format=DXGI_FORMAT_R32_FLOAT; texture.SampleDesc.Count=1;
    auto depth=make(dev,D3D12_HEAP_TYPE_DEFAULT,texture,D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT footprint{};
    UINT64 depth_bytes=0;
    dev->GetCopyableFootprints(&texture,0,1,0,&footprint,nullptr,nullptr,&depth_bytes);
    auto depth_in=make(dev,D3D12_HEAP_TYPE_UPLOAD,buffer(depth_bytes),D3D12_RESOURCE_STATE_GENERIC_READ);
    check(depth_in->Map(0,nullptr,&mapped),"ambient depth input");
    for (UINT y=0;y<36;++y) for (UINT x=0;x<64;++x) {
        float z = x<32 ? 2.f : 4.f;
        float d = (.1f*1000.f/z-.1f)/(1000.f-.1f);
        std::memcpy(static_cast<char*>(mapped)+y*footprint.Footprint.RowPitch+x*4,&d,4);
    }
    depth_in->Unmap(0,nullptr);
    texture.Format=DXGI_FORMAT_R32_UINT; texture.Flags=D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    auto light=make(dev,D3D12_HEAP_TYPE_DEFAULT,texture,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    auto light_readback=make(dev,D3D12_HEAP_TYPE_READBACK,buffer(depth_bytes),D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_DESCRIPTOR_HEAP_DESC heap_desc{D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,2,D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,0};
    ComPtr<ID3D12DescriptorHeap> heap;
    check(dev->CreateDescriptorHeap(&heap_desc,IID_PPV_ARGS(&heap)), "ambient heap");
    auto cpu=heap->GetCPUDescriptorHandleForHeapStart();
    auto gpu=heap->GetGPUDescriptorHandleForHeapStart();
    auto stride=dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_SHADER_RESOURCE_VIEW_DESC srv{}; srv.Format=DXGI_FORMAT_R32_FLOAT; srv.ViewDimension=D3D12_SRV_DIMENSION_TEXTURE2D; srv.Shader4ComponentMapping=D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING; srv.Texture2D.MipLevels=1;
    dev->CreateShaderResourceView(depth.Get(),&srv,cpu);
    cpu.ptr+=stride;
    D3D12_UNORDERED_ACCESS_VIEW_DESC uv{}; uv.Format=DXGI_FORMAT_R32_UINT; uv.ViewDimension=D3D12_UAV_DIMENSION_TEXTURE2D;
    dev->CreateUnorderedAccessView(light.Get(),nullptr,&uv,cpu);
    D3D12_DESCRIPTOR_HEAP_DESC clear_desc{D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,1,D3D12_DESCRIPTOR_HEAP_FLAG_NONE,0};
    ComPtr<ID3D12DescriptorHeap> clear_heap;
    check(dev->CreateDescriptorHeap(&clear_desc,IID_PPV_ARGS(&clear_heap)),"ambient clear heap");
    auto clear_cpu=clear_heap->GetCPUDescriptorHandleForHeapStart();
    dev->CreateUnorderedAccessView(light.Get(),nullptr,&uv,clear_cpu);
    D3D12_COMMAND_QUEUE_DESC qd{}; qd.Type=D3D12_COMMAND_LIST_TYPE_DIRECT;
    ComPtr<ID3D12CommandQueue> queue; check(dev->CreateCommandQueue(&qd,IID_PPV_ARGS(&queue)),"ambient queue");
    ComPtr<ID3D12CommandAllocator> alloc; check(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,IID_PPV_ARGS(&alloc)),"ambient alloc");
    ComPtr<ID3D12GraphicsCommandList> list; check(dev->CreateCommandList(0,D3D12_COMMAND_LIST_TYPE_DIRECT,alloc.Get(),nullptr,IID_PPV_ARGS(&list)),"ambient list");
    auto transition=[&](ID3D12Resource* r,D3D12_RESOURCE_STATES before,D3D12_RESOURCE_STATES after) {
        D3D12_RESOURCE_BARRIER b{}; b.Type=D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        b.Transition={r,D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,before,after}; list->ResourceBarrier(1,&b);
    };
    list->CopyBufferRegion(cells.Get(),0,input.Get(),0,bytes);
    list->CopyBufferRegion(points.Get(),0,input.Get(),bytes,pbytes);
    transition(cells.Get(),D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    transition(points.Get(),D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    D3D12_TEXTURE_COPY_LOCATION from{},to{};
    from.pResource=depth_in.Get(); from.Type=D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT; from.PlacedFootprint=footprint;
    to.pResource=depth.Get(); to.Type=D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    list->CopyTextureRegion(&to,0,0,0,&from,nullptr);
    transition(depth.Get(),D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    ID3D12DescriptorHeap* heaps[]={heap.Get()}; list->SetDescriptorHeaps(1,heaps); list->SetComputeRootSignature(root.Get());
    list->SetComputeRootDescriptorTable(1,gpu); gpu.ptr+=stride; list->SetComputeRootDescriptorTable(2,gpu);
    UINT zero[4]{};
    list->ClearUnorderedAccessViewUint(gpu,clear_cpu,light.Get(),zero,0,nullptr);
    D3D12_RESOURCE_BARRIER clear_barrier{}; clear_barrier.Type=D3D12_RESOURCE_BARRIER_TYPE_UAV; list->ResourceBarrier(1,&clear_barrier);
    list->SetComputeRootUnorderedAccessView(3,cells->GetGPUVirtualAddress());
    list->SetComputeRootUnorderedAccessView(4,points->GetGPUVirtualAddress());
    UINT words[40]{};
    auto f=[&](UINT i,float v){ std::memcpy(words+i,&v,4); };
    f(0,.72f); f(2,1.f); f(3,.6f); f(4,.1f); f(5,.45f); words[6]=64; words[7]=36;
    f(8,.04f); f(9,4.f); f(13,1.f); words[14]=1; words[15]=10; words[17]=1; f(18,.1f); f(19,.45f);
    f(20,1); f(25,1); f(30,-1); f(35,1); f(36,1000); f(37,64.f/36); words[38]=1;
    auto dispatch=[&](ID3D12PipelineState* pipeline,UINT x,UINT y) {
        list->SetComputeRoot32BitConstants(0,40,words,0); list->SetPipelineState(pipeline); list->Dispatch(x,y,1);
        D3D12_RESOURCE_BARRIER b{}; b.Type=D3D12_RESOURCE_BARRIER_TYPE_UAV; list->ResourceBarrier(1,&b);
    };
    dispatch(snapshot.Get(),40,23); dispatch(link.Get(),40,23);
    words[15]=11;
    dispatch(place.Get(),8,9); dispatch(gather.Get(),10,12); dispatch(trace.Get(),10,6); dispatch(raise.Get(),8,5);
    transition(light.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION light_from{}, light_to{};
    light_from.pResource=light.Get(); light_from.Type=D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;
    light_to.pResource=light_readback.Get(); light_to.Type=D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;
    light_to.PlacedFootprint=footprint;
    light_to.PlacedFootprint.Footprint.Format=DXGI_FORMAT_R32_UINT;
    list->CopyTextureRegion(&light_to,0,0,0,&light_from,nullptr);
    transition(light.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    transition(cells.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
    transition(points.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(output.Get(),0,cells.Get(),0,bytes); list->CopyBufferRegion(output.Get(),bytes,points.Get(),0,pbytes);
    transition(cells.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    transition(points.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    words[15]=13;
    dispatch(trace.Get(),10,6); dispatch(link.Get(),1,1); dispatch(gather.Get(),10,12);
    transition(points.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(output.Get(),2*bytes+pbytes,points.Get(),0,pbytes);
    transition(points.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    transition(cells.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(output.Get(),bytes+pbytes,cells.Get(),0,bytes);
    transition(cells.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_COPY_DEST);
    list->CopyBufferRegion(cells.Get(),UINT64(cs)*16,input.Get(),bytes+pbytes,16);
    transition(cells.Get(),D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    auto mean_sample=[&](UINT slot) {
        dispatch(mean.Get(),1,1);
        transition(cells.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
        transition(points.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
        list->CopyBufferRegion(mean_output.Get(),slot*32,cells.Get(),UINT64(cs)*16,16);
        list->CopyBufferRegion(mean_output.Get(),slot*32+16,points.Get(),UINT64(ready)*16,16);
        transition(cells.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        transition(points.Get(),D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    };
    mean_sample(0);
    words[15]=14;
    mean_sample(1);
    words[15]=15; f(32,20.f);
    mean_sample(2);
    dispatch(gather.Get(),10,12);
    transition(cells.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_DEST);
    list->CopyBufferRegion(cells.Get(),UINT64(cs)*16,input.Get(),bytes+pbytes,16);
    transition(cells.Get(),D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    words[15]=17;
    mean_sample(3);
    dispatch(blend.Get(),1,1);
    transition(cells.Get(),D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(blend_output.Get(),0,cells.Get(),UINT64(traced)*16,272);
    check(list->Close(),"ambient close");
    ID3D12CommandList* lists[]={list.Get()}; queue->ExecuteCommandLists(1,lists);
    ComPtr<ID3D12Fence> fence; check(dev->CreateFence(0,D3D12_FENCE_FLAG_NONE,IID_PPV_ARGS(&fence)),"ambient fence");
    HANDLE event=CreateEvent(nullptr,FALSE,FALSE,nullptr);
    check(queue->Signal(fence.Get(),1),"ambient signal"); check(fence->SetEventOnCompletion(1,event),"ambient wait");
    if (WaitForSingleObject(event,60000)!=WAIT_OBJECT_0) throw std::runtime_error("ambient timeout");
    CloseHandle(event);
    check(output->Map(0,nullptr,&mapped),"ambient readback");
    auto* data=static_cast<const float*>(mapped);
    if (data[hist*4+2]!=1.f || std::abs(data[hd*4]-2.f)>.001f) throw std::runtime_error("ambient history link");
    auto* ps=data+bytes/4;
    if (ps[ready*4]!=1.f || ps[ready*4+1]!=80.f || ps[ready*4+2]!=45.f) throw std::runtime_error("ambient probe grid");
    UINT hits=0;
    for (UINT i=0;i<tx*ty;++i) {
        const float* v=data+4*(traced+i);
        hits+=v[3]>0;
        if (!std::isfinite(v[0]) || !std::isfinite(v[1]) || !std::isfinite(v[2]) || !(v[3]>=0 && v[3]<=1))
            throw std::runtime_error("ambient traced bounds");
        if (std::abs(v[0]-.4f*v[3])>1e-4f || std::abs(v[1]-.3f*v[3])>1e-4f || std::abs(v[2]-.2f*v[3])>1e-4f)
            throw std::runtime_error("ambient trace radiance");
    }
    if (hits==0) throw std::runtime_error("ambient trace no valid hit");
    const float* stale=data+(bytes+pbytes)/4;
    if (stale[hist*4+2]!=0.f) throw std::runtime_error("ambient stale link");
    const float* full=data+(2*bytes+pbytes)/4;
    if (full[ready*4]!=1.f || full[ready*4+1]!=80.f || full[ready*4+2]!=45.f)
        throw std::runtime_error("ambient invalid history must retain spatial grid");
    for (UINT i=0;i<tx*ty*3;++i)
        if (!std::isfinite(full[4*i+3]) || full[4*i+3]<=0.f)
            throw std::runtime_error("ambient spatial gather has missing probes");
    for (UINT i=0;i<tx*ty*4;++i)
        if (stale[traced*4+i]!=0.f) throw std::runtime_error("ambient stale trace");
    output->Unmap(0,nullptr);
    check(mean_output->Map(0,nullptr,&mapped),"ambient mean readback");
    const auto* means=static_cast<const float*>(mapped);
    if (std::abs(means[0]-3.964f)>.002f || std::abs(means[8]-3.92836f)>.002f ||
        means[4]!=1.f || means[12]!=1.f) throw std::runtime_error("ambient mean continuous history");
    for (UINT slot=2;slot<4;++slot) {
        const float* v=means+8*slot;
        if (std::abs(v[0]-.4f)>.001f || std::abs(v[1]-.3f)>.001f ||
            std::abs(v[2]-.2f)>.001f || v[3]!=1.f || v[4]!=0.f)
            throw std::runtime_error("ambient mean invalidated after cut or gap");
    }
    mean_output->Unmap(0,nullptr);
    check(blend_output->Map(0,nullptr,&mapped),"ambient blend readback");
    const auto* mixed=static_cast<const float*>(mapped);
    const float expected[3]={.8f*.72f*.55f,.4f*.72f*.55f,.2f*.72f*.55f};
    for (UINT i=0;i<5;++i)
        for (UINT c=0;c<3;++c)
            if (!std::isfinite(mixed[i*4+c]) || std::abs(mixed[i*4+c]-(i==2?0.f:expected[c]))>1e-5f)
                throw std::runtime_error("ambient trace scaling or invalid-confidence fallback");
    float luma=0, base_luma=0;
    const float weights[]={0.2126f,0.7152f,0.0722f};
    for (UINT c=0;c<3;++c) {
        if (!std::isfinite(mixed[20+c]) || mixed[20+c]<0) throw std::runtime_error("invalid blue trace");
        luma+=mixed[20+c]*weights[c]; base_luma+=expected[c]*weights[c];
    }
    if (luma>base_luma+1e-5f) throw std::runtime_error("bright trace increased local exposure");
    for (UINT c=0;c<3;++c) {
        if (mixed[20+c]>expected[c]+1e-5f || !std::isfinite(mixed[24+c]) ||
            mixed[24+c]>expected[c]+1e-5f || std::abs(mixed[28+c]-expected[c])>1e-5f)
            throw std::runtime_error("blue trace or sky channel exceeded local energy");
    }
    for (UINT c=0;c<3;++c) {
        const float blue = c == 2 ? expected[c]*1.5f : 0.f;
        if (std::abs(mixed[32+c]-blue)>1e-5f ||
            std::abs(mixed[36+c]-expected[c]*1.5f)>1e-5f ||
            std::abs(mixed[40+c]-expected[c])>1e-5f)
            throw std::runtime_error("non-DXR diffuse probe energy bound");
    }
    if (std::abs(mixed[46]-base_luma*4.f/weights[2])>1e-4f)
        throw std::runtime_error("DXR diffuse band changed");
    for (UINT c=0;c<3;++c)
        if (std::abs(mixed[48+c]-.075f)>1e-5f || std::abs(mixed[52+c]-.075f)>1e-5f || mixed[56+c]!=0.f)
            throw std::runtime_error("stable reflection must reject earlier bright/blue room and missing history");
    const float turn_expected[]={.04f,0.f,.03375f,0.f,0.f,0.f,0.f,0.f};
    for (UINT i=0;i<8;++i)
        if (!std::isfinite(mixed[60+i]) || std::abs(mixed[60+i]-turn_expected[i])>1e-5f)
            throw std::runtime_error("ambient turning hold bounds");
    blend_output->Unmap(0,nullptr);
    check(light_readback->Map(0,nullptr,&mapped),"ambient light readback");
    for (UINT y=0;y<36;++y) for (UINT x=0;x<64;++x) {
        UINT packed_light=0;
        std::memcpy(&packed_light,static_cast<const char*>(mapped)+y*footprint.Footprint.RowPitch+x*4,4);
        if (!(packed_light & 0x7ffffffu)) throw std::runtime_error("ambient black pixel");
    }
    light_readback->Unmap(0,nullptr);
    for (UINT64 i=0;i<info->GetNumStoredMessages();++i) {
        SIZE_T n=0; info->GetMessage(i,nullptr,&n); std::vector<char> rawmsg(n); auto* msg=reinterpret_cast<D3D12_MESSAGE*>(rawmsg.data());
        check(info->GetMessage(i,msg,&n),"ambient message");
        if (msg->Severity==D3D12_MESSAGE_SEVERITY_ERROR || msg->Severity==D3D12_MESSAGE_SEVERITY_CORRUPTION) {
            std::fprintf(stderr,"%s\n",msg->pDescription); return 1;
        }
    }
    std::puts("WARP ambient: linked camera history, half-grid gather and bounded reprojected trace");
    return 0;
}
static int irradiance_miss_test(ID3D12Device* dev, ID3D12InfoQueue* info) {
    auto code=read("irradiance_shadow_no_ray.dxil");
    D3D12_ROOT_PARAMETER1 params[3]{};
    params[0].ParameterType=D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants={0,0,20};
    for (UINT i=1;i<3;++i) {
        params[i].ParameterType=D3D12_ROOT_PARAMETER_TYPE_SRV;
        params[i].Descriptor={251+i,1,D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE};
    }
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC rs{};
    rs.Version=D3D_ROOT_SIGNATURE_VERSION_1_1;
    rs.Desc_1_1={3,params,0,nullptr,D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED};
    ComPtr<ID3DBlob> sig,err;
    check(D3D12SerializeVersionedRootSignature(&rs,&sig,&err),"irradiance root");
    ComPtr<ID3D12RootSignature> root;
    check(dev->CreateRootSignature(0,sig->GetBufferPointer(),sig->GetBufferSize(),IID_PPV_ARGS(&root)),"irradiance signature");
    D3D12_COMPUTE_PIPELINE_STATE_DESC desc{};
    desc.pRootSignature=root.Get(); desc.CS={code.data(),code.size()};
    ComPtr<ID3D12PipelineState> pso;
    D3D12_FEATURE_DATA_D3D12_OPTIONS1 waves{};
    check(dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1,&waves,sizeof(waves)),"irradiance wave capabilities");
    std::printf("WARP irradiance: wave lanes %u-%u\n",waves.WaveLaneCountMin,waves.WaveLaneCountMax);
    const HRESULT pso_hr=dev->CreateComputePipelineState(&desc,IID_PPV_ARGS(&pso));
    if (FAILED(pso_hr)) {
        for (UINT64 i=0;i<info->GetNumStoredMessages();++i) {
            SIZE_T n=0; info->GetMessage(i,nullptr,&n);
            std::vector<char> raw(n); auto* msg=reinterpret_cast<D3D12_MESSAGE*>(raw.data());
            if (SUCCEEDED(info->GetMessage(i,msg,&n))) std::fprintf(stderr,"%s\n",msg->pDescription);
        }
    }
    check(pso_hr,"irradiance no-ray PSO");
    auto upload=[&](const void* data,UINT64 bytes) {
        auto r=make(dev,D3D12_HEAP_TYPE_UPLOAD,buffer(bytes),D3D12_RESOURCE_STATE_GENERIC_READ);
        void* mapped=nullptr;
        check(r->Map(0,nullptr,&mapped),"irradiance upload");
        std::memcpy(mapped,data,size_t(bytes)); r->Unmap(0,nullptr);
        return r;
    };
    std::array<UINT,64> tables{}, shifts{};
    std::array<UINT,256> regular{}, alternate{}, counts{};
    tables[20]=0; tables[32]=1; tables[33]=2; tables[34]=3;
    tables[37]=4; tables[38]=5; tables[39]=6;
    for (UINT i=0;i<35;++i) regular[4*i]=i;
    alternate[0]=0; alternate[4]=17; alternate[8]=34;
    counts[0]=35; counts[64]=3;
    std::array<UINT,512> volume{};
    volume[1420/4]=8; volume[1424/4]=8;
    auto bits=[](float x) { UINT u; std::memcpy(&u,&x,4); return u; };
    for (UINT k=0;k<3;++k) {
        for (UINT c=0;c<4;++c) volume[(1428+k*16)/4+c]=bits(c==3?1.f:2.f+float(k));
        volume[(1520+k*16)/4]=bits(1.f);
    }
    std::array<UINT,128> sun{};
    sun[272/4]=bits(0.f); sun[276/4]=bits(0.f); sun[280/4]=bits(-1.f);
    std::array<UINT,32> config{};
    config[20/4]=16; config[68/4]=bits(10.f);
    auto table=upload(tables.data(),sizeof(tables)), shift=upload(shifts.data(),sizeof(shifts));
    auto vol=upload(volume.data(),sizeof(volume)), list0=upload(regular.data(),sizeof(regular));
    auto light=upload(sun.data(),sizeof(sun)), count=upload(counts.data(),sizeof(counts));
    auto list1=upload(alternate.data(),sizeof(alternate)), cfg=upload(config.data(),sizeof(config));
    std::array<float,256> sentinel{}; sentinel.fill(-7.f);
    auto initial=upload(sentinel.data(),sizeof(sentinel));
    auto outdesc=buffer(sizeof(sentinel)); outdesc.Flags=D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    auto out=make(dev,D3D12_HEAP_TYPE_DEFAULT,outdesc,D3D12_RESOURCE_STATE_COPY_DEST);
    auto result=make(dev,D3D12_HEAP_TYPE_READBACK,buffer(2*sizeof(sentinel)),D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_DESCRIPTOR_HEAP_DESC hd{D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,7,D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,0};
    ComPtr<ID3D12DescriptorHeap> heap;
    check(dev->CreateDescriptorHeap(&hd,IID_PPV_ARGS(&heap)),"irradiance heap");
    const auto step=dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    auto handle=[&](UINT i) { auto h=heap->GetCPUDescriptorHandleForHeapStart(); h.ptr+=SIZE_T(i)*step; return h; };
    auto srv=[&](UINT i,ID3D12Resource* r,bool raw) {
        D3D12_SHADER_RESOURCE_VIEW_DESC d{};
        d.Format=raw?DXGI_FORMAT_R32_TYPELESS:DXGI_FORMAT_R32G32B32A32_FLOAT;
        d.ViewDimension=D3D12_SRV_DIMENSION_BUFFER; d.Shader4ComponentMapping=D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
        d.Buffer.NumElements=UINT(r->GetDesc().Width/(raw?4:16));
        d.Buffer.Flags=raw?D3D12_BUFFER_SRV_FLAG_RAW:D3D12_BUFFER_SRV_FLAG_NONE;
        dev->CreateShaderResourceView(r,&d,handle(i));
    };
    srv(0,vol.Get(),true); srv(1,list0.Get(),false); srv(2,light.Get(),true);
    srv(3,count.Get(),false); srv(4,list1.Get(),false); srv(6,cfg.Get(),true);
    D3D12_UNORDERED_ACCESS_VIEW_DESC u{};
    u.Format=DXGI_FORMAT_R32G32B32A32_FLOAT; u.ViewDimension=D3D12_UAV_DIMENSION_BUFFER; u.Buffer.NumElements=64;
    dev->CreateUnorderedAccessView(out.Get(),nullptr,&u,handle(5));
    D3D12_COMMAND_QUEUE_DESC qd{}; qd.Type=D3D12_COMMAND_LIST_TYPE_DIRECT;
    ComPtr<ID3D12CommandQueue> queue;
    check(dev->CreateCommandQueue(&qd,IID_PPV_ARGS(&queue)),"irradiance queue");
    ComPtr<ID3D12CommandAllocator> alloc;
    check(dev->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,IID_PPV_ARGS(&alloc)),"irradiance alloc");
    ComPtr<ID3D12GraphicsCommandList> cmd;
    check(dev->CreateCommandList(0,D3D12_COMMAND_LIST_TYPE_DIRECT,alloc.Get(),pso.Get(),IID_PPV_ARGS(&cmd)),"irradiance list");
    auto transition=[&](D3D12_RESOURCE_STATES a,D3D12_RESOURCE_STATES b) {
        D3D12_RESOURCE_BARRIER barrier{}; barrier.Type=D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        barrier.Transition={out.Get(),D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,a,b}; cmd->ResourceBarrier(1,&barrier);
    };
    ID3D12DescriptorHeap* heaps[]={heap.Get()}; cmd->SetDescriptorHeaps(1,heaps);
    cmd->SetComputeRootSignature(root.Get());
    cmd->SetComputeRootShaderResourceView(1,table->GetGPUVirtualAddress());
    cmd->SetComputeRootShaderResourceView(2,shift->GetGPUVirtualAddress());
    UINT words[20]{}; words[5]=1024;
    for (UINT mode=0;mode<2;++mode) {
        if (mode!=0) transition(D3D12_RESOURCE_STATE_COPY_SOURCE,D3D12_RESOURCE_STATE_COPY_DEST);
        cmd->CopyBufferRegion(out.Get(),0,initial.Get(),0,sizeof(sentinel));
        transition(D3D12_RESOURCE_STATE_COPY_DEST,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        words[6]=mode==0?0:16;
        cmd->SetComputeRoot32BitConstants(0,20,words,0);
        cmd->Dispatch(2,1,1);
        transition(D3D12_RESOURCE_STATE_UNORDERED_ACCESS,D3D12_RESOURCE_STATE_COPY_SOURCE);
        cmd->CopyBufferRegion(result.Get(),mode*sizeof(sentinel),out.Get(),0,sizeof(sentinel));
    }
    check(cmd->Close(),"irradiance close");
    ID3D12CommandList* lists[]={cmd.Get()}; queue->ExecuteCommandLists(1,lists);
    ComPtr<ID3D12Fence> fence;
    check(dev->CreateFence(0,D3D12_FENCE_FLAG_NONE,IID_PPV_ARGS(&fence)),"irradiance fence");
    HANDLE event=CreateEvent(nullptr,FALSE,FALSE,nullptr);
    check(queue->Signal(fence.Get(),1),"irradiance signal");
    check(fence->SetEventOnCompletion(1,event),"irradiance event");
    const DWORD waited=WaitForSingleObject(event,60000); CloseHandle(event);
    if (waited!=WAIT_OBJECT_0) throw std::runtime_error("irradiance timeout");
    void* mapped=nullptr; check(result->Map(0,nullptr,&mapped),"irradiance readback");
    const auto* data=static_cast<const float*>(mapped);
    for (UINT mode=0;mode<2;++mode) for (UINT i=0;i<64;++i) {
        const bool active=mode==0?i<35:(i==0||i==17||i==34);
        for (UINT c=0;c<4;++c) {
            const float value=data[(mode*64+i)*4+c];
            if (value!=(active?.5f:-7.f)) {
                std::fprintf(stderr,"irradiance mode=%u probe=%u channel=%u value=%g\n",mode,i,c,double(value));
                throw std::runtime_error("irradiance miss or inactive probe output");
            }
        }
    }
    result->Unmap(0,nullptr);
    for (UINT64 i=0;i<info->GetNumStoredMessages();++i) {
        SIZE_T n=0; info->GetMessage(i,nullptr,&n);
        std::vector<char> raw(n); auto* msg=reinterpret_cast<D3D12_MESSAGE*>(raw.data());
        check(info->GetMessage(i,msg,&n),"irradiance message");
        if (msg->Severity==D3D12_MESSAGE_SEVERITY_ERROR || msg->Severity==D3D12_MESSAGE_SEVERITY_CORRUPTION) {
            std::fprintf(stderr,"%s\n",msg->pDescription); return 1;
        }
    }
    std::puts("WARP irradiance: both probe encodings write an unoccluded 0.5; inactive entries unchanged");
    return 0;
}
#include "frame_pipeline.inc"
int main(int argc, char** argv) {
    try {
        ComPtr<ID3D12Debug> debug;
        check(D3D12GetDebugInterface(IID_PPV_ARGS(&debug)), "debug layer");
        debug->EnableDebugLayer();
        ComPtr<IDXGIFactory4> factory;
        check(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)), "factory");
        ComPtr<IDXGIAdapter> warp;
        if (argc == 7 && std::strcmp(argv[1], "--frame") == 0 && std::strncmp(argv[6], "hardware:", 9) == 0) {
            check(factory->EnumAdapters(std::stoul(argv[6]+9), warp.GetAddressOf()), "hardware adapter");
            DXGI_ADAPTER_DESC adapter{}; check(warp->GetDesc(&adapter), "adapter description");
            std::fprintf(stderr, "Adapter vendor=%04x device=%04x\n", adapter.VendorId, adapter.DeviceId);
        } else check(factory->EnumWarpAdapter(IID_PPV_ARGS(&warp)), "WARP adapter");
        ComPtr<ID3D12Device> dev;
        check(D3D12CreateDevice(warp.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&dev)), "WARP device");
        ComPtr<ID3D12InfoQueue> info;
        check(dev.As(&info), "info queue");
        if (argc == 7 && std::strcmp(argv[1], "--frame") == 0) return frame_pipeline_test(dev.Get(), info.Get(), argv[2], argv[3], std::stoul(argv[4]), std::stoul(argv[5]));
        if (argc == 2 && std::strcmp(argv[1], "--compact") == 0) return compact_test(dev.Get(), info.Get());
        if (argc == 2 && std::strcmp(argv[1], "--ambient") == 0) return ambient_history_test(dev.Get(), info.Get());
        if (argc == 2 && std::strcmp(argv[1], "--irradiance") == 0) return irradiance_miss_test(dev.Get(), info.Get());
        const bool scene = argc == 2 && (std::strcmp(argv[1], "--scene") == 0 || std::strcmp(argv[1], "--scene-amd") == 0);
        const bool guard_gs = argc == 2 && std::strcmp(argv[1], "--guard-gs") == 0;
        const bool guarded = guard_gs || (argc == 2 && (std::strcmp(argv[1], "--amd") == 0 || std::strcmp(argv[1], "--scene-amd") == 0));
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
        const auto generated = read(scene ? (guarded ? "room_unpack_amd.dxil" : "room_unpack.dxil") : (guarded && !guard_gs ? "unpack_vs_amd.dxil" : "unpack_vs.dxil"));
        const auto ps = read(scene ? "room_pixel.dxil" : "pixel.dxil");
        const auto gs = guard_gs ? read("mesh_guard.dxil") : std::vector<char>{};
        auto pipeline = [&](const std::vector<char>& vs, bool use_gs) {
            D3D12_GRAPHICS_PIPELINE_STATE_DESC p{};
            p.pRootSignature = root.Get();
            p.VS = {vs.data(), vs.size()};
            p.PS = {ps.data(), ps.size()};
            if (use_gs) p.GS = {gs.data(), gs.size()};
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
        auto a = pipeline(reference, false), b = pipeline(generated, guard_gs);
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
