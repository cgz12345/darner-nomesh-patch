use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::sync::atomic::{AtomicBool, Ordering::{Acquire, Release}};

type Job = Box<dyn FnOnce() + Send>;
const MAX_QUEUED: usize = 8;

fn sender() -> &'static mpsc::SyncSender<Job> {
    static SENDER: OnceLock<mpsc::SyncSender<Job>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Job>(MAX_QUEUED);
        let rx = Arc::new(Mutex::new(rx));
        let workers = std::thread::available_parallelism().map_or(1, |n| (n.get() / 4).clamp(1, 2));
        for i in 0..workers {
            let rx = rx.clone();
            let _ = std::thread::Builder::new().name(format!("larp-close-{i}")).spawn(move || {
                loop {
                    let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    match job {
                        Ok(run) => run(),
                        Err(_) => break,
                    }
                }
            });
        }
        tx
    })
}

#[derive(Default)]
pub(super) struct DeferredClose {
    pending: AtomicBool,
    ticket: Mutex<Option<mpsc::Receiver<i32>>>,
}

impl DeferredClose {
    pub(super) fn start(&self, run: impl FnOnce() -> i32 + Send + 'static) {
        let mut slot = self.ticket.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!self.pending.load(Acquire));
        let (tx, rx) = mpsc::sync_channel(1);
        let job: Job = Box::new(move || { let _ = tx.send(run()); });
        *slot = Some(rx);
        self.pending.store(true, Release);
        match sender().try_send(job) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(job) | mpsc::TrySendError::Disconnected(job)) => job(),
        }
    }

    pub(super) fn finish(&self, done: impl FnOnce(Result<i32, mpsc::RecvError>)) {
        if !self.pending.load(Acquire) { return; }
        let mut slot = self.ticket.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rx) = slot.take() {
            done(rx.recv());
            self.pending.store(false, Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    #[test]
    fn completion_is_joined_once_before_reuse() {
        let d = DeferredClose::default();
        let run = Arc::new(AtomicUsize::new(0));
        let called = AtomicUsize::new(0);
        let (release, gate) = mpsc::channel();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            release.send(()).unwrap();
        });
        let r = run.clone();
        d.start(move || { gate.recv().unwrap(); r.fetch_add(1, SeqCst); 37 });
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| d.finish(|result| {
                    assert_eq!(result.unwrap(), 37);
                    assert_eq!(run.load(SeqCst), 1);
                    called.fetch_add(1, SeqCst);
                }));
            }
        });
        releaser.join().unwrap();
        assert_eq!(called.load(SeqCst), 1);
        d.start(|| 91);
        d.finish(|r| assert_eq!(r.unwrap(), 91));
    }

    #[test]
    fn bounded_queue_preserves_every_job() {
        let jobs: Vec<_> = (0..64).map(|_| DeferredClose::default()).collect();
        let count = Arc::new(AtomicUsize::new(0));
        for (i, d) in jobs.iter().enumerate() {
            let c = count.clone();
            d.start(move || { c.fetch_add(1, SeqCst); i as i32 });
        }
        for (i, d) in jobs.iter().enumerate() {
            d.finish(|r| assert_eq!(r.unwrap(), i as i32));
        }
        assert_eq!(count.load(SeqCst), jobs.len());
    }
}

#[cfg(all(test, windows))]
#[test]
fn deferred_close_warp_readback_matches_sync() {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::core::Interface;
    unsafe {
        let mut debug: Option<ID3D12Debug> = None;
        if D3D12GetDebugInterface(&mut debug).is_ok() {
            if let Some(debug) = debug { debug.EnableDebugLayer(); }
        }
        let adapter: IDXGIAdapter = CreateDXGIFactory1::<IDXGIFactory4>().unwrap().EnumWarpAdapter().unwrap();
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
        let device = device.unwrap();
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default()
        }).unwrap();
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: 256, Height: 1,
            DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default()
        };
        let make = |heap_type, state| {
            let heap = D3D12_HEAP_PROPERTIES { Type: heap_type, CreationNodeMask: 1, VisibleNodeMask: 1, ..Default::default() };
            let mut resource: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut resource).unwrap();
            resource.unwrap()
        };
        let upload = make(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
        let mut p = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut p)).unwrap();
        for i in 0..256usize { p.cast::<u8>().add(i).write((i ^ 0x5a) as u8); }
        upload.Unmap(0, None);
        let mut kept = Vec::new();
        for asynchronous in [false, true, true, true] {
            let back = make(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            list.CopyBufferRegion(&back, 0, &upload, 0, 256);
            let pending = DeferredClose::default();
            if asynchronous {
                let clone = list.clone();
                pending.start(move || clone.Close().map_or_else(|e| e.code().0, |_| 0));
            } else {
                list.Close().unwrap();
            }
            kept.push((alloc, list, back, pending));
        }
        let mut commands = Vec::new();
        for (_, list, _, pending) in &kept {
            pending.finish(|r| windows::core::HRESULT(r.unwrap()).ok().unwrap());
            commands.push(Some(list.cast::<ID3D12CommandList>().unwrap()));
        }
        queue.ExecuteCommandLists(&commands);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while fence.GetCompletedValue() < 1 {
            device.GetDeviceRemovedReason().unwrap();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        device.GetDeviceRemovedReason().unwrap();
        for (_, _, back, _) in &kept {
            let mut p = std::ptr::null_mut();
            back.Map(0, None, Some(&mut p)).unwrap();
            let bytes = std::slice::from_raw_parts(p.cast::<u8>(), 256);
            assert!(bytes.iter().enumerate().all(|(i,&v)| v == (i ^ 0x5a) as u8));
            back.Unmap(0, None);
        }
        if let Ok(info) = device.cast::<ID3D12InfoQueue>() {
            for i in 0..info.GetNumStoredMessages() {
                let mut size = 0;
                if info.GetMessage(i, None, &mut size).is_err() || size == 0 { continue; }
                let mut storage = vec![0u64; size.div_ceil(8)];
                let message = storage.as_mut_ptr().cast::<D3D12_MESSAGE>();
                info.GetMessage(i, Some(message), &mut size).unwrap();
                assert!(!matches!((*message).Severity, D3D12_MESSAGE_SEVERITY_ERROR | D3D12_MESSAGE_SEVERITY_CORRUPTION));
            }
        }
    }
}
