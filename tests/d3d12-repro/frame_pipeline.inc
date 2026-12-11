#include <chrono>

static int frame_pipeline_test(ID3D12Device* dev, ID3D12InfoQueue* info, const char* source, const char* output, UINT w, UINT h) {
    if (w<64 || h<36 || w%2 || h%2 || w>3840 || h>2160) throw std::runtime_error("fixture dimensions");
    constexpr UINT count=2*64*36+1+25*64*36+12+2*320*180+80*45+4+2*(64*36/4)+2*64*36+1+12+2*64*36+3+8+80*45+160*90;
    constexpr UINT packed_count=2*64*36+1+25*64*36+12+2*320*180+80*45+4+2*(64*36/4)+2*64*36;
    constexpr UINT64 cb=UINT64(count)*16, pb=UINT64(160*90*3+1)*16;
    auto raw=read(source), scene=read("tests/d3d12-repro/frame_scene.hlsl");
    std::string ambient(raw.begin(),raw.end()), fixture(scene.begin(),scene.end());
    ComPtr<ID3D12RootSignature> root, finish_root;
    auto compile=[&](const std::string& body,const char* define,const char* entry,ComPtr<ID3D12RootSignature>& rs) {
        std::string s="#define "+std::string(define)+"\n#define HOLD 0.45\n#define FLOOR 0.15\n"+body;
        ComPtr<ID3DBlob> code,errors,sig;
        HRESULT hr=D3DCompile(s.data(),s.size(),entry,nullptr,nullptr,entry,"cs_5_1",0,0,&code,&errors);
        if(errors) std::fprintf(stderr,"%s",static_cast<const char*>(errors->GetBufferPointer()));
        check(hr,entry);
        if(!rs) {
            check(D3DGetBlobPart(code->GetBufferPointer(),code->GetBufferSize(),D3D_BLOB_ROOT_SIGNATURE,0,&sig),"fixture root blob");
            check(dev->CreateRootSignature(0,sig->GetBufferPointer(),sig->GetBufferSize(),IID_PPV_ARGS(&rs)),"fixture root");
        }
        D3D12_COMPUTE_PIPELINE_STATE_DESC d{}; d.pRootSignature=rs.Get(); d.CS={code->GetBufferPointer(),code->GetBufferSize()};
        ComPtr<ID3D12PipelineState> p; check(dev->CreateComputePipelineState(&d,IID_PPV_ARGS(&p)),entry); return p;
    };
    bool world=GetEnvironmentVariableA("LARP_FIXTURE_WORLD",nullptr,0)!=0;
    bool coherent=GetEnvironmentVariableA("LARP_FIXTURE_COHERENT",nullptr,0)!=0;
    bool fast=GetEnvironmentVariableA("LARP_FIXTURE_FAST_RESOLVE",nullptr,0)!=0;
    bool complex_scene=GetEnvironmentVariableA("LARP_FIXTURE_COMPLEX",nullptr,0)!=0;
    char grid_text[16]{};
    GetEnvironmentVariableA("LARP_FIXTURE_PROBES",grid_text,sizeof(grid_text));
    UINT probes=std::strcmp(grid_text,"48")==0?48:std::strcmp(grid_text,"64")==0?64:80;
    char taps_text[16]{};
    GetEnvironmentVariableA("LARP_FIXTURE_AO_TAPS",taps_text,sizeof(taps_text));
    UINT taps=std::strcmp(taps_text,"6")==0?6:std::strcmp(taps_text,"8")==0?8:12;
    std::string raise_def="RAISE\n#define AO_TAPS "+std::to_string(taps);
    if(fast)raise_def+="\n#define PROBE_Z_CACHE\n#define FAST_RESOLVE";
    if(complex_scene)fixture="#define COMPLEX_SCENE\n"+fixture;
    std::string gather_def="GATHER";
    if(coherent)gather_def+="\n#define COHERENT_GATHER";
    if(probes!=80)gather_def+="\n#define PERF_PROBES "+std::to_string(probes);
    if(fast)gather_def+="\n#define PROBE_Z_CACHE";
    std::string place_def="PLACE";
    if(world)place_def+="\n#define WORLD_CACHE";
    if(coherent)place_def+="\n#define COHERENT_GATHER";
    auto keep=compile(ambient,world?"KEEP\n#define WORLD_CACHE":"KEEP","keep",root), mean=compile(ambient,"KEEP","mean",root),
         place=compile(ambient,place_def.c_str(),"place",root), gather=compile(ambient,gather_def.c_str(),"gather",root),
         raise=compile(ambient,raise_def.c_str(),"raise",root), bound=compile(ambient,world?"BOUND\n#define WORLD_BOUND":"BOUND","bound_light",root),
         depth_pso=compile(fixture,"SCENE_DEPTH","main",root), rad_pso=compile(fixture,"SCENE_RADIANCE","main",root),
         final_pso=compile(fixture,"SCENE_COMPOSITE","main",finish_root);
    ComPtr<ID3D12PipelineState> world_update, world_reflect, compact;
    if(coherent)compact=compile(ambient,"COMPACT_CELLS","compact_cells",root);
    if(world){world_update=compile(ambient,"WORLD_UPDATE","world_update",root);world_reflect=compile(ambient,"WORLD_REFLECT","world_reflect",root);}
    auto uav_buffer=[](UINT64 n){auto d=buffer(n);d.Flags=D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;return d;};
    auto cells=make(dev,D3D12_HEAP_TYPE_DEFAULT,uav_buffer(cb),D3D12_RESOURCE_STATE_COPY_DEST);
    auto points=make(dev,D3D12_HEAP_TYPE_DEFAULT,uav_buffer(pb),D3D12_RESOURCE_STATE_COPY_DEST);
    auto zeros=make(dev,D3D12_HEAP_TYPE_UPLOAD,buffer(cb+pb),D3D12_RESOURCE_STATE_GENERIC_READ);
    void* map=nullptr; check(zeros->Map(0,nullptr,&map),"fixture zero map"); std::memset(map,0,size_t(cb+pb)); zeros->Unmap(0,nullptr);
    auto tex=[&](DXGI_FORMAT fmt,UINT x,UINT y){
        D3D12_RESOURCE_DESC d{};d.Dimension=D3D12_RESOURCE_DIMENSION_TEXTURE2D;d.Width=x;d.Height=y;
        d.DepthOrArraySize=d.MipLevels=1;d.Format=fmt;d.SampleDesc.Count=1;d.Flags=D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
        return make(dev,D3D12_HEAP_TYPE_DEFAULT,d,D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    };
    auto depth=tex(DXGI_FORMAT_R32_FLOAT,w,h), radiance=tex(DXGI_FORMAT_R11G11B10_FLOAT,w,h),
         light=tex(DXGI_FORMAT_R32_UINT,w,h), miss=tex(DXGI_FORMAT_R11G11B10_FLOAT,w/2,h/2),
         actual=tex(DXGI_FORMAT_R32G32B32A32_FLOAT,w,h), truth=tex(DXGI_FORMAT_R32G32B32A32_FLOAT,w,h);
    D3D12_DESCRIPTOR_HEAP_DESC hd{D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,9,D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,0};
    ComPtr<ID3D12DescriptorHeap> heap;check(dev->CreateDescriptorHeap(&hd,IID_PPV_ARGS(&heap)),"fixture heap");
    hd.Flags=D3D12_DESCRIPTOR_HEAP_FLAG_NONE;
    ComPtr<ID3D12DescriptorHeap> clear_heap;check(dev->CreateDescriptorHeap(&hd,IID_PPV_ARGS(&clear_heap)),"fixture clear heap");
    UINT step=dev->GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    auto cpu=[&](UINT n,bool visible=true){auto h=(visible?heap:clear_heap)->GetCPUDescriptorHandleForHeapStart();h.ptr+=UINT64(n)*step;return h;};
    auto gpu=[&](UINT n){auto h=heap->GetGPUDescriptorHandleForHeapStart();h.ptr+=UINT64(n)*step;return h;};
    auto srv=[&](ID3D12Resource* r,UINT n){D3D12_SHADER_RESOURCE_VIEW_DESC d{};d.Format=r->GetDesc().Format;d.ViewDimension=D3D12_SRV_DIMENSION_TEXTURE2D;d.Shader4ComponentMapping=D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;d.Texture2D.MipLevels=1;dev->CreateShaderResourceView(r,&d,cpu(n));};
    auto uav=[&](ID3D12Resource* r,UINT n){D3D12_UNORDERED_ACCESS_VIEW_DESC d{};d.Format=r->GetDesc().Format;d.ViewDimension=D3D12_UAV_DIMENSION_TEXTURE2D;dev->CreateUnorderedAccessView(r,nullptr,&d,cpu(n));dev->CreateUnorderedAccessView(r,nullptr,&d,cpu(n,false));};
    srv(depth.Get(),0);uav(depth.Get(),1);uav(radiance.Get(),2);uav(light.Get(),3);uav(miss.Get(),4);
    srv(light.Get(),5);srv(miss.Get(),6);uav(actual.Get(),7);uav(truth.Get(),8);
    D3D12_COMMAND_QUEUE_DESC qd{};qd.Type=D3D12_COMMAND_LIST_TYPE_DIRECT;
    ComPtr<ID3D12CommandQueue> queue;check(dev->CreateCommandQueue(&qd,IID_PPV_ARGS(&queue)),"fixture queue");
    ComPtr<ID3D12CommandAllocator> alloc;check(dev->CreateCommandAllocator(qd.Type,IID_PPV_ARGS(&alloc)),"fixture allocator");
    ComPtr<ID3D12GraphicsCommandList> list;check(dev->CreateCommandList(0,qd.Type,alloc.Get(),nullptr,IID_PPV_ARGS(&list)),"fixture list");
    ComPtr<ID3D12Fence> fence;check(dev->CreateFence(0,D3D12_FENCE_FLAG_NONE,IID_PPV_ARGS(&fence)),"fixture fence");
    HANDLE evt=CreateEvent(nullptr,FALSE,FALSE,nullptr);if(!evt)throw std::runtime_error("fixture event");
    UINT64 serial=0,freq=0;check(queue->GetTimestampFrequency(&freq),"fixture timestamp frequency");
    auto execute=[&](){check(list->Close(),"fixture close");ID3D12CommandList* ls[]={list.Get()};queue->ExecuteCommandLists(1,ls);check(queue->Signal(fence.Get(),++serial),"fixture signal");check(fence->SetEventOnCompletion(serial,evt),"fixture fence event");if(WaitForSingleObject(evt,120000)!=WAIT_OBJECT_0)throw std::runtime_error("fixture timeout");};
    auto trans=[&](ID3D12Resource* r,D3D12_RESOURCE_STATES x,D3D12_RESOURCE_STATES y){D3D12_RESOURCE_BARRIER b{};b.Type=D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;b.Transition={r,D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,x,y};list->ResourceBarrier(1,&b);};
    auto barrier=[&](){D3D12_RESOURCE_BARRIER b{};b.Type=D3D12_RESOURCE_BARRIER_TYPE_UAV;list->ResourceBarrier(1,&b);};
    const auto U=D3D12_RESOURCE_STATE_UNORDERED_ACCESS,S=D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,C=D3D12_RESOURCE_STATE_COPY_SOURCE;
    list->CopyBufferRegion(cells.Get(),0,zeros.Get(),0,cb);list->CopyBufferRegion(points.Get(),0,zeros.Get(),cb,pb);
    trans(cells.Get(),D3D12_RESOURCE_STATE_COPY_DEST,U);trans(points.Get(),D3D12_RESOURCE_STATE_COPY_DEST,U);execute();
    D3D12_QUERY_HEAP_DESC qh{D3D12_QUERY_HEAP_TYPE_TIMESTAMP,7,0};ComPtr<ID3D12QueryHeap> queries;check(dev->CreateQueryHeap(&qh,IID_PPV_ARGS(&queries)),"fixture queries");
    auto times=make(dev,D3D12_HEAP_TYPE_READBACK,buffer(7*8),D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT fp{};UINT64 image_bytes=0;auto desc=actual->GetDesc();dev->GetCopyableFootprints(&desc,0,1,0,&fp,nullptr,nullptr,&image_bytes);
    image_bytes=(image_bytes+511)&~UINT64(511);
    auto images=make(dev,D3D12_HEAP_TYPE_READBACK,buffer(image_bytes*2),D3D12_RESOURCE_STATE_COPY_DEST);
    auto packed_read=make(dev,D3D12_HEAP_TYPE_READBACK,buffer(32),D3D12_RESOURCE_STATE_COPY_DEST);
    auto copy=[&](ID3D12Resource* r,UINT64 offset){trans(r,U,C);D3D12_TEXTURE_COPY_LOCATION src{},dst{};src.pResource=r;src.Type=D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX;dst.pResource=images.Get();dst.Type=D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT;dst.PlacedFootprint=fp;dst.PlacedFootprint.Offset=offset;list->CopyTextureRegion(&dst,0,0,0,&src,nullptr);trans(r,C,U);};
    std::ofstream csv(std::string(output)+".csv");if(!csv)throw std::runtime_error("fixture csv");
    bool raw_images=GetEnvironmentVariableA("LARP_FIXTURE_METRICS_ONLY",nullptr,0)==0;
    std::ofstream actual_raw, truth_raw;
    if(raw_images) {
        actual_raw.open(std::string(output)+".actual.bin",std::ios::binary);
        truth_raw.open(std::string(output)+".truth.bin",std::ios::binary);
        if(!actual_raw||!truth_raw)throw std::runtime_error("fixture raw output");
    }
    csv<<"frame,pitch,source_visible,wall_ms,gpu_ms,scene_ms,keep_ms,gather_ms,raise_ms,miss_ms,composite_ms,ideal_red,actual_red,red_rmse,rgb_rmse,gather_cells,probe_count\n";
    for(UINT i=0;i<32;++i) {
        float angle=i<8?-10.f:i<20?-10.f-(i-7)*2.8f:-43.6f+(i-19)*2.8f;
        float yaw=20.f*3.14159265358979323846f/180.f,si=std::sin(yaw),co=std::cos(yaw);
        float pitch=angle*3.14159265358979323846f/180.f,sp=std::sin(pitch),cp=std::cos(pitch);
        UINT words[40]{};auto f=[&](UINT n,float v){std::memcpy(words+n,&v,4);};
        f(0,.72f);f(2,1.f);f(3,.6f);f(4,.1f);f(5,.45f);words[6]=w;words[7]=h;f(8,.04f);f(9,4.f);f(13,1.f);
        words[15]=i+1+(GetEnvironmentVariableA("LARP_FIXTURE_CUT",nullptr,0)!=0 && i>=17?5:0);words[17]=1;f(18,.1f);f(19,.45f);f(20,co);f(22,-si);f(24,-si*sp);f(25,cp);f(26,-co*sp);f(28,si*cp);f(29,sp);f(30,co*cp);f(33,1.5f);f(35,1);f(36,1000);f(37,float(w)/h);words[38]=1;words[39]=i*100;
        auto start=std::chrono::steady_clock::now();
        check(alloc->Reset(),"fixture reset allocator");check(list->Reset(alloc.Get(),nullptr),"fixture reset list");ID3D12DescriptorHeap* hs[]={heap.Get()};list->SetDescriptorHeaps(1,hs);
        list->SetComputeRootSignature(root.Get());list->SetComputeRoot32BitConstants(0,40,words,0);
        list->SetComputeRootUnorderedAccessView(3,cells->GetGPUVirtualAddress());list->SetComputeRootUnorderedAccessView(4,points->GetGPUVirtualAddress());list->SetComputeRootDescriptorTable(1,gpu(0));
        auto mark=[&](UINT n){list->EndQuery(queries.Get(),D3D12_QUERY_TYPE_TIMESTAMP,n);};
        auto run=[&](ID3D12PipelineState* p,UINT target,UINT x,UINT y){list->SetComputeRootDescriptorTable(2,gpu(target));list->SetPipelineState(p);list->Dispatch(x,y,1);barrier();};
        auto dx=(w+7)/8,dy=(h+7)/8;
        mark(0);run(depth_pso.Get(),1,dx,dy);trans(depth.Get(),U,S);run(rad_pso.Get(),2,dx,dy);mark(1);
        run(keep.Get(),2,8,9);run(mean.Get(),2,1,1);if(world)run(world_update.Get(),2,1,1);mark(2);
        run(place.Get(),3,8,9);if(world)run(world_update.Get(),3,1,1);if(coherent)run(compact.Get(),3,1,1);run(gather.Get(),3,(probes+15)/16,(probes*9/16+7)/8);mark(3);
        UINT clear[4]{};list->ClearUnorderedAccessViewUint(gpu(3),cpu(3,false),light.Get(),clear,0,nullptr);barrier();
        run(raise.Get(),3,dx,dy);mark(4);
        f(0,.75f);list->SetComputeRoot32BitConstants(0,40,words,0);if(world)run(world_reflect.Get(),4,10,6);run(bound.Get(),4,(w/2+7)/8,(h/2+7)/8);mark(5);
        trans(light.Get(),U,S);trans(miss.Get(),U,S);
        list->SetComputeRootSignature(finish_root.Get());list->SetComputeRoot32BitConstants(0,40,words,0);list->SetComputeRootDescriptorTable(1,gpu(5));list->SetComputeRootDescriptorTable(2,gpu(7));list->SetPipelineState(final_pso.Get());list->Dispatch(dx,dy,1);barrier();mark(6);
        list->ResolveQueryData(queries.Get(),D3D12_QUERY_TYPE_TIMESTAMP,0,7,times.Get(),0);
        trans(depth.Get(),S,U);trans(light.Get(),S,U);trans(miss.Get(),S,U);execute();
        double wall=std::chrono::duration<double,std::milli>(std::chrono::steady_clock::now()-start).count();
        check(times->Map(0,nullptr,&map),"fixture timestamps");auto t=static_cast<UINT64*>(map);double ms[6];for(UINT j=0;j<6;++j){if(t[j+1]<t[j])throw std::runtime_error("fixture timestamp order");ms[j]=(t[j+1]-t[j])*1000.0/freq;}double total=(t[6]-t[0])*1000.0/freq;times->Unmap(0,nullptr);
        check(alloc->Reset(),"fixture readback allocator");check(list->Reset(alloc.Get(),nullptr),"fixture readback list");copy(actual.Get(),0);copy(truth.Get(),image_bytes);
        if(coherent){trans(cells.Get(),U,C);list->CopyBufferRegion(packed_read.Get(),0,cells.Get(),UINT64(packed_count)*16,16);trans(cells.Get(),C,U);}
        trans(points.Get(),U,C);list->CopyBufferRegion(packed_read.Get(),16,points.Get(),UINT64(160*90*3)*16,16);trans(points.Get(),C,U);
        execute();
        check(packed_read->Map(0,nullptr,&map),"fixture grid");auto grid=static_cast<float*>(map)+4;
        if(grid[0]!=1||grid[1]!=float(probes)||grid[2]!=float(probes*9/16))throw std::runtime_error("fixture probe grid mismatch");
        packed_read->Unmap(0,nullptr);
        float gather_cells=2304;
        if(coherent){check(packed_read->Map(0,nullptr,&map),"fixture packed count");gather_cells=*static_cast<float*>(map);packed_read->Unmap(0,nullptr);if(!(gather_cells>=576&&gather_cells<=2304))throw std::runtime_error("fixture packed count bounds");}
        check(images->Map(0,nullptr,&map),"fixture image map");double ideal=0,got=0,red_err=0,rgb_err=0;UINT samples=0;
        for(UINT y=0;y<h;++y){
            if(raw_images) {
                actual_raw.write(static_cast<const char*>(map)+y*fp.Footprint.RowPitch,w*16);
                truth_raw.write(static_cast<const char*>(map)+image_bytes+y*fp.Footprint.RowPitch,w*16);
            }
            for(UINT x=0;x<w;++x){
            auto p=reinterpret_cast<const float*>(static_cast<const char*>(map)+y*fp.Footprint.RowPitch+x*16);
            auto q=reinterpret_cast<const float*>(static_cast<const char*>(map)+image_bytes+y*fp.Footprint.RowPitch+x*16);
            for(UINT c=0;c<4;++c)if(!std::isfinite(p[c])||!std::isfinite(q[c]))throw std::runtime_error("fixture nonfinite pixel");
            if(q[3]>.03f){ideal+=q[3];got+=p[3];red_err+=(p[3]-q[3])*(p[3]-q[3]);++samples;}
            for(UINT c=0;c<3;++c)rgb_err+=(p[c]-q[c])*(p[c]-q[c]);
        }
        }
        images->Unmap(0,nullptr);
        if(!samples)throw std::runtime_error("fixture reference highlight missing");
        float z=(3*si+5*co)*cp-.7f*sp;
        bool visible=z>0 && std::abs((3*co-5*si)/(z*.45f*w/h))<1 && std::abs((-(3*si+5*co)*sp-.7f*cp)/(z*.45f))<1;
        csv<<i<<','<<angle<<','<<int(visible)<<','<<wall<<','<<total;
        for(double x:ms)csv<<','<<x;
        csv<<','<<ideal/samples<<','<<got/samples<<','<<std::sqrt(red_err/samples)<<','<<std::sqrt(rgb_err/(3.0*w*h))<<','<<gather_cells<<','<<probes*(probes*9/16)<<'\n';
    }
    CloseHandle(evt);
    for(UINT64 i=0;i<info->GetNumStoredMessages();++i){SIZE_T n=0;info->GetMessage(i,nullptr,&n);std::vector<char> buf(n);auto msg=reinterpret_cast<D3D12_MESSAGE*>(buf.data());info->GetMessage(i,msg,&n);if(msg->Severity==D3D12_MESSAGE_SEVERITY_ERROR||msg->Severity==D3D12_MESSAGE_SEVERITY_CORRUPTION){std::fprintf(stderr,"%s\n",msg->pDescription);return 1;}}
    return 0;
}
