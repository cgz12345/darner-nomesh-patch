use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::{Global, Texture, LAYOUT_UNDEFINED};
use crate::askwhy::Who;

static ENABLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn enable() {
    ENABLED.store(true, Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Relaxed)
}

pub(crate) fn state(layout: u32, flags: u32) -> D3D12_RESOURCE_STATES {
    let read = 0xc0 | 0x800;
    let depth = if flags & 2 != 0 { 0x20 } else { 0 };
    let bits = match layout {
        0 | 18 | 24 | 30 | 31 | LAYOUT_UNDEFINED => 0,
        1 | 19 | 25 => read | depth,
        2 => 0x4,
        3 | 20 | 26 => 0x8,
        4 => 0x10,
        5 => 0x20,
        6 | 21 | 27 => read,
        7 | 22 | 28 => 0x800,
        8 | 23 | 29 => 0x400,
        9 => 0x2000,
        10 => 0x1000,
        11 => 0x100_0000,
        _ => crate::host::fail(format_args!("legacy barriers: unsupported texture layout {layout}")),
    };
    D3D12_RESOURCE_STATES(crate::host::legal_for(flags, bits) as i32)
}

fn subresources(sub: [u32; 6], [mips, slices, planes]: [u32; 3]) -> Vec<u32> {
    if sub[1] == 0 {
        if sub[0] == u32::MAX || sub[0] < mips.saturating_mul(slices).saturating_mul(planes) {
            return vec![sub[0]];
        }
        return Vec::new();
    }
    let mut indices = Vec::new();
    for plane in sub[4]..sub[4].saturating_add(sub[5]).min(planes) {
        for slice in sub[2]..sub[2].saturating_add(sub[3]).min(slices) {
            for mip in sub[0]..sub[0].saturating_add(sub[1]).min(mips) {
                indices.push(mip + slice * mips + plane * mips * slices);
            }
        }
    }
    indices
}

fn uav() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: ManuallyDrop::new(None) }),
        },
    }
}

fn alias(resource: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                pResourceBefore: ManuallyDrop::new(None),
                pResourceAfter: unsafe { std::mem::transmute_copy(resource) },
            }),
        },
    }
}

fn transition(resource: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES, sub: u32) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: sub,
                StateBefore: from,
                StateAfter: to,
            }),
        },
    }
}

pub(super) fn record(list: &ID3D12GraphicsCommandList, globals: &[Global], textures: &[Texture]) {
    if !globals.is_empty() {
        unsafe { list.ResourceBarrier(&[uav()]); }
    }
    for t in textures {
        let Some(resource) = (unsafe { ID3D12Resource::from_raw_borrowed(&t.resource) }) else { continue };
        let desc = unsafe { resource.GetDesc() };
        let from = state(t.layout[0], desc.Flags.0 as u32);
        let to = state(t.layout[1], desc.Flags.0 as u32);
        if t.layout[0] == LAYOUT_UNDEFINED || t.flags & 1 != 0 {
            unsafe { list.ResourceBarrier(&[alias(resource)]); }
        }
        if from != to {
            let indices = if t.sub[0] == u32::MAX && t.sub[1] == 0 {
                vec![u32::MAX]
            } else {
                subresources(t.sub, crate::resource::shape_of(resource, &desc))
            };
            let barriers: Vec<_> = indices.into_iter().map(|sub| transition(resource, from, to, sub)).collect();
            if !barriers.is_empty() {
                unsafe { list.ResourceBarrier(&barriers); }
            }
        } else if from == D3D12_RESOURCE_STATE_UNORDERED_ACCESS {
            unsafe { list.ResourceBarrier(&[uav()]); }
        }
    }
}

#[derive(Default)]
pub(crate) struct Buffers {
    states: HashMap<usize, (ID3D12Resource, Option<D3D12_RESOURCE_STATES>)>,
}

fn buffer_state(who: Who) -> D3D12_RESOURCE_STATES {
    match who {
        Who::RootUav | Who::TableUav => D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        Who::CopyDest => D3D12_RESOURCE_STATE_COPY_DEST,
        _ => D3D12_RESOURCE_STATE_GENERIC_READ,
    }
}

impl Buffers {
    pub(crate) fn clear(&mut self) {
        self.states.clear();
    }

    pub(crate) fn use_buffer(&mut self, list: &ID3D12GraphicsCommandList, buffer: &ID3D12Resource, who: Who) {
        let (_, stored) = self.states.entry(buffer.as_raw() as usize).or_insert_with(|| {
            let mut heap = D3D12_HEAP_PROPERTIES::default();
            let desc = unsafe { buffer.GetDesc() };
            let ok = unsafe { buffer.GetHeapProperties(Some(&mut heap), None) }.is_ok();
            let track = ok && heap.Type == D3D12_HEAP_TYPE_DEFAULT &&
                desc.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0;
            (buffer.clone(), track.then_some(D3D12_RESOURCE_STATE_COMMON))
        });
        let Some(old) = *stored else { return };
        let next = buffer_state(who);
        if old != next {
            unsafe { list.ResourceBarrier(&[crate::host::transition(buffer, old, next)]); }
            *stored = Some(next);
        }
    }

    pub(crate) fn finish(&mut self, list: &ID3D12GraphicsCommandList) {
        let barriers: Vec<_> = self.states.drain().filter_map(|(_, (buffer, old))| {
            let old = old?;
            if old == D3D12_RESOURCE_STATE_COMMON { return None; }
            Some((buffer, old))
        }).collect();
        let transitions: Vec<_> = barriers.iter().map(|(buffer, old)| {
            crate::host::transition(buffer, *old, D3D12_RESOURCE_STATE_COMMON)
        }).collect();
        if !transitions.is_empty() {
            unsafe { list.ResourceBarrier(&transitions); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_warp_copy_and_texture_transitions() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        unsafe {
            let mut debug: Option<ID3D12Debug> = None;
            if D3D12GetDebugInterface(&mut debug).is_ok() {
                if let Some(debug) = debug { debug.EnableDebugLayer(); }
            }
            let adapter: IDXGIAdapter = CreateDXGIFactory1::<IDXGIFactory4>().unwrap().EnumWarpAdapter().unwrap();
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
            let device = device.unwrap();
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default()
            }).unwrap();
            let make = |desc: &D3D12_RESOURCE_DESC, heap_type, state| {
                let heap = D3D12_HEAP_PROPERTIES { Type: heap_type, CreationNodeMask: 1, VisibleNodeMask: 1, ..Default::default() };
                let mut resource: Option<ID3D12Resource> = None;
                device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut resource).unwrap();
                resource.unwrap()
            };
            let buffer_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: 256, Height: 1,
                DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default()
            };
            let upload = make(&buffer_desc, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
            let back = make(&buffer_desc, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
            let card_desc = D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..buffer_desc };
            let card = make(&card_desc, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON);
            let mut ptr = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut ptr)).unwrap();
            std::ptr::write_bytes(ptr.cast::<u8>(), 0x5a, 256);
            upload.Unmap(0, None);
            let mut tracked = Buffers::default();
            tracked.use_buffer(&list, &card, Who::CopyDest);
            list.CopyBufferRegion(&card, 0, &upload, 0, 256);
            tracked.use_buffer(&list, &card, Who::CopySource);
            list.CopyBufferRegion(&back, 0, &card, 0, 256);
            tracked.finish(&list);
            let texture_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 32, Height: 32, MipLevels: 2,
                DepthOrArraySize: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Format: DXGI_FORMAT_R8G8B8A8_UNORM, ..Default::default()
            };
            let src = make(&texture_desc, D3D12_HEAP_TYPE_DEFAULT, state(0, 0));
            let dst = make(&texture_desc, D3D12_HEAP_TYPE_DEFAULT, state(0, 0));
            let barrier = |resource: &ID3D12Resource, from, to| Texture {
                sync: [1, 1], access: [0, 0], layout: [from, to],
                resource: resource.as_raw(), sub: super::super::WHOLE, flags: 0,
            };
            record(&list, &[super::super::FULL], &[barrier(&src, 0, 7), barrier(&dst, 0, 8)]);
            list.CopyResource(&dst, &src);
            record(&list, &[], &[barrier(&src, 7, 0), barrier(&dst, 8, 1)]);
            record(&list, &[], &[barrier(&dst, 1, 0)]);
            list.Close().unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let cmd: ID3D12CommandList = list.cast().unwrap();
            queue.ExecuteCommandLists(&[Some(cmd)]);
            queue.Signal(&fence, 1).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while fence.GetCompletedValue() < 1 {
                device.GetDeviceRemovedReason().unwrap();
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            device.GetDeviceRemovedReason().unwrap();
            ptr = std::ptr::null_mut();
            back.Map(0, None, Some(&mut ptr)).unwrap();
            assert_eq!(std::slice::from_raw_parts(ptr.cast::<u8>(), 256), &[0x5a; 256]);
            back.Unmap(0, None);
            if let Ok(info) = device.cast::<ID3D12InfoQueue>() {
                for i in 0..info.GetNumStoredMessages() {
                    let mut size = 0;
                    if info.GetMessage(i, None, &mut size).is_err() || size == 0 { continue; }
                    let mut storage = vec![0u64; size.div_ceil(8)];
                    let message = storage.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    info.GetMessage(i, Some(message), &mut size).unwrap();
                    let message = &*message;
                    let body = std::slice::from_raw_parts(message.pDescription, message.DescriptionByteLength);
                    assert!(message.Severity.0 > D3D12_MESSAGE_SEVERITY_ERROR.0, "{}", String::from_utf8_lossy(body));
                }
            }
        }
    }

    #[test]
    fn legacy_layouts_and_ranges() {
        assert_eq!(state(0, 0), D3D12_RESOURCE_STATE_COMMON);
        assert_eq!(state(31, 0), D3D12_RESOURCE_STATE_COMMON);
        assert_eq!(state(u32::MAX, 0), D3D12_RESOURCE_STATE_COMMON);
        assert_eq!(state(2, 1), D3D12_RESOURCE_STATE_RENDER_TARGET);
        assert_eq!(state(20, 4), D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        assert_eq!(state(8, 0), D3D12_RESOURCE_STATE_COPY_DEST);
        assert_eq!(state(22, 0), D3D12_RESOURCE_STATE_COPY_SOURCE);
        assert_eq!(state(19, 2).0, 0x8e0);
        assert_eq!(state(19, 8).0, 0x800);
        assert_eq!(subresources([u32::MAX, 0, 0, 0, 0, 0], [4, 3, 2]), [u32::MAX]);
        assert_eq!(subresources([1, 2, 1, 2, 1, 1], [4, 3, 2]), [17, 18, 21, 22]);
        assert!(subresources([24, 0, 0, 0, 0, 0], [4, 3, 2]).is_empty());
        assert_eq!(buffer_state(Who::RootUav), D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        assert_eq!(buffer_state(Who::CopyDest), D3D12_RESOURCE_STATE_COPY_DEST);
        assert_eq!(buffer_state(Who::Indirect), D3D12_RESOURCE_STATE_GENERIC_READ);
    }
}
