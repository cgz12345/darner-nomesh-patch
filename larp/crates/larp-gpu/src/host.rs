//! The host GPU: one D3D12 device, two queues (`crate::queues`: the title's
//! graphics queue and the layer's own work on one, the title's compute
//! queues on the other), and a window to present on.
//!
//! Submissions are sent ahead and land on a thread of their own ([`late`]);
//! in the timing run every submission is waited for, so CPU and GPU never
//! overlap there.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DisplayConfigGetDeviceInfo,
};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

use crate::askwhy::{Ask, Who};
use crate::hostmem::Pool;
use crate::pipeline::{WindowsIdentity, set_windows_identity};

/// Resource states without the console's own bits (compression hints from
/// bit 25 up), which the host rejects.
pub(crate) fn pc_state(state: u32) -> u32 {
    state & 0x01ff_ffff
}

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    pc_state(state) & !BUFFER_ONLY
}

/// The render target slots of a thread's own view heap ([`Host::rtv`]):
/// as many as a list binds at once.
const TARGET_SLOTS: u32 = D3D12_SIMULTANEOUS_RENDER_TARGET_COUNT;

/// A thread's own host target views ([`Host::rtv`], [`Host::dsv`]):
/// [`TARGET_SLOTS`] render target slots and one depth slot, in heaps made
/// at the thread's first view. A view lives only until the command that
/// names it is recorded (`OMSetRenderTargets` or a `Clear*View`: D3D12
/// copies the descriptors at that call), and only the thread that owns a
/// slot writes it, so no other thread's view can take its place between
/// the making and the recording. Every caller records before it makes
/// another view at the same slot: the targets of a draw take one slot each,
/// by their place; a clear and a layer pass make one view and record it at
/// once. The heaps are released when the thread ends; the host device,
/// static, outlives them.
struct TargetViews {
    rtvs: ID3D12DescriptorHeap,
    dsvs: ID3D12DescriptorHeap,
}

thread_local! {
    static TARGET_VIEWS: std::cell::OnceCell<TargetViews> = const { std::cell::OnceCell::new() };
}

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    /// The host queues, by `crate::queues::GRAPHICS` and `COMPUTE`.
    queues: [ID3D12CommandQueue; 2],
    /// Each queue's fence, signalled behind what goes to it.
    fences: [ID3D12Fence; 2],
    /// The last value signalled on each queue's fence, behind the
    /// submission lock.
    submitted: Mutex<[u64; 2]>,
    /// The same values once their signals are on the queues, for threads
    /// that do not hold the submission lock (the relay's fetch).
    signalled: [std::sync::atomic::AtomicU64; 2],
    mesh_emu_fence: [std::sync::atomic::AtomicU64; 2],
    ambient_fence: [std::sync::atomic::AtomicU64; 2],
    /// Per queue, the value of the other queue's fence it was told to wait
    /// for last ([`Host::order`]); held while a wait is put on a queue, so
    /// that what any thread sends after it is behind it.
    waited: Mutex<[u64; 2]>,
    /// Per host queue, the other queue's fence value the title's waits put
    /// its work behind, the highest so far ([`Host::title_ordered`]).
    ordered: [std::sync::atomic::AtomicU64; 2],
    /// A send of the layer's went to the graphics queue in the submission
    /// being prepared ([`Host::graphics_send`], [`Host::sends_signal`]).
    sends_made: std::sync::atomic::AtomicBool,
    /// The graphics queue's fence value signalled behind the layer's last
    /// sends ([`Host::sends_signal`]).
    sends_at: std::sync::atomic::AtomicU64,
    /// The copy queue: copies from upload memory into buffers in the
    /// card's memory, run beside the host queues ([`Host::copy_send`]); its
    /// fence, signalled behind each send.
    copy_queue: ID3D12CommandQueue,
    copy_fence: ID3D12Fence,
    /// The last value signalled on `copy_fence` (sent under the submission
    /// lock).
    copy_sent: std::sync::atomic::AtomicU64,
    /// Per host queue, the value of `copy_fence` it was told to wait for
    /// last, or found reached ([`Host::behind_copies`]).
    copy_waited: Mutex<[u64; 2]>,
    /// Signalled on the graphics queue behind each send that maps chunks
    /// of the pieces' buffers ([`Host::geometry_tiles_sent`]): the last
    /// value signalled, and the value the copy queue was told to wait for
    /// last ([`Host::copies_behind_tiles`]). Both under the submission lock.
    tiles_fence: ID3D12Fence,
    tiles_sent: std::sync::atomic::AtomicU64,
    tiles_waited: std::sync::atomic::AtomicU64,
    /// Waited on under the submission lock, for `fences[GRAPHICS]`.
    event: HANDLE,
    /// The size of a render target descriptor, for the slots of the
    /// threads' own view heaps ([`TargetViews`]; the depth heap has one).
    rtv_size: u32,
    /// With `LARP_D3D12_DEBUG` on: the debug layer's messages.
    messages: Option<ID3D12InfoQueue>,
    presenter: Mutex<Option<Presenter>>,
    /// Per-host-queue stack of open PIX `BeginEvent` scopes tagged by
    /// originating title queue owner ID (`GRAPHICS` / `COMPUTE`).
    pix_queue_events: [Mutex<crate::pix::QueueEventStack>; 2],
    /// The adapter the device is on, for its memory budget
    /// ([`Host::video_memory`]); `None` if the system does not name it.
    adapter: Option<IDXGIAdapter3>,
}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

/// Host objects the title let go of while a submission may still use them
/// (a texture its descriptors name, a descriptor slot's old resource), by
/// the submission count they wait for. The title's descriptor writes and
/// releases reach the host at once, from its own threads, while the host
/// runs a submission: freeing there is a GPU page fault on the freed
/// texture (a device hang).
static RETIRED: Mutex<Vec<(u64, Retired)>> = Mutex::new(Vec::new());
/// Count of objects currently stored in [`RETIRED`] and [`RETIRED_RELEASE`],
/// updated under their mutexes so [`retired_waiting`] can return `0` lock-free
/// when truly idle.
static RETIRED_QUEUED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Submissions started and finished (waited for).
static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Packed pre-[`STARTED`] registration and idle retire-gate state:
/// - bits `0..40` (`& REG_TOKEN_MASK`): monotonic submit registration token issued atomically
///   with the active pre-[`STARTED`] submitter count increment on [`enter_submit_guard`] entry;
/// - bits `40..52` (`& REG_COUNT_MASK`, `>> REG_SHIFT`): count of [`Host::submit`] /
///   [`Host::execute_own`] calls currently between [`enter_submit_guard`] entry and post-stamp
///   completion;
/// - bits `52..64` (`& RETIRE_GATE_MASK`, `>> RETIRE_GATE_SHIFT`): re-entrant idle retire-gate
///   depth held across inline `drop(object)` in [`retire`] and [`retire_release`] (re-entrant so
///   completion drops such as `rt::Remake::drop` that recursively call [`retire`] stay lock-free
///   without self-deadlocking while keeping new submitters blocked until the outermost idle drop
///   finishes).
static REGISTERING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const REG_SHIFT: u32 = 40;
const REG_ONE: u64 = 1u64 << REG_SHIFT;
const REG_TOKEN_MASK: u64 = (1u64 << REG_SHIFT) - 1;
const REG_COUNT_MAX: u64 = (1u64 << 12) - 1;
const REG_COUNT_MASK: u64 = REG_COUNT_MAX << REG_SHIFT;
const RETIRE_GATE_SHIFT: u32 = 52;
const RETIRE_GATE_ONE: u64 = 1u64 << RETIRE_GATE_SHIFT;
const RETIRE_GATE_MAX: u64 = (1u64 << 12) - 1;
const RETIRE_GATE_MASK: u64 = RETIRE_GATE_MAX << RETIRE_GATE_SHIFT;
const _: () = {
    assert!((REG_TOKEN_MASK & REG_COUNT_MASK) == 0);
    assert!((REG_TOKEN_MASK & RETIRE_GATE_MASK) == 0);
    assert!((REG_COUNT_MASK & RETIRE_GATE_MASK) == 0);
    assert!((REG_TOKEN_MASK | REG_COUNT_MASK | RETIRE_GATE_MASK) == u64::MAX);
};

#[inline]
const fn reg_count(raw: u64) -> u64 {
    (raw & REG_COUNT_MASK) >> REG_SHIFT
}

#[inline]
const fn retire_gate_count(raw: u64) -> u64 {
    (raw & RETIRE_GATE_MASK) >> RETIRE_GATE_SHIFT
}

#[cfg(test)]
#[inline]
fn registering_count() -> usize {
    reg_count(REGISTERING.load(Ordering::SeqCst)) as usize
}

#[cfg(test)]
#[inline]
fn retire_gate_depth() -> usize {
    retire_gate_count(REGISTERING.load(Ordering::SeqCst)) as usize
}

/// Panic-safe RAII guard holding one unit of [`RETIRE_GATE_ONE`] in [`REGISTERING`]
/// until the inline idle `drop(object)` has finished.
struct IdleRetireGateGuard;

impl Drop for IdleRetireGateGuard {
    fn drop(&mut self) {
        REGISTERING.fetch_sub(RETIRE_GATE_ONE, Ordering::SeqCst);
    }
}

/// Lock-free idle retire gate acquisition.
///
/// Soundness under the `SeqCst` total order:
/// - `compare_exchange` increments `retire_gate_count` only when `reg_count == 0` (and below
///   [`RETIRE_GATE_MAX`]).
/// - Any submitter that exited `reg_count` earlier released [`DisarmRegisteringOnDrop`] strictly
///   after advancing [`STARTED`] in [`ActiveGuard::advance_started`] (or aborted in
///   [`ActiveGuard::drop`] under [`SUBMIT_WINDOW`] without submitting), so its [`STARTED`] update
///   is visible to the post-CAS `STARTED <= FINISHED` check.
/// - While `retire_gate_count > 0`, no new submitter can pass [`enter_submit_guard`]'s gate CAS,
///   so [`STARTED`] cannot advance and no new submission can begin using host resources until
///   [`IdleRetireGateGuard`] drops strictly after `drop(object)` completes.
#[inline]
fn try_enter_idle_retire_gate() -> Option<IdleRetireGateGuard> {
    if STARTED.load(Ordering::SeqCst) > FINISHED.load(Ordering::SeqCst) {
        return None;
    }
    let guard = loop {
        let cur = REGISTERING.load(Ordering::SeqCst);
        if reg_count(cur) != 0 || retire_gate_count(cur) >= RETIRE_GATE_MAX {
            return None;
        }
        #[cfg(test)]
        run_retire_after_zero_reg_hook();
        if REGISTERING
            .compare_exchange(cur, cur + RETIRE_GATE_ONE, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            break IdleRetireGateGuard;
        }
        std::hint::spin_loop();
    };
    if STARTED.load(Ordering::SeqCst) <= FINISHED.load(Ordering::SeqCst) {
        Some(guard)
    } else {
        drop(guard);
        None
    }
}

struct SubmitWindow {
    active: Vec<u64>,
    retired_contiguous: u64,
    retired_out_of_order: Vec<u64>,
    pending_retired: Vec<(u64, Retired)>,
    pending_release: Vec<ReleaseEntry>,
}

impl SubmitWindow {
    const fn new() -> Self {
        Self {
            active: Vec::new(),
            retired_contiguous: 0,
            retired_out_of_order: Vec::new(),
            pending_retired: Vec::new(),
            pending_release: Vec::new(),
        }
    }

    fn complete_token(&mut self, token: u64) {
        if let Some(pos) = self.active.iter().position(|&t| t == token) {
            self.active.swap_remove(pos);
        }
        if token == self.retired_contiguous + 1 {
            self.retired_contiguous = token;
            while let Some(pos) = self
                .retired_out_of_order
                .iter()
                .position(|&t| t == self.retired_contiguous + 1)
            {
                self.retired_out_of_order.swap_remove(pos);
                self.retired_contiguous += 1;
            }
        } else if token > self.retired_contiguous + 1 {
            self.retired_out_of_order.push(token);
        }
    }

    fn drain_ready(&mut self) -> (Vec<Retired>, Vec<ReleaseEntry>) {
        let settled = self.retired_contiguous;
        let ready_retired = if self.pending_retired.is_empty() {
            Vec::new()
        } else {
            let (ready, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_retired)
                .into_iter()
                .partition(|(need, _)| *need <= settled);
            self.pending_retired = keep;
            ready.into_iter().map(|(_, obj)| obj).collect()
        };
        let ready_release = if self.pending_release.is_empty() {
            Vec::new()
        } else {
            let (ready, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_release)
                .into_iter()
                .partition(|(need, ..)| *need <= settled);
            self.pending_release = keep;
            ready
        };
        (ready_retired, ready_release)
    }
}

static SUBMIT_WINDOW: Mutex<SubmitWindow> = Mutex::new(SubmitWindow::new());

struct DisarmRegisteringOnDrop;

impl Drop for DisarmRegisteringOnDrop {
    fn drop(&mut self) {
        REGISTERING.fetch_sub(REG_ONE, Ordering::SeqCst);
    }
}

struct ActiveGuard {
    token: Option<u64>,
}

impl ActiveGuard {
    fn advance_started(mut self) -> u64 {
        let token = self.token.take().expect("active submit guard already consumed");
        let _disarm = DisarmRegisteringOnDrop;
        let (number, ready_retired, ready_release) = {
            let mut win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
            let number = STARTED.fetch_add(1, Ordering::SeqCst) + 1;
            win.complete_token(token);
            let (ready_retired, ready_release) = win.drain_ready();
            (number, ready_retired, ready_release)
        };
        stamp_ready_retirements(number, ready_retired, ready_release);
        number
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        let _disarm = DisarmRegisteringOnDrop;
        let (stamp, ready_retired, ready_release) = {
            let mut win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
            win.complete_token(token);
            let stamp = STARTED.load(Ordering::SeqCst);
            let (ready_retired, ready_release) = win.drain_ready();
            (stamp, ready_retired, ready_release)
        };
        if ready_retired.is_empty() && ready_release.is_empty() {
            return;
        }
        if stamp <= FINISHED.load(Ordering::SeqCst) {
            drop((ready_retired, ready_release));
        } else {
            stamp_ready_retirements(stamp, ready_retired, ready_release);
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardHookStage {
    BlockedOnRetireGate,
    BeforeLock,
    AfterLock,
    AfterActivePush,
}

#[cfg(test)]
thread_local! {
    static ENTER_SUBMIT_GUARD_HOOK: std::cell::Cell<Option<(GuardHookStage, Box<dyn FnOnce()>)>> =
        const { std::cell::Cell::new(None) };
    static RETIRE_ENTRY_HOOK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    static RETIRE_AFTER_ZERO_REG_HOOK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn run_enter_submit_guard_hook(stage: GuardHookStage) {
    ENTER_SUBMIT_GUARD_HOOK.with(|slot| {
        if let Some((wanted, hook)) = slot.take() {
            if wanted == stage {
                hook();
            } else {
                slot.set(Some((wanted, hook)));
            }
        }
    });
}

#[cfg(test)]
fn run_retire_entry_hook() {
    if let Some(hook) = RETIRE_ENTRY_HOOK.with(|slot| slot.take()) {
        hook();
    }
}

#[cfg(test)]
fn run_retire_after_zero_reg_hook() {
    if let Some(hook) = RETIRE_AFTER_ZERO_REG_HOOK.with(|slot| slot.take()) {
        hook();
    }
}

fn enter_submit_guard() -> ActiveGuard {
    let mut spins = 0u32;
    let token = loop {
        let cur = REGISTERING.load(Ordering::SeqCst);
        if retire_gate_count(cur) != 0 || reg_count(cur) >= REG_COUNT_MAX {
            #[cfg(test)]
            if retire_gate_count(cur) != 0 {
                run_enter_submit_guard_hook(GuardHookStage::BlockedOnRetireGate);
            }
            if spins < 64 {
                spins += 1;
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
            continue;
        }
        assert!((cur & REG_TOKEN_MASK) < REG_TOKEN_MASK, "REGISTERING token overflow");
        if REGISTERING
            .compare_exchange(cur, cur + REG_ONE + 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            break (cur & REG_TOKEN_MASK) + 1;
        }
        std::hint::spin_loop();
    };
    let guard = ActiveGuard { token: Some(token) };
    #[cfg(test)]
    run_enter_submit_guard_hook(GuardHookStage::BeforeLock);
    let mut win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(test)]
    run_enter_submit_guard_hook(GuardHookStage::AfterLock);
    win.active.push(token);
    #[cfg(test)]
    run_enter_submit_guard_hook(GuardHookStage::AfterActivePush);
    drop(win);
    guard
}

fn stamp_ready_retirements(
    stamp: u64,
    ready_retired: Vec<Retired>,
    ready_release: Vec<ReleaseEntry>,
) {
    if !ready_retired.is_empty() {
        let drop_now = {
            let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
            if stamp <= FINISHED.load(Ordering::SeqCst) {
                ready_retired
            } else {
                let count = ready_retired.len();
                retired.extend(ready_retired.into_iter().map(|obj| (stamp, obj)));
                RETIRED_QUEUED.fetch_add(count, Ordering::SeqCst);
                Vec::new()
            }
        };
        drop(drop_now);
    }
    if !ready_release.is_empty() {
        let drop_now = {
            let mut retired = RETIRED_RELEASE.lock().unwrap_or_else(|e| e.into_inner());
            if stamp <= FINISHED.load(Ordering::SeqCst) {
                ready_release
            } else {
                let count = ready_release.len();
                retired.extend(ready_release.into_iter().map(|(_, bytes, obj)| (stamp, bytes, obj)));
                RETIRED_QUEUED.fetch_add(count, Ordering::SeqCst);
                Vec::new()
            }
        };
        drop(drop_now);
    }
}

/// Host submissions started so far, and the number up to which they have
/// finished: what is noted at the first is read by no list the card may
/// still run once the second has reached it.
pub(crate) fn submissions() -> (u64, u64) {
    (STARTED.load(Ordering::Acquire), FINISHED.load(Ordering::Acquire))
}

/// A list of ours sent ahead of a submission, open, and the lease of the
/// allocator it records from (`crate::allocators`).
type Small = (crate::allocators::Lease, ID3D12GraphicsCommandList);

/// The graphics queue's lists of the layer's sends ([`Host::small_list`]:
/// readback objects' bytes up to their copies, [`Host::small_send`]; the
/// texture events' uploads; title lists' waits
/// recorded anew), each with the submission it went in, the lease of the
/// allocator it was recorded from and the copies it names, held until that
/// submission has finished ([`FINISHED`]); then the lease goes back and the
/// list is used again.
type SmallList = (
    u64,
    Option<crate::allocators::Lease>,
    ID3D12GraphicsCommandList,
    Vec<std::sync::Arc<crate::shadow::Shadow>>,
);
static SMALL_LISTS: Mutex<Vec<SmallList>> = Mutex::new(Vec::new());

/// The copy queue's lists ([`Host::copy_send`]), each with the submission
/// it went ahead of and the lease of the allocator it was recorded from:
/// given back, and the list used again, once that submission has finished
/// ([`FINISHED`]), which its queue ran behind the list's copies.
type CopyList = (u64, Option<crate::allocators::Lease>, ID3D12GraphicsCommandList);
static COPY_LISTS: Mutex<Vec<CopyList>> = Mutex::new(Vec::new());

/// Keeps `small`, closed and sent ahead of submission `number`, with the
/// copies it names ([`SMALL_LISTS`]).
fn keep_small(number: u64, (lease, list): Small, held: Vec<std::sync::Arc<crate::shadow::Shadow>>) {
    lease.closed();
    SMALL_LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((number, Some(lease), list, held));
}

/// Keeps `copy`, closed and sent ahead of submission `number` on the copy
/// queue ([`COPY_LISTS`]).
fn keep_copy(number: u64, (lease, list): Small) {
    lease.closed();
    COPY_LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((number, Some(lease), list));
}

/// Copies were sent to the copy queue ([`Host::copy_send`]) that its fence
/// is not yet signalled behind: signalled where the next host submission's
/// queue goes behind them ([`Host::behind_copies`]).
static COPIES_UNSIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Since the last frame line: host submissions whose queue was to go behind
/// copies of the copy queue it was not behind yet ([`Host::behind_copies`]),
/// and of them those for which the copy queue had not reached them (a wait
/// was put on the queue).
static COPY_WAITS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Since the last frame line: per [`CopyClass`], the copies the copy queue
/// was sent and their bytes; then its lists (each an `ExecuteCommandLists`
/// call of its own) and its fence signals.
static COPY_COUNTS: [std::sync::atomic::AtomicU64; 2 * COPY_CLASSES + 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2 * COPY_CLASSES + 2];
const COPY_LIST_COUNT: usize = 2 * COPY_CLASSES;
const COPY_SIGNAL_COUNT: usize = 2 * COPY_CLASSES + 1;

/// What a copy on the copy queue carries (for the counts only).
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum CopyClass {
    /// The fed graphics heap (`crate::heapfeed`).
    Heap = 0,
    /// A buffer object's bytes (`crate::bufobj`, `crate::shadow::owned_sends`).
    Object = 1,
    /// A taken buffer's bytes (`crate::wcheap`, `crate::shadow::owned_sends`).
    Taken = 2,
    /// Pieces' bytes (`crate::pieces`, [`Host::pieces_send`]).
    Pieces = 3,
}

/// How many [`CopyClass`]es there are.
const COPY_CLASSES: usize = 4;

/// A copy the copy queue makes ([`Host::copy_send`]): `len` bytes from
/// `offset` of upload buffer `from` to offset `at` of buffer `to` in the
/// card's memory.
pub(crate) struct CopyUp {
    pub(crate) class: CopyClass,
    pub(crate) to: ID3D12Resource,
    pub(crate) from: ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) at: u64,
    pub(crate) len: u64,
}

/// Disjoint ranges `[from, to)` of one buffer by their start, those that
/// touch joined.
/// Borrowed equivalent of [`CopyUp`] so callers can submit without cloning
/// `ID3D12Resource` COM pointers per copy.
pub(crate) struct CopyRef<'a> {
    pub(crate) class: CopyClass,
    pub(crate) to: &'a ID3D12Resource,
    pub(crate) from: &'a ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) at: u64,
    pub(crate) len: u64,
}

#[derive(Default)]
struct Spans(std::collections::BTreeMap<u64, u64>);

impl Spans {
    /// Whether one range holds all of `[from, to)`.
    fn covers(&self, from: u64, to: u64) -> bool {
        self.0.range(..=from).next_back().is_some_and(|(_, &end)| end >= to)
    }

    /// Whether a range shares a byte with `[from, to)`.
    fn meets(&self, from: u64, to: u64) -> bool {
        self.0.range(..to).next_back().is_some_and(|(_, &end)| end > from)
    }

    fn add(&mut self, mut from: u64, mut to: u64, scratch: &mut Vec<u64>) {
        if let Some((&a, &b)) = self.0.range(..=from).next_back()
            && b >= from
        {
            from = a;
            to = to.max(b);
        }
        scratch.clear();
        scratch.extend(self.0.range(from..=to).map(|(&a, _)| a));
        for &a in scratch.iter() {
            if let Some(b) = self.0.remove(&a) {
                to = to.max(b);
            }
        }
        self.0.insert(from, to);
    }
}

mod copy_stream;

/// The copies `copies` in the order they were taken, as the copy
/// queue's runs: indices into `copies`, in order. The same bytes are the
/// same offsets of the same buffer (the destinations are buffers of their
/// own: no two alias). A copy all of whose bytes later copies write is left
/// out (those hold later bytes); a copy that writes a byte an earlier copy
/// of the run writes begins the next run, which the queue runs after it.
fn copy_runs(copies: &[CopyRef<'_>]) -> Vec<Vec<usize>> {
    copy_runs_core(copies.len(), |i| {
        let c = &copies[i];
        (c.to.as_raw() as usize, c.at, c.len)
    })
}

#[derive(Default)]
struct GenSpans {
    gen_id: u32,
    spans: Spans,
}

// Adapted from CNF-Larp (72dadfb). Prove that each destination is written
// in ascending, disjoint spans. Different buffers may be interleaved.
// Bound the scan's per-item work and keep the existing planner for all
// other cases, including empty and overflowing spans.
fn ordered_copies(items: &[(usize, u64, u64, u32)]) -> bool {
    let mut ends = [(0usize, 0u64); 8];
    let mut used = 0;
    for &(id, at, end, _) in items {
        if end <= at || end == u64::MAX {
            return false;
        }
        if let Some((_, last)) = ends[..used].iter_mut().find(|(key, _)| *key == id) {
            if at < *last {
                return false;
            }
            *last = end;
        } else {
            if used == ends.len() {
                return false;
            }
            ends[used] = (id, end);
            used += 1;
        }
    }
    true
}

fn copy_runs_core(n: usize, get: impl Fn(usize) -> (usize, u64, u64)) -> Vec<Vec<usize>> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![vec![0]];
    }
    thread_local! {
        static COPY_RUNS_SCRATCH: std::cell::RefCell<(
            Vec<(usize, u64, u64, u32)>,
            Vec<u8>,
            Spans,
            FastMap<usize, GenSpans>,
            Vec<u64>,
            u32,
        )> = std::cell::RefCell::new((
            Vec::new(),
            Vec::new(),
            Spans::default(),
            FastMap::default(),
            Vec::new(),
            0,
        ));
    }
    COPY_RUNS_SCRATCH.with(|cell| {
        let (items, state, cluster_spans, run_map, scratch, gen_ctr) = &mut *cell.borrow_mut();
        items.clear();
        if items.capacity() < n {
            items.reserve(n - items.capacity());
        }
        let mut any_zero = false;
        for i in 0..n {
            let (to, at, len) = get(i);
            if len == 0 {
                any_zero = true;
            }
            items.push((to, at, at.saturating_add(len), i as u32));
        }
        if n >= 16 && ordered_copies(items) {
            return vec![(0..n).collect()];
        }
        // Sort by (buffer, start offset) so overlapping intervals on the same
        // buffer are contiguous connected components.
        items.sort_unstable_by_key(|&(to, at, _, _)| (to, at));

        // 0 = dropped (covered by later copies), 1 = kept & disjoint, 2 = kept & clustered.
        state.clear();
        state.resize(n, 1);
        let mut any_clustered = false;
        let mut kept_count = n;

        let mut start = 0usize;
        while start < n {
            let to = items[start].0;
            let mut max_end = items[start].2;
            let mut end = start + 1;
            while end < n && items[end].0 == to {
                let cur_at = items[end].1;
                if cur_at < max_end || (any_zero && cur_at <= max_end) {
                    if items[end].2 > max_end {
                        max_end = items[end].2;
                    }
                    end += 1;
                } else {
                    break;
                }
            }
            let clen = end - start;
            if clen == 1 {
                // Singleton: cannot be covered by or conflict with any other copy.
            } else if clen == 2 && !any_zero {
                let mut a = items[start];
                let mut b = items[start + 1];
                if a.3 > b.3 {
                    std::mem::swap(&mut a, &mut b);
                }
                // `a` is earlier than `b`.
                if b.1 <= a.1 && b.2 >= a.2 {
                    state[a.3 as usize] = 0;
                    kept_count -= 1;
                    // `b` is now alone in this component; stays `1` (disjoint).
                } else {
                    state[a.3 as usize] = 2;
                    state[b.3 as usize] = 2;
                    any_clustered = true;
                }
            } else if !any_zero
                && items[start].1 == items[end - 1].1
                && max_end != u64::MAX
                && items[start..end].iter().all(|item| item.2 == max_end)
            {
                // Sorted starts agree at both ends, and every write ends at
                // max_end. Only the last input write survives. The sort is
                // unstable, so take the greatest original index explicitly.
                let mut last = 0;
                for &(_, _, _, idx) in &items[start..end] {
                    state[idx as usize] = 0;
                    last = last.max(idx as usize);
                }
                state[last] = 1;
                kept_count -= clen - 1;
            } else {
                let cluster = &mut items[start..end];
                cluster.sort_unstable_by(|a, b| b.3.cmp(&a.3));
                cluster_spans.0.clear();
                let mut survivors = 0usize;
                let mut last_survivor = 0usize;
                for &(_, at, end_at, idx) in cluster.iter() {
                    if !cluster_spans.covers(at, end_at) {
                        cluster_spans.add(at, end_at, scratch);
                        survivors += 1;
                        last_survivor = idx as usize;
                    } else {
                        state[idx as usize] = 0;
                        kept_count -= 1;
                    }
                }
                if survivors >= 2 {
                    for &(_, _, _, idx) in cluster.iter() {
                        if state[idx as usize] != 0 {
                            state[idx as usize] = 2;
                        }
                    }
                    any_clustered = true;
                } else if survivors == 1 {
                    // Only one copy survived in this component: disjoint in pass 2.
                    state[last_survivor] = 1;
                }
            }
            start = end;
        }

        if kept_count == 0 {
            return Vec::new();
        }
        if !any_clustered {
            let mut only = Vec::with_capacity(kept_count);
            for (i, &st) in state.iter().enumerate() {
                if st != 0 {
                    only.push(i);
                }
            }
            return vec![only];
        }

        // General pass 2: only clustered copies (`state == 2`) touch `run_map`.
        // Generation tagging avoids freeing `BTreeMap`s on every run split.
        *gen_ctr = gen_ctr.wrapping_add(1);
        if *gen_ctr == 0 {
            run_map.clear();
            *gen_ctr = 1;
        }
        let mut cur_gen = *gen_ctr;
        let mut runs: Vec<Vec<usize>> = Vec::new();
        for i in 0..n {
            let st = state[i];
            if st == 0 {
                continue;
            }
            if st == 1 {
                if runs.is_empty() {
                    runs.push(Vec::new());
                }
                runs.last_mut().unwrap().push(i);
                continue;
            }
            let (to, at, len) = get(i);
            let end_at = at + len;
            let conflict = runs.is_empty()
                || run_map
                    .get(&to)
                    .is_some_and(|g| g.gen_id == cur_gen && g.spans.meets(at, end_at));
            if conflict {
                runs.push(Vec::new());
                *gen_ctr = gen_ctr.wrapping_add(1);
                if *gen_ctr == 0 {
                    run_map.clear();
                    *gen_ctr = 1;
                }
                cur_gen = *gen_ctr;
            }
            let entry = run_map.entry(to).or_default();
            if entry.gen_id != cur_gen {
                entry.spans.0.clear();
                entry.gen_id = cur_gen;
            }
            entry.spans.add(at, end_at, scratch);
            runs.last_mut().unwrap().push(i);
        }
        if run_map.capacity().saturating_mul(std::mem::size_of::<(usize, GenSpans)>()) > KEEP_BYTES {
            run_map.clear();
            run_map.shrink_to_fit();
        }
        runs
    })
}

#[cfg(test)]
mod oversized_generation_tests {
    use super::{downscaled, oversized_generation_warning};

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn an_output_larger_than_its_window_names_the_downscale() {
        // #2445: 4K frames in a 1440p window (a 1440p monitor's whole
        // screen, or a 1440p window on a 4K monitor): two thirds each way,
        // 56% more pixels made than shown.
        let (kw, kh, surplus) = downscaled((3840, 2160), (2560, 1440)).unwrap();
        assert!(close(kw, 2.0 / 3.0) && close(kh, 2.0 / 3.0) && close(surplus, 5.0 / 9.0));
        let said = oversized_generation_warning((3840, 2160), (2560, 1440)).unwrap();
        assert!(
            said.starts_with(
                "frame generation is making 3840x2160 frames shown in a 2560x1440 window, which scales them down (to 67% of their width and 67% of their height): 56% of each generated frame's pixels"
            ),
            "{said}"
        );
        assert!(said.contains("LARP_RESOLUTION=2560x1440"), "{said}");
        // 4K in a 1080p window: three quarters.
        assert!(close(
            downscaled((3840, 2160), (1920, 1080)).unwrap().2,
            0.75
        ));
    }

    #[test]
    fn a_stretched_window_scales_down_only_one_axis() {
        // 4K stretched across a 5120x1440 ultrawide client: scaled up across
        // (all its columns' samples shown), two thirds down.
        let (kw, kh, surplus) = downscaled((3840, 2160), (5120, 1440)).unwrap();
        assert!(close(kw, 1.0) && close(kh, 2.0 / 3.0) && close(surplus, 1.0 / 3.0));
        let said = oversized_generation_warning((3840, 2160), (5120, 1440)).unwrap();
        assert!(
            said.contains("(to 100% of their width and 67% of their height): 33%"),
            "{said}"
        );
        // A 5120x1440 output in a 3440x1440 window: across only.
        let (kw, kh, _) = downscaled((5120, 1440), (3440, 1440)).unwrap();
        assert!(close(kw, 3440.0 / 5120.0) && close(kh, 1.0));
    }

    #[test]
    fn an_output_that_fits_its_window_or_an_unknown_size_says_nothing() {
        assert_eq!(downscaled((2560, 1440), (2560, 1440)), None);
        // A 1440p output in a 4K window is scaled up: nothing to say.
        assert_eq!(downscaled((2560, 1440), (3840, 2160)), None);
        assert_eq!(downscaled((3840, 2160), (0, 0)), None);
        assert_eq!(
            oversized_generation_warning((1920, 1080), (2560, 1440)),
            None
        );
    }
}

#[cfg(test)]
mod copy_runs_tests {
    use super::*;

    #[test]
    fn repeated_copy_spans_keep_the_last_input_index() {
        let mut batch = Vec::new();
        for _ in 0..32 {
            batch.extend([(1, 12, 7), (2, 12, 7), (1, 19, 7)]);
        }
        let runs = copy_runs_core(batch.len(), |i| batch[i]);
        assert_eq!(runs, vec![vec![93, 94, 95]]);
        assert_eq!(runs, copy_runs_ref(&batch));

        // A shorter write at the same start, a partial overlap, and
        // an empty span must retain the general planner's semantics.
        for tail in [(1, 12, 5), (1, 18, 3), (1, 19, 0)] {
            batch.push(tail);
            assert_eq!(copy_runs_core(batch.len(), |i| batch[i]), copy_runs_ref(&batch));
            batch.pop();
        }
    }

    fn copy_runs_ref(copies: &[(usize, u64, u64)]) -> Vec<Vec<usize>> {
        if copies.is_empty() {
            return Vec::new();
        }
        if copies.len() == 1 {
            return vec![vec![0]];
        }
        let mut later: std::collections::HashMap<usize, Spans> = std::collections::HashMap::new();
        let mut kept = vec![false; copies.len()];
        let mut scratch = Vec::new();
        for (i, &(to, at, len)) in copies.iter().enumerate().rev() {
            let later = later.entry(to).or_default();
            if !later.covers(at, at + len) {
                kept[i] = true;
                later.add(at, at + len, &mut scratch);
            }
        }
        let mut runs: Vec<Vec<usize>> = Vec::new();
        let mut run: std::collections::HashMap<usize, Spans> = std::collections::HashMap::new();
        for (i, &(to, at, len)) in copies.iter().enumerate().filter(|(i, _)| kept[*i]) {
            if runs.is_empty() || run.get(&to).is_some_and(|s| s.meets(at, at + len)) {
                runs.push(Vec::new());
                run.clear();
            }
            run.entry(to).or_default().add(at, at + len, &mut scratch);
            if let Some(last) = runs.last_mut() {
                last.push(i);
            }
        }
        runs
    }

    #[test]
    fn ordered_copies_preserve_interleaved_destinations_and_reject_ambiguity() {
        let mut batch: Vec<_> = (0..128u64).map(|i| ((i % 8) as usize, i / 8 * 4, 4)).collect();
        let check = |batch: &[(usize, u64, u64)], ordered| {
            let items: Vec<_> = batch.iter().enumerate()
                .map(|(i, &(id, at, len))| (id, at, at.saturating_add(len), i as u32))
                .collect();
            assert_eq!(ordered_copies(&items), ordered);
            assert_eq!(copy_runs_core(batch.len(), |i| batch[i]), copy_runs_ref(batch));
        };
        check(&batch, true);
        for tail in [(0, 63, 4), (0, 0, 4), (8, 64, 4), (0, 64, 0)] {
            batch.push(tail);
            check(&batch, false);
            batch.pop();
        }
        assert!(!ordered_copies(&[(0, u64::MAX - 1, u64::MAX, 0)]));
    }

    #[test]
    fn copy_runs_matches_reference_fuzz() {
        let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next = || -> u64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let fixed: Vec<Vec<(usize, u64, u64)>> = vec![
            vec![],
            vec![(1, 0, 16)],
            vec![(1, 0, 20), (1, 0, 10), (1, 10, 10)],
            vec![(1, 5, 10), (1, 0, 10), (1, 10, 10)],
            vec![(1, 0, 10), (1, 10, 10), (1, 5, 10)],
            vec![(1, 5, 0), (1, 0, 5), (1, 5, 10)],
            vec![(1, 0, 5), (1, 5, 0), (1, 5, 10)],
            vec![(1, 0, 10), (2, 0, 10), (1, 0, 10), (3, 0, 10)],
        ];
        for case in &fixed {
            let expected = copy_runs_ref(case);
            let actual = copy_runs_core(case.len(), |i| case[i]);
            assert_eq!(actual, expected, "fixed case failed: {case:?}");
        }
        for _ in 0..2000 {
            let n = (next() % 40) as usize;
            let bufs = 1 + (next() % 5) as usize;
            let max_off = 1 + (next() % 64);
            let mut case = Vec::with_capacity(n);
            for _ in 0..n {
                let to = 1 + (next() as usize % bufs);
                let at = next() % max_off;
                let len = if next() % 20 == 0 { 0 } else { 1 + (next() % 16) };
                case.push((to, at, len));
            }
            let expected = copy_runs_ref(&case);
            let actual = copy_runs_core(case.len(), |i| case[i]);
            assert_eq!(actual, expected, "fuzz case failed: {case:?}");
        }
    }
}

/// The report's line of the copy queue, per frame: copies and
/// megabytes by [`CopyClass`], lists and fence signals, and the host
/// submissions put behind it ([`Host::behind_copies`]) with those it had
/// not reached. Said only when there is something to say.
pub(crate) fn copy_line(frames: f64) {
    let c: [u64; 2 * COPY_CLASSES + 2] = std::array::from_fn(|i| COPY_COUNTS[i].swap(0, Ordering::Relaxed));
    let waits = COPY_WAITS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    if c.iter().all(|&v| v == 0) && waits == [0, 0] {
        return;
    }
    let n = |v: u64| v as f64 / frames;
    let mb = |v: u64| v as f64 / 1e6 / frames;
    let class = |k: CopyClass| (n(c[2 * k as usize]), mb(c[2 * k as usize + 1]));
    let [h, o, t, w] = [CopyClass::Heap, CopyClass::Object, CopyClass::Taken, CopyClass::Pieces].map(class);
    // With `LARP_CARD_TIMES` an INFO line: what the copy queue carries over the bus each frame.
    macro_rules! copy_say {
        ($($t:tt)*) => {
            if crate::cardzones::times() { tracing::info!($($t)*) } else { tracing::debug!($($t)*) }
        };
    }
    copy_say!(
        "the copy queue per frame: copies sent (MB) of the fed graphics heap {:.1} ({:.2}), of buffer objects {:.1} \
         ({:.2}), of taken buffers {:.1} ({:.2}), of pieces {:.1} ({:.2}); {:.1} lists, {:.1} fence \
         signals; host submissions put behind it {:.1}, of them {:.1} it had not reached",
        h.0,
        h.1,
        o.0,
        o.1,
        t.0,
        t.1,
        w.0,
        w.1,
        n(c[COPY_LIST_COUNT]),
        n(c[COPY_SIGNAL_COUNT]),
        n(waits[0]),
        n(waits[1]),
    );
}

/// A retired object, dropped on whatever thread finishes the submission.
struct Retired(#[allow(dead_code)] Box<dyn std::any::Any>);
// SAFETY: what is retired is D3D12 objects (free-threaded) and the
// reference-counted wrappers holding them, dropped once.
unsafe impl Send for Retired {}

/// Milliseconds since the first call.
pub(crate) fn now_ms() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// [`now_ms`] as it was last moved ([`tick`]): at every submission, at
/// every frame begun and every 100 ms by the thread that watches for stalls
/// (`crate::stall`). 0: not moved yet. A host object is noted as used at
/// every bind that names it (a run's profile: the clock was 4% of the
/// recording threads' samples), for an idle time of seconds.
static COARSE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Moves [`COARSE_MS`] to the clock (never back, whichever thread moves it
/// last).
pub(crate) fn tick() {
    COARSE_MS.fetch_max(now_ms(), Ordering::Relaxed);
}

/// This moment, for telling later how long ago it was ([`long_ago`]): the
/// frames begun so far (high half, `crate::frame::current`) and tenths of a
/// second since the start, by [`COARSE_MS`] (the clock itself until that is
/// first moved). Host copies of title memory and host textures note when
/// they were last used with it.
pub(crate) fn moment() -> u64 {
    let ms = match COARSE_MS.load(Ordering::Relaxed) {
        0 => now_ms(),
        ms => ms,
    };
    (crate::frame::current() << 32) | ((ms / 100) & 0xffff_ffff)
}

/// A number no earlier call gave, never 0: what a container of the bind
/// path's takes each time it is emptied (a host list's [`HostList::id`] at
/// its reset), so that a note of the number says "this container, with
/// nothing emptied since", whichever list or state is pooled and used again.
pub(crate) fn fresh_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Notes in `used` that it was used at this [`moment`]: stored only where
/// that changes, so that threads binding the same object within a tenth of
/// a second read its line and leave it shared.
pub(crate) fn note_used(used: &std::sync::atomic::AtomicU64) {
    let now = moment();
    if used.load(Ordering::Relaxed) != now {
        used.store(now, Ordering::Relaxed);
    }
}

/// Whether `moment` lies at least `ms` milliseconds and `frames` frames
/// back. Both: at seconds per frame, what every frame uses is not touched
/// for seconds, and at many frames per second not for many frames. (A title
/// that never waits for frames has no frame count: nothing is then idle.)
pub(crate) fn long_ago(moment: u64, ms: u64, frames: u64) -> bool {
    let now = self::moment();
    let tenths = (now & 0xffff_ffff).saturating_sub(moment & 0xffff_ffff);
    (now >> 32).saturating_sub(moment >> 32) >= frames && tenths * 100 >= ms
}

/// Available physical RAM on the host in bytes, from `GlobalMemoryStatusEx`.
pub(crate) fn available_physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then_some(m.ullAvailPhys)
}

/// Effective idle timeout (in milliseconds) for system-RAM caches (loose
/// shadows), scaled down
/// when free physical RAM is low. Never returns less than 2,000 ms.
pub(crate) fn ram_idle_ms(avail_phys: Option<u64>) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    const NORMAL_MS: u64 = 10_000;
    const MODERATE_MS: u64 = 5_000;
    const HIGH_MS: u64 = 2_000;
    let Some(avail) = avail_phys else {
        return NORMAL_MS;
    };
    if avail < 2 * GIB {
        HIGH_MS
    } else if avail < 4 * GIB {
        MODERATE_MS
    } else {
        NORMAL_MS
    }
}

/// The least free physical RAM, in MiB, for making new host copies
/// (`LARP_HOST_RAM_FLOOR_MB`, default 768; `0` turns the gate off).
/// Ported from Kelvaroq's 0091 host RAM floor: a run there died
/// `E_OUTOFMEMORY` with commit still showing 1,682 MB free but only
/// 147 MB of RAM resident â€” commit charge is not the resource that ran
/// out.
fn host_ram_floor_mb() -> u64 {
    static FLOOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FLOOR.get_or_init(|| host_ram_floor_from(std::env::var("LARP_HOST_RAM_FLOOR_MB").ok().as_deref()))
}

/// `LARP_HOST_RAM_FLOOR_MB`'s value: the megabyte count it parses to
/// (default 768, junk reads as the default).
fn host_ram_floor_from(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(768)
        .min(1 << 26)
}

/// Whether new host copies may be made with `avail` bytes of free
/// physical RAM: always when the floor is off or RAM could not be asked
/// (an unanswerable host counts as room, as in Kelvaroq's gate).
fn host_ram_ok_for(avail: Option<u64>, floor_mb: u64) -> bool {
    floor_mb == 0 || avail.map_or(true, |a| (a >> 20) >= floor_mb)
}

/// Whether a new host copy may be made now: [`host_ram_ok_for`] at the
/// run's floor and the RAM available at this moment. Consulted only
/// where a copy is *optional* (a card-side shadow copy): paths that
/// return host memory (uploads) are never gated on it.
pub(crate) fn host_ram_ok() -> bool {
    host_ram_ok_for(available_physical_ram(), host_ram_floor_mb())
}

#[cfg(test)]
mod host_ram_floor_tests {
    use super::*;

    #[test]
    fn the_ram_floor_is_a_megabyte_count_with_a_sane_default() {
        assert_eq!(host_ram_floor_from(None), 768);
        assert_eq!(host_ram_floor_from(Some("512")), 512);
        assert_eq!(host_ram_floor_from(Some(" 0 ")), 0);
        assert_eq!(host_ram_floor_from(Some("soon")), 768);
    }

    #[test]
    fn the_measured_death_state_is_not_room() {
        // 147 MiB resident free with a 768 MiB floor: no new host copies.
        assert!(!host_ram_ok_for(Some(147 << 20), 768));
        assert!(host_ram_ok_for(Some(768 << 20), 768));
        assert!(!host_ram_ok_for(Some((768 << 20) - (1 << 20)), 768));
    }

    #[test]
    fn unknown_ram_and_a_zero_floor_count_as_room() {
        assert!(host_ram_ok_for(None, 768));
        assert!(host_ram_ok_for(Some(0), 0));
        assert!(host_ram_ok_for(None, 0));
    }
}

/// How many references are held on a host object (its COM count): ours
/// all, since the host's views and commands hold none. A buffer or texture
/// with one is held by its owner alone: no descriptor slot keeps it
/// (`HostHeap::kept`) and no list (`HostList::keep`).
pub(crate) fn references(object: &impl Interface) -> u32 {
    type Method = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
    let raw = object.as_raw();
    // SAFETY: a live COM object, whose first three methods are those of
    // `IUnknown` (query, add a reference, release one); the pair leaves the
    // count as it was, and the release returns it. The first is not called.
    unsafe {
        let methods = *raw.cast::<*const [Method; 3]>();
        ((*methods)[1])(raw);
        ((*methods)[2])(raw)
    }
}

/// Whether [`Host::sweep`] should run [`sweep`] before a submission starts.
#[inline]
fn should_sweep_before_submit(behind: bool, now: u64, last_swept: u64) -> bool {
    !behind || now > last_swept + SWEEP_SETTLE_MS
}

/// Once a second, before a submission starts: lets go of what nothing
/// names any more (copies of windows of title memory).
fn sweep() {
    tick();
    // Staged views, every few frames (`crate::descriptor::stage`).
    crate::descriptor::stage::sweep();
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    crate::pipeline::save_lists_soon();
    crate::shadow::let_go_idle();
    let finished = finished();
    crate::shadow::trim_uploads(finished, now, false);
    crate::heapfeed::trim_uploads(finished, now, false);
}

/// The number of the last submission finished (waited for, or landed).
pub(crate) fn finished() -> u64 {
    FINISHED.load(Ordering::Acquire)
}

/// The number of the last submission started.
pub(crate) fn started() -> u64 {
    STARTED.load(Ordering::Acquire)
}

/// `LARP_D3D12_DEBUG`: whether the D3D12 debug layer is asked for. Read once
/// per run, so device creation and the pipeline watchdog see one answer.
pub(crate) fn d3d12_debug_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_D3D12_DEBUG"))
}

/// `LARP_D3D12_GBV`: whether GPU-based validation is asked for, which acts
/// only with the debug layer on ([`d3d12_debug_on`]). Read once per run.
pub(crate) fn d3d12_gbv_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| d3d12_debug_on() && larp_core::switch::on("LARP_D3D12_GBV"))
}

/// `LARP_NOTE_BUFFERS=1`: whether host objects of 1 MiB or more are
/// logged as they are made and as they go ([`note_buffer`], [`note_texture`]).
fn notes_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_NOTE_BUFFERS").is_some_and(|v| v == "1"))
}

/// `LARP_NOTE_BUFFERS=1`: a log line for each host buffer of 1 MiB or
/// more as it is made (what it is for, its size, its address on the card),
/// and one as the host destroys it ([`Gone`]), to name the objects whose
/// memory a fault report's address lay in: the report lists every range
/// that ever held the address, with the times it was bound and unbound.
pub(crate) fn note_buffer(what: &'static str, buffer: &ID3D12Resource, size: u64) {
    if size < (1 << 20) || !notes_on() {
        return;
    }
    // SAFETY: a plain query of a buffer.
    let at = unsafe { buffer.GetGPUVirtualAddress() };
    tracing::debug!(what, size, at = format_args!("{at:#x}"), "noted host objects: a buffer made");
    Gone::attach(buffer, what, format!("size={size} at={at:#x}"));
}

/// `LARP_NOTE_BUFFERS=1`: as [`note_buffer`], for a host texture of 1 MiB
/// or more (by the host's allocation size). D3D12 gives a texture no address
/// on the card: the fault report names its range by the image's size, levels
/// and format, so its line gives those.
pub(crate) fn note_texture(what: &'static str, texture: &ID3D12Resource) {
    if !notes_on() {
        return;
    }
    let Some(host) = host() else { return };
    // SAFETY: plain queries of a live texture and the device.
    let (desc, size) = unsafe {
        let desc = texture.GetDesc();
        (desc, host.device.GetResourceAllocationInfo(0, &[desc]).SizeInBytes)
    };
    if size < (1 << 20) {
        return;
    }
    let shape = format!(
        "size={size} {}x{}x{} levels={} format={} flags={:#x}",
        desc.Width, desc.Height, desc.DepthOrArraySize, desc.MipLevels, desc.Format.0, desc.Flags.0
    );
    tracing::debug!(what, "noted host objects: a texture made, {shape}");
    Gone::attach(texture, what, shape);
}

/// What a noted host object was, logged when the host destroys the object:
/// kept as private data of the object, which the host releases when it
/// destroys it, after it gave back the object's memory (vkd3d-proton
/// `d3d12_resource_destroy`, as D3D12 does). A minimal COM object: its first
/// field is the table of `IUnknown`'s three methods.
#[repr(C)]
struct Gone {
    methods: &'static GoneMethods,
    refs: AtomicU32,
    what: &'static str,
    shape: String,
    /// The object, as [`LET_GO`] has it.
    #[cfg(feature = "diagnostics")]
    object: usize,
}

#[repr(C)]
struct GoneMethods {
    query: unsafe extern "system" fn(*mut std::ffi::c_void, *const windows::core::GUID, *mut *mut std::ffi::c_void) -> windows::core::HRESULT,
    add_ref: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
}

/// The key of [`Gone`] in an object's private data.
const GONE_KEY: windows::core::GUID = windows::core::GUID::from_u128(0x5d1c_7a3e_9b42_4f0e_8c61_2a7d_e3b9_0f14);

static GONE_METHODS: GoneMethods = GoneMethods { query: Gone::query, add_ref: Gone::add_ref, release: Gone::release };

impl Gone {
    /// Gives `object` a [`Gone`] that logs `what` and `shape` when the host
    /// destroys it.
    fn attach(object: &ID3D12Resource, what: &'static str, shape: String) {
        Gone::attach_as(object, &GONE_KEY, what, shape);
    }

    /// [`Gone::attach`] under `key`: an object has one `Gone` for each key.
    fn attach_as(object: &ID3D12Resource, key: &windows::core::GUID, what: &'static str, shape: String) {
        let gone = Box::into_raw(Box::new(Gone {
            methods: &GONE_METHODS,
            refs: AtomicU32::new(1),
            what,
            shape,
            #[cfg(feature = "diagnostics")]
            object: object.as_raw() as usize,
        }));
        // SAFETY: a COM object of ours, its first field its method table;
        // the `IUnknown` made here owns the reference it was made with.
        let unknown = unsafe { windows::core::IUnknown::from_raw(gone.cast()) };
        // SAFETY: a plain call on a live object; the host takes a reference
        // of its own.
        if let Err(e) = unsafe { object.SetPrivateDataInterface(key, &unknown) } {
            tracing::warn!(error = %e, what, "noted host objects: one takes no private data; its end is not said");
        }
    }

    unsafe extern "system" fn query(
        this: *mut std::ffi::c_void,
        iid: *const windows::core::GUID,
        out: *mut *mut std::ffi::c_void,
    ) -> windows::core::HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller passes an interface id and a place for the answer.
        unsafe {
            if !iid.is_null() && *iid == windows::core::IUnknown::IID {
                Gone::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut std::ffi::c_void) -> u32 {
        // SAFETY: a live `Gone`.
        unsafe { &*this.cast::<Gone>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut std::ffi::c_void) -> u32 {
        // SAFETY: a live `Gone`.
        let left = unsafe { &*this.cast::<Gone>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `attach`.
            let gone = unsafe { Box::from_raw(this.cast::<Gone>()) };
            #[cfg(feature = "diagnostics")]
            if gone.what == crate::shows::WHAT {
                crate::shows::gone(gone.object, &gone.shape);
                return left;
            }
            tracing::debug!(what = gone.what, "noted host objects: one gone, {}", gone.shape);
            #[cfg(feature = "diagnostics")]
            if gone.what == LET_GO_WHAT {
                let mut let_go = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(map) = let_go.as_mut() {
                    map.remove(&gone.object);
                    LET_GO_N.store(map.len(), Ordering::Relaxed);
                }
            }
        }
        left
    }
}

/// The key of `crate::shows`'s [`Gone`] in an object's private data.
#[cfg(feature = "diagnostics")]
const SHOWN_KEY: windows::core::GUID = windows::core::GUID::from_u128(0x5d1c_7a3e_9b42_4f0e_8c61_2a7d_e3b9_0f16);

/// Diagnostics (`crate::shows`): `object`, written into a descriptor for
/// the first time, tells that record its end, with `shape`.
#[cfg(feature = "diagnostics")]
pub(crate) fn watch_shown(object: &ID3D12Resource, shape: String) {
    Gone::attach_as(object, &SHOWN_KEY, crate::shows::WHAT, shape);
}

/// Diagnostics: the host textures a freed slot's host slot showed when it
/// was made null with the slot still held back from the title's pool
/// (`crate::descriptor::host`, `HostHeap::make_from`; `crate::slotfree`),
/// by the object's address with what was said of it, from that null until
/// the host destroys the texture ([`Gone`] under [`LET_GO_KEY`]). A card
/// fault's dump has named destroyed textures of the sizes such nulls let
/// go, read by a program half a minute after: the lines say whether the
/// null is what ends the texture (who else holds it then), when the host
/// destroys it, and whether a slot is made of it again in between
/// ([`shown_after_let_go`]); named objects carry the null in their name,
/// so a dump says whether its texture is one of these.
#[cfg(feature = "diagnostics")]
static LET_GO: Mutex<Option<FastMap<usize, String>>> = Mutex::new(None);
#[cfg(feature = "diagnostics")]
static LET_GO_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(feature = "diagnostics")]
const LET_GO_WHAT: &str = "a texture let go at a held slot's null";
/// The key of [`LET_GO`]'s [`Gone`] in a texture's private data.
#[cfg(feature = "diagnostics")]
const LET_GO_KEY: windows::core::GUID = windows::core::GUID::from_u128(0x5d1c_7a3e_9b42_4f0e_8c61_2a7d_e3b9_0f15);

/// Diagnostics ([`LET_GO`]): the host slot `slot` of the title slot at
/// `handle` is made null while the title's pool has not the slot back, and
/// lets go of `texture`, which it showed (the caller holds `texture` by a
/// reference of its own beside the slot's). `others`: the other slots of
/// the heap that keep the texture, how many and the first of them; asked
/// only when something beside the slot holds it, and at most
/// [`LET_GO_LOOKS`] times a frame (it walks the heap's slots).
#[cfg(feature = "diagnostics")]
pub(crate) fn let_go_at_null(texture: &ID3D12Resource, slot: u32, handle: u64, showed: &str, others: impl FnOnce() -> (usize, Vec<u32>)) {
    /// The walks of the heap a frame, and the lines since the start.
    const LET_GO_LOOKS: u64 = 8;
    const LET_GO_SAID: u64 = 4000;
    static LOOKS: Mutex<(u64, u64)> = Mutex::new((u64::MAX, 0));
    static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let raw = texture.as_raw() as usize;
    let frame = crate::frame::current();
    // (The slot's reference and the caller's.)
    let beside = references(texture).saturating_sub(2);
    // SAFETY: a plain query of a live texture.
    let d = unsafe { texture.GetDesc() };
    let shape = format!(
        "{}x{}x{} levels={} format={} flags={:#x}",
        d.Width, d.Height, d.DepthOrArraySize, d.MipLevels, d.Format.0, d.Flags.0
    );
    let slots = if beside == 0 {
        "none looked for".to_string()
    } else {
        let look = {
            let mut looks = LOOKS.lock().unwrap_or_else(|e| e.into_inner());
            if looks.0 != frame {
                *looks = (frame, 0);
            }
            looks.1 += 1;
            looks.1 <= LET_GO_LOOKS
        };
        if look {
            let (n, first) = others();
            format!("{n} {first:?}")
        } else {
            "not looked for (the frame's walks are spent)".to_string()
        }
    };
    let said = format!(
        "slot {slot} at {handle:#x}, frame {frame}, {shape}, object {raw:#x}; it showed {showed}; references beside the slot's {beside} (other slots of the heap, lists, staged views, the texture's owner); other slots that keep it: {slots}"
    );
    let first = {
        let mut let_go = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
        let map = let_go.get_or_insert_with(Default::default);
        let first = map.insert(raw, said.clone()).is_none();
        LET_GO_N.store(map.len(), Ordering::Relaxed);
        first
    };
    if SAID.fetch_add(1, Ordering::Relaxed) < LET_GO_SAID {
        tracing::trace!("freed view slots: a held slot's null lets go of a host texture{}: {said}", if first { "" } else { " (let go by another such null before)" });
    }
    if first {
        name(texture, || format!("let go at null: slot {slot} frame {frame} {shape}"));
        Gone::attach_as(texture, &LET_GO_KEY, LET_GO_WHAT, said);
    }
}

/// Diagnostics ([`LET_GO`]): host slot `slot` is made of `texture`; said
/// if a held slot's null let go of that texture and the host has not
/// destroyed it since.
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_after_let_go(texture: &ID3D12Resource, slot: u32, by: &str) {
    if LET_GO_N.load(Ordering::Relaxed) == 0 {
        return;
    }
    static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let let_go = LET_GO.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(said) = let_go.as_ref().and_then(|map| map.get(&(texture.as_raw() as usize)))
        && SAID.fetch_add(1, Ordering::Relaxed) < 400
    {
        tracing::debug!(
            "freed view slots: slot {slot} is made ({by}) of a host texture a held slot's null let go of (frame {}): {said}",
            crate::frame::current()
        );
    }
}

/// Drops `object` once every submission running now has finished: at once
/// if none is.
pub(crate) fn retire<T: 'static>(object: T) {
    #[cfg(test)]
    run_retire_entry_hook();
    if let Some(_gate) = try_enter_idle_retire_gate() {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    let started = {
        let mut win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        let last_token = REGISTERING.load(Ordering::SeqCst) & REG_TOKEN_MASK;
        if last_token > win.retired_contiguous {
            RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
            win.pending_retired.push((last_token, Retired(Box::new(object))));
            return;
        }
        STARTED.load(Ordering::SeqCst)
    };
    if started <= FINISHED.load(Ordering::SeqCst) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    let drop_now = {
        let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        if started <= FINISHED.load(Ordering::SeqCst) {
            Some(object)
        } else {
            RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
            retired.push((started, Retired(Box::new(object))));
            RETIRED_QUEUED.fetch_add(1, Ordering::SeqCst);
            None
        }
    };
    if let Some(object) = drop_now {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
    }
}

/// Bounded background reaper for release-only GPU objects (upload buffers,
/// shadow Arcs) whose `Drop` performs only COM `Release()` / memory free â€”
/// never completion side effects such as `rt::Remake`.
type ReleaseEntry = (u64, usize, Box<dyn std::any::Any + Send>);
static RETIRED_RELEASE: Mutex<Vec<ReleaseEntry>> = Mutex::new(Vec::new());
/// Approximate upload bytes currently queued in `larp-reaper`; batches that
/// would push retained memory over `REAPER_BYTE_BUDGET` drop inline instead.
static REAPER_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const REAPER_BYTE_BUDGET: usize = 64 * 1024 * 1024;

pub(crate) fn retire_release<T: Send + 'static>(bytes: usize, object: T) {
    #[cfg(test)]
    run_retire_entry_hook();
    if let Some(_gate) = try_enter_idle_retire_gate() {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    let started = {
        let mut win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        let last_token = REGISTERING.load(Ordering::SeqCst) & REG_TOKEN_MASK;
        if last_token > win.retired_contiguous {
            RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
            win.pending_release.push((last_token, bytes, Box::new(object)));
            return;
        }
        STARTED.load(Ordering::SeqCst)
    };
    if started <= FINISHED.load(Ordering::SeqCst) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    let drop_now = {
        let mut retired = RETIRED_RELEASE.lock().unwrap_or_else(|e| e.into_inner());
        if started <= FINISHED.load(Ordering::SeqCst) {
            Some(object)
        } else {
            RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
            retired.push((started, bytes, Box::new(object)));
            RETIRED_QUEUED.fetch_add(1, Ordering::SeqCst);
            None
        }
    };
    if let Some(object) = drop_now {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
    }
}

fn reaper_tx() -> Option<&'static std::sync::mpsc::SyncSender<(usize, Vec<ReleaseEntry>)>> {
    static TX: OnceLock<Option<std::sync::mpsc::SyncSender<(usize, Vec<ReleaseEntry>)>>> =
        OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, Vec<ReleaseEntry>)>(64);
        std::thread::Builder::new()
            .name("larp-reaper".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                while let Ok((bytes, batch)) = rx.recv() {
                    drop(batch);
                    if bytes != 0 {
                        REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
                    }
                }
            })
            .ok()
            .map(|_| tx)
    })
    .as_ref()
}

/// Drops what waited for submissions up to `finished`.
/// `RETIRED` (which may hold completion actions like `rt::Remake`) is always
/// dropped synchronously before returning; `RETIRED_RELEASE` (release-only COM
/// uploads/shadows) is handed to the bounded `larp-reaper` worker when enabled
/// and within `REAPER_BYTE_BUDGET`, falling back to inline drop otherwise.
fn bury(finished: u64) {
    let done: Vec<(u64, Retired)> = {
        let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        if retired.is_empty() {
            Vec::new()
        } else {
            let (done, keep) = std::mem::take(&mut *retired)
                .into_iter()
                .partition(|(at, _)| *at <= finished);
            *retired = keep;
            if !done.is_empty() {
                RETIRED_QUEUED.fetch_sub(done.len(), Ordering::SeqCst);
            }
            done
        }
    };
    drop(done);
    let release_done: Vec<ReleaseEntry> = {
        let mut retired = RETIRED_RELEASE.lock().unwrap_or_else(|e| e.into_inner());
        if retired.is_empty() {
            return;
        }
        let (done, keep) = std::mem::take(&mut *retired)
            .into_iter()
            .partition(|(at, ..)| *at <= finished);
        *retired = keep;
        if !done.is_empty() {
            RETIRED_QUEUED.fetch_sub(done.len(), Ordering::SeqCst);
        }
        done
    };
    if release_done.is_empty() {
        return;
    }
    let batch_bytes = release_done
        .iter()
        .fold(0usize, |acc, (_, b, _)| acc.saturating_add(*b));
    if crate::perf_flags::opt_release_held()
        && batch_bytes <= REAPER_BYTE_BUDGET
        && let Some(tx) = reaper_tx()
    {
        let prev = REAPER_BYTES.fetch_add(batch_bytes, Ordering::Relaxed);
        if prev.saturating_add(batch_bytes) <= REAPER_BYTE_BUDGET {
            if let Err(
                std::sync::mpsc::TrySendError::Full((bytes, batch))
                | std::sync::mpsc::TrySendError::Disconnected((bytes, batch)),
            ) = tx.try_send((batch_bytes, release_done))
            {
                if bytes != 0 {
                    REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
                }
                drop(batch);
            }
            return;
        }
        REAPER_BYTES.fetch_sub(batch_bytes, Ordering::Relaxed);
    }
    drop(release_done);
}

/// Immediately offloads an already-settled release-only object to `larp-reaper`
/// when `LARP_OPT_RELEASE_HELD` is active and within budget; else drops inline.
pub(crate) fn reap_now<T: Send + 'static>(bytes: usize, object: T) {
    if crate::perf_flags::opt_release_held()
        && bytes <= REAPER_BYTE_BUDGET
        && let Some(tx) = reaper_tx()
    {
        let prev = REAPER_BYTES.fetch_add(bytes, Ordering::Relaxed);
        if prev.saturating_add(bytes) <= REAPER_BYTE_BUDGET {
            let entry: ReleaseEntry = (0, bytes, Box::new(object));
            if let Err(
                std::sync::mpsc::TrySendError::Full((b, batch))
                | std::sync::mpsc::TrySendError::Disconnected((b, batch)),
            ) = tx.try_send((bytes, vec![entry]))
            {
                if b != 0 {
                    REAPER_BYTES.fetch_sub(b, Ordering::Relaxed);
                }
                drop(batch);
            }
            return;
        }
        REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
    }
    drop(object);
}

/// Objects [`retire`] dropped at once (no submission was running) and
/// kept until a running submission finished, since the start.
static RETIREMENTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// For the memory line (`crate::shadow::memory_line`): the objects that
/// wait for a submission to finish now ([`RETIRED`], [`RETIRED_RELEASE`],
/// and any pre-[`STARTED`] [`SUBMIT_WINDOW`] items).
///
/// Lock-free when truly idle: masking [`REGISTERING`] to active submitter
/// count plus monotonic token (`ACTIVE_OR_TOKEN_MASK`) ignores concurrent idle
/// retire-gate depth; if `reg_count == 0` both before and after observing
/// `RETIRED_QUEUED == 0` with identical registration token, no submitter was
/// active or entered anywhere in that interval, so `SUBMIT_WINDOW` and
/// in-transit batches were empty at the instant `RETIRED_QUEUED == 0` was read.
pub(crate) fn retired_waiting() -> usize {
    const ACTIVE_OR_TOKEN_MASK: u64 = REG_COUNT_MASK | REG_TOKEN_MASK;
    let reg = REGISTERING.load(Ordering::SeqCst) & ACTIVE_OR_TOKEN_MASK;
    if reg_count(reg) == 0
        && RETIRED_QUEUED.load(Ordering::SeqCst) == 0
        && (REGISTERING.load(Ordering::SeqCst) & ACTIVE_OR_TOKEN_MASK) == reg
    {
        return 0;
    }
    let pending = if reg_count(reg) == 0
        && (REGISTERING.load(Ordering::SeqCst) & ACTIVE_OR_TOKEN_MASK) == reg
    {
        0
    } else {
        let win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
        win.pending_retired.len() + win.pending_release.len()
    };
    let retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner()).len();
    let release = RETIRED_RELEASE.lock().unwrap_or_else(|e| e.into_inner()).len();
    retired + release + pending
}

/// What the layer did to the host's objects lately, newest last (sweeps
/// that let host copies go, pipeline creations and trims): said
/// once when the host device is removed ([`log_removal_context`]), with
/// what the submitting thread and the pipeline workers were doing at that
/// moment. A device the driver removes "internally" names no command, and
/// the pass that happens to notice first names only the view it was at:
/// the three such losses, in three runs, each came within 5 ms of a
/// pipeline creation that no line of the log tied to them.
static TRAIL: Mutex<std::collections::VecDeque<(u64, u32, String)>> = Mutex::new(std::collections::VecDeque::new());
/// The entries kept.
const TRAIL_MOST: usize = 96;

/// Microseconds since the first call.
pub(crate) fn now_us() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// The calling thread, as the log's other lines name threads.
pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Notes something done to the host's objects ([`TRAIL`]).
pub(crate) fn trail(what: impl FnOnce() -> String) {
    let entry = (now_us(), thread_id(), what());
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    if trail.len() >= TRAIL_MOST {
        trail.pop_front();
    }
    trail.push_back(entry);
}

/// What the submitting thread is doing (0 nothing: between submissions,
/// 1 preparing one, 2 waiting for the card to run it, 3 copying back what
/// it wrote), the lists of that submission, and since when ([`now_us`]).
static SUBMITTING: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn submitting(phase: u64, lists: usize) {
    SUBMITTING[1].store(lists as u64, Ordering::Relaxed);
    SUBMITTING[2].store(now_us(), Ordering::Relaxed);
    SUBMITTING[0].store(phase, Ordering::Relaxed);
}

/// What the submitting thread is doing now and for how long (the stall
/// observer's report, `crate::stall::say`).
pub(crate) fn submitting_now() -> String {
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions",
        1 => "preparing a submission",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote",
    };
    format!(
        "the submitting thread is {phase} (of {} lists) for {:.1} ms",
        SUBMITTING[1].load(Ordering::Relaxed),
        now_us().saturating_sub(SUBMITTING[2].load(Ordering::Relaxed)) as f64 / 1000.0
    )
}

/// What was going on when the host device went: whether a submission was
/// on the card, the pipeline creations running,
/// and the trail.
pub(crate) fn removal_context() -> String {
    use std::fmt::Write;
    let now = now_us();
    let ms = |at: u64| now.saturating_sub(at) as f64 / 1000.0;
    let phase = SUBMITTING[0].load(Ordering::Relaxed);
    // Submissions sent ahead ([`late`]) run on the card whatever the
    // submitting thread is doing.
    let open = STARTED.load(Ordering::Relaxed).saturating_sub(FINISHED.load(Ordering::Relaxed));
    let card = match (phase, open) {
        (2, _) => String::new(),
        (_, 0) => " (nothing of ours was running on the card)".to_owned(),
        (_, n) => format!(" ({n} submissions started and not finished)"),
    };
    let phase = match phase {
        0 => "between submissions",
        1 => "preparing a submission",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote",
    };
    let mut text = format!(
        "the submitting thread was {phase}{card}, of {} lists, for {:.1} ms; {}; objects let go at once {} and after a running submission {}; submissions started {} finished {}",
        SUBMITTING[1].load(Ordering::Relaxed),
        ms(SUBMITTING[2].load(Ordering::Relaxed)),
        crate::pipeline::removal_note(),
        RETIREMENTS[0].load(Ordering::Relaxed),
        RETIREMENTS[1].load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    );
    let trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = write!(text, "; the last {} things done, newest last:", trail.len());
    for (at, thread, what) in trail.iter() {
        let _ = write!(text, "\n  {:.1} ms before, thread {thread}: {what}", ms(*at));
    }
    text
}

/// Says [`removal_context`] in the log, once: called by whoever finds the
/// host device removed. Then the flights still in the line, with their
/// lists' pipelines (those the relay took out of it to land are said
/// where it finds the removal, [`Host::relay_land`]); not waited for if
/// another thread holds the line.
pub(crate) fn log_removal_context() {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if SAID.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::error!("device removal: {}", removal_context());
    let line = match LINE.try_lock() {
        Ok(line) => line,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            tracing::error!("device removal: the line of flights sent ahead was held by another thread; its flights are not said");
            return;
        }
    };
    let flights = flights_of(&line);
    if !flights.is_empty() {
        say_flights(&flights, "in the line at the removal", 0, true);
    }
}

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
static COPY_BACK: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued on either
/// host queue; how much of that while the thread that holds the submission
/// lock was working (the card idle behind us: preparing and copying back
/// are done with the card standing); how long that thread stood waiting for
/// the card; how long both host queues had something of ours to run with
/// neither standing at a wait for the other (the card could run both); and
/// per queue how long it stood at a wait for the other ([`card_clock_held`]).
///
/// Every send of lists to a queue is followed by a signal on a fence of the
/// clock's own for that queue ([`Host::card_sent`]). A thread of the clock
/// per queue waits for the newest signal on it and notes the moment the
/// card reached it with nothing newer sent; the next send to that queue
/// ends that queue's idle stretch.
static CARD_CLOCK_US: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Of the thread that holds the submission lock: the microseconds it has
/// worked so far (preparing, copying back; not its waits for the card), and
/// since when it works now ([`now_us`] plus one; 0: it does not).
static WORKING: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
fn working(on: bool) -> bool {
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::Relaxed);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    since != 0
}

/// [`WORKING`] as of now: microseconds worked so far.
fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 { (now_us() + 1).saturating_sub(since) } else { 0 };
    WORKING[0].load(Ordering::Relaxed) + now
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now ([`CARD_CLOCK_US`]).
fn stood(since: std::time::Instant) {
    CARD_CLOCK_US[2].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// What [`CARD_CLOCK_US`] is measured with.
struct CardClock {
    /// A fence per host queue.
    fences: [ID3D12Fence; 2],
    /// The host's own fence per host queue ([`Host::fences`]), which a
    /// queue's wait for the other names.
    host: [ID3D12Fence; 2],
    state: Mutex<ClockState>,
    /// Per queue: a signal was sent.
    sent: [std::sync::Condvar; 2],
    /// Per queue: a wait for the other queue was put on it.
    waits: [std::sync::Condvar; 2],
}

/// [`CardClock`]'s state.
struct ClockState {
    /// Signals sent so far on each queue's fence.
    sent: [u64; 2],
    /// Per queue, since when the card has reached its last signal (`None`
    /// while something sent to it is not run).
    idle: [Option<std::time::Instant>; 2],
    /// While both are idle: since when, and what [`worked`] said then.
    none: Option<(std::time::Instant, u64)>,
    /// Per queue, the waits for the other queue put on it and not yet
    /// watched, oldest first: the signals sent on its fence before the
    /// wait, and the value of the other queue's host fence it waits for.
    waits: [std::collections::VecDeque<(u64, u64)>; 2],
    /// Per queue, while it stands at a wait for the other queue (what was
    /// sent to it before the wait has run, the other has not reached the
    /// wait's value): since when.
    held: [Option<std::time::Instant>; 2],
    /// While both have something sent and not run and neither stands at a
    /// wait for the other: since when.
    both: Option<std::time::Instant>,
}

/// After a change of a queue's idle or held time: starts or ends the
/// stretch in which both queues run something ([`ClockState::both`]).
fn clock_both(state: &mut ClockState) {
    let on = (0..2).all(|q| state.idle[q].is_none() && state.held[q].is_none());
    if on {
        state.both.get_or_insert_with(std::time::Instant::now);
    } else if let Some(since) = state.both.take() {
        CARD_CLOCK_US[3].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

/// The clock's second thread for host queue `queue`: for each wait for the
/// other queue put on it, in order, notes from when the queue stands at
/// the wait (what was sent before it has run) until the other queue has
/// reached the wait's value.
fn card_clock_held(clock: &'static CardClock, queue: usize) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let reached = |fence: &ID3D12Fence, value: u64| {
        // SAFETY: a plain query; the fence and this thread's event.
        unsafe {
            if crate::fence::host_completed(fence) < value && fence.SetEventOnCompletion(value, event).is_ok() {
                WaitForSingleObject(event, INFINITE);
            }
        }
    };
    let other = crate::queues::other(queue);
    loop {
        let (before, value) = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
            loop {
                if let Some(wait) = state.waits[queue].pop_front() {
                    break wait;
                }
                state = clock.waits[queue].wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        reached(&clock.fences[queue], before);
        // SAFETY: a plain query.
        if crate::fence::host_completed(&clock.host[other]) >= value {
            continue;
        }
        {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            state.held[queue] = Some(std::time::Instant::now());
            clock_both(&mut state);
        }
        reached(&clock.host[other], value);
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(since) = state.held[queue].take() {
            CARD_CLOCK_US[4 + queue].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        clock_both(&mut state);
    }
}

// SAFETY: fences (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

/// The clock's thread for host queue `queue`: waits for the newest signal
/// sent to it and notes when the card got there with nothing newer behind
/// it.
fn card_clock_watch(clock: &'static CardClock, queue: usize) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        tracing::warn!("card's clock: no event to wait on; its idle times stay 0");
        return;
    };
    CARD_CLOCK_WATCHED[queue].store(true, Ordering::Relaxed);
    let other = crate::queues::other(queue);
    let mut seen = 0;
    loop {
        let target = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
            while state.sent[queue] == seen {
                state = clock.sent[queue].wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.sent[queue]
        };
        // SAFETY: the clock's fence and this thread's event.
        unsafe {
            if clock.fences[queue].SetEventOnCompletion(target, event).is_ok() {
                WaitForSingleObject(event, INFINITE);
            }
        }
        seen = target;
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.sent[queue] == target && state.idle[queue].is_none() {
            let now = std::time::Instant::now();
            state.idle[queue] = Some(now);
            clock_both(&mut state);
            if state.idle[other].is_some() {
                state.none = Some((now, worked()));
            }
        }
    }
}

/// Presents sent ahead ([`late`]), since the last frame-rate line: how many
/// earlier ones the card had not finished at each, how long the swap
/// chain's `Present` took, and how long after that call the present's own
/// flight landed (the card had copied the frame to the back buffer). For
/// the question of how far the title's frames run ahead of the picture.
#[derive(Default)]
struct PresentsAhead {
    /// Presents in the air by the submission they flew as, and when their
    /// `Present` returned.
    flying: std::collections::VecDeque<(u64, std::time::Instant)>,
    presents: u64,
    /// Earlier presents in the air at a present: summed, the most.
    air: (u64, u64),
    /// `Present` calls, microseconds: summed, the longest.
    call: (u64, u64),
    /// From `Present` returning to the flight landing, microseconds:
    /// landings, summed, the longest.
    land: (u64, u64, u64),
}

static PRESENTS_AHEAD: Mutex<Option<PresentsAhead>> = Mutex::new(None);

fn presents_ahead() -> std::sync::MutexGuard<'static, Option<PresentsAhead>> {
    PRESENTS_AHEAD.lock().unwrap_or_else(|e| e.into_inner())
}

/// A present sent ahead as submission `flown`, with `air` earlier ones not
/// finished, whose `Present` took `call`.
fn present_ahead(flown: u64, air: u64, call: std::time::Duration) {
    let mut p = presents_ahead();
    let p = p.get_or_insert_with(PresentsAhead::default);
    let us = call.as_micros() as u64;
    p.presents += 1;
    p.air = (p.air.0 + air, p.air.1.max(air));
    p.call = (p.call.0 + us, p.call.1.max(us));
    p.flying.push_back((flown, std::time::Instant::now()));
}

/// Submissions up to `last` have landed: the presents among them.
fn presents_landed(last: u64) {
    let mut p = presents_ahead();
    let Some(p) = p.as_mut() else { return };
    while let Some(&(flown, since)) = p.flying.front() {
        if flown > last {
            break;
        }
        p.flying.pop_front();
        let us = since.elapsed().as_micros() as u64;
        p.land = (p.land.0 + 1, p.land.1 + us, p.land.2.max(us));
    }
}

/// For the frame-rate line: [`PresentsAhead`].
fn presents_ahead_line() {
    let mut p = presents_ahead();
    let Some(p) = p.as_mut() else { return };
    if p.presents == 0 {
        return;
    }
    let n = p.presents as f64;
    tracing::debug!(
        "presents sent ahead: {} since the last line; earlier presents the card had not finished at each: {:.2} on \
         average, {} at most; the swap chain's Present call {:.2} ms on average, {:.1} ms the longest; from that call \
         to the present's flight landing {:.1} ms on average, {:.1} ms the longest ({} landed)",
        p.presents,
        p.air.0 as f64 / n,
        p.air.1,
        p.call.0 as f64 / n / 1000.0,
        p.call.1 as f64 / 1000.0,
        if p.land.0 == 0 { 0.0 } else { p.land.1 as f64 / p.land.0 as f64 / 1000.0 },
        p.land.2 as f64 / 1000.0,
        p.land.0,
    );
    (p.presents, p.air, p.call, p.land) = (0, (0, 0), (0, 0), (0, 0, 0));
}

/// Whether the clock's thread for each host queue watches it
/// ([`card_clock_watch`]), which is what counts the idle time in
/// [`CARD_CLOCK_US`]. The threads say so themselves: that the clock was made
/// does not say that both started and got their event. Until both watch
/// (before the first send, or for the whole run where one could not), the
/// idle time stays 0, which is not a card that was never idle.
static CARD_CLOCK_WATCHED: [std::sync::atomic::AtomicBool; 2] =
    [const { std::sync::atomic::AtomicBool::new(false) }; 2];

/// For the frame-rate line: [`CARD_CLOCK_US`] per frame, `ms` being the
/// frame's time. Returns the card's busy share by this count, in percent;
/// `None`, with no line, while the clock's threads do not watch both queues
/// ([`CARD_CLOCK_WATCHED`]).
fn card_clock_line(frames: f64, ms: f64) -> Option<f64> {
    let [idle, behind, stood, both, graphics, compute] =
        CARD_CLOCK_US.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    if !CARD_CLOCK_WATCHED.iter().all(|w| w.load(Ordering::Relaxed)) {
        return None;
    }
    let busy = if ms > 0.0 { (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0) } else { 0.0 };
    tracing::debug!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest while the title \
         had not submitted; the submitting thread stood waiting for the card {stood:.1} ms; both host queues had \
         something of ours to run, neither standing at a wait for the other, {both:.1} ms; standing at a wait for \
         the other queue: the graphics queue {graphics:.1} ms, the compute queue {compute:.1} ms",
        busy
    );
    Some(busy)
}

/// The line after the frame line, indented as its continuation: the
/// card's memory as the system counts it for this process
/// ([`Host::video_memory_groups`]), in the words of the memory account's
/// line (`crate::hostmem`).
fn card_memory_line([own, shared]: [[u64; 4]; 2]) -> String {
    format!(
        "  card memory, the system's count: the card's own in use {} MB of a budget of {} MB, the PC's shared with the \
         card in use {} MB of {} MB",
        own[1] >> 20,
        own[0] >> 20,
        shared[1] >> 20,
        shared[0] >> 20,
    )
}

/// The frame line's words for the card's busy share ([`card_clock_line`]).
fn busy_text(busy: Option<f64>) -> String {
    match busy {
        Some(busy) => format!("the card about {busy:.0}% busy"),
        None => "the card's busy share unknown (no card clock)".to_owned(),
    }
}

/// Of the preparing: title memory copies (microseconds, bytes), since the
/// last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Host buffers made since the start, as (count, bytes): in the upload heap
/// (staging, list scratch), shared with the processor (host copies of title
/// memory) and the graphics card's own (indirect arguments, twins' copies).
/// For the memory line: against what is alive, they show what was let go.
pub(crate) static MADE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What of that is alive now, for the memory line (`MADE` counts what was
/// ever made: 42,607 upload buffers, 77.9 GB, in five minutes of one run,
/// and nothing said how many were alive): host lists; the lists' scratch
/// chunks and their bytes; of those, the chunks no list holds (kept for the
/// next list, [`Spare`]) and their bytes; chunks taken from those kept
/// instead of made, since the start; and the lists' other upload buffers
/// (texture data copied from buffers, scratch too big for a chunk) and
/// their bytes.
pub(crate) static ALIVE: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// About host lists, for the memory line: lists made by the host since the
/// start; preludes made (a list's second list, for its prelude or its list
/// behind, made when it first needs one, [`HostList::prelude`]); and, in
/// diagnostics builds, the bytes the process's private memory grew by while
/// lists were being made
/// (what a list costs: host objects with the driver's command memory; 631
/// lists were alive in one run, each with a prelude it may never use).
/// Then the lists alive that were never reset since they were made: the
/// host sides of title lists the title made and has not used (a host list
/// cost 0.68 MB of private memory in one run: 431 MB for the 632 the title
/// makes at its start).
pub(crate) static LISTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The process's private bytes: its committed private memory
/// (`PagefileUsage` of the short form of the counters), one counter read
/// with no walk of the working set. Around the making of lists, and the
/// performance panel's Commit row, made on the frame's path: there
/// [`private_resident`] cost a walk of every page of the working set (the
/// system counts `PrivateWorkingSetSize` so), several ms at 30 GB and more,
/// a late present then an early one each time the panel was made (every
/// 250 ms).
pub(crate) fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as u64
}

/// The system's commit charge and its limit, in bytes (`CommitTotal` and
/// `CommitLimit` of the performance information: the commit of every
/// process together, and what the physical memory and the page files can
/// back). One call, no walk; `None` when the system does not answer. Said
/// beside [`private_bytes`] in the memory line, so the system's commit
/// can be told from the process's own.
pub(crate) fn system_commit() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
    let size = size_of::<PERFORMANCE_INFORMATION>() as u32;
    let mut info = PERFORMANCE_INFORMATION { cb: size, ..Default::default() };
    // SAFETY: the buffer and its size describe a writable PERFORMANCE_INFORMATION.
    if unsafe { K32GetPerformanceInfo(&mut info, size) } == 0 || info.PageSize == 0 || info.CommitLimit == 0 {
        return None;
    }
    let page = info.PageSize as u64;
    Some(((info.CommitTotal as u64).saturating_mul(page), (info.CommitLimit as u64).saturating_mul(page)))
}

/// The memory line's commit fields, appended after its other fields (tools
/// read the line by its fields, so the earlier ones keep their words): the
/// process's commit (its private bytes), then the system's commit and
/// limit when the system said them.
pub(crate) fn commit_fields(process: u64, system: Option<(u64, u64)>) -> String {
    match system {
        Some((used, limit)) => {
            format!("; process commit {} MB; system commit {} of {} MB", process >> 20, used >> 20, limit >> 20)
        }
        None => format!("; process commit {} MB; system commit unknown", process >> 20),
    }
}

/// The process's private memory that is in the PC's physical memory (the
/// memory lines of the log; a walk of the working set, so off the frame's
/// path: [`private_bytes`]). The private bytes are not that on
/// Windows: they count every page committed, touched or not, and whatever
/// else the system charges to the process's commit. Windows reports the
/// private working set in the longer form of the counters
/// (`PROCESS_MEMORY_COUNTERS_EX2`, Windows 10 22H2 on); a system that
/// fills only the short form leaves the field 0, or refuses the longer
/// one, and the private bytes stand in: an older Windows, and Wine, whose
/// private bytes are the anonymous memory resident or swapped out, so the
/// same thing already.
pub(crate) fn private_resident() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    /// `PROCESS_MEMORY_COUNTERS_EX2`: `cb`, the page faults, six sizes
    /// (the working set's and the quotas'), `PagefileUsage`, its peak and
    /// `PrivateUsage`, `PrivateWorkingSetSize`, `SharedCommitUsage`.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        _page_faults: u32,
        _before: [usize; 6],
        pagefile: usize,
        _between: [usize; 2],
        private_working_set: usize,
        _shared_commit: u64,
    }
    let mut c = Counters { cb: size_of::<Counters>() as u32, ..Default::default() };
    // SAFETY: our own process; the structure begins as the short form does
    // and `cb` says its whole size, which is what the call may fill.
    let filled = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) } != 0;
    if filled && c.private_working_set != 0 {
        return c.private_working_set as u64;
    }
    // The short form, which every system fills.
    c = Counters { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: as above; the short form is the structure's beginning, up
    // to the peak of `PagefileUsage`.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) };
    c.pagefile as u64
}

static DRED_REPORT: Mutex<()> = Mutex::new(());

fn dred_read_bytes(src: *const u8, dst: *mut u8, len: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if src.is_null() || len == 0 {
        return false;
    }
    let mut done = 0;
    unsafe { ReadProcessMemory(GetCurrentProcess(), src.cast(), dst.cast(), len, &mut done) != 0 && done == len }
}

unsafe fn dred_read<T>(src: *const T) -> Option<std::mem::ManuallyDrop<T>> {
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    if !dred_read_bytes(src.cast(), value.as_mut_ptr().cast(), size_of::<T>()) {
        return None;
    }
    Some(std::mem::ManuallyDrop::new(unsafe { value.assume_init() }))
}

fn dred_name(src: *const u16) -> String {
    if src.is_null() {
        return "unnamed".to_owned();
    }
    let mut name = Vec::new();
    for i in 0..256 {
        let Some(ch) = (unsafe { dred_read(src.wrapping_add(i)) }) else { break };
        if *ch == 0 {
            break;
        }
        name.push(*ch);
    }
    String::from_utf16_lossy(&name)
}

const DRED_MAX_NODES: usize = 4096;
const DRED_MAX_HISTORY: usize = 1 << 20;

fn dred_history(src: *const D3D12_AUTO_BREADCRUMB_OP, count: usize) -> Option<Vec<D3D12_AUTO_BREADCRUMB_OP>> {
    if count == 0 || count > DRED_MAX_HISTORY || src.is_null() {
        return None;
    }
    let mut values = vec![D3D12_AUTO_BREADCRUMB_OP(0); count];
    dred_read_bytes(src.cast(), values.as_mut_ptr().cast(), count * size_of::<D3D12_AUTO_BREADCRUMB_OP>())
        .then_some(values)
}

#[test]
fn dred_reads_are_bounded_and_reject_invalid_addresses() {
    let word = 41u32;
    assert_eq!(unsafe { dred_read(&word) }.map(|v| *v), Some(41));
    assert!(unsafe { dred_read::<u32>(std::ptr::null()) }.is_none());
    assert!(unsafe { dred_read(1usize as *const u32) }.is_none());
    assert!(dred_history(std::ptr::null(), 1).is_none());
    assert!(dred_history(1usize as *const _, DRED_MAX_HISTORY + 1).is_none());
    let ops = [D3D12_AUTO_BREADCRUMB_OP(1), D3D12_AUTO_BREADCRUMB_OP(5)];
    assert_eq!(dred_history(ops.as_ptr(), ops.len()).unwrap(), ops);
}

pub(crate) fn poll_stalled_device_removal() -> bool {
    let Some(Some(host)) = HOST.get() else { return false };
    let Err(error) = (unsafe { host.device.GetDeviceRemovedReason() }) else { return false };
    tracing::error!("stall: device removed before title watchdog: {error}; {}", submitting_now());
    let report = host.removal_data(&[]);
    tracing::error!("stall: early DRED{report}");
    true
}

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

/// Sets what a host GPU failure does (the runtime's crash report).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// What the runtime prints with the diagnostics report, after the GPU side's
/// lines (`larp-hle`: the storage module's counts, the settings
/// manager's update), in the order they were added.
static ON_REPORT: Mutex<Vec<fn()>> = Mutex::new(Vec::new());

/// Adds to what the runtime prints with each diagnostics report.
pub fn on_report(report: fn()) {
    ON_REPORT.lock().unwrap_or_else(|e| e.into_inner()).push(report);
}

/// What the runtime prints with each report in every build, release too
/// (`larp-hle` gameinput's line).
static ON_EVERY_REPORT: OnceLock<fn()> = OnceLock::new();

/// Sets what the runtime prints with each report, in every build.
pub fn on_every_report(report: fn()) {
    let _ = ON_EVERY_REPORT.set(report);
}

/// What each of the layer's threads that does a frame's work beside the
/// title's threads calls first (`larp-hle`'s placement: binds it where
/// the title's threads run).
static ON_FRAME_THREAD: OnceLock<fn()> = OnceLock::new();

/// Sets what each of the layer's frame threads calls first.
pub fn on_frame_thread(start: fn()) {
    let _ = ON_FRAME_THREAD.set(start);
}

/// Called first by each of the layer's frame threads: the relay, its
/// helper and the lander, the memory value watcher, the shadow refresh
/// workers, the texture thread, the frame pacer. The layer's other
/// threads (pipeline compiles, writers, watchers, the window) do not call
/// it.
pub(crate) fn frame_thread() {
    if let Some(start) = ON_FRAME_THREAD.get() {
        start();
    }
}

/// Ends the run on a host GPU failure: what failed, the removal reason and
/// the debug layer's first error, if any (`LARP_D3D12_DEBUG=1` names
/// the command, on a D3D12 that has the layer).
pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
    let mut text = what.to_string();
    let mut removed = false;
    if let Some(host) = host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            removed = true;
            text.push_str(&format!("; device removed: {e}"));
            tracing::error!("{text}");
            // A copy/upload/view thread can discover the removal before a
            // submitting thread does. Collect DRED here too, or that first
            // failure loses the fault address and command-list breadcrumbs.
            if dred_on() && !has_dred_report(&text) {
                text.push_str(&host.removal_data(&[]));
            }
            log_removal_context();
        }
        match host.log_messages() {
            Some(first) => text.push_str(&format!("; debug layer: {first}")),
            None if host.messages.is_none() => text.push_str(
                "; no debug layer messages (LARP_D3D12_DEBUG=1, where the D3D12 has the layer; \
                 vkd3d-proton has none, and reports a fault in its own log with VKD3D_CONFIG=fault and \
                 VKD3D_DEBUG=err)",
            ),
            None => {}
        }
    }
    tracing::error!("{text}");
    // The card driver's dump of the fault, if Aftermath is on: written by
    // a thread of the driver's, which the end of the process would cut off.
    #[cfg(feature = "aftermath")]
    if removed {
        crate::aftermath::wait_dump();
    }
    // vkd3d-proton marks the device removed before it writes its fault
    // report (up to 5 s to see the loss, 1 s for the driver's report: its
    // `device.c`, `d3d12_device_report_fault`); ending the process at once
    // would cut the report off.
    if removed && let Some(config) = vkd3d_reports_faults() {
        tracing::error!("device removal: the process ends in 6 s, after vkd3d-proton's fault report (VKD3D_CONFIG={config})");
        std::thread::sleep(std::time::Duration::from_secs(6));
    }
    match ON_FAILURE.get() {
        Some(report) => report(&text),
        None => std::process::abort(),
    }
}

/// Whether the failure text already includes a DRED report from a submission path.
fn has_dred_report(text: &str) -> bool {
    [
        "; page fault",
        "; breadcrumbs",
        "; no device-removed data",
        "; no breadcrumbs",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

#[cfg(test)]
#[test]
fn failure_text_detects_existing_dred_report() {
    for report in [
        "; page fault at 0x1234",
        "; breadcrumbs (done/count, list) []",
        "; no device-removed data from this D3D12",
        "; no breadcrumbs (0x887A0004)",
    ] {
        assert!(has_dred_report(report), "{report}");
    }
    assert!(!has_dred_report("host GPU device removed after a submission"));
}

/// `VKD3D_CONFIG`, if it asks vkd3d-proton for its fault report or its
/// breadcrumbs (`fault`, `breadcrumbs`, `breadcrumbs_sync`,
/// `breadcrumbs_trace`: whole names between commas or semicolons, as it
/// reads them).
fn vkd3d_reports_faults() -> Option<String> {
    let config = std::env::var("VKD3D_CONFIG").ok()?;
    config
        .split([',', ';'])
        .any(|o| o == "fault" || o == "breadcrumbs" || o == "breadcrumbs_sync" || o == "breadcrumbs_trace")
        .then_some(config)
}

/// The host GPU, created on first use; `None` without one (a run then
/// behaves as before: nothing executes).
static HOST: OnceLock<Option<Host>> = OnceLock::new();

pub(crate) fn initialized<T>(cell: &OnceLock<Option<T>>) -> Option<&T> {
    cell.get().and_then(Option::as_ref)
}

/// The host, if another caller has already created it. Telemetry must not
/// initialize D3D12 just to read optional adapter counters.
pub(crate) fn host_if_initialized() -> Option<&'static Host> {
    initialized(&HOST)
}

pub(crate) fn host_cell() -> &'static OnceLock<Option<Host>> {
    &HOST
}

pub(crate) fn host() -> Option<&'static Host> {

    HOST.get_or_init(|| match create() {
        Ok(host) => {
            require_shader_caps(&host.device);
            require_ray_queries(&host.device);
            Some(host)
        }
        Err(e) => {
            tracing::error!(error = %e, "host device: no D3D12 device; command lists will not run");
            None
        }
    })
    .as_ref()
}

pub fn host_device_available() -> bool {
    host().is_some()
}

/// Whether the device supports `SV_Barycentrics`
/// (`D3D12_OPTIONS3.BarycentricsSupported`), `None` if the query fails.
pub(crate) fn barycentrics_supported(device: &ID3D12Device) -> Option<bool> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
    // SAFETY: a plain query into a struct of its size.
    let asked = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS3,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    };
    asked.is_ok().then_some(options.BarycentricsSupported.as_bool())
}

/// Whether the device runs mesh shaders at shader model 6.6
/// (`D3D12_OPTIONS7.MeshShaderTier` and `D3D12_FEATURE_SHADER_MODEL`), `None`
/// if a required query fails.
pub(crate) fn mesh_shaders_supported(device: &ID3D12Device) -> Option<bool> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
    // SAFETY: a plain query into a struct of its size.
    unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS7,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    }
    .ok()?;
    if options.MeshShaderTier == D3D12_MESH_SHADER_TIER_NOT_SUPPORTED {
        return Some(false);
    }
    let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
        HighestShaderModel: D3D_SHADER_MODEL_6_6,
    };
    // SAFETY: a plain query into a struct of its size.
    let asked = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_SHADER_MODEL,
            (&raw mut model).cast(),
            size_of_val(&model) as u32,
        )
    };
    asked.is_ok().then_some(model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0)
}

/// What a host device's non-optional D3D12 shader capabilities
/// (`SV_Barycentrics` and mesh shaders at SM 6.6) mean for a run.
#[derive(Debug, PartialEq, Eq)]
enum RequiredShaderCaps {
    Supported,
    Unknown {
        barycentrics_unknown: bool,
        mesh_shaders_unknown: bool,
    },
    Refused {
        missing_barycentrics: bool,
        missing_mesh_shaders: bool,
    },
}

/// The verdict for a device's `SV_Barycentrics` and SM 6.6 mesh shader probes
/// (`None`: the query failed). Any confirmed `Some(false)` refuses startup even
/// if the other query returned `None`.
fn required_shader_caps(barycentrics: Option<bool>, mesh_shaders: Option<bool>) -> RequiredShaderCaps {
    let missing_barycentrics = barycentrics == Some(false);
    let missing_mesh_shaders = mesh_shaders == Some(false);
    if missing_barycentrics || missing_mesh_shaders {
        return RequiredShaderCaps::Refused {
            missing_barycentrics,
            missing_mesh_shaders,
        };
    }
    let barycentrics_unknown = barycentrics.is_none();
    let mesh_shaders_unknown = mesh_shaders.is_none();
    if barycentrics_unknown || mesh_shaders_unknown {
        return RequiredShaderCaps::Unknown {
            barycentrics_unknown,
            mesh_shaders_unknown,
        };
    }
    RequiredShaderCaps::Supported
}

fn shader_cap_names(barycentrics: bool, mesh_shaders: bool) -> &'static str {
    match (barycentrics, mesh_shaders) {
        (true, true) => "SV_Barycentrics and mesh shaders (SM 6.6)",
        (true, false) => "SV_Barycentrics",
        (false, true) => "mesh shaders (SM 6.6)",
        (false, false) => "required D3D12 shader capabilities",
    }
}

/// Under Wine/Proton these D3D12 shader capabilities come from vkd3d-proton
/// and the underlying Vulkan driver.
const WINE_SHADER_CAPS: &str = " Under Wine/Proton these capabilities come from vkd3d-proton: check that \
                                vkd3d-proton and the Vulkan driver are current.";

/// The text a run refused for missing `SV_Barycentrics` and/or SM 6.6 mesh
/// shaders stops with. There is no software fallback for either capability.
fn shader_caps_refusal(missing_barycentrics: bool, missing_mesh_shaders: bool, wine: bool) -> String {
    let missing = shader_cap_names(missing_barycentrics, missing_mesh_shaders);
    format!(
        "host device: unsupported GPU: it does not support {missing}, which translated pipelines require \
         (D3D12 would refuse them with E_INVALIDARG and the world would not draw). This is a missing GPU \
         capability, not a lost device. GPUs lacking required D3D12 shader capabilities (GTX 10-series, \
         RX 5000 / RDNA 1, Vega, many integrated GPUs) are not supported: {SUPPORTED_GPUS}.{}",
        if wine { WINE_SHADER_CAPS } else { "" }
    )
}

/// Stops the run on a host device missing `SV_Barycentrics` or mesh shaders
/// (SM 6.6), before `require_ray_queries` runs so cards without these
/// capabilities are not told `LARP_ALLOW_NO_RT=1` can bypass them.
fn automatic_shader_modes(mesh: Option<bool>, bary: Option<bool>, force_mesh: bool, force_bary: bool) -> (bool, bool) {
    (mesh != Some(true) || force_mesh, bary != Some(true) || force_bary)
}

fn require_shader_caps(device: &ID3D12Device) {
    let barycentrics = barycentrics_supported(device);
    let mesh = mesh_shaders_supported(device);
    let (emulation, no_barycentrics) = automatic_shader_modes(
        mesh, barycentrics,
        std::env::var_os("LARP_MESH_EMULATION").is_some_and(|v| v == "1"),
        std::env::var_os("LARP_NO_BARYCENTRICS").is_some_and(|v| v == "1"),
    );
    larp_shader::emit::set_mesh_emulation(emulation);
    larp_shader::emit::set_no_barycentrics(no_barycentrics);
    tracing::info!(?mesh, ?barycentrics, mesh_emulation = emulation, no_barycentrics,
        "automatic GPU compatibility profile");
    match required_shader_caps(barycentrics, mesh) {
        RequiredShaderCaps::Supported => {}
        RequiredShaderCaps::Refused { missing_barycentrics, missing_mesh_shaders } => {
            tracing::warn!(missing_barycentrics, missing_mesh_shaders, "host device: missing native features; enabling compatibility fallbacks");
        }
        RequiredShaderCaps::Unknown { barycentrics_unknown, mesh_shaders_unknown } => {
            tracing::warn!(barycentrics_unknown, mesh_shaders_unknown, "host device: incomplete feature probe; using conservative fallback");
        }
    }
}

#[test]
fn automatic_shader_modes_respect_hardware_and_explicit_forcing() {
    for mesh in [None, Some(false), Some(true)] {
        for bary in [None, Some(false), Some(true)] {
            for force_mesh in [false, true] {
                for force_bary in [false, true] {
                    let (emulate, approximate) = automatic_shader_modes(mesh, bary, force_mesh, force_bary);
                    assert_eq!(!emulate, mesh == Some(true) && !force_mesh);
                    assert_eq!(!approximate, bary == Some(true) && !force_bary);
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn required_shader_caps_covers_all_probe_combinations() {
    assert_eq!(required_shader_caps(Some(true), Some(true)), RequiredShaderCaps::Supported);

    assert_eq!(
        required_shader_caps(Some(false), Some(true)),
        RequiredShaderCaps::Refused {
            missing_barycentrics: true,
            missing_mesh_shaders: false,
        }
    );
    assert_eq!(
        required_shader_caps(Some(true), Some(false)),
        RequiredShaderCaps::Refused {
            missing_barycentrics: false,
            missing_mesh_shaders: true,
        }
    );
    assert_eq!(
        required_shader_caps(Some(false), Some(false)),
        RequiredShaderCaps::Refused {
            missing_barycentrics: true,
            missing_mesh_shaders: true,
        }
    );
    assert_eq!(
        required_shader_caps(Some(false), None),
        RequiredShaderCaps::Refused {
            missing_barycentrics: true,
            missing_mesh_shaders: false,
        }
    );
    assert_eq!(
        required_shader_caps(None, Some(false)),
        RequiredShaderCaps::Refused {
            missing_barycentrics: false,
            missing_mesh_shaders: true,
        }
    );

    assert_eq!(
        required_shader_caps(None, Some(true)),
        RequiredShaderCaps::Unknown {
            barycentrics_unknown: true,
            mesh_shaders_unknown: false,
        }
    );
    assert_eq!(
        required_shader_caps(Some(true), None),
        RequiredShaderCaps::Unknown {
            barycentrics_unknown: false,
            mesh_shaders_unknown: true,
        }
    );
    assert_eq!(
        required_shader_caps(None, None),
        RequiredShaderCaps::Unknown {
            barycentrics_unknown: true,
            mesh_shaders_unknown: true,
        }
    );
}

#[cfg(test)]
#[test]
fn shader_caps_refusal_names_missing_caps_and_cards() {
    for wine in [false, true] {
        let bary_only = shader_caps_refusal(true, false, wine);
        assert!(bary_only.contains("SV_Barycentrics"), "{bary_only}");
        assert!(!bary_only.contains("mesh shaders"), "{bary_only}");

        let mesh_only = shader_caps_refusal(false, true, wine);
        assert!(mesh_only.contains("mesh shaders (SM 6.6)"), "{mesh_only}");
        assert!(!mesh_only.contains("SV_Barycentrics"), "{mesh_only}");

        let both = shader_caps_refusal(true, true, wine);
        assert!(both.contains("SV_Barycentrics"), "{both}");
        assert!(both.contains("mesh shaders (SM 6.6)"), "{both}");

        for msg in [&bary_only, &mesh_only, &both] {
            for part in [
                "E_INVALIDARG",
                "This is a missing GPU capability, not a lost device.",
                "not a lost device",
                SUPPORTED_GPUS,
                "GTX 10-series",
                "RX 5000",
                "RDNA 1",
                "Vega",
                "integrated GPUs",
            ] {
                assert!(msg.contains(part), "{part:?} in {msg}");
            }
            assert!(!msg.contains("LARP_ALLOW_NO_RT"), "{msg}");
            assert!(!msg.contains("nodxr"), "{msg}");
            assert!(!msg.to_ascii_lowercase().contains("dxr"), "{msg}");
            if wine {
                assert!(msg.contains("vkd3d"), "{msg}");
                assert!(msg.contains("Vulkan"), "{msg}");
            } else {
                assert!(!msg.contains("vkd3d"), "{msg}");
            }
        }
    }
}

/// What a host device's ray-tracing tier means for a run.
#[derive(Debug, PartialEq, Eq)]
enum RayQueries {
    /// Tier 1.1 or above: the host runs the title's ray queries.
    Supported,
    /// Tier 1.0: the title reaches gameplay, but host ray tracing is off
    /// (`crate::rt` needs 1.1), so indirectly lit places go dark.
    Partial,
    /// The tier could not be read: the run goes on, host ray tracing off.
    Unknown,
    /// No ray tracing, run anyway (`LARP_ALLOW_NO_RT`).
    AllowedWithout,
    /// No ray tracing: the run stops before the title stalls or crashes in
    /// its first 3D scene.
    Refused,
}

/// The verdict for a device whose ray-tracing tier (`D3D12_RAYTRACING_TIER`,
/// e.g. 11 for 1.1) is `tier` (`None`: the query failed), given
/// `LARP_ALLOW_NO_RT`.
fn ray_queries(tier: Option<i32>, allow_without: bool) -> RayQueries {
    match tier {
        None => RayQueries::Unknown,
        Some(t) if t >= D3D12_RAYTRACING_TIER_1_1.0 => RayQueries::Supported,
        Some(t) if t >= D3D12_RAYTRACING_TIER_1_0.0 => RayQueries::Partial,
        Some(_) if allow_without => RayQueries::AllowedWithout,
        Some(_) => RayQueries::Refused,
    }
}

/// The device's ray-tracing tier (`D3D12_OPTIONS5.RaytracingTier`), `None`
/// if the query fails.
pub(crate) fn raytracing_tier(device: &ID3D12Device) -> Option<i32> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: a plain query into a struct of its size.
    let asked = unsafe {
        device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, (&raw mut options).cast(), size_of_val(&options) as u32)
    };
    asked.is_ok().then_some(options.RaytracingTier.0)
}

/// A ray-tracing tier as it is written, `1.1` for 11.
pub(crate) fn tier_text(tier: i32) -> String {
    format!("{}.{}", tier / 10, tier % 10)
}

/// Where the GPUs larp supports are listed.
const SUPPORTED_GPUS: &str = "https://github.com/larpcity/larp/blob/main/docs/troubleshooting-and-crashes.md";

/// Under Wine/Proton the tier is vkd3d-proton's answer, which settings can
/// lower on a capable card.
const WINE_TIER: &str = " Under Wine/Proton the tier comes from vkd3d-proton: check that VKD3D_CONFIG has no \
                         `nodxr` and that the driver is current.";

/// The text a refused run stops with: the tier found, what larp needs, the
/// cards it hits, where the supported GPUs are listed and how to run anyway.
fn ray_queries_refusal(tier: i32, wine: bool) -> String {
    format!(
        "host device: unsupported GPU: it reports no DirectX ray tracing (DXR tier {}), and larp needs DXR \
         (tier 1.1 for full lighting); without it the title stalls or crashes once it reaches its first 3D scene. \
         This is a missing GPU capability, not a lost device. GPUs below DXR 1.1 (GTX 10- and 16-series, \
         RX 5000 / RDNA 1, many integrated GPUs) are not supported: {SUPPORTED_GPUS}. LARP_ALLOW_NO_RT=1 starts \
         the title anyway, with host ray tracing off.{}",
        tier_text(tier),
        if wine { WINE_TIER } else { "" }
    )
}

/// The warning a tier-1.0 run goes on with.
fn ray_queries_partial(wine: bool) -> String {
    format!(
        "host device: DXR tier 1.0: the title runs, but host ray tracing needs tier 1.1 and stays off, so \
         indirectly lit places are dark. GPUs below DXR 1.1 are not supported: {SUPPORTED_GPUS}.{}",
        if wine { WINE_TIER } else { "" }
    )
}

/// Stops the run on a host device with no ray tracing, unless
/// `LARP_ALLOW_NO_RT` allows it: the title's ray-traced work would otherwise
/// be dropped and the title led into a stall or crash. Warns at tier 1.0 or
/// when the tier can't be read. `create()` has one caller, `host()`, which
/// runs this; larp_shader's `Host` makes its own device and is not checked.
fn require_ray_queries(device: &ID3D12Device) {
    let tier = raytracing_tier(device);
    let wine = on_wine();
    let allow_no_rt = !std::env::var("LARP_ALLOW_NO_RT").is_ok_and(|v| v.trim() == "0");
    match ray_queries(tier, allow_no_rt) {
        RayQueries::Supported => {
            larp_shader::emit::sites::set_host_no_rt(false);
        }
        RayQueries::Partial => {
            larp_shader::emit::sites::set_host_no_rt(true);
            tracing::warn!("{}", ray_queries_partial(wine));
        }
        RayQueries::Unknown => {
            larp_shader::emit::sites::set_host_no_rt(true);
            tracing::warn!("host device: the ray-tracing tier could not be read; host ray tracing stays off")
        }
        RayQueries::AllowedWithout => {
            larp_shader::emit::sites::set_host_no_rt(true);
            tracing::warn!(
                tier = %tier_text(tier.unwrap_or(0)),
                rt_miss = larp_shader::emit::sites::missed(),
                "host device: no DXR, run anyway (LARP_ALLOW_NO_RT): host ray tracing is off; clean ray-query miss lowering active when rt_miss=true (LARP_RT_MISS=0 to disable)"
            );
        }
        RayQueries::Refused => {
            // The log is the process' stderr, so this one line reaches both.
            tracing::error!("{}", ray_queries_refusal(tier.unwrap_or(0), wine));
            // A test binary on such a box fails that test instead of leaving.
            if cfg!(test) {
                panic!("host device below DXR tier 1.0");
            }
            std::process::exit(EXIT_UNSUPPORTED_GPU);
        }
    }
}

/// The process' exit code for a GPU without ray tracing (not 3: that is
/// `abort()`'s on Windows and under Wine).
const EXIT_UNSUPPORTED_GPU: i32 = 78;

#[cfg(test)]
#[test]
fn only_a_device_without_ray_tracing_is_refused() {
    let none = Some(D3D12_RAYTRACING_TIER_NOT_SUPPORTED.0);
    assert_eq!(ray_queries(none, false), RayQueries::Refused);
    assert_eq!(ray_queries(none, true), RayQueries::AllowedWithout);
    for allow in [false, true] {
        assert_eq!(ray_queries(Some(D3D12_RAYTRACING_TIER_1_0.0), allow), RayQueries::Partial);
        assert_eq!(ray_queries(Some(D3D12_RAYTRACING_TIER_1_1.0), allow), RayQueries::Supported);
        assert_eq!(ray_queries(Some(D3D12_RAYTRACING_TIER_1_1.0 + 1), allow), RayQueries::Supported);
        assert_eq!(ray_queries(None, allow), RayQueries::Unknown);
    }
}

#[cfg(test)]
#[test]
fn the_refusal_names_the_tier_the_cards_and_the_way_round() {
    let native = ray_queries_refusal(D3D12_RAYTRACING_TIER_NOT_SUPPORTED.0, false);
    for part in ["DXR tier 0.0", "tier 1.1", "RX 5000", "LARP_ALLOW_NO_RT=1", "not a lost device", SUPPORTED_GPUS] {
        assert!(native.contains(part), "{part:?} in {native}");
    }
    assert!(!native.contains("vkd3d"), "{native}");
    assert!(ray_queries_refusal(0, true).contains("nodxr"));
    assert!(ray_queries_partial(true).contains("nodxr") && !ray_queries_partial(false).contains("nodxr"));
}

#[cfg(test)]
#[test]
fn tiers_are_written_as_their_version() {
    assert_eq!(tier_text(D3D12_RAYTRACING_TIER_1_1.0), "1.1");
    assert_eq!(tier_text(D3D12_RAYTRACING_TIER_1_0.0), "1.0");
    assert_eq!(tier_text(0), "0.0");
}

/// Native driver blob compatibility for the adapter selected by D3D12.
pub(crate) fn windows_pipeline_identity(adapter: &IDXGIAdapter3, pix: bool) -> Option<WindowsIdentity> {
    // SAFETY: the live adapter fills a descriptor with value fields.
    let desc = unsafe { adapter.GetDesc1() }.ok()?;
    // The LUID addresses this adapter in the current boot. Windows returns a
    // device interface path, which identifies the instance across boots.
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: desc.AdapterLuid,
            id: 0,
        },
        ..Default::default()
    };
    // SAFETY: the header starts a writable packet of its declared size.
    let status = unsafe { DisplayConfigGetDeviceInfo((&raw mut name).cast()) };
    let display_path = (status == 0).then_some(name.adapterDevicePath.as_slice());
    let (identity_name, used_description) = adapter_identity_name(&desc, display_path);
    if used_description {
        tracing::debug!(
            status,
            "host adapter: using DXGI description for native pipeline identity"
        );
    }
    // SAFETY: DXGI accepts this IID to report the selected adapter's driver
    // package version, shared by its D3D9, D3D11 and D3D12 UMDs since WDDM 2.3.
    let driver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
        .inspect_err(|error| tracing::debug!(%error, "host adapter: no driver package version"))
        .ok()? as u64;
    adapter_identity(&desc, &identity_name, driver, pix)
}

// A display-less adapter still has a stable DXGI description. Prefix it so
// it cannot collide with a display path; the identity also hashes its PCI IDs.
fn adapter_identity_name(
    desc: &DXGI_ADAPTER_DESC1,
    display_path: Option<&[u16]>,
) -> (Vec<u16>, bool) {
    if let Some(path) = display_path
        && let Some(end) = path.iter().position(|&unit| unit == 0).filter(|&end| end != 0)
    {
        return (path[..=end].to_vec(), false);
    }
    let mut name: Vec<u16> = "desc:".encode_utf16().collect();
    name.extend(
        desc.Description
            .iter()
            .copied()
            .take_while(|&unit| unit != 0),
    );
    name.push(0);
    (name, true)
}

fn adapter_identity(desc: &DXGI_ADAPTER_DESC1, name: &[u16], driver: u64, pix: bool) -> Option<WindowsIdentity> {
    if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 | DXGI_ADAPTER_FLAG_REMOTE.0) as u32 != 0
        || desc.VendorId == 0
        || desc.DeviceId == 0
        || driver == 0
    {
        return None;
    }
    let end = name.iter().position(|&unit| unit == 0).filter(|&end| end != 0)?;
    let mut hash = blake3::Hasher::new();
    for id in [desc.VendorId, desc.DeviceId, desc.SubSysId, desc.Revision] {
        hash.update(&id.to_le_bytes());
    }
    for &unit in &name[..end] {
        let unit = u8::try_from(unit).map_or(unit, |ascii| u16::from(ascii.to_ascii_lowercase()));
        hash.update(&unit.to_le_bytes());
    }
    Some(WindowsIdentity { adapter: *hash.finalize().as_bytes(), driver, pix })
}

#[cfg(test)]
#[test]
fn windows_pipeline_identity_uses_device_instance_across_luid_changes() {
    let mut desc = DXGI_ADAPTER_DESC1 { VendorId: 1, DeviceId: 2, ..Default::default() };
    let a = adapter_identity(&desc, &[65, 0], 1, false).unwrap();
    desc.AdapterLuid.LowPart = 3;
    desc.AdapterLuid.HighPart = 4;
    let restarted = adapter_identity(&desc, &[65, 0], 1, false).unwrap();
    let recased = adapter_identity(&desc, &[97, 0], 1, false).unwrap();
    let other_adapter = adapter_identity(&desc, &[66, 0], 1, false).unwrap();
    assert_eq!(a.adapter, restarted.adapter);
    assert_eq!(a.adapter, recased.adapter);
    assert_ne!(a.adapter, other_adapter.adapter);
    assert!(adapter_identity(&desc, &[0], 1, false).is_none());
    assert!(adapter_identity(&desc, &[65], 1, false).is_none());
    assert!(adapter_identity(&desc, &[65, 0], 0, false).is_none());
}

#[cfg(test)]
#[test]
fn headless_adapters_are_named_by_their_description() {
    let mut desc = DXGI_ADAPTER_DESC1 {
        VendorId: 0x10de,
        DeviceId: 0x1f0b,
        ..Default::default()
    };
    desc.Description[..4].copy_from_slice(&[78, 86, 73, 0]);

    let (fallback, used_description) = adapter_identity_name(&desc, None);
    let expected: Vec<u16> = "desc:NVI".encode_utf16().chain([0]).collect();
    assert!(used_description);
    assert_eq!(fallback, expected);
    let (empty_path, used_description) = adapter_identity_name(&desc, Some(&[0, 0]));
    assert!(used_description);
    assert_eq!(empty_path, fallback);
    let (unterminated_path, used_description) = adapter_identity_name(&desc, Some(&[65]));
    assert!(used_description);
    assert_eq!(unterminated_path, fallback);
    let path = [65, 0];
    let (display_name, used_description) = adapter_identity_name(&desc, Some(&path));
    assert!(!used_description);
    assert_eq!(display_name, path);

    let identity = adapter_identity(&desc, &fallback, 1, false).unwrap();
    desc.AdapterLuid.LowPart = 3;
    desc.AdapterLuid.HighPart = 4;
    let (restarted_name, _) = adapter_identity_name(&desc, None);
    let restarted = adapter_identity(&desc, &restarted_name, 1, false).unwrap();
    assert_eq!(identity.adapter, restarted.adapter);

    desc.Description[0] = 110;
    let (recased_name, _) = adapter_identity_name(&desc, None);
    let recased = adapter_identity(&desc, &recased_name, 1, false).unwrap();
    assert_eq!(identity.adapter, recased.adapter);

    let other = DXGI_ADAPTER_DESC1 { VendorId: 0x10de, DeviceId: 0x1f02, ..desc };
    let (other_name, _) = adapter_identity_name(&other, None);
    let other_identity = adapter_identity(&other, &other_name, 1, false).unwrap();
    assert_ne!(identity.adapter, other_identity.adapter);
}

fn create() -> windows::core::Result<Host> {
    // Before the device: vkd3d-proton reads its options when it is made.
    crate::pipeline::prepare_host();
    // And PIX's capture libraries hook its making.
    crate::pix::load();
    // And NVIDIA's Aftermath takes no device made before it was enabled.
    #[cfg(feature = "aftermath")]
    crate::aftermath::enable();
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        // The debug layer under its switch, in every build: a fault that
        // shows only at a release build's frame times is looked for there.
        let debug = d3d12_debug_on();
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => match &layer {
                    Some(l) => {
                        l.EnableDebugLayer();
                        tracing::info!("D3D12 debug layer: on (LARP_D3D12_DEBUG)");
                    }
                    None => tracing::warn!(
                        "D3D12 debug layer: not available, no interface (LARP_D3D12_DEBUG)"
                    ),
                },
                Err(e) => tracing::warn!(error = %e, "D3D12 debug layer: not available (LARP_D3D12_DEBUG)"),
            }
            // GPU-based validation (`LARP_D3D12_GBV`): out-of-range
            // descriptor heap indices and the like become messages naming
            // the command instead of page faults. Without state tracking
            // (directly indexed textures are not transitioned).
            if d3d12_gbv_on()
                && let Some(l) = &layer
            {
                if let Ok(d1) = l.cast::<ID3D12Debug1>() {
                    d1.SetEnableGPUBasedValidation(true);
                    tracing::info!("D3D12 debug layer: GPU-based validation on (LARP_D3D12_GBV)");
                } else {
                    tracing::warn!(
                        "D3D12 debug layer: GPU-based validation not available (LARP_D3D12_GBV)"
                    );
                }
                if let Ok(d2) = l.cast::<ID3D12Debug2>() {
                    d2.SetGPUBasedValidationFlags(
                        D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                    );
                }
            }
        }
        // Device-removed data (the command that faulted, the faulting
        // address), read when the device is removed.
        if dred_on() {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                tracing::info!("device-removed data on (LARP_D3D12_DRED): breadcrumbs and page faults");
            } else {
                tracing::warn!("device-removed data asked (LARP_D3D12_DRED) but this D3D12 gave no settings for it");
            }
        }
        // Streamline, only on explicit opt-in (`LARP_FG_BACKEND=streamline`):
        // loaded before the device. Unset, nothing of it is loaded or run.
        if crate::slfg::backend_streamline() {
            crate::slfg::init();
        }
        tracing::info!(build = build_name(), "LarpCity (github.com/larpcity/larp): larp build {}", build_name());
        let native = !on_wine();
        // PIX can also launch this process with the GPU capturer already loaded.
        let pix = native
            && (crate::pix::capturing() || GetModuleHandleW(w!("WinPixGpuCapturer.dll")).is_ok());
        if pix || (native && GetModuleHandleW(w!("WinPixTimingCapturer.dll")).is_ok()) {
            crate::pix::mark_attached();
        }
        let device = create_host_device()?;
        // Before anything else has a static sampler.
        crate::pipeline::samplers::prime(&device);
        crate::tdr::log();
        #[cfg(feature = "aftermath")]
        crate::aftermath::initialize(&device);
        // The runtime's background work (the driver compiling shaders again
        // on the "D3D Background Thread"s, for minutes after pipelines were
        // made or loaded) is left as it is: while those threads ran, the
        // same shot took 1,000-1,200 ms a frame, and 830-950 ms from the
        // moment they stopped (one run), but whether
        // the card is slower with the shaders it then keeps is not known.
        // the widest wave the GPU runs: 32 (NVIDIA) gets console wave64 compute programs whose
        // cross-lane code stays in 32-lane halves translated for waves of 32
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        if device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut o1).cast(), size_of_val(&o1) as u32)
            .is_ok()
        {
            let requested = std::env::var("LARP_HOST_MAX_WAVE").ok();
            let effective = effective_host_max_wave(o1.WaveLaneCountMin, o1.WaveLaneCountMax, requested.as_deref());
            tracing::info!(min = o1.WaveLaneCountMin, max = o1.WaveLaneCountMax, effective, requested = ?requested, "host device: wave lanes");
            larp_shader::emit::set_host_wave_range(o1.WaveLaneCountMin, effective);
            if larp_shader::emit::host_wave64_only() {
                tracing::info!("Wave64-only adapter: partition physical waves into logical 32-lane waves for console Wave32 shaders");
            }
        }
        let messages = debug
            .then(|| device.cast::<ID3D12InfoQueue>().ok())
            .flatten();
        // With Streamline's frame generation the direct queue is made through
        // its device proxy (the native queue behind it is ours to submit on).
        let queue: ID3D12CommandQueue = match crate::slfg::device_made(&device) {
            Some(queue) => queue,
            None => device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?,
        };
        let compute: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: crate::queues::COMPUTE_TYPE,
            ..Default::default()
        })?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let compute_fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let copy_queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_COPY,
            ..Default::default()
        })?;
        let copy_fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let tiles_fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let rtv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let adapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid()))
            .ok();
        // NVIDIA's graphics stages read user data at rows the driver cannot know
        // (`larp_shader::emit::USER_ZERO`), whichever way the device was chosen.
        let adapter_desc = adapter.as_ref().and_then(|a| a.GetDesc1().ok());
        let vendor_id = adapter_desc.as_ref().map(|d| d.VendorId);
        let nvidia = vendor_id == Some(0x10de);
        larp_shader::emit::set_host_nvidia(nvidia);
        if larp_shader::emit::host_float_bits() != 0 {
            tracing::info!(
                bits = larp_shader::emit::host_float_bits(),
                "experimental host float forms enabled (LARP_HOST_FLOAT: FMax/FMin, med3 clamp, legacy_mul)"
            );
        }
        let is_amd = vendor_id == Some(0x1002);
        larp_shader::emit::set_host_amd(is_amd);
        let emulate_barycentrics = barycentrics_supported(&device) == Some(false)
            && mesh_shaders_supported(&device) == Some(false)
            && std::env::var("LARP_EMULATE_BARYCENTRICS").ok().as_deref() == Some("1");
        larp_shader::emit::set_emulate_barycentrics(emulate_barycentrics);
        tracing::info!(emulated = emulate_barycentrics, "host device: barycentrics emulation");
        let ps_keep_waterfall_default =
            is_amd && !on_wine() && barycentrics_supported(&device) == Some(false);
        larp_shader::emit::set_ps_keep_waterfall_default(ps_keep_waterfall_default);
        tracing::info!(
            default = ps_keep_waterfall_default,
            effective = larp_shader::emit::ps_keep_waterfall_enabled(),
            "shader translation: pixel waterfall policy (LARP_PS_KEEP_WATERFALL)"
        );
        if is_amd {
            tracing::info!(
                heap_first_lane = larp_shader::emit::heap_first_lane_enabled(),
                "host device: AMD GPU detected (AMD workarounds active; NVIDIA unaffected)"
            );
        }
        if let Some(programs) = larp_shader::emit::no_live_quads_key() {
            tracing::info!(
                programs,
                "shader translation: killed pixels leave at the kill, not with their quad (LARP_NO_LIVE_QUADS; 0 turns it off)"
            );
        }
        let unread = larp_shader::emit::no_live_quads_unread();
        if !unread.is_empty() {
            tracing::warn!(
                ?unread,
                "LARP_NO_LIVE_QUADS: entries that are no 16-digit shader hash (nor all); the value is read as unset unless all is in it"
            );
        }
        if native {
            set_windows_identity(adapter.as_ref().and_then(|adapter| windows_pipeline_identity(adapter, pix)));
        }
        say_card(adapter.as_ref());
        tracing::info!("host device: D3D12 device made");
        Ok(Host {
            device,
            queues: [queue, compute],
            fences: [fence, compute_fence],
            submitted: Mutex::new([0; 2]),
            signalled: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
            mesh_emu_fence: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
            ambient_fence: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
            waited: Mutex::new([0; 2]),
            ordered: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
            sends_made: std::sync::atomic::AtomicBool::new(false),
            sends_at: std::sync::atomic::AtomicU64::new(0),
            copy_queue,
            copy_fence,
            copy_sent: std::sync::atomic::AtomicU64::new(0),
            copy_waited: Mutex::new([0; 2]),
            tiles_fence,
            tiles_sent: std::sync::atomic::AtomicU64::new(0),
            tiles_waited: std::sync::atomic::AtomicU64::new(0),
            event,
            rtv_size,
            messages,
            presenter: Mutex::new(None),
            pix_queue_events: [Mutex::default(), Mutex::default()],
            adapter,
        })
    }
}

/// The log's `gpu` line: the card the host device is on, as a report needs
/// it: its name, its PCI ids, the driver's version as DXGI gives it (with
/// NVIDIA's public number for it on an NVIDIA card), its own memory and the
/// budget the system gives this process of it.
fn card_line(name: &str, vendor: u32, device: u32, driver: Option<u64>, own_mb: u64, budget_mb: Option<u64>) -> String {
    let driver = match driver {
        Some(v) => {
            let part = |shift: u32| (v >> shift) & 0xffff;
            let mut text = format!("driver {}.{}.{}.{}", part(48), part(32), part(16), part(0));
            if vendor == 0x10de {
                let public = Host::nvidia_driver_version_from_umd(v);
                text.push_str(&format!(" (NVIDIA {}.{:02})", public / 100, public % 100));
            }
            text
        }
        None => "driver version not given by the system".to_owned(),
    };
    let budget = match budget_mb {
        Some(mb) => format!("the system's budget for this process {mb} MB"),
        None => "budget not given by the system".to_owned(),
    };
    format!(
        "gpu            {name} (vendor {vendor:#06x}, device {device:#06x}), {driver}, {own_mb} MB of its own memory, {budget}"
    )
}

/// Says [`card_line`] for the host device's adapter in the log's summary
/// lines, and keeps it for the summary a crashed run ends with.
fn say_card(adapter: Option<&IDXGIAdapter3>) {
    // SAFETY: plain queries of a live adapter that fill our structures.
    let line = adapter.and_then(|adapter| unsafe {
        let desc = adapter.GetDesc1().ok()?;
        let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end]);
        let driver = adapter.CheckInterfaceSupport(&IDXGIDevice::IID).ok().map(|v| v as u64);
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let budget = adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
            .is_ok()
            .then_some(own.Budget >> 20);
        Some(card_line(
            name.trim(),
            desc.VendorId,
            desc.DeviceId,
            driver,
            (desc.DedicatedVideoMemory >> 20) as u64,
            budget,
        ))
    });
    let line = line.unwrap_or_else(|| "gpu            the adapter of the host device is not named by the system".to_owned());
    larp_core::runinfo::set("gpu", line["gpu".len()..].trim_start());
    println!("{line}");
}

#[cfg(test)]
#[test]
fn the_card_line_names_the_card_its_driver_and_its_memory() {
    assert_eq!(
        card_line("NVIDIA GeForce RTX 5060 Laptop GPU", 0x10de, 0x2d19, Some(0x0020_0000_000f_23b8), 7899, Some(7131)),
        "gpu            NVIDIA GeForce RTX 5060 Laptop GPU (vendor 0x10de, device 0x2d19), driver 32.0.15.9144 (NVIDIA \
         591.44), 7899 MB of its own memory, the system's budget for this process 7131 MB"
    );
    assert_eq!(
        card_line("AMD Radeon RX 7800 XT", 0x1002, 0x747e, None, 16_368, None),
        "gpu            AMD Radeon RX 7800 XT (vendor 0x1002, device 0x747e), driver version not given by the system, \
         16368 MB of its own memory, budget not given by the system"
    );
}

/// Selects the first high-performance hardware D3D12 adapter that supports
/// enhanced barriers (`#852`), so hybrid-GPU laptops do not stall on an iGPU
/// that lacks `D3D12_OPTIONS12.EnhancedBarriersSupported`. Falls back to the
/// default adapter if `IDXGIFactory6` enumeration yields none.
unsafe fn create_host_device() -> windows::core::Result<ID3D12Device> {
    let selected = std::env::var("LARP_ADAPTER").ok().filter(|v| !v.trim().is_empty());
    let mut last_err: Option<windows::core::Error> = None;
    let mut legacy_candidate: Option<ID3D12Device> = None;
    let requested = std::env::var("LARP_LEGACY_BARRIERS").ok();
    let force_legacy = requested.as_deref() == Some("1");
    let allow_legacy = requested.as_deref() != Some("0");
    if let Ok(factory) = unsafe { CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) } {
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe {
            factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(idx, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
        } {
            idx += 1;
            let desc = unsafe { adapter.GetDesc1() }.ok();
            if let Some(ref d) = desc
                && (d.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0
            {
                continue;
            }
            let name = desc
                .as_ref()
                .map(|d| {
                    let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..end])
                })
                .unwrap_or_else(|| format!("adapter #{idx}"));
            if selected.as_ref().is_some_and(|s| {
                let s = s.trim();
                s.parse::<u32>().map_or_else(|_| !name.to_lowercase().contains(&s.to_lowercase()), |n| n != idx - 1)
            }) {
                continue;
            }
            let vendor = desc.as_ref().map_or(0, |d| d.VendorId);
            let vram_mb = desc.as_ref().map_or(0, |d| d.DedicatedVideoMemory >> 20);
            let mut candidate: Option<ID3D12Device> = None;
            let created = unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut candidate) }
                .and_then(|()| candidate.ok_or_else(windows::core::Error::empty));
            match created {
                Ok(dev) => match if force_legacy {
                    Err(windows::core::Error::from(DXGI_ERROR_UNSUPPORTED))
                } else { enhanced_barriers(&dev) } {
                    Ok(()) => {
                        if let Some(ref d) = desc {
                            crate::mfg::set_device_adapter(d.AdapterLuid);
                        } else {
                            // SAFETY: live D3D12 device.
                            crate::mfg::set_device_adapter(unsafe { dev.GetAdapterLuid() });
                        }
                        tracing::info!(
                            adapter = %name,
                            vendor = format_args!("{vendor:#06x}"),
                            vram_mb,
                            "host device: selected high-performance adapter"
                        );
                        return Ok(dev);
                    }
                    Err(e) => {
                        tracing::info!(
                            adapter = %name,
                            vendor = format_args!("{vendor:#06x}"),
                            vram_mb,
                            error = %e,
                            legacy_fallback = allow_legacy,
                            "host device: adapter rejected by enhanced barrier selection"
                        );
                        last_err = Some(e);
                        if allow_legacy && legacy_candidate.is_none() {
                            match validate_legacy(&dev) {
                                Ok(()) => legacy_candidate = Some(dev),
                                Err(e) => {
                                    tracing::warn!(adapter = %name, error = %e, "host device: legacy barrier fallback unavailable on this adapter");
                                    last_err = Some(e);
                                }
                            }
                        }
                    }
                },
                Err(e) => {
                    tracing::info!(
                        adapter = %name,
                        vendor = format_args!("{vendor:#06x}"),
                        vram_mb,
                        error = %e,
                        "host device: skipping adapter (D3D12CreateDevice failed)"
                    );
                    last_err = Some(e);
                }
            }
        }
    }
    if let Some(device) = legacy_candidate {
        select_legacy(&device)?;
        return Ok(device);
    }
    if let Some(selected) = selected {
        return Err(last_err.unwrap_or_else(|| windows::core::Error::new(DXGI_ERROR_UNSUPPORTED, format!("requested adapter not available: {selected}"))));
    }
    let mut device: Option<ID3D12Device> = None;
    unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.map_err(|e| last_err.clone().unwrap_or(e))?;
    let device = device.ok_or_else(|| last_err.clone().unwrap_or_else(windows::core::Error::empty))?;
    if force_legacy {
        select_legacy(&device)?;
    } else if let Err(e) = enhanced_barriers(&device) {
        if !allow_legacy { return Err(last_err.unwrap_or(e)); }
        select_legacy(&device)?;
    }
    // SAFETY: live D3D12 device.
    crate::mfg::set_device_adapter(unsafe { device.GetAdapterLuid() });
    Ok(device)
}

fn validate_legacy(device: &ID3D12Device) -> windows::core::Result<()> {
    crate::allocators::closed_list(crate::allocators::DIRECT, device)?
        .cast::<ID3D12GraphicsCommandList7>().map(drop)
        .map_err(|e| windows::core::Error::new(e.code(), "legacy barriers require the command-list interface ID3D12GraphicsCommandList7; update the D3D12 runtime"))
}

fn select_legacy(device: &ID3D12Device) -> windows::core::Result<()> {
    validate_legacy(device)?;
    crate::barriers::legacy::enable();
    crate::mfg::set_device_adapter(unsafe { device.GetAdapterLuid() });
    tracing::warn!("host device: experimental legacy D3D12 barrier path selected; enhanced barriers unavailable or explicitly disabled");
    Ok(())
}

/// What the host device must have for the layer's barriers: D3D12 enhanced
/// barriers (`D3D12_OPTIONS12.EnhancedBarriersSupported`), and its lists as
/// `ID3D12GraphicsCommandList7`, whose `Barrier` records them. The title's
/// barrier groups and the layer's own waits go to the host as enhanced
/// barriers (`crate::barriers`), and a title texture's host texture is
/// made in the layout the title names, which `ID3D12Device10` takes. The
/// error names the missing one; a device without it is no host device.
fn enhanced_barriers(device: &ID3D12Device) -> windows::core::Result<()> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
    // SAFETY: writes `options` of the given size.
    let ok = unsafe {
        device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, (&raw mut options).cast(), size_of_val(&options) as u32)
            .is_ok()
    };
    if !ok || !options.EnhancedBarriersSupported.as_bool() {
        return Err(windows::core::Error::new(
            DXGI_ERROR_UNSUPPORTED,
            "the host device has no D3D12 enhanced barriers (D3D12_OPTIONS12.EnhancedBarriersSupported), which \
             the layer requires",
        ));
    }
    device.cast::<ID3D12Device10>().map_err(|e| {
        windows::core::Error::new(
            e.code(),
            "the host device is no ID3D12Device10 (D3D12 enhanced barriers: a texture made in a layout), which the \
             layer requires",
        )
    })?;
    crate::allocators::closed_list(crate::allocators::DIRECT, device)?
        .cast::<ID3D12GraphicsCommandList7>()
        .map(drop)
        .map_err(|e| {
            windows::core::Error::new(
                e.code(),
                "the host device's command lists are no ID3D12GraphicsCommandList7 (D3D12 enhanced barriers), \
                 which the layer requires",
            )
        })
}

/// Places of a list's `held_lately`.
const HELD_LATELY: usize = 8;

mod deferred_close;

/// A host command list, recorded from allocators of the threads that open
/// it (`crate::allocators`).
pub(crate) struct HostList {
    pub(crate) list: ID3D12GraphicsCommandList,
    close_job: deferred_close::DeferredClose,
    /// The same list as `ID3D12GraphicsCommandList7`, for its `Barrier`
    /// (`crate::barriers`): cast once when the list is made.
    pub(crate) list7: ID3D12GraphicsCommandList7,
    legacy_buffers: Mutex<crate::barriers::legacy::Buffers>,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    /// Copies the list holds (`Deferred::copies_held`), each at the place
    /// its address falls on, 0 for none: [`HostList::hold_copy`] of one of
    /// them returns with no lock. Written with `deferred` locked, and
    /// emptied with it ([`HostList::clear`]), so a copy found here is held.
    held_lately: [std::sync::atomic::AtomicUsize; HELD_LATELY],
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// The title textures the list names, by host copy: by a use of a
    /// command of the title's ([`HostList::uses`]) or by a barrier of the
    /// title's ([`HostList::stated`]). The list moves none of them itself
    /// (`crate::barriers`): what it reads and writes is for the order
    /// between the host queues ([`Touch`]). Holding the copies keeps every
    /// texture the list names alive until it is reset, even if the title
    /// releases the resource first.
    named: Mutex<FastMap<usize, Named>>,
    /// The layouts the list's title barriers leave their textures in, in
    /// recorded order: host copy, subresource range, host layout. Applied
    /// to the textures when the list is submitted
    /// ([`HostList::layouts_submitted`]).
    entries: Mutex<Vec<(std::sync::Arc<crate::resource::HostTexture>, [u32; 6], u32)>>,
    /// The textures of the layer's own that the list has out of their
    /// resting state now, each with the state it is in
    /// ([`HostList::own_use`]): back there before the list closes.
    away: Mutex<Vec<(std::sync::Arc<crate::resource::HostTexture>, u32)>>,
    /// True when `away` may be non-empty, so `own_back` skips locking `away`
    /// on lists that never moved an owned texture.
    has_away: std::sync::atomic::AtomicBool,
    /// True after a buffer/global barrier was recorded on the list, so
    /// [`HostList::skippable_after_steps`] does not skip submitting a list that
    /// carries barriers.
    has_barrier: std::sync::atomic::AtomicBool,
    /// True for title-owned command lists created by `crate::list`; false for
    /// internal layer lists (`present`, `rt`, `capture`, `passrec`), which
    /// record commands directly onto the host list without touching `deferred`.
    title: bool,
    /// True after the list has been opened for recording and not yet cleared
    /// by `clear()`, so `reset()` skips a redundant second `clear()` on lists
    /// already cleared in `release()`.
    dirty: std::sync::atomic::AtomicBool,
    /// The twins of depth textures the list's commands name
    /// ([`HostList::holds_twin`]), by twin.
    twins: Mutex<FastMap<usize, std::sync::Arc<crate::resource::Twin>>>,
    /// The pass that draws a depth plane's twin into the plane was
    /// recorded and left the list with its own heap, graphics root
    /// signature, pipeline, target, viewport, scissor and topology
    /// ([`HostList::pass_state_left`]).
    pass_state: std::sync::atomic::AtomicBool,
    /// How often the last use of a texture the list names changed
    /// ([`HostList::uses_key`]), and how often to one that writes it
    /// ([`HostList::texture_writes`]).
    uses_changed: std::sync::atomic::AtomicU64,
    texture_writes: std::sync::atomic::AtomicU64,
    /// The list that runs just before this one with the fills done on the
    /// card ([`fill_late`]), made when the list first has such fills:
    /// most lists never have one.
    prelude: OnceLock<Option<ID3D12GraphicsCommandList>>,
    /// For `crate::copyback`: the list that runs behind the submission
    /// this list ends, copying the textures read through readback buffers
    /// that it wrote, made when it is first needed.
    behind: OnceLock<Option<ID3D12GraphicsCommandList>>,
    /// The leases of the allocators the list, its prelude and its list
    /// behind were last recorded from ([`LEASE_LIST`], [`LEASE_PRELUDE`],
    /// [`LEASE_BEHIND`]), held until that recording is done with: the list
    /// is opened again, given back ([`HostList::release`]) or dropped. The
    /// list's is `None` once given back: it holds nothing to run then.
    leases: Mutex<[Option<crate::allocators::Lease>; 3]>,
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: Mutex<std::collections::BTreeSet<String>>,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted, and after
    /// it what the clamp notes about mesh records. In memory the CPU maps.
    budget: OnceLock<Option<(ID3D12Resource, usize)>>,
    /// The same words in the card's own memory ([`card_budget`]), which the
    /// clamp uses instead when there is one: zeroed in the list before its
    /// first clamp, its notes copied to `budget` when the list closes.
    card_budget: OnceLock<Option<ID3D12Resource>>,
    /// Device-local scratch buffer for clamped indirect arguments (`indirect`),
    /// grown to the largest indirect execution recorded on the list.
    indirect_args: Mutex<Option<(ID3D12Resource, u64)>>,
    /// A device-local buffer constant buffer views of the list read, filled by copies on the card ([`HostList::card_constants`]):
    /// the buffer, the bytes used, and whether it is in the constant buffer
    /// state (it decays to the common state when a submission has run).
    card_constants: Mutex<Option<(ID3D12Resource, u64, bool)>>,
    /// What those copies read: the host copy (its pointer) and the title
    /// addresses (from, to), for the order between the host queues
    /// ([`Touch`]).
    card_reads: Mutex<Vec<(usize, usize, usize)>>,
    /// What the title's list holds that this host list does not show, as
    /// [`Repeat`] bits; set when a submission takes it ([`HostList::mark`]).
    repeat: std::sync::atomic::AtomicU8,
    /// The hudless copy this list recorded (`crate::hudless`), taken at its submission.
    hudless: std::sync::atomic::AtomicU64,
    /// With [`fill_late`]: fills of this submission done on the card, in its
    /// prelude: the scratch chunk and the offset in it, the host copy and
    /// the offset in its buffer, the bytes.
    card_fills: Mutex<Vec<(ID3D12Resource, u64, std::sync::Arc<crate::shadow::Shadow>, u64, u64)>>,
    /// With [`copy_late`]: the ranges of host copies this submission's
    /// card copies write (copy, address, bytes), declared as shaders'
    /// writes are (`Step::GpuWrite`) so that the flight's landing puts
    /// them into title memory. Set anew at each submission of the list.
    card_declared: Mutex<Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>>,
    /// With [`refresh_late`]: the ranges of host copies this submission's
    /// card copies write from another copy (copy, address, bytes, the
    /// other copy), kept closed until the flight lands ([`Closed`]). Set
    /// anew at each submission of the list.
    card_closed: Mutex<Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, std::sync::Arc<crate::shadow::Shadow>)>>,
    /// The list's number ([`fresh_id`]), taken anew at every reset: two
    /// equal ones are the same list with no reset between.
    id: std::sync::atomic::AtomicU64,
    /// Moved wherever `Deferred::refreshed` is emptied while the list
    /// records: with [`HostList::id`], [`HostList::refresh_key`].
    refresh_epoch: std::sync::atomic::AtomicU64,
    /// Counts the list in [`ALIVE`] while it lives.
    _alive: Counted,
    /// The title's occlusion queries recorded into it (`crate::query`).
    queries: crate::query::OnList,
    /// Its timestamps of the card's clock, for the profiler's zones
    /// (`crate::cardzones`).
    pub(crate) zones: crate::cardzones::OnList,
    /// The texts of the markers `note_op` and `note_program` set, in order
    /// (for device-removed data without marker texts), with the host GPU
    /// range a copy reads.
    notes: Mutex<Vec<Note>>,
    close_trace: Mutex<(u64, std::collections::VecDeque<(u64, String)>)>,
    /// Open PIX `BeginEvent` depth currently recorded into `list` (for balanced `close`).
    pix_depth: std::sync::atomic::AtomicU32,
    /// With `LARP_GPU_TIMING`: a GPU timestamp before each noted command
    /// and at the end, and where they are read back.
    #[cfg(feature = "diagnostics")]
    stamps: OnceLock<Option<(ID3D12QueryHeap, ID3D12Resource)>>,
    /// What `crate::barriers` keeps of the list's draws and barrier calls
    /// (`crate::barriers::Marks`).
    #[cfg(feature = "diagnostics")]
    barrier_marks: Mutex<crate::barriers::Marks>,
    /// Whether any deferred emulated mesh draws are queued on this list.
    mesh_emu_holding: std::sync::atomic::AtomicBool,
    mesh_emu_used: std::sync::atomic::AtomicBool,
    ambient_used: std::sync::atomic::AtomicBool,
    /// Incremented each time `flush_mesh_emu` emits commands into `self.list`
    /// so `draw::State` knows its cached root signatures/PSOs/topology changed.
    mesh_emu_flush_gen: std::sync::atomic::AtomicU32,
}

/// An allocator and a closed list of their own (the card copies' lists,
/// [`Host::own_pair`]).
type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

/// The places in [`HostList::leases`].
const LEASE_LIST: usize = 0;
const LEASE_PRELUDE: usize = 1;
const LEASE_BEHIND: usize = 2;

/// Timestamps per list (diagnostics); commands past them are not timed.
#[cfg(feature = "diagnostics")]
pub(crate) const STAMPS: u32 = 4096;

/// A marker's text and the host range its command reads.
type Note = (String, Option<(u64, u64)>);

/// What a title list submitted holds beside its host list
/// (`crate::list`'s `taking`).
#[derive(Clone, Copy, Default)]
pub(crate) struct Repeat {
    /// The title recorded a wait for earlier work (pipeline sync 0x420)
    /// into it: the title's setup lists, run before a list that reuses a
    /// transient page another queue, or this one earlier in the frame,
    /// released. Its submission goes behind everything submitted before it
    /// on both host queues.
    pub(crate) syncs: bool,
    /// It is submitted again with no reset since its last submission: its
    /// host list is one given back, which is not run, and the wait is
    /// recorded anew.
    pub(crate) again: bool,
    /// And its first submission did work besides its syncs, which is not
    /// run again.
    pub(crate) worked: bool,
}

/// What a list does with a title texture ([`HostList::named`]).
struct Named {
    /// Held until the list is reset.
    _copy: std::sync::Arc<crate::resource::HostTexture>,
    /// The list's last use of it ([`HostList::uses`]): the legacy state
    /// of a use that writes it, [`TEXTURE_READ`] for any that reads it, 0
    /// with none yet; and the states of the uses since that last changed,
    /// together.
    last: u32,
    seen: u32,
    /// A command of the list writes it, or a barrier of the title's in the
    /// list takes it to a layout the title writes it in.
    write: bool,
}

impl Named {
    fn of(copy: &std::sync::Arc<crate::resource::HostTexture>) -> Named {
        Named { _copy: copy.clone(), last: 0, seen: 0, write: false }
    }
}

/// The host states in which a texture is written (target, unordered
/// access, depth write, stream out, copy and resolve destination, video
/// writes, ray-tracing structure): a list whose uses of a texture have
/// none of them only reads it.
const WRITE_STATES: u32 = 0x4 | 0x8 | 0x10 | 0x100 | 0x400 | 0x1000 | 0x2_0000 | 0x8_0000 | 0x40_0000 | 0x80_0000;

/// The pass that draws the twin of a depth plane into the plane: one
/// triangle over each mip of each slice, its pixel shader writing the
/// twin's texel as the depth, with the depth test "always" and no stencil
/// (the stencil plane is copied through a buffer and not touched here).
///
/// A 16-bit twin holds whole steps of 1/65535, and the depth written is
/// the step times the float nearest 1/65535 (0x37800080). That is how
/// The title's tiled lighting computes the depth of the
/// rectangles it then draws with the test "equal", one class of materials
/// a draw (all six of its vertex shaders multiply the class number by that
/// constant), so the pass and the draw give the host the same float, and
/// the host turns the same float into the same 24 bits. The step divided
/// by 65535 is another float for 512 of the 65,536 steps (none under 257),
/// and lands in another 24-bit step for 127 of them (none under 385).
pub(crate) const PLANE_CORNERS: &str = r#"
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
"#;
pub(crate) const PLANE_STEPS: &str = r#"
Texture2DArray<uint> twin : register(t0);
float plane(float4 p : SV_Position) : SV_Depth {
    return float(twin.Load(int4(int2(p.xy), 0, 0))) * asfloat(0x37800080);
}
"#;
pub(crate) const PLANE_FLOATS: &str = r#"
Texture2DArray<float> twin : register(t0);
float plane(float4 p : SV_Position) : SV_Depth {
    return twin.Load(int4(int2(p.xy), 0, 0));
}
"#;

/// Views of twins the pass reads, in a heap of ours used as a ring.
/// shortcut: a view must last until its list has run; with a pass for
/// each command that writes a twin of a depth plane (a handful a frame)
/// the ring is far from coming round.
const PLANE_VIEWS: u32 = 256;

/// What the pass draws with: the heap of its views of twins, and per kind
/// of twin (16-bit steps or floats) and depth format the root signature
/// and pipeline, made when first needed (`None`: the host refused).
struct PlanePass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for PlanePass {}
// SAFETY: as above.
unsafe impl Sync for PlanePass {}

fn plane_pass() -> Option<&'static PlanePass> {
    static PASS: OnceLock<Option<PlanePass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain heap creation and queries.
        unsafe {
            let views: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: PLANE_VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?;
            Some(PlanePass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: host.device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                made: Mutex::default(),
            })
        }
    })
    .as_ref()
}

/// Compiles function `entry` of `source` for `target` with the system's
/// compiler, as the indirect-argument clamp is (`crate::indirect`).
pub(crate) fn compile(
    source: &str,
    entry: windows::core::PCSTR,
    target: windows::core::PCSTR,
) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            windows::core::s!("larp"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe {
                std::slice::from_raw_parts(
                    errors.GetBufferPointer().cast::<u8>(),
                    errors.GetBufferSize(),
                )
            };
            tracing::warn!("shaders of ours: one did not compile: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

impl PlanePass {
    /// The root signature and pipeline for a twin of 16-bit steps (`steps`)
    /// or of floats and the depth format `format`.
    fn pipeline(&self, steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (steps, format.0)) {
            return pipeline.clone();
        }
        let pipeline = match Self::make(steps, format) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    steps,
                    format = format.0,
                    "depth planes: no pipeline to draw one from its twin; such planes stay as they are"
                );
                None
            }
        };
        made.push((steps, format.0, pipeline.clone()));
        pipeline
    }

    fn make(steps: bool, format: DXGI_FORMAT) -> windows::core::Result<PlanePipeline> {
        use windows::core::s;
        let device = &host().ok_or_else(windows::core::Error::empty)?.device;
        let vs = compile(PLANE_CORNERS, s!("corner"), s!("vs_5_1"))?;
        let source = if steps { PLANE_STEPS } else { PLANE_FLOATS };
        let ps = compile(source, s!("plane"), s!("ps_5_1"))?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        // SAFETY: `range` lives through serialization inside
        // `root_signature_from_params`; the PSO points at live data.
        unsafe {
            let range = D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
            };
            let param = D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &range,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            };
            let root = root_signature_from_params(device, &[param])?;
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // Every texel is written; stencil stays off.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                DSVFormat: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
            Ok((root, pipeline))
        }
    }
}

/// Records into `list` the pass that draws `plane`, the twin of the depth
/// plane of `depth`, into that plane: `depth` in the depth-write state,
/// `plane` readable by pixel shaders. The pass sets the list's descriptor
/// heap, graphics root signature, pipeline, depth target, viewport,
/// scissor and topology and puts none of them back: the list records
/// nothing of the title's after it, or has the title's state set again
/// (`HostList::pass_state_left`).
fn record_plane_pass(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    plane: &ID3D12Resource,
) {
    let (Some(host), Some(pass)) = (host(), plane_pass()) else {
        return;
    };
    // SAFETY: live resources.
    let (of, twin) = unsafe { (depth.GetDesc(), plane.GetDesc()) };
    // An R16 typeless twin (53) holds steps, read as R16_UINT (57); an R32
    // typeless one floats, read as R32_FLOAT (41). The depth view names
    // the depth-stencil format of the texture's family (44: 45, 19: 20).
    let steps = twin.Format.0 == 53;
    let format = DXGI_FORMAT(match of.Format.0 {
        44 => 45,
        19 => 20,
        typed => typed,
    });
    let Some((root, pipeline)) = pass.pipeline(steps, format) else {
        return;
    };
    let slices = u32::from(of.DepthOrArraySize);
    let mips = u32::from(of.MipLevels);
    if slices == 0 || mips == 0 {
        return;
    }
    // Bind invariant descriptor heap, root signature, PSO and topology once
    // before the (slice, mip) loop instead of re-binding on every subresource.
    // SAFETY: an open list; the pass's heap, root signature and pipeline live
    // for the process.
    unsafe {
        list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
        list.SetGraphicsRootSignature(&root);
        list.SetPipelineState(&pipeline);
        list.IASetPrimitiveTopology(
            windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
        );
    }
    for slice in 0..slices {
        for mip in 0..mips {
            let slot = pass.next.fetch_add(1, Ordering::Relaxed) % PLANE_VIEWS;
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(if steps { 57 } else { 41 }),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MostDetailedMip: mip,
                        MipLevels: 1,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            };
            let target = D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_DSV {
                        MipSlice: mip,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                    },
                },
                ..Default::default()
            };
            let target = host.dsv(depth, Some(&target));
            let (width, height) = ((of.Width >> mip).max(1) as u32, (of.Height >> mip).max(1));
            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: pass.cpu + (slot * pass.step) as usize,
            };
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: pass.gpu + u64::from(slot * pass.step),
            };
            // SAFETY: an open list; a slot of our heap; live resources and
            // objects (the pass's own live as long as the process).
            unsafe {
                host.device
                    .CreateShaderResourceView(plane, Some(&view), cpu);
                crate::shows::wrote(cpu, Some(plane), "as a pass's view of a plane");
                list.SetGraphicsRootDescriptorTable(0, gpu);
                list.OMSetRenderTargets(0, None, false, Some(&target));
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                list.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                }]);
                list.DrawInstanced(3, 1, 0, 0);
            }
            crate::resource::PLANES[0].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The subresources of a depth plane of `mips` by `slices` that a twin
/// copy of `sub` (a barrier's range, as the title gave it) names: an
/// index, every one for `u32::MAX`, or each mip and slice of a range. A
/// range's count may be `u32::MAX` (all that remain), so its end is
/// clamped to the shape, not added past it, as in `HostTexture::stated`;
/// an index or range outside the shape names none.
fn twin_copy_indices(sub: [u32; 6], mips: u32, slices: u32) -> Vec<u32> {
    let Some(count) = mips.checked_mul(slices) else {
        return Vec::new();
    };
    if sub[1] == 0 {
        return match sub[0] {
            u32::MAX => (0..count).collect(),
            index if index < count => vec![index],
            _ => Vec::new(),
        };
    }
    let mip_end = sub[0].saturating_add(sub[1]).min(mips);
    let slice_end = sub[2].saturating_add(sub[3]).min(slices);
    (sub[2]..slice_end).flat_map(|slice| (sub[0]..mip_end).map(move |mip| mip + slice * mips)).collect()
}

/// Records into `list` the copy of the subresources `sub` (a barrier's
/// range) of depth texture `depth` into its colour twin (`colour`) or of
/// the twin's into the depth texture, each side where a copy may read or
/// write it: textures of one size in one format family, which the host
/// copies as they are; or, for the twin of a stencil plane, that plane
/// alone and whole, through the twin's buffer.
fn record_twin_copy(
    list: &ID3D12GraphicsCommandList,
    depth: &crate::resource::HostTexture,
    twin: &crate::resource::Twin,
    sub: [u32; 6],
    colour: bool,
) {
    let whole = sub == crate::barriers::WHOLE;
    let [mips, slices, _] = depth.shape();
    let depth = &depth.texture;
    let (from, to) = if colour {
        (depth, &twin.colour.texture)
    } else {
        (&twin.colour.texture, depth)
    };
    crate::resource::TWINS[2 + usize::from(colour)].fetch_add(1, Ordering::Relaxed);
    // shortcut: the depth plane's twin is not given the plane (that is a
    // pass the other way: the plane read by a shader, the twin as its
    // target). The twin then lacks what draws and clears wrote to the
    // plane since shaders last wrote the twin. In the title
    // nothing writes that plane but the twin's pass (its 192 draws against
    // it only test), so the twin lacks nothing. Counted.
    if colour && twin.plane.is_some() {
        crate::resource::PLANES[1].fetch_add(1, Ordering::Relaxed);
    }
    let subresource = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let Some(through) = &twin.through else {
        // SAFETY: an open list and two live textures of one shape.
        unsafe {
            if whole {
                list.CopyResource(to, from);
            } else {
                for index in twin_copy_indices(sub, mips, slices) {
                    list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &subresource(from, index), None);
                }
            }
        }
        return;
    };
    // A stencil plane and its twin: each mip and slice of the plane goes
    // into the buffer, laid out as the host lays the plane out for copies,
    // and from the buffer into the other texture, whole subresources both
    // times. In the depth texture the stencil plane's subresources follow
    // the depth plane's; the twin has the one plane.
    let rows = &twin.through_rows;
    let planes = rows.len() as u32;
    if planes == 0 {
        return;
    }
    let (first_from, first_to) = if colour { (planes, 0) } else { (0, planes) };
    let placed = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(through) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, source, dest) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer was made as big
    // as these footprints, and rests in the common state between copies.
    unsafe {
        list.ResourceBarrier(&[transition(through, common, dest)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_from + i as u32;
            list.CopyTextureRegion(&placed(row), 0, 0, 0, &subresource(from, index), None);
        }
        list.ResourceBarrier(&[transition(through, dest, source)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_to + i as u32;
            list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &placed(row), None);
        }
        list.ResourceBarrier(&[transition(through, source, common)]);
    }
}

#[cfg(test)]
mod twin_copy_indices_tests {
    use super::twin_copy_indices;

    /// What the copy named before the range was clamped, for a range whose
    /// sums do not overflow.
    fn unclamped(sub: [u32; 6], mips: u32, slices: u32) -> Vec<u32> {
        let mut indices = Vec::new();
        for slice in sub[2]..(sub[2] + sub[3]).min(slices) {
            for mip in sub[0]..(sub[0] + sub[1]).min(mips) {
                indices.push(mip + slice * mips);
            }
        }
        indices
    }

    #[test]
    fn a_range_inside_the_shape_names_what_it_named_before() {
        for sub in [[0, 1, 0, 1, 0, 1], [1, 2, 0, 3, 0, 1], [0, 4, 2, 1, 0, 1], [2, 5, 1, 9, 0, 1]] {
            assert_eq!(twin_copy_indices(sub, 4, 3), unclamped(sub, 4, 3), "{sub:?}");
        }
        assert_eq!(twin_copy_indices([1, 2, 1, 2, 0, 1], 4, 3), [5, 6, 9, 10]);
    }

    #[test]
    fn all_that_remain_after_a_first_mip_or_slice_is_clamped_to_the_shape() {
        assert_eq!(twin_copy_indices([1, u32::MAX, 0, 1, 0, 1], 4, 3), [1, 2, 3]);
        assert_eq!(twin_copy_indices([0, 1, 1, u32::MAX, 0, 1], 4, 3), [4, 8]);
        assert_eq!(twin_copy_indices([3, u32::MAX, 2, u32::MAX, 0, 1], 4, 3), [11]);
    }

    #[test]
    fn an_index_names_itself_inside_the_shape_and_none_outside_it() {
        assert_eq!(twin_copy_indices([11, 0, 0, 0, 0, 0], 4, 3), [11]);
        assert!(twin_copy_indices([12, 0, 0, 0, 0, 0], 4, 3).is_empty());
        assert_eq!(twin_copy_indices([u32::MAX, 0, 0, 0, 0, 0], 2, 2), [0, 1, 2, 3]);
    }

    #[test]
    fn a_range_starting_past_the_shape_or_of_no_slices_names_none() {
        assert!(twin_copy_indices([4, 1, 0, 1, 0, 1], 4, 3).is_empty());
        assert!(twin_copy_indices([0, 1, 3, 1, 0, 1], 4, 3).is_empty());
        assert!(twin_copy_indices([0, 1, 0, 0, 0, 1], 4, 3).is_empty());
        assert!(twin_copy_indices([0, 1, 0, 1, 0, 1], u32::MAX, u32::MAX).is_empty());
    }
}

/// Whether device-removed data is on (`LARP_D3D12_DRED`, in every
/// build): the runtime keeps each list's commands by kind and how far the
/// card came in it, and names what a faulting address lies in. A diagnostics
/// build notes every command for it ([`HostList::note_op`]); a build
/// without, the program of each of the title's draws and dispatches
/// ([`HostList::note_program`]), so the report of either names the programs
/// the card stood in.
pub(crate) fn dred_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_D3D12_DRED"))
}

/// Indirect mesh dispatches since the last frame line: the largest group
/// count a record asked for, and the groups asked in all (from the lists'
/// budget buffers, a run late).
static MESH_GROUPS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The indirect budget the lists spent since the last frame line (a run
/// late, as [`MESH_GROUPS`]): the most one list's run spent, and the runs
/// that spent all of it (their later records ran empty).
static BUDGET_SPENT: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the clamp noted about the records it bounded (budget words 5 and
/// 6, taken as [`MESH_GROUPS`] is): those whose counts it changed, and
/// all.
static CLAMP_NOTES: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// `LARP_GPU_TIMING`: whether the timing run is on. In every build a
/// queue's submissions then wait for the card one by one ([`late`] is off).
/// In a diagnostics build each list of a submission also runs and is timed
/// on its own, slow ones logged with their commands (the commands are noted
/// with `LARP_D3D12_DRED` on). Read once per run.
fn timing_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_GPU_TIMING"))
}

/// [`timing_on`] for the other modules.
#[cfg(feature = "diagnostics")]
pub(crate) fn timing_run() -> bool {
    timing_on()
}

/// The heap a host resource was made in, as the device says
/// (diagnostics): its type, and for a custom heap its memory pool (L0 the
/// PC's memory, L1 the card's) and CPU page property.
#[cfg(feature = "diagnostics")]
pub(crate) fn heap_kind(resource: &ID3D12Resource) -> String {
    let mut heap = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: a plain query of a live resource.
    if unsafe { resource.GetHeapProperties(Some(&mut heap), None) }.is_err() {
        return "heap unknown (reserved?)".into();
    }
    match heap.Type.0 {
        1 => "default".into(),
        2 => "upload (PC memory)".into(),
        3 => "readback (PC memory)".into(),
        5 => "gpu-upload (card memory)".into(),
        4 => format!(
            "custom {} cpu-page {}",
            match heap.MemoryPoolPreference.0 {
                1 => "L0 (PC memory)",
                2 => "L1 (card memory)",
                _ => "pool unknown",
            },
            match heap.CPUPageProperty.0 {
                1 => "not-available",
                2 => "write-combine",
                3 => "write-back",
                _ => "unknown",
            }
        ),
        t => format!("type {t}"),
    }
}

/// Whether host objects are named: with device-removed data on, whose
/// report names the allocations a page fault hit; with NVIDIA's Aftermath
/// on (`crate::aftermath`, a build with the `aftermath` feature), whose dump names the resource a faulting
/// address lay in, alive or destroyed; or with `LARP_NAME_OBJECTS` on
/// (in every build), for a report taken outside the program: the same dump
/// through Nsight's crash-dump monitor (under vkd3d-proton the names reach
/// the driver only with `debug_utils` in `VKD3D_CONFIG`).
/// `crate::aftermath::wanted`, in a build with the `aftermath` feature.
fn aftermath_wanted() -> bool {
    #[cfg(feature = "aftermath")]
    return crate::aftermath::wanted();
    #[cfg(not(feature = "aftermath"))]
    false
}

pub(crate) fn names_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        dred_on() || aftermath_wanted() || larp_core::switch::on("LARP_NAME_OBJECTS")
    })
}

/// Names a host object for such a report ([`names_on`]).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    if names_on()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
struct Counted {
    /// Not reset since it was made.
    fresh: std::sync::atomic::AtomicBool,
}

impl Counted {
    fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        self.used();
    }
}

/// A chunk of upload memory for lists' scratch data: the buffer, its
/// mapping and its host GPU address.
struct Chunk {
    buffer: ID3D12Resource,
    data: usize,
    gpu: u64,
    /// In a GPU upload heap ([`SCRATCH_ON_CARD`]): the card may copy into it
    /// ([`fill_late`]); an upload heap's buffer may only be read.
    card: bool,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Upload chunks handed out front to back: the chunks (each with its
/// bytes), the one in use and the bytes used in it.
#[derive(Default)]
struct Scratch {
    chunks: Vec<(Chunk, u64)>,
    current: usize,
    used: u64,
}

// SAFETY: the chunk pointers are persistent mappings of upload buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks(std::mem::take(&mut self.chunks));
    }
}

const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk: most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
const SCRATCH_FIRST: u64 = 256 << 10;
/// The most bytes of chunks kept while no list holds them.
const SPARE_MOST: u64 = 128 << 20;

// Lists share their scratch chunks: a list takes a chunk when it first
// needs one, a small one first, and gives all of them back when it is
// reset or dropped, for the next list ([`SPARE`]). A list that kept every
// chunk it ever took (4 MiB each) for as long as it lived, used or not,
// and the host lists of held submissions, which live for one submission,
// each making theirs anew: some 57 upload buffers of 4 MiB made, zeroed
// and freed per frame of gameplay.

/// The lists' scratch memory (what draws read of constant buffer views
/// filled at submission, root views not on a 256-byte line, made
/// rectangles, replay tables) is in the card's memory, mapped for the CPU
/// to write, where the host has such heaps.
///
/// Upload memory is where vkd3d-proton chooses: in the card's memory
/// through the large BAR, within a budget of a sixteenth of the card, as
/// long as nothing was ever made in a GPU upload heap; from the first such
/// buffer on (the walks' page directory, `crate::memory`, or windows with
/// [`crate::shadow`]'s mapped windows) every upload buffer made is in the
/// PC's memory ("UPLOAD_HEAP memory will not use ReBar memory because the
/// game has allocated memory from the GPU_UPLOAD_HEAP in the past",
/// `libs/vkd3d/memory.c`), and every draw's constants are read over the
/// bus. A buffer asked for in a GPU upload heap is in the card's memory
/// whatever was made before. The CPU only writes scratch memory (fills at
/// submission, tables when recording); nothing reads it back.
///
/// Scratch chunks made in the card's memory, and their bytes.
pub(crate) static SCRATCH_ON_CARD: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A buffer of `size` bytes for scratch memory: in the card's memory
/// ([`SCRATCH_ON_CARD`]) if the host can, else upload memory.
#[track_caller]
fn scratch_buffer(host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8, bool)> {
    if let Some((buffer, data)) = host.card_mapped_buffer(Pool::Bind, size) {
        crate::made::at("card-mapped buffer", size);
        SCRATCH_ON_CARD[0].fetch_add(1, Ordering::Relaxed);
        SCRATCH_ON_CARD[1].fetch_add(size, Ordering::Relaxed);
        return Some((buffer, data, true));
    }
    host.upload_buffer(Pool::Bind, size).map(|(buffer, data)| (buffer, data, false))
}

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
struct Spare<T> {
    kept: Vec<(T, u64)>,
    bytes: u64,
}

impl<T> Spare<T> {
    const fn new() -> Self {
        Spare { kept: Vec::new(), bytes: 0 }
    }

    /// A kept thing of `size` bytes, the one given last.
    fn take(&mut self, size: u64) -> Option<T> {
        let at = self.kept.iter().rposition(|(_, s)| *s == size)?;
        self.bytes -= size;
        Some(self.kept.remove(at).0)
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }
}

/// Scratch chunks no list holds.
static SPARE: Mutex<Spare<Chunk>> = Mutex::new(Spare::new());

/// A scratch chunk of `size` bytes: one kept ([`SPARE`]) or a new one.
fn take_chunk(host: &Host, size: u64) -> Option<Chunk> {
    if let Some(chunk) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size)
    {
        ALIVE[3].fetch_sub(1, Ordering::Relaxed);
        ALIVE[4].fetch_sub(size, Ordering::Relaxed);
        ALIVE[5].fetch_add(1, Ordering::Relaxed);
        return Some(chunk);
    }
    let (buffer, data, card) = scratch_buffer(host, size)?;
    name(&buffer, || "list scratch".into());
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    Some(Chunk {
        buffer,
        data: data as usize,
        gpu,
        card,
    })
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`SPARE_MOST`] and
/// without the pool.
fn give_chunks(chunks: Vec<(Chunk, u64)>) {
    if chunks.is_empty() {
        return;
    }
    let mut freed = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, size) in chunks {
            match spare.give(chunk, size, SPARE_MOST) {
                None => {
                    ALIVE[3].fetch_add(1, Ordering::Relaxed);
                    ALIVE[4].fetch_add(size, Ordering::Relaxed);
                }
                Some(chunk) => {
                    ALIVE[1].fetch_sub(1, Ordering::Relaxed);
                    ALIVE[2].fetch_sub(size, Ordering::Relaxed);
                    freed.push(chunk);
                }
            }
        }
    }
    // Freed outside the lock.
    drop(freed);
}

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    fetch: Prelude,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    /// One dword per piece compared, set where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    differs: (ID3D12Resource, usize, u64),
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    fetched: Option<(ID3D12Resource, usize, u64)>,
    /// The dwords of `differs` taken by plans whose results were not read
    /// yet.
    taken: u32,
    /// Plans made and not done with (`Host::card_done`).
    out: u32,
    /// The fetch inside flights ([`inflight_fetch`]), if it is on and was
    /// made.
    inflight: Option<CardInflight>,
}

/// What the fetch inside flights needs ([`inflight_fetch`], [`CARD_FETCH`]).
struct CardInflight {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    /// PC memory, mapped (buffer, mapping, bytes): dword 0 the counter of
    /// tickets, then one dword per dword of `CardWork::differs`, the entry
    /// of that piece.
    table: (ID3D12Resource, usize, u64),
    /// PC memory, mapped (buffer, mapping, slots of [`INFLIGHT_SLOT`]
    /// bytes): where the pieces come down.
    fetched: (ID3D12Resource, usize, u32),
    /// Every ticket below it belongs to a landed flight: its slot may be
    /// written over. Raised by the thread that lands flights; read when a
    /// compare's list is recorded (an older value only gives fewer slots).
    landed: u32,
    /// What fetches the old way brought (copy, offsets, and the highest
    /// send whose lists were surely on the queue ahead of the fetch: its
    /// order of the queue less one). A flight sent at or before that ran
    /// ahead of the fetch, so the CPU's side holds those bytes as the card
    /// had them after the flight, or newer: the flight's own slot is older
    /// there and is not merged there. Dropped once every flight sent up to
    /// it has landed.
    brought: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)>,
}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, used only
// under the submission lock.
unsafe impl Send for CardWork {}

static CARD_WORK: Mutex<Option<CardWork>> = Mutex::new(None);

pub(crate) fn root_param_constants(
    shader_register: u32,
    num_32bit_values: u32,
) -> D3D12_ROOT_PARAMETER {
    D3D12_ROOT_PARAMETER {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: shader_register,
                RegisterSpace: 0,
                Num32BitValues: num_32bit_values,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

pub(crate) fn root_param_descriptor(
    parameter_type: D3D12_ROOT_PARAMETER_TYPE,
    shader_register: u32,
) -> D3D12_ROOT_PARAMETER {
    D3D12_ROOT_PARAMETER {
        ParameterType: parameter_type,
        Anonymous: D3D12_ROOT_PARAMETER_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR {
                ShaderRegister: shader_register,
                RegisterSpace: 0,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

/// Serializes and creates a root signature from `params` without relying on
/// HLSL `[RootSignature(...)]`, which Wine's `vkd3d-shader` drops.
pub(crate) fn root_signature_from_params(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER],
) -> windows::core::Result<ID3D12RootSignature> {
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 0,
        pStaticSamplers: std::ptr::null(),
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    // SAFETY: `desc` points at the live `params` slice and the serialized
    // blob bytes are consumed completely before `blob` is dropped.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

pub(crate) fn card_compare_root_signature(
    device: &ID3D12Device,
) -> windows::core::Result<ID3D12RootSignature> {
    root_signature_from_params(
        device,
        &[
            root_param_constants(0, 6),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 1),
        ],
    )
}

/// [`CARD_FETCH`]'s root signature: 8 constants, the copy, the tickets'
/// table, the slots and the compare's results.
pub(crate) fn card_fetch_root_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    root_signature_from_params(
        device,
        &[
            root_param_constants(0, 8),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 1),
            root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 2),
        ],
    )
}

/// The compare of a declared range of a copy in the card's memory with
/// its bytes from before, a group of 64 threads per 64 KiB piece (cut at
/// multiples of 64 KiB of title memory, as `Shadow::card_piece` cuts
/// them): `differs` gets a dword per piece, 1 where a byte differs. The
/// constants: the first piece, where the copy starts in its piece 0, the
/// copy's buffer in bytes (a multiple of 64 KiB), the pieces, the first
/// piece's dword in `differs` in bytes, and 0 (the hashes are stored) or
/// else compared with those stored (2: and then stored). `hashes` holds
/// 16 bytes per piece: the hash of its bytes when they were last sent up
/// (or hashed whole, the first time). The offsets are widened to 16 bytes;
/// buffers are multiples of 64 KiB, and a piece flagged for a byte just
/// outside the range costs a fetch that finds nothing.
///
/// The threads take the piece's 16-byte steps in turn, 64 each, and their
/// hashes are summed. One thread per piece made 4,096 loads one after the
/// other, so a pass took milliseconds however few its pieces, and a wide
/// one left the card's load units waiting. A change in the steps of one
/// thread always changes that thread's hash; the last mixing keeps changes
/// in several threads from cancelling out in the sum.
/// Written with structured buffers of dwords, the root signature
/// [`card_compare_root_signature`]'s, a group's hashes summed by its first
/// thread from shared memory, no atomics there: the author's
/// `ByteAddressBuffer`/`Load4` form and embedded root signature are not
/// taken by Wine's own compiler (vkd3d-shader, `D3DCOMPILER_DLL=`); under Wine
/// Microsoft's is loaded. Whether Wine's takes the shared memory and
/// the group barrier is not checked. A compile failure turns copies in the
/// card's memory off (`make_card_work`).
/// shortcut: the final mixing is not one-to-one, so a change in one thread's
/// steps changes its hash before that mixing, not certainly after it.

pub(crate) const CARD_COMPARE_WIDE: &str = r#"
cbuffer Span : register(b0) {
    uint first;
    uint skew;
    uint size;
    uint pieces;
    uint out_at;
    uint compare;
};
StructuredBuffer<uint> now : register(t0);
RWStructuredBuffer<uint> hashes : register(u0);
RWStructuredBuffer<uint> differs : register(u1);
groupshared uint4 part[64];
[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint t : SV_GroupIndex) {
    uint piece = first + group.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) ^ ((t + 1u) * 0x9E3779B1u);
    [loop]
    for (uint at = lo + t * 16u; at < hi; at += 1024u) {
        uint w = at / 4u;
        uint4 v = uint4(now[w], now[w + 1u], now[w + 2u], now[w + 3u]);
        h = (h ^ v) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    // Two rounds in which every word goes into every other.
    h = (h ^ (h >> 16)) * 0x85EBCA6Bu;
    h += h.yzwx;
    h = (h ^ (h >> 13)) * 0xC2B2AE35u;
    h += h.zwxy;
    h ^= h >> 16;
    part[t] = h;
    GroupMemoryBarrierWithGroupSync();
    if (t != 0u || group.x >= pieces) return;
    uint4 all = uint4(0u, 0u, 0u, 0u);
    [loop]
    for (uint i = 0u; i < 64u; i++) {
        all += part[i];
    }
    uint hw = piece * 4u;
    if (compare != 0u) {
        uint4 old = uint4(hashes[hw], hashes[hw + 1u], hashes[hw + 2u], hashes[hw + 3u]);
        differs[(out_at / 4u) + group.x] = any(all != old) ? 1u : 0u;
        if (compare == 2u) {
            hashes[hw] = all.x;
            hashes[hw + 1u] = all.y;
            hashes[hw + 2u] = all.z;
            hashes[hw + 3u] = all.w;
        }
    } else {
        hashes[hw] = all.x;
        hashes[hw + 1u] = all.y;
        hashes[hw + 2u] = all.z;
        hashes[hw + 3u] = all.w;
    }
}
"#;

/// Whether the pieces a flight's compare flags come down to the PC inside
/// the flight itself: with [`late`].
///
/// With the relay the thread that lands flights fetched the flagged pieces
/// with a list of its own on the host's queue, the one the submitting
/// thread keeps filling: the fetch ran behind every flight sent meanwhile.
/// Measured on an RTX 3070 Laptop: 140.9 ms a frame of that thread waiting
/// for fetches, for 63 pieces (3.2 MB) in about five fetches, some 28 ms a
/// fetch spent queued behind newer flights; and the submitting thread
/// waited 81.7 ms a frame in "title memory read" settles for that thread.
///
/// So the compare's list does the fetch: right behind the
/// compare, [`CARD_FETCH`] copies each piece it flagged into a slot of a
/// buffer in the PC's memory ([`CardInflight`]), so when the flight's fence
/// is reached its bytes are there, and the landing merges them
/// (`Shadow::card_merge_relay`) with no list, signal or wait of its own.
/// The merge's "fetched after" is the flight's own send number
/// (`CardPlan::sent_as`): see [`Host::relay_card_back`] for why that is
/// exact and when a landing falls back to the old fetch.
///
/// One run (RTX 5090, fetching inside flights): 1,446 pieces (89 MB) a frame merged with no
/// fetch of their own, none fetched the old way, none overflowing the
/// slots; the relay's waits for fetches went from 78.8 ms a frame (in an earlier run) to
/// 0, the settles for title memory read from 77 to 44 ms a frame, the frame
/// from 255-310 ms to 210-232 ms, the picture right. What it costs where
/// nothing is flagged: one dispatch of one group per compared piece, behind
/// the compare in the same list, that writes the piece's table entry.
fn inflight_fetch() -> bool {
    late()
}

/// The bytes of the PC's memory pieces fetched inside flights go to
/// ([`inflight_fetch`]): 64 MiB, 1,024 slots ([`inflight_slots`]). A
/// flight whose flagged pieces find no free slot lands the old way.
const INFLIGHT_FETCH_BYTES: u64 = 64 << 20;

/// A slot of [`CARD_FETCH`]: a 64 KiB piece as the compare cuts it, widened
/// to 16 bytes at both ends (one more 16-byte step where the copy does not
/// start at a multiple of 16 in its piece).
pub(crate) const INFLIGHT_SLOT: u64 = (64 << 10) + 16;

/// The slots for `bytes` asked of [`INFLIGHT_FETCH_BYTES`]: one per 64 KiB,
/// rounded down to a power of two (at least 1, at most 2^15: the shader's
/// byte offsets into the slots are 32-bit), so that
/// `ticket % slots` runs on without a jump when the 32-bit ticket wraps
/// (2^32 is a multiple of it; with 1,023 slots it would jump by 4 and two
/// tickets in the air could share a slot). The buffer is `slots` times
/// [`INFLIGHT_SLOT`], a little over `bytes`.
pub(crate) fn inflight_slots(bytes: u64) -> u32 {
    let wanted = (bytes >> 16).clamp(1, 1 << 15);
    1u32 << (63 - wanted.leading_zeros())
}

/// [`CARD_FETCH`]'s table entry for a piece the compare did not flag.
pub(crate) const INFLIGHT_NONE: u32 = 0xffff_ffff;

/// Where piece `i` of `span` starts in its [`CARD_FETCH`] slot, as an
/// offset of the copy: the compare's lower bound of the piece, widened down
/// to 16 bytes ([`CARD_COMPARE_WIDE`], before clamping to the declared range).
/// What `Shadow::card_piece` gives for the piece lies at or above it, and
/// within [`INFLIGHT_SLOT`] of it.
pub(crate) fn inflight_piece_from(span: &crate::shadow::CardSpan, i: u32) -> usize {
    let lo = (span.first + i) as usize * 65536;
    let lo = lo.saturating_sub(span.skew as usize);
    lo & !15
}

/// Whether the ticket `k` of [`CARD_FETCH`]'s counter gets a slot, with
/// every ticket below `floor` landed and `slots` slots: the slot is
/// `k % slots`. The tickets of flights still in the air are at or above
/// `floor` (they are taken in the order the compares run, which is the
/// line's: two compares on different host queues are ordered by a wait,
/// [`meet`]; and flights land in the line's order), so two that get a
/// slot are fewer than `slots` apart and never share one. The arithmetic
/// of the shader.
pub(crate) fn inflight_gets_slot(k: u32, floor: u32, slots: u32) -> bool {
    k.wrapping_sub(floor) < slots
}

/// The fetch inside a flight ([`inflight_fetch`]), run in the compare's list
/// right behind the compare of a declared range (a UAV barrier between):
/// one group per piece (looping where a range has more than 65,535); where
/// `differs` flags the piece, its first thread takes a ticket of the
/// counter (`table`'s dword 0) and, if [`inflight_gets_slot`], the group
/// copies the piece, cut and widened as the compare hashes it, into slot
/// `ticket % slots` of `fetched`. Every piece's entry in `table` (dword 1 +
/// its dword in `differs`) is written: the ticket, also one that got no
/// slot (the landing repeats the test with the plan's `landed`), or
/// [`INFLIGHT_NONE`].
/// Written as [`CARD_COMPARE_WIDE`] is (structured buffers of dwords, the root
/// signature [`card_fetch_root_signature`]'s), not as the author's
/// `ByteAddressBuffer` form with an embedded root signature, which Wine's
/// own compiler does not take.
pub(crate) const CARD_FETCH: &str = r#"
#define SLOT 65552u
#define NONE 0xffffffffu
cbuffer Span : register(b0) {
    uint first;    // the first piece
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint pieces;
    uint out_at;   // the first piece's dword in `differs`, in bytes
    uint landed;   // every ticket below it is landed
    uint slots;    // slots of `fetched`
    uint groups;   // groups dispatched
};
StructuredBuffer<uint> now : register(t0);
RWStructuredBuffer<uint> differs : register(u0);
RWStructuredBuffer<uint> table : register(u1);
RWStructuredBuffer<uint> fetched : register(u2);
groupshared uint ticket;
[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint t : SV_GroupIndex) {
    [loop]
    for (uint i = group.x; i < pieces; i += groups) {
        if (t == 0u) {
            uint entry = NONE;
            if (differs[(out_at / 4u) + i] != 0u) {
                uint k;
                InterlockedAdd(table[0], 1u, k);
                entry = k;
            }
            table[1u + (out_at / 4u) + i] = entry;
            ticket = entry;
        }
        GroupMemoryBarrierWithGroupSync();
        uint k = ticket;
        GroupMemoryBarrierWithGroupSync();
        if (k != NONE && (k - landed) < slots) {
            uint piece = first + i;
            uint lo = piece * 65536u;
            lo = lo > skew ? lo - skew : 0u;
            uint hi = min((piece + 1u) * 65536u - skew, size);
            lo = lo & ~15u;
            hi = (hi + 15u) & ~15u;
            uint into = (k % slots) * (SLOT / 4u);
            [loop]
            for (uint at = lo + t * 16u; at < hi; at += 1024u) {
                uint w = at / 4u;
                uint d = into + (at - lo) / 4u;
                fetched[d] = now[w];
                fetched[d + 1u] = now[w + 1u];
                fetched[d + 2u] = now[w + 2u];
                fetched[d + 3u] = now[w + 3u];
            }
        }
    }
}
"#;

/// Since the last frame-rate line, of our own passes over copies in the
/// card's memory: hash passes after ranges were sent up, the pieces they
/// hashed, and compare passes after the lists.
static CARD_PASSES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// One declared range of a copy in the card's memory, in a submission.
struct CardRange {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    declared: (usize, usize),
    span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    at: u32,
    /// Whether the card compares it; else every piece is fetched.
    compared: bool,
}

/// What a submission does for copies in the card's memory.
struct CardPlan {
    ranges: Vec<CardRange>,
    /// The compare, run after the submission's lists.
    check: Option<ID3D12CommandList>,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    lists: Vec<(bool, Prelude)>,
    /// With [`late`], the number of this plan's send of changed ranges
    /// (`QUEUE_ORDER`); else 0.
    sent_as: u64,
    /// Whether the compare's list fetches the flagged pieces itself
    /// ([`inflight_fetch`]): every compared range has its [`CARD_FETCH`].
    inflight: bool,
    /// The `CardInflight::landed` its [`CARD_FETCH`] was told: which of its
    /// tickets got a slot ([`inflight_gets_slot`]).
    inflight_landed: u32,
}

/// What made a copy or fill step (`Step::Copy`, `Step::Fill`), for the
/// steps' counts (`crate::safecopy::steps_line`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum StepFrom {
    /// The title's buffer-region copy (`list.rs`, `copy_buffer_region`).
    CopyRegion,
    /// The title's copy of a whole buffer (`list.rs`, `copy_resource`).
    CopyResource,
    /// A constant buffer view in a descriptor table (`draw.rs`).
    FillTable,
    /// A root constant buffer view not on 256 bytes (`draw.rs`,
    /// `root_view`).
    FillRoot,
    /// A block the list handed out to the title (`draw.rs`,
    /// `upload_view`).
    FillUpload,
    /// A texture copy's source footprint in a buffer (`list.rs`).
    FillFootprint,
}

impl StepFrom {
    #[cfg(feature = "diagnostics")]
    pub(crate) const N: usize = 6;
    #[cfg(feature = "diagnostics")]
    pub(crate) const ALL: [StepFrom; Self::N] =
        [Self::CopyRegion, Self::CopyResource, Self::FillTable, Self::FillRoot, Self::FillUpload, Self::FillFootprint];

    #[cfg(feature = "diagnostics")]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::CopyRegion => "title buffer-region copies",
            Self::CopyResource => "title whole-buffer copies",
            Self::FillTable => "fills for table constant views",
            Self::FillRoot => "fills for root constant views not on 256 bytes",
            Self::FillUpload => "fills of upload blocks",
            Self::FillFootprint => "fills of texture copy footprints",
        }
    }
}

/// One piece of submission-time work, in recorded order.
enum Step {
    /// A copy into title memory (destination, source, bytes, what made
    /// it): the title's buffer copies, which later refreshes must see.
    Copy(usize, usize, usize, StepFrom),
    /// A copy of title memory into the list's own upload memory
    /// (destination, source, bytes, what made it).
    Fill(usize, usize, usize, StepFrom),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes. With who asked (diagnostics, `crate::askwhy`).
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize, Ask),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only.
    Host(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, reading title memory `(address, bytes)`.
    HostRead(usize, usize, Box<dyn Fn() + Send>),
    /// Shaders write a range (address, bytes) of a buffer's host copy.
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Brings exactly a range (address, bytes) of a buffer's host copy up
    /// to date, copied whole from title memory with nothing asked of the
    /// guards: a root view read by the engine's size (`crate::rootsize`).
    /// The checks of submissions sent ahead ([`late`]) take it as a read of
    /// title memory, as they take a `Refresh`; it is never done on the card
    /// behind the flights ([`plan_card_order`]).
    Exact(std::sync::Arc<crate::shadow::Shadow>, usize, usize, Ask),
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
struct Deferred {
    /// Destination, source, bytes.
    copies: Vec<Step>,
    uploads: Vec<ID3D12Resource>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    kept: Vec<windows::core::IUnknown>,
    /// The objects of `kept`, by interface pointer: each is kept once
    /// however often the list's commands name it.
    kept_ids: FastSet<usize>,
    /// Host copies whose card buffer is the layer's that the list's commands
    /// read or write, each once, by pointer ([`HostList::hold_copy`]).
    copies_held: FastMap<usize, std::sync::Arc<crate::shadow::Shadow>>,
    /// What else the list's commands need alive until it has run: a DLSS
    /// feature it evaluated (`crate::dlss`).
    held: Vec<Box<dyn std::any::Any + Send>>,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    refreshed: FastSet<(usize, usize, usize)>,
    /// Textures the list has used ([`HostList::first_use`]).
    textures: FastSet<usize>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    backs: Vec<(ID3D12Resource, usize, [usize; 3])>,
    /// For `crate::copyback`: the textures the list moved into a write
    /// state, by resource, with their host copies.
    wrote: FastMap<usize, std::sync::Arc<crate::resource::HostTexture>>,
    /// For `crate::copyback`: the copies into textures' readback buffers
    /// recorded behind the list's submission, counted once it has run.
    texture_backs: Vec<crate::copyback::Back>,
    /// For `crate::copyback`: the ranges of readback objects the list
    /// declared written, grouped by the copy for each generation.
    readbacks: Vec<crate::copyback::readbacks::Writes>,
    /// For `crate::copyback`: the copies of readback objects recorded
    /// behind the list's submission, landed once it has run.
    readback_backs: Vec<crate::copyback::readbacks::Back>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    budget_zeroed: bool,
    /// The bytes of the indirect scratch buffer the clamps of this
    /// recording wrote, from its start ([`HostList::indirect_slot`]).
    indirect_used: u64,
    /// Buffer objects (`crate::bufobj`) the list used while a write lock
    /// on them was open, each once: their bytes go up at its submission.
    open_uses: Vec<std::sync::Arc<crate::bufobj::Object>>,
    /// Fills of table constant views done at the list's close instead of
    /// as steps (`crate::fillclose`).
    at_close: crate::fillclose::AtClose,
    /// Diagnostics: the constants the list reads in the heap view, and
    /// their bytes at its submission (`crate::constcheck`).
    #[cfg(feature = "diagnostics")]
    heap_constants: crate::constcheck::Held,
    /// Diagnostics, with the fed heap's check: the ranges of the fed heap
    /// the list's binds read, compared at its submission with what went up
    /// (`crate::heapfeed::Reads`).
    #[cfg(feature = "diagnostics")]
    fed_reads: crate::heapfeed::Reads,
    /// The list ends at a bottom-of-pipe value write that a queue may wait
    /// for (`crate::list`'s cut at such a write): its submission signals
    /// the host queue's fence right behind it ([`Host::submit`]).
    ends_at_write: bool,
    /// Bitmasks of `mesh_emu` ring slots (0..64) currently left in
    /// `NON_PIXEL_SHADER_RESOURCE` (`output`, `slot_map`) or
    /// `INDIRECT_ARGUMENT` (`indirect`) on this command list so we never
    /// emit per-draw `-> COMMON` full-pipeline drains; transitioned back to
    /// `COMMON` once in `HostList::close()`.
    mesh_emu_out_srv: u64,
    mesh_emu_ind_arg: u64,
    mesh_emu_map_srv: u64,
    mesh_emu_compact_read: u64,
    mesh_emu_batch: Vec<crate::mesh_emu::PendingMeshDraw>,
    mesh_emu_batch_mask: u64,
    mesh_emu_om_tail: Vec<crate::mesh_emu::OmChange>,
}

impl Deferred {
    /// Holds `buffer` (`size` bytes of upload memory) until the list is
    /// reset.
    fn hold_upload(&mut self, buffer: ID3D12Resource, size: u64) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        self.upload_bytes += size;
        self.uploads.push(buffer);
    }
}

impl Deferred {
    /// What dropping it and taking a new one did, keeping the containers'
    /// capacity ([`Reuse`]): the counts of [`Drop`] first, then each field
    /// in the order of its declaration, the order they were dropped in.
    fn clear(&mut self) {
        let Deferred {
            copies,
            uploads,
            upload_bytes,
            kept,
            kept_ids,
            copies_held,
            held,
            refreshed,
            textures,
            writes,
            backs,
            wrote,
            texture_backs,
            readbacks,
            readback_backs,
            budget_zeroed,
            indirect_used,
            open_uses,
            at_close,
            #[cfg(feature = "diagnostics")]
            heap_constants,
            #[cfg(feature = "diagnostics")]
            fed_reads,
            ends_at_write,
            mesh_emu_out_srv,
            mesh_emu_ind_arg,
            mesh_emu_map_srv,
            mesh_emu_compact_read,
            mesh_emu_batch,
            mesh_emu_batch_mask,
            mesh_emu_om_tail,
        } = self;
        ALIVE[6].fetch_sub(uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(*upload_bytes, Ordering::Relaxed);
        copies.reuse();
        uploads.reuse();
        *upload_bytes = 0;
        kept.reuse();
        kept_ids.reuse();
        copies_held.reuse();
        held.reuse();
        refreshed.reuse();
        textures.reuse();
        writes.reuse();
        backs.reuse();
        wrote.reuse();
        texture_backs.reuse();
        readbacks.reuse();
        readback_backs.reuse();
        *budget_zeroed = false;
        *indirect_used = 0;
        open_uses.reuse();
        at_close.reuse();
        #[cfg(feature = "diagnostics")]
        heap_constants.reuse();
        #[cfg(feature = "diagnostics")]
        fed_reads.reuse();
        *ends_at_write = false;
        *mesh_emu_out_srv = 0;
        *mesh_emu_ind_arg = 0;
        *mesh_emu_map_srv = 0;
        *mesh_emu_compact_read = 0;
        mesh_emu_batch.clear();
        *mesh_emu_batch_mask = 0;
        mesh_emu_om_tail.clear();
    }
}

/// The most bytes of capacity one container of a list's ([`Deferred`],
/// `crate::draw::State`) keeps across the list's reset; one that grew
/// past it is let go and starts empty, as every one did before. A list's
/// reset dropped every container, and each recording grew them again
/// (a run's profile: heap allocation 6% of the recording threads'
/// samples, with the vectors' and maps' growth among it). The bound keeps
/// one large recording from holding its memory for the run on a host list
/// that later records little (host lists move between the title's lists
/// through `crate::list`'s idle ones; rtoff1 had 887 alive), and bounds
/// what clearing a map costs (it walks the map's whole capacity). Not
/// measured: how large lists' containers grow.
pub(crate) const KEEP_BYTES: usize = 256 << 10;

/// The per-list maps' and sets' hasher: their keys are pointers,
/// addresses and small numbers the layer makes, each mixed once
/// (`crate::descriptor::stage::KeyHasher`) in place of SipHash.
pub(crate) type FastHash = std::hash::BuildHasherDefault<crate::descriptor::stage::KeyHasher>;
pub(crate) type FastMap<K, V> = std::collections::HashMap<K, V, FastHash>;
pub(crate) type FastSet<K> = std::collections::HashSet<K, FastHash>;

/// Emptied for the next use, with its capacity kept up to [`KEEP_BYTES`].
/// The elements are dropped in the same order either way.
pub(crate) trait Reuse {
    fn reuse(&mut self);
}

impl<T> Reuse for Vec<T> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<T>()) > KEEP_BYTES {
            *self = Vec::new();
        } else {
            self.clear();
        }
    }
}

impl<K, V, S: Default> Reuse for std::collections::HashMap<K, V, S> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<(K, V)>()) > KEEP_BYTES {
            *self = Self::default();
        } else {
            self.clear();
        }
    }
}

impl<K, S: Default> Reuse for std::collections::HashSet<K, S> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<K>()) > KEEP_BYTES {
            *self = Self::default();
        } else {
            self.clear();
        }
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        ALIVE[6].fetch_sub(self.uploads.len() as u64, Ordering::Relaxed);
        ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
    }
}

/// Whether a queue's submissions go to the card without a wait for each:
/// always but in the timing run (`LARP_GPU_TIMING`, [`timing_on`]), which
/// waits for every list on its own, in a build without diagnostics too.
///
/// Every submission was prepared, sent, waited for and copied back before
/// the next one was looked at, so the card stood idle while we prepared
/// and we stood idle while it ran: in one run a frame of 446 ms is 134 ms of
/// preparing, 194 ms of waiting and 78 ms of copying back, one after the
/// other, on the one thread that submits.
///
/// So a queue's submission is sent and joins a line of "flights"
/// ([`Flight`]); the thread goes on to the next one while the card runs.
/// A thread of its own ([`relay_worker`]) lands flights as soon as the
/// card has run them, in the order they were sent and without the
/// submission lock: it fetches and merges what their shaders wrote to
/// copies in the card's memory, compares and merges the other copies,
/// frees the flights' ranges, and then does their read-backs, their
/// bottom-of-pipe writes and the fence signals behind them, in the line's
/// order. The submitting thread meanwhile prepares and sends the next
/// submissions. Where the title, or our own preparing, can observe what
/// the flights do, [`Host::settle`] waits until that thread has landed
/// what is in the air. Those points, exactly:
///
/// 1. a synchronous submission of ours ([`Host::execute`]): a read-back or
///    map of a texture, a clear or upload run at once;
/// 2. the next submission reads title memory that a flight's shaders may
///    write: a title buffer copy, a fill of upload memory, a texture's
///    memory, any step that runs code of ours on title memory
///    ([`late_blocked`]); a read that runs no code of ours waits only
///    until the flights that declared that memory have landed, not for
///    everything in the air (the walls of the first room were found drawn
///    in every run with this and in fewer than half without it);
/// 3. the next submission refreshes a range of a host copy that a flight's
///    shaders may write, the title wrote a page of it since it was last
///    copied, and the bytes the title changed cannot be put in beside the
///    flights' writes ([`stale_under_flights`], below);
/// 4. a queue stands at a wait for a memory value that no flight's
///    bottom-of-pipe write is known to satisfy, at an address a flight may
///    write ([`late_met`]);
/// 5. the title blocks on a fence without an event;
/// 6. the flights hold [`LATE_MOST`] host lists: it waits until there are
///    fewer, not until there are none.
///
/// What the title is told (bottom-of-pipe writes, fence values) is told
/// when the card has really run the work, later than before and never
/// earlier; a fence signalled on a queue while flights are in the air is
/// set behind them. A wait for a memory value that a flight's
/// bottom-of-pipe write satisfies counts as met: the waiting part goes to
/// the card behind the fence signal right after the list that ends at the
/// write (the flight's own signal for a write no wait had named when it
/// was recorded), which is the order the wait asks for.
///
/// With every settle done on the thread that holds the submission lock
/// (wait for everything in the air, copy back with the card standing, only
/// then go on preparing) the frame stayed a relay: the card worked about
/// 242 ms of it and one thread prepared, waited and copied back for about
/// 220. What makes landing on another thread safe is in
/// `crate::shadow`'s notes on the relay (ranges counted per flight; a merge that never
/// stores into memory the card may be writing; sends to card copies
/// numbered) and here: flights land in the order of [`LINE`] by one
/// thread, so a later flight's results never reach title memory before an
/// earlier flight's; the compare on the card stores the hash it made, so
/// each flight's compare flags exactly what changed since the compare
/// before it, however late the pieces are fetched; the fetch goes to the
/// queue under [`QUEUE_ORDER`], which says which sends of title bytes the
/// card had received when it ran.
///
/// Where the title wrote a page that lies in a range a flight's shaders
/// may write, the bytes the title changed are found (the page as it is now
/// against what the copy held when the flight was prepared) and put into
/// the copy, and only those: what the flight's shaders write beside them
/// stays (`Shadow::merge_under_writes`). The flights are settled for it
/// only where that cannot be done: memory that is not write-watched, or a
/// copy in the card's memory with more changed runs than a submission
/// should send up one by one. Settling there instead settled the flights
/// five times a frame of twelve in one run, each time with the card's work
/// still to wait for: 172 ms a frame of waiting were left of 200. What
/// differs from settling first: a byte both the title and a flight's
/// shader wrote is the title's if the shader wrote it first, the shader's
/// if it wrote it afterwards; settled first it was always the shader's.
/// The title writing a byte a shader of its own is writing is a race on
/// the console too.
///
/// The present is no point where flights are settled either. The copy to
/// the back buffer is sent as a flight of its own (`Host::execute_own`, a
/// list of its own for each present in the air) and the swap chain is told
/// to present behind it; the queue's call returns, and the card finishes
/// the frame while the title records the next one. What is left out with
/// it: the look whether the presented frame is black (diagnostics; it
/// reads the frame back at once). A frame that is saved or listed is
/// presented the old way. Once every second and a half a submission
/// settles the flights all the same, for the sweep that lets idle host
/// objects go (it needs nothing in the air).
///
/// What it assumes beyond today: memory the title rewrites between two of
/// its submissions, without waiting for the first, may be seen by the
/// first's shaders (as on the console, where the card reads title memory
/// when it runs, not when the list is submitted).
pub(crate) fn late() -> bool {
    !timing_on()
}

/// Told when something joins [`LINE`], for the thread that lands flights
/// ([`late`]); [`LINE_MOVED`] stays the word for the thread that looks at
/// what queues hold.
static RELAY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Told when flights have landed ([`late`]): who waits for that looks
/// again, and the lander ([`lander`]) takes their lists.
static LINE_LANDED: std::sync::Condvar = std::sync::Condvar::new();

/// With [`late`], the order of what we put on the queue: the number of
/// sends of changed ranges to copies in the card's memory so far
/// (`Host::card_before`). Held from the taking of the ranges until their
/// list is on the queue, and while a fetch of pieces goes to the queue: a
/// fetch sent with the count at N ran behind sends 1..N and ahead of every
/// later one.
static QUEUE_ORDER: Mutex<u64> = Mutex::new(0);

/// The relay's last fetch of card copies' pieces on the graphics queue
/// ([`Host::relay_card_back`]): its fence, the value signalled behind it,
/// and the value the compute queue was last told to wait for
/// ([`Host::behind_fetch`]). Set and read with [`QUEUE_ORDER`] held.
struct FetchMark {
    fence: ID3D12Fence,
    value: u64,
    told: u64,
}
// SAFETY: a D3D12 fence (free-threaded).
unsafe impl Send for FetchMark {}
static RELAY_FETCH: Mutex<Option<FetchMark>> = Mutex::new(None);

/// Since the last frame-rate line, of the thread that lands flights
/// ([`late`]): landings, flights landed, microseconds it waited for the
/// card with nothing to land, microseconds it waited for fetches of card
/// copies' pieces, microseconds of landing in all.
static RELAY_STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Since the last frame-rate line, with [`inflight_fetch`]: pieces merged
/// from the slots their flights fetched them to, their bytes, landings that
/// went the old way because a plan's pieces overflowed the slots, and
/// landings that fetched the old way (for any reason, overflow too).
static INFLIGHT_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// After a fetch the old way taken with the queue's count at `after`, for
/// plans whose highest send is `landed`: up to which send the notes of
/// sends to card copies may go (`crate::shadow::relay_fetched`).
///
/// Without [`inflight_fetch`] every later merge is of a later fetch, whose
/// count is `after` or more: notes up to `after` are of no use, as before.
/// With it, a flight still in the air, sent before the fetch, merges its
/// own slot with "fetched after" its own send, which may be below `after`:
/// it needs the notes of the sends between, or it takes the title's bytes
/// that went up in them for its shaders' writes and puts its older card
/// bytes over them. (Flights 5, 6, 7 in the air; 5 lands the old way with
/// the count at 7; a title byte went up in send 7 into a piece 6's shaders
/// write; 6 lands from its slot, which holds that byte from before send 7.)
/// So the mark goes only to the landed plans' highest send: every flight
/// still to land was sent after it, and every later fetch the old way
/// takes a count at least that high. (`CardInflight::brought` is another
/// matter: the card's bytes the fetch put in the CPU's side, not the
/// title's.)
pub(crate) fn fallback_fetched_mark(inflight: bool, after: u64, landed: Option<u64>) -> u64 {
    match (inflight, landed) {
        (false, _) => after,
        (true, Some(landed)) => landed.min(after),
        (true, None) => 0,
    }
}

/// The landed mark of [`CARD_FETCH`]'s tickets after ticket `k` landed: one
/// past `k` if that is ahead of `landed`, in wrapping order (tickets in the
/// air are always within 2^31 of the mark), else `landed`.
pub(crate) fn inflight_raise(landed: u32, k: u32) -> u32 {
    let next = k.wrapping_add(1);
    if (next.wrapping_sub(landed) as i32) > 0 { next } else { landed }
}

/// With [`inflight_fetch`], after a landing merged (either way): the tickets
/// these plans' fetches took are landed, and their slots may be written
/// over. Plans land in the line's order and tickets are taken in the
/// order the compares run (a UAV barrier opens every compare's list, and
/// two compares on different host queues are ordered by a wait, [`meet`]),
/// which is the line's, so every ticket of a plan in the air is ahead of
/// these.
///
/// The counter is never reset and wraps after 2^32 tickets: the mark is
/// raised in wrapping order ([`inflight_raise`]), and the slots are a power
/// of two, so `k % slots` runs on across the wrap. shortcut: ticket
/// 0xffff_ffff reads as [`INFLIGHT_NONE`]; a flagged piece that draws it
/// copies nothing and its landing goes the old way, once every 2^32.
fn inflight_tickets_landed(plans: &[&CardPlan]) {
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(work) = work.as_mut() else {
        return;
    };
    let dwords = (work.differs.2 / 4) as usize;
    let Some(inflight) = work.inflight.as_mut() else {
        return;
    };
    // SAFETY: the mapping of the tickets; these plans' fetches have run.
    let table = unsafe { std::slice::from_raw_parts((inflight.table.1 as *const u32).add(1), dwords) };
    for plan in plans.iter().filter(|p| p.inflight) {
        for r in plan.ranges.iter().filter(|r| r.compared) {
            for p in 0..r.span.pieces {
                if let Some(&k) = table.get((r.at + p) as usize)
                    && k != INFLIGHT_NONE
                {
                    inflight.landed = inflight_raise(inflight.landed, k);
                }
            }
        }
    }
    // Every flight still to land was sent after these: what fetches the old
    // way brought up to them concerns none of them.
    if let Some(last) = plans.iter().map(|p| p.sent_as).max() {
        inflight.brought.retain(|b| b.3 > last);
    }
}

/// Of the line's things in order (a flight: its host queue and the value
/// signalled on that queue's fence behind it; a write or a signal behind a
/// flight: `None`): how many, from the front, can be landed when the card
/// has reached `completed` on each queue's fence: everything ahead of the
/// first flight it has not run. A later flight never lands before an
/// earlier one, whichever queue each ran on, and what follows a flight (its
/// bottom-of-pipe writes, signals) never before the flight.
fn landable(line: &[Option<(usize, u64)>], completed: [u64; 2]) -> usize {
    line.iter().position(|f| f.is_some_and(|(q, f)| f > completed[q])).unwrap_or(line.len())
}

/// For one plan of copies in the card's memory, with [`late`]: `flags`
/// holds, for every piece of every range of the plan, the copy, the
/// piece's number in the copy and whether the compare flagged it there (or
/// did not run). The pieces to fetch, under whichever range: all of them
/// flagged under any. Two ranges of a plan may hold parts of the same
/// 64 KiB piece; the compare hashes the whole piece for each and stores
/// the hash, so the second of them may find it stored already and not
/// flag it.
fn flagged_pieces(flags: &[(usize, u32, bool)]) -> std::collections::HashSet<(usize, u32)> {
    flags.iter().filter(|f| f.2).map(|f| (f.0, f.1)).collect()
}

/// The most host lists in the air before the submitting thread waits for
/// fewer (128 stopped the submitting thread twice a frame for 92-103 ms in
/// all while the card stood idle 64-113 ms a frame, in three runs;
/// 32 settled the flights three times a
/// frame in one run and 64 still 1.3-1.7 times in another, with 12,919 tables
/// asked and none refused; watch "tables asked, N refused"): their dynamic
/// descriptor slots, upload
/// memory and scratch chunks are held until then, and a frame's lists held
/// all at once ran the slots out before.
const LATE_MOST: usize = 256;

fn parse_late_most(requested: Option<&str>) -> usize {
    requested
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| (1..=LATE_MOST).contains(&v))
        .unwrap_or(LATE_MOST)
}

fn late_most() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let requested = std::env::var("LARP_MAX_INFLIGHT_LISTS").ok();
        let effective = parse_late_most(requested.as_deref());
        tracing::info!(effective, requested = ?requested, "host submissions: in-flight list limit");
        effective
    })
}

#[cfg(test)]
#[test]
fn inflight_list_limit_respects_bounds() {
    for (request, expected) in [
        (None, 256),
        (Some("64"), 64),
        (Some(" 1 "), 1),
        (Some("256"), 256),
        (Some("0"), 256),
        (Some("257"), 256),
        (Some("invalid"), 256),
    ] {
        assert_eq!(parse_late_most(request), expected);
    }
}

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

/// Per host copy, ranges (address, end) a submission's card copies wrote
/// from another host copy ([`refresh_late`]), and that copy: kept closed
/// to the copy's refreshes until the submission lands, with nothing put
/// back into title memory from them (the other copy's own flight puts the
/// same bytes there). Until then they count as that other copy's writes
/// in the air.
type Closed = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>, std::sync::Arc<crate::shadow::Shadow>);

/// What flights' [`Closed`] ranges add to the line: (address, end) and
/// (owner, address, end), the owner the copy the bytes came from.
fn closed_in_line(closed: &[Closed]) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
    closed
        .iter()
        .flat_map(|(_, ranges, from)| ranges.iter().map(move |&(a, b)| (std::sync::Arc::as_ptr(from) as usize, a, b)))
}

/// Adds ranges not already present, retaining a borrowed slice when no
/// new range is needed. The callback receives each duplicate in input order.
fn merge_release_ranges(
    into: &mut std::borrow::Cow<'_, [(usize, usize)]>,
    ranges: &[(usize, usize)],
    mut duplicate: impl FnMut((usize, usize)),
) {
    for &range in ranges {
        if into.contains(&range) {
            duplicate(range);
        } else {
            into.to_mut().push(range);
        }
    }
}

#[cfg(test)]
mod release_range_tests {
    use super::merge_release_ranges;
    use std::borrow::Cow;

    #[test]
    fn duplicate_ranges_keep_the_borrowed_slice() {
        let back = [(4, 8), (12, 16)];
        let closed = [(4, 8), (12, 16)];
        let mut merged = Cow::Borrowed(&back[..]);
        let mut duplicates = Vec::new();

        merge_release_ranges(&mut merged, &closed, |range| duplicates.push(range));

        assert!(matches!(merged, Cow::Borrowed(_)));
        assert_eq!(&*merged, &back);
        assert_eq!(duplicates, closed);
    }

    #[test]
    fn new_ranges_clone_only_when_the_merge_is_needed() {
        let back = [(4, 8), (12, 16)];
        let closed = [(4, 8), (20, 24)];
        let mut merged = Cow::Borrowed(&back[..]);
        let mut duplicates = Vec::new();

        merge_release_ranges(&mut merged, &closed, |range| duplicates.push(range));

        assert!(matches!(merged, Cow::Owned(_)));
        assert_eq!(&*merged, &[(4, 8), (12, 16), (20, 24)]);
        assert_eq!(duplicates, [(4, 8)]);
    }
}

#[cfg(test)]
mod nvidia_blackwell_tests {
    use super::is_nvidia_blackwell_description;

    #[test]
    fn is_nvidia_blackwell_description_distinguishes_blackwell_from_ada_and_ampere() {
        for blackwell in [
            "NVIDIA GeForce RTX 5060 Laptop GPU",
            "NVIDIA GeForce RTX 5070 Ti",
            "NVIDIA GeForce RTX 5080",
            "NVIDIA GeForce RTX 5090",
            "NVIDIA RTX PRO 6000 Blackwell Workstation Edition",
        ] {
            assert!(is_nvidia_blackwell_description(blackwell), "{blackwell}");
        }
        for other in [
            "NVIDIA GeForce RTX 4070 Ti SUPER",
            "NVIDIA GeForce RTX 4060 Ti",
            "NVIDIA GeForce RTX 3070 Ti",
            "Quadro RTX 5000",
            "NVIDIA RTX 5000 Ada Generation",
        ] {
            assert!(!is_nvidia_blackwell_description(other), "{other}");
        }
    }
}

/// A landed flight's declared ranges released: each declared range of a
/// copy once ([`crate::shadow::Shadow::copy_back_done`]), whether its
/// shaders write it (`back`), its card copies do ([`Closed`]), or both.
///
/// Each submission that declares a range counts once in the copy's
/// flights' counts, however it declares it (`writing` or `closing`, any
/// number of times). The landing released `back` and then each `Closed`
/// group: a range in both (a title buffer copy done on the card,
/// [`copy_late`], whose destination is also a piece of a refresh done on
/// the card, [`refresh_late`]) or in two groups was released twice, and
/// with another flight in the air holding it too, that flight's hold went
/// with it: the range open to refreshes (title bytes over what its
/// shaders write), its bytes taken again for a later snapshot, and with
/// nothing else declared the snapshot given back while that flight was
/// still to be compared with it.
///
/// The pages a flight's card copies wrote from another copy ([`Closed`])
/// keep that copy's bytes, and stay noted current, until the title writes
/// them: where the other copy's bytes were not the title's (bytes of it
/// the write watch did not flag, a merge left with title memory not
/// there), nothing takes the title's again.
///
/// With diagnostics, each range that is no longer held though a flight
/// still in the air declared it is said (`crate::shadow::RACE` 0), and
/// ranges that were released twice are counted (1) either way.
fn release(flight: &Flight) {
    // Borrow ranges in the common case; allocate only when ranges from
    // back and closed need to be merged for the same shadow.
    let mut all: Vec<(
        &std::sync::Arc<crate::shadow::Shadow>,
        std::borrow::Cow<'_, [(usize, usize)]>,
    )> = flight
        .back
        .iter()
        .map(|(shadow, ranges)| {
            (shadow, std::borrow::Cow::Borrowed(ranges.as_slice()))
        })
        .collect();
    for (shadow, ranges, _) in &flight.closed {
        match all.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
            Some((_, list)) => {
                let number = flight.number;
                merge_release_ranges(list, ranges, |range| {
                    crate::shadow::race(1, || {
                        format!("flight {number}: {range:x?} both written and closed, or closed twice")
                    });
                });
            }
            None => all.push((shadow, std::borrow::Cow::Borrowed(ranges.as_slice()))),
        }
    }
    for (shadow, ranges) in &all {
        shadow.copy_back_done(ranges);
    }
    #[cfg(feature = "diagnostics")]
    {
        let open: Vec<(&std::sync::Arc<crate::shadow::Shadow>, (usize, usize))> = all
            .iter()
            .flat_map(|(shadow, ranges)| ranges.iter().map(move |&range| (*shadow, range)))
            .filter(|(shadow, range)| !shadow.holds(*range))
            .collect();
        if open.is_empty() {
            return;
        }
        let line = line();
        for (shadow, range) in open {
            let held = line.line.iter().find_map(|item| match item {
                Late::Run(f)
                    if f.back.iter().any(|(s, r)| std::sync::Arc::ptr_eq(s, shadow) && r.contains(&range))
                        || f.closed.iter().any(|(s, r, _)| std::sync::Arc::ptr_eq(s, shadow) && r.contains(&range)) =>
                {
                    Some(f.number)
                }
                _ => None,
            });
            if let Some(later) = held {
                let number = flight.number;
                crate::shadow::race(0, || format!("flight {number} released {range:x?}, which flight {later} in the air declared"));
            }
        }
    }
}

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
struct Sent {
    /// Its number among the submissions started.
    number: u64,
    /// The host queue its lists went to (`crate::queues`), and the value
    /// signalled on that queue's fence behind them.
    queue: usize,
    fence: u64,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// Ranges its card copies wrote from other copies ([`Closed`]).
    closed: Vec<Closed>,
    /// Title memory ranges written by its texture read-backs on landing.
    backs: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes: address, what, bytes, and the value of
    /// its host queue's fence signalled behind the list that holds the
    /// write (at most `fence`: a list that ends at a write a queue may wait
    /// for ends a group of the submission's lists, [`Host::submit`]).
    writes: Vec<(usize, crate::queue::Written, usize, u64)>,
    /// What its lists touch, for the other host queue's work sent while
    /// it may run.
    touch: Option<FlightTouch>,
    /// The marks of its lists of the layer's own (`crate::cardzones`).
    layers: Vec<crate::cardzones::Layer>,
    /// How its lists were sent (`crate::cardzones::sent_at`).
    sent_at: crate::cardzones::Sending,
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
struct Flight {
    number: u64,
    /// The host queue its lists run on (`crate::queues`), and the value
    /// signalled on that queue's fence behind them.
    queue: usize,
    fence: u64,
    lists: Vec<crate::list::Detached>,
    order: Vec<usize>,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    closed: Vec<Closed>,
    backs: Vec<(usize, usize)>,
    /// As [`Sent`]'s.
    touch: Option<FlightTouch>,
    /// As [`Sent`]'s, landed with its lists.
    layers: Vec<crate::cardzones::Layer>,
    /// As [`Sent`]'s.
    sent_at: crate::cardzones::Sending,
}

impl Flight {
    /// What this flight touches, materialized once on first cross-queue query.
    fn touch_ref(&self) -> Option<&Touch> {
        Some(self.touch.as_ref()?.get_or_build(|noted, from| {
            let runs: Vec<&HostList> = self.order.iter().map(|&i| self.lists[i].host()).collect();
            Touch::of(&runs, self.card.as_ref(), noted, from)
        }))
    }
}

/// What a flight's lists touch: materialized eagerly when the other queue has
/// flights in the air, or deferred until a cross-queue check actually inspects it.
enum FlightTouch {
    Ready(Box<Touch>),
    Pending {
        noted: PreludeNotes,
        from: u64,
        built: std::sync::OnceLock<Box<Touch>>,
    },
}

impl FlightTouch {
    fn get_or_build(&self, build: impl FnOnce(&PreludeNotes, u64) -> Touch) -> &Touch {
        match self {
            FlightTouch::Ready(t) => t,
            FlightTouch::Pending { noted, from, built } => built.get_or_init(|| Box::new(build(noted, *from))),
        }
    }
}

/// What a submission's own work beside the title's commands did, for the
/// order between the host queues: the title textures its copies of
/// textures read back (`crate::copyback::behind`) took to a copy layout
/// and back (by host copy), and the host copies its fills on the card
/// read.
#[derive(Default)]
struct PreludeNotes {
    moves: Vec<usize>,
    read: Vec<usize>,
}

/// A texture as a submission uses it ([`Touch`]).
#[derive(Clone, Copy)]
struct TexUse {
    /// A list writes it ([`Named`]'s); else the lists only read it or
    /// state its layout.
    write: bool,
    /// The layer takes it to a copy layout and back behind the lists, for
    /// the copy of a texture read back (`crate::copyback::behind`): the
    /// one layout change that is not the title's.
    bracket: bool,
}

/// What a submission's lists and the layer's work in them touch, as far as
/// the layer tracks it: the textures they name and those the layer takes
/// to a copy layout, the ranges of host copies they bring up to date
/// and those their shaders and card copies write, what the layer's copies
/// on the card read, the copies of memory the GPU owns they name, the
/// copies their compare in the card's memory reads, the copies their fills
/// on the card read. What shaders read through views they pick from a heap
/// by a computed index is not in it.
#[derive(Default)]
struct Touch {
    textures: FastMap<usize, TexUse>,
    /// By host copy (its pointer): title address ranges, sorted and joined.
    reads: FastMap<usize, Vec<(usize, usize)>>,
    writes: FastMap<usize, Vec<(usize, usize)>>,
    /// What the layer's copies on the card read ([`HostList::card_constants`],
    /// the card copies of [`refresh_late`]).
    steps: FastMap<usize, Vec<(usize, usize)>>,
    /// Copies of memory the GPU owns and buffer objects the lists name
    /// (read or written: not told apart).
    held: FastSet<usize>,
    /// The host copies the compare in the card's memory reads.
    card: FastSet<usize>,
    /// The host copies the fills of [`fill_late`] read in the preludes.
    fills: FastSet<usize>,
    /// The value of its host queue's fence signalled last before its
    /// lists: its marks (the signals behind its groups,
    /// [`Host::send_groups`]) and its fence are above it, and no other
    /// signal of that queue lies between them ([`bracketed`]).
    from: u64,
}

impl Touch {
    /// Of the lists `runs` of a submission, with its compare `card` and
    /// what its own work did, `noted`; `from`, its host queue's fence value
    /// signalled last before its lists.
    fn of(runs: &[&HostList], card: Option<&CardPlan>, noted: &PreludeNotes, from: u64) -> Touch {
        use std::sync::Arc;
        let mut t = Touch { from, ..Touch::default() };
        let add = |to: &mut FastMap<usize, Vec<(usize, usize)>>, shadow: usize, from: usize, end: usize| {
            to.entry(shadow).or_default().push((from, end));
        };
        for list in runs {
            for (&key, n) in list.named.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                t.textures.entry(key).or_insert(TexUse { write: false, bracket: false }).write |= n.write;
            }
            {
                let deferred = list.deferred();
                for step in &deferred.copies {
                    match step {
                        Step::Refresh(shadow, address, len, _) | Step::Exact(shadow, address, len, _) => {
                            add(&mut t.reads, Arc::as_ptr(shadow) as usize, *address, *address + *len)
                        }
                        Step::GpuWrite(shadow, address, len) => {
                            add(&mut t.writes, Arc::as_ptr(shadow) as usize, *address, *address + *len)
                        }
                        _ => {}
                    }
                }
                for &key in deferred.copies_held.keys() {
                    t.held.insert(key);
                }
            }
            for (shadow, address, len) in list.card_declared.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                add(&mut t.writes, Arc::as_ptr(shadow) as usize, *address, *address + *len);
            }
            for (shadow, address, len, from) in list.card_closed.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                add(&mut t.writes, Arc::as_ptr(shadow) as usize, *address, *address + *len);
                add(&mut t.steps, Arc::as_ptr(from) as usize, *address, *address + *len);
            }
            for &(shadow, from, end) in list.card_reads.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                add(&mut t.steps, shadow, from, end);
            }
        }
        // The layer's own: a texture taken to a copy layout and back.
        for &key in &noted.moves {
            t.textures.entry(key).or_insert(TexUse { write: false, bracket: false }).bracket = true;
        }
        t.fills.extend(noted.read.iter().copied());
        if let Some(plan) = card {
            t.card.extend(plan.ranges.iter().map(|r| Arc::as_ptr(&r.shadow) as usize));
        }
        for ranges in t.reads.values_mut().chain(t.writes.values_mut()).chain(t.steps.values_mut()) {
            *ranges = crate::shadow::joined(std::mem::take(ranges));
        }
        t
    }

    /// Whether the submission names host copy `shadow` at all.
    fn names(&self, shadow: usize) -> bool {
        self.held.contains(&shadow)
            || self.reads.contains_key(&shadow)
            || self.writes.contains_key(&shadow)
            || self.steps.contains_key(&shadow)
            || self.card.contains(&shadow)
            || self.fills.contains(&shadow)
    }
}

/// What a submission and a flight of the other host queue the card may
/// still run share ([`meet`]).
#[derive(Default)]
struct Shared {
    /// The submission's work goes behind the flight.
    order: bool,
    /// Of that, a texture one of the two writes by a title command, and a
    /// range of a host copy one writes and the other touches: the pairs the
    /// title's own fences are to order between its queues.
    textures: bool,
    ranges: bool,
    /// Both name a copy of memory the GPU owns or a buffer object (reads
    /// and writes not told apart).
    held: bool,
}

/// Whether submission `a` must go behind flight `b` of the other host
/// queue, by what both touch as the layer tracks it (the rule is the same
/// either way round):
/// - a texture both name, one of the two writing it, or taking it to a
///   copy layout and back for a copy back (a layout change of the layer's
///   own on one queue may not meet a use on the other). A layout change a
///   barrier of the title's states is no reason: it stands on the host
///   where it stands on the console, and the title orders it against its
///   other queue's uses by its fences as it does there;
/// - a range of a host copy one writes and the other reads or writes;
/// - a host copy one writes that the other's layer copies on the card,
///   compare in the card's memory or fills on the card read;
/// - a fill of one over a copy the other's compare reads;
/// - two compares in the card's memory, whatever copies they read: the
///   fetch behind a compare takes its tickets on the card in the order the
///   lists run, and the landings count on that being the line's order
///   ([`inflight_tickets_landed`]).
///
/// Copies of memory the GPU owns and buffer objects both name are not a
/// reason: in a list the layer neither copies into them nor moves them
/// (its sends to them go ahead of a submission's lists, ordered by
/// [`Host::graphics_send`] and the compute queue's wait for the sends), so
/// what both do there is the title's commands, ordered by its fences as on
/// the console. They are counted.
fn meet(a: &Touch, b: &Touch) -> Shared {
    let mut s = Shared::default();
    for (k, u) in &a.textures {
        let Some(v) = b.textures.get(k) else { continue };
        if u.write || v.write {
            s.order = true;
            s.textures = true;
        } else if u.bracket || v.bracket {
            s.order = true;
        }
    }
    for (x, y) in [(a, b), (b, a)] {
        for (k, w) in &x.writes {
            if y.reads.get(k).is_some_and(|r| ranges_meet(r, w)) || y.writes.get(k).is_some_and(|r| ranges_meet(r, w)) {
                s.order = true;
                s.ranges = true;
            }
            if y.steps.get(k).is_some_and(|r| ranges_meet(r, w)) || y.card.contains(k) || y.fills.contains(k) {
                s.order = true;
            }
        }
        if x.fills.iter().any(|k| y.card.contains(k)) {
            s.order = true;
        }
    }
    if !a.card.is_empty() && !b.card.is_empty() {
        s.order = true;
    }
    s.held = a.held.iter().any(|k| b.names(*k)) || b.held.iter().any(|k| a.names(*k));
    s
}

/// The textures of submission `t` that the layer takes to a copy layout
/// and back for a copy back and that its lists do not write, which a
/// flight of the other host queue may read through a view picked from a
/// heap (which no [`Touch`] holds): each asks the wait for every flight of
/// the other queue. A texture the submission writes by the title's
/// commands is not asked about: the title orders its writes against every
/// read on its other queues by its fences. Nor is a layout change a
/// barrier of the title's states ([`meet`]). `newest` is the newest flight
/// of the other queue the submission is not behind yet: one that names the
/// texture is behind every flight before it on its queue, and [`meet`]
/// puts the submission behind it.
fn untold(t: &Touch, newest: &Touch) -> u32 {
    t.textures.iter().filter(|(k, u)| u.bracket && !u.write && !newest.textures.contains_key(*k)).count() as u32
}

/// The other way round from [`untold`]: the textures flight `f` of the
/// other host queue takes to a copy layout and back for a copy back that
/// submission `t`, sent after it, does not name, which `t`'s lists may
/// reach through a view picked from a heap: each asks the wait for all of
/// `f`. The copy back follows `f`'s last list, behind every mark of `f`'s
/// (the signals behind its groups, [`Host::send_groups`]), so a value wait
/// of the title's met at a mark of `f`'s puts `t` behind `f`'s lists up to
/// it and not behind the copy back. A texture `f` writes by the title's
/// commands is asked about only where the title's waits put `t` behind a
/// mark of `f`'s (`floor`, the fence value of `f`'s queue they put it
/// behind, [`Host::title_ordered`], above `f`'s `from`): the title orders a
/// use of it on its other queues behind the write by its fences, and a use
/// behind none of `f` would meet the write on the console. One `f` does
/// not write (a first copy into a buffer just asked for) is asked about
/// whatever the title's waits. A texture `t` names is [`meet`]'s.
fn bracketed(t: &Touch, f: &Touch, floor: u64) -> u32 {
    let into = floor > f.from;
    f.textures.iter().filter(|(k, u)| u.bracket && (into || !u.write) && !t.textures.contains_key(*k)).count() as u32
}

/// [`Host::graphics_lists`] and [`Host::compute_lists`]: submission `t` to
/// host queue `queue` against `flights` of the other queue, those above
/// the title's order (oldest first; `waited`: the other queue's fence value
/// `queue` was told to wait for so far; `floor`: the one the title's waits
/// put `t` behind, [`Host::title_ordered`]). The newest flight it shares
/// something with ([`meet`]; 0: none), and where [`untold`] found textures
/// the newest flight does not name or [`bracketed`] textures of a flight
/// `queue` is not behind yet, the newest such flight with what each found.
/// The pairs the title's waits leave unordered are counted.
fn across(
    queue: usize,
    t: &Touch,
    flights: &[(u64, Option<&Touch>)],
    waited: u64,
    floor: u64,
) -> (u64, Option<(u64, [u32; 2])>) {
    let mut shared = 0;
    let mut pairs = [0u64; 3];
    let (mut latest, mut found) = (0, [0u32; 2]);
    for &(fence, other) in flights {
        let Some(other) = other else {
            shared = fence;
            continue;
        };
        let s = meet(t, other);
        if s.order {
            shared = fence;
        }
        for (n, on) in pairs.iter_mut().zip([s.textures, s.ranges, s.held]) {
            *n += u64::from(on);
        }
        if fence > waited {
            let n = bracketed(t, other, floor);
            if n > 0 {
                latest = fence;
                found[1] += n;
            }
        }
    }
    crate::queues::unordered(queue, pairs);
    if let Some(&(fence, Some(newest))) = flights.last()
        && fence > waited
    {
        let n = untold(t, newest);
        if n > 0 {
            latest = fence;
            found[0] = n;
        }
    }
    (shared, (latest > 0).then_some((latest, found)))
}

/// Whether `ranges` (sorted and joined, of one host copy) meet any of
/// `other`'s.
fn ranges_meet(ranges: &[(usize, usize)], other: &[(usize, usize)]) -> bool {
    other.iter().any(|&(from, to)| touches(ranges, from, to))
}

/// One thing in the line of what waits for the card, in order. (A few
/// dozen in the line at most: the flights' size is not worth a box.)
#[allow(clippy::large_enum_variant)]
enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what,
    /// bytes, and the value of the flight's host queue fence from which the
    /// card has run everything before the write ([`Sent`]'s `writes`).
    Write(usize, crate::queue::Written, usize, u64),
    /// A fence signalled behind the flights before it.
    Signal(crate::fence::FenceRef, u64),
}

struct Line {
    line: Vec<Late>,
    /// The title memory the flights' shaders and read-backs may write
    /// (address, end), in order and joined.
    written: Vec<(usize, usize)>,
    /// `written` by owner (`Shadow` pointer, or `0` for read-backs), joined
    /// per owner so an aliased `Shadow` refresh sees writes of other copies.
    by_copy: Vec<(usize, usize, usize)>,
    /// Host lists in the flights.
    lists: usize,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    poke: bool,
    /// Host lists of landed flights, with when they landed: reset and given
    /// back by the lander ([`lander`]), on no thread a settle or the frame
    /// waits for. Only the relay adds to it, once the card has run them.
    landed: Vec<(std::time::Instant, Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`late`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    in_hand: Vec<(usize, crate::queue::Written, usize)>,
}

// Bottom-of-pipe writes still in flight or being landed (labels, fence
// values: `Late::Write`) do not hold back a submission whose CPU-side
// reads touch them: 18-34 such writes are in the air each frame, and if
// one sits inside a range refreshed every submission (the frame heap,
// say) nearly every submission would wait; where they lie has not been
// looked at in a run.

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

impl Line {
    const fn new() -> Self {
        Self {
            line: Vec::new(),
            written: Vec::new(),
            by_copy: Vec::new(),
            lists: 0,
            settling: false,
            poke: false,
            landed: Vec::new(),
            in_hand: Vec::new(),
        }
    }

    fn push_signal(&mut self, fence: crate::object::This, value: u64) -> bool {
        if self.line.is_empty() && !self.settling {
            return false;
        }
        self.line.push(Late::Signal(crate::fence::FenceRef::retain(fence), value));
        true
    }
}

fn settle_late_signal(fence: crate::fence::FenceRef, value: u64) {
    crate::fence::set(fence.as_this(), value);
}

static LINE: Mutex<Line> = Mutex::new(Line::new());
/// Told when a flight joins [`LINE`] or it is poked.
static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

fn line() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why flights were settled ([`LATE_STATS`]' places from 2 on).
const WHY_SYNC: usize = 2;
const WHY_VALUE: usize = 4;
const WHY_STALE: usize = 5;
const WHY_READ: usize = 6;
const WHY_RUN: usize = 7;
const WHY_MOST: usize = 8;
const WHY_FENCE: usize = 10;

/// Since the last frame-rate line: submissions sent without a wait;
/// settles; settles by reason ([`WHY_SYNC`]..; 3, 9 and 11 unused);
/// microseconds settles waited for the card; value waits met by a flight's
/// bottom-of-pipe write; fence signals set behind flights.
/// Then: the settles for title memory read, by what read it (a buffer
/// copy, a fill of upload memory, another host copy).
static LATE_STATS: [std::sync::atomic::AtomicU64; 18] = [const { std::sync::atomic::AtomicU64::new(0) }; 18];

/// Since the last frame-rate line: the microseconds settles waited for the
/// card, by why they settled (the `WHY_` places).
static LATE_WAITED: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// Diagnostics, since the last frame-rate line: the settles for title
/// memory read with the relay: settles, flights in the air
/// when each began, flights still in the air when each ended, microseconds
/// waited, microseconds of the relay's waits for fetches of card copies'
/// pieces that ended meanwhile, settles that left nothing in the air (the
/// card had nothing of ours queued when the submission went on preparing).
/// Then the settles made for the sweep ([`SWEEP_SETTLE_MS`]) and their
/// microseconds. Then, of the settling submissions' steps, those before
/// the first that the flights block (which could be done while waiting),
/// and all of them.
#[cfg(feature = "diagnostics")]
static READ_SETTLES: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];

/// Diagnostics, since the last frame-rate line: the first step of a
/// settling submission that the flights block, by kind: a fill of upload
/// memory whose bytes only one host copy's shaders may write (so a copy on
/// the card, behind the flights, would read them as the fill does after
/// the settle), another fill, a title buffer copy, a read of ours, a
/// refresh of a copy over bytes another copy's shaders write, a step of
/// ours that may write title memory; then the bytes that step reads, and
/// the bytes of the declared shader writes it meets.
#[cfg(feature = "diagnostics")]
static READ_FIRST: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// Diagnostics: [`READ_FIRST`] for `step`, the first that the flights
/// block.
#[cfg(feature = "diagnostics")]
fn read_first(step: &Step, written: &[(usize, usize)], by_copy: &[(usize, usize, usize)]) {
    let (kind, from, len) = match step {
        &Step::Fill(_, src, len, _) => {
            let only = crate::shadow::find(src as u64, len as u64).is_some_and(|c| {
                let owner = std::sync::Arc::as_ptr(&c) as usize;
                by_copy.iter().filter(|&&(_, a, b)| a < src + len && src < b).all(|&(o, _, _)| o == owner)
            });
            (if only { 0 } else { 1 }, src, len)
        }
        &Step::Copy(_, src, len, _) => (2, src, len),
        &Step::HostRead(src, len, _) => (3, src, len),
        &Step::Refresh(_, at, len, _) => (4, at, len),
        &Step::Exact(_, at, len, _) => (4, at, len),
        _ => (5, 0, 0),
    };
    READ_FIRST[kind].fetch_add(1, Ordering::Relaxed);
    READ_FIRST[6].fetch_add(len as u64, Ordering::Relaxed);
    let met: usize = written.iter().filter(|r| r.0 < from + len && from < r.1).map(|r| r.1 - r.0).sum();
    READ_FIRST[7].fetch_add(met as u64, Ordering::Relaxed);
}

/// Diagnostics: a settle for title memory read under way ([`READ_SETTLES`]).
#[cfg(feature = "diagnostics")]
struct ReadSettle {
    started: std::time::Instant,
    fetching: u64,
}

#[cfg(feature = "diagnostics")]
impl ReadSettle {
    fn flying() -> u64 {
        line().line.iter().filter(|l| matches!(l, Late::Run(_))).count() as u64
    }

    fn begin(runs: &[&HostList]) -> Self {
        READ_SETTLES[1].fetch_add(Self::flying(), Ordering::Relaxed);
        let (written, by_copy) = {
            let line = line();
            (line.written.clone(), line.by_copy.clone())
        };
        let (mut before, mut total) = (None, 0u64);
        let mut other_writes = crate::write_ranges::OtherWrites::new(&by_copy);
        for list in runs {
            for step in &list.deferred().copies {
                if before.is_none() && blocked_by_steps(&written, &mut other_writes, std::iter::once(step)).is_some() {
                    before = Some(total);
                    read_first(step, &written, &by_copy);
                }
                total += 1;
            }
        }
        READ_SETTLES[8].fetch_add(before.unwrap_or(total), Ordering::Relaxed);
        READ_SETTLES[9].fetch_add(total, Ordering::Relaxed);
        ReadSettle {
            started: std::time::Instant::now(),
            fetching: RELAY_STATS[3].load(Ordering::Relaxed),
        }
    }

    fn end(self) {
        let left = Self::flying();
        READ_SETTLES[0].fetch_add(1, Ordering::Relaxed);
        READ_SETTLES[2].fetch_add(left, Ordering::Relaxed);
        READ_SETTLES[3].fetch_add(self.started.elapsed().as_micros() as u64, Ordering::Relaxed);
        READ_SETTLES[4].fetch_add(RELAY_STATS[3].load(Ordering::Relaxed).saturating_sub(self.fetching), Ordering::Relaxed);
        READ_SETTLES[5].fetch_add(u64::from(left == 0), Ordering::Relaxed);
    }
}

/// With the present sent ahead ([`late`]): at least this many
/// milliseconds between the settles made so that the sweep finds nothing
/// in the air. Each settles every flight, with the card's work and the
/// copy-back still to wait for: one run (3.6 frames a second) made 0.2 a
/// frame, 15 ms a frame of waiting. A longer time keeps idle host objects
/// (copies of windows) that long before they are let go.
const SWEEP_SETTLE_MS: u64 = 5000;

/// What the flights in the air may write ([`Line`]'s `written` and
/// `by_copy`) as they were last changed, written under the line's lock
/// ([`in_air_changed`]): the recording threads ask at every constant view,
/// and do not wait for the line or for each other.
#[allow(clippy::type_complexity)]
static IN_AIR: std::sync::RwLock<(Vec<(usize, usize)>, Vec<(usize, usize, usize)>)> =
    std::sync::RwLock::new((Vec::new(), Vec::new()));

/// The line's `written` and `by_copy` are these now.
fn in_air_changed(written: &[(usize, usize)], by_copy: &[(usize, usize, usize)]) {
    let mut now = IN_AIR.write().unwrap_or_else(|e| e.into_inner());
    now.0.clear();
    now.0.extend_from_slice(written);
    now.1.clear();
    now.1.extend_from_slice(by_copy);
}

/// Whether title memory `[from, to)` lies in what flights in the air may
/// write (with [`late`]).
pub(crate) fn flights_write(from: usize, to: usize) -> bool {
    touches(&IN_AIR.read().unwrap_or_else(|e| e.into_inner()).0, from, to)
}

/// Whether what flights in the air may write of title memory `[from, to)`
/// is all written through the host copy `copy` (its shaders write that
/// copy's buffer; a texture read-back, or another copy over the same bytes,
/// lands in title memory only, so `copy`'s card side would not hold it).
pub(crate) fn flights_write_only(copy: &crate::shadow::Shadow, from: usize, to: usize) -> bool {
    let owner = copy as *const crate::shadow::Shadow as usize;
    let now = IN_AIR.read().unwrap_or_else(|e| e.into_inner());
    now.1
        .iter()
        .filter(|&&(_, a, b)| a < to && from < b)
        .all(|&(o, _, _)| o == owner)
}

/// Whether a fill of upload memory (`Step::Fill`: a table's or a root
/// constant buffer view in the list's scratch memory) that reads bytes a
/// flight's shaders write is done on the card instead of settling the
/// submission (with the relay's exact mode).
///
/// When the submission is planned ([`plan_card_order`]): if only one host
/// copy's shaders write those bytes, no bottom-of-pipe write lands in them,
/// the list's scratch is in a GPU upload heap, and no list of the
/// submission before this one declares a write of those bytes, then at its
/// turn the copy's range is refreshed (around what the shaders write) and
/// the card copies the bytes from the copy's buffer into the scratch in the
/// list's prelude, behind the flights (on the same host queue by its
/// order, on the other by a wait, [`meet`]), as
/// [`HostList::card_constants`] does for what it sees at recording. A fill where that cannot be done
/// (or whose copy the title wrote under the flights' writes, found after
/// the submission's write-watch asking: [`recheck_plan`]) is done on the
/// CPU at its turn as before, the flights it meets waited for just before
/// its list's steps: the lists before it are prepared meanwhile, and by
/// then those flights have often landed. (The first form of the switch
/// waited at the fill itself, with its list's steps held, which a landing
/// that needs the same list's steps could not get past.)
///
/// Two runs: 2.0 and 1.0 settles for title memory read a frame began at
/// such a fill. A third (with the first form of the switch, which waited at
/// the fill itself where it could not copy on the card): the fill settles
/// were gone, and the fills' line counted none met at their turn: the
/// only way that line counts nothing is that by then the flights they met
/// at the start of the submission had landed, so the fills were done on
/// the CPU, after the landing, with the right bytes.
/// The line now also counts the fills that met flights' writes when their
/// submission began.
pub(crate) fn fill_late() -> bool {
    late()
}

/// Since the last frame-rate line, with [`fill_late`]: fills done on the
/// card, waits before a list for its fills' flights and their time
/// (microseconds), fills that met a flight's writes when their submission
/// began; the bytes the card copied, and the preludes that did.
static FILL_LATE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Since the last frame-rate line: tables' constant views in the fed
/// graphics heap read where they are, in the heap view
/// (`crate::draw`'s `table_constants`).
pub(crate) static CONSTANTS_IN_PLACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Constant views whose bytes are in a buffer on the card
/// (`crate::draw` `table_constants`, `root_view`). Tables' views of what
/// flights write: bound where they are, copied for not lying on 256 bytes,
/// copied for the view's room; the same three of memory the GPU owns; root
/// views of memory the GPU owns not on 256 bytes, copied; of the tables'
/// views not on 256 bytes, those whose title address is on 256 bytes and
/// those inside a piece (`crate::pieces`); of the latter, those filled on
/// the CPU from the piece's system copy (`crate::draw` `piece_constants`;
/// not copied, so in neither count of copies), and those still copied on
/// the card: of a piece a program was declared to write, with no scratch
/// memory.
pub(crate) static CARD_CONSTANTS: [std::sync::atomic::AtomicU64; 12] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 12];

/// Whether a title buffer copy (`Step::Copy`) whose source bytes a
/// flight's shaders write is done on the card in queue order instead of
/// settling the submission (with the relay's exact mode).
///
/// At submission, if the flights' writes the copy's source meets are all
/// one host copy's (the source's own), the destination is a host copy too,
/// no flight writes the destination, and no other step of the submission
/// reads or writes the destination's bytes in title memory (or through
/// another copy): the source copy's range is brought up to date (around
/// what the flights' shaders write, as any refresh), the destination
/// copy's range too, and that range is declared written by this
/// submission, as a shader's write is. In the list's prelude the card then
/// copies the bytes from the source copy into the destination copy, behind
/// the flights (on the same host queue by its order, on the other by a
/// wait, [`meet`]). Title memory at the destination is not
/// written now: the flight's landing puts the bytes there, as for any
/// shader write, before anything that tells the title its work is done.
///
/// What could read the destination's stale title bytes meanwhile: our
/// refreshes of that copy (they leave declared ranges alone), of other
/// copies over those bytes and other steps reading them (they meet this
/// flight's declared write and wait for it, as for any shader write); the
/// title's CPU (the copy is GPU work: only after the fence, which waits for
/// the landing). Anything else keeps the old way: the submission settles
/// before its steps.
///
/// One run: 1.0 settle a frame began at such a copy (0.34 MB read on
/// average), each draining all flights in the air.
pub(crate) fn copy_late() -> bool {
    late()
}

/// Whether a refresh of a host copy over bytes another copy's shaders
/// write in a flight (`Step::Refresh`, the settle "a refresh of a copy over
/// bytes another copy's shaders write") is done without settling
/// (with the relay's exact mode).
///
/// The bytes the other copy's shaders write are closed to this copy's
/// refreshes ([`Closed`]: declared as this submission's, with nothing put
/// back from them when it lands), the refresh is done around them, and
/// ahead of the submission's lists the card copies them from that copy into
/// this one, behind the flights (on the same host queue by its order, on
/// the other by a wait, [`meet`]): on the card this copy
/// holds what the flight wrote, as it would after a settle. Where each such
/// byte is written by one other copy's flights and by none of this copy's
/// (in the air or in this submission), in any host copy but one in title
/// memory itself: one in the card's memory (its CPU side keeps what it had
/// there) or a window the card reads where the CPU writes it (in the PC's
/// memory, or mapped from the card's: in one run every such refresh was of a
/// 4 MiB window over 8-64-byte writes of other copies).
///
/// Exact: the copy's bytes there are the writing flight's, as after the
/// settle. Until this submission lands they stay closed, so no refresh puts
/// title memory's older bytes over them while its lists may read them, and
/// later submissions find them as the other copy's writes in the air (a
/// refresh of this copy over them is planned the same way again, or
/// settles; title memory read there waits for this flight). Nothing is put
/// back into title memory from them: the other copy's own flight landed
/// first and put the same bytes there, and a write of the title's CPU
/// there after that flight's fence is not overwritten. When this flight
/// lands the bytes open, title memory having changed there since the copy
/// took it, and the next refresh takes them.
///
/// Not chosen: refreshing around those bytes with no card copy, letting the
/// landing bring them. This submission's lists would read the copy's old
/// bytes there, not the flight's: inexact wherever they read them.
///
/// One run: 0.8 settle a frame began at such a refresh; another: 1.2, none taken
/// to the card while only copies in the card's memory were.
pub(crate) fn refresh_late() -> bool {
    late()
}

/// A copy between host copies on the card, ahead of a submission's lists:
/// from `src`'s buffer at `from` into `dst`'s at `to`, `len` bytes. Ahead
/// of all the lists, as the title buffer copies done on the CPU and the
/// refreshes are (their bytes go up before the lists).
struct CardCopy {
    src: std::sync::Arc<crate::shadow::Shadow>,
    from: u64,
    dst: std::sync::Arc<crate::shadow::Shadow>,
    to: u64,
    len: u64,
}

/// What a submission does on the card for a step instead of settling
/// ([`copy_late`], [`refresh_late`]), by the step's address.
enum Planned {
    /// A title buffer copy: from this copy into that one; its source
    /// (address, bytes); and other copies that hold destination bytes the
    /// submission refreshes, with the destination bytes each holds
    /// (address, end), copied into from the source too.
    Copy(
        std::sync::Arc<crate::shadow::Shadow>,
        std::sync::Arc<crate::shadow::Shadow>,
        usize,
        usize,
        Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    ),
    /// A refresh: these ranges (address, end) from these copies after it.
    Refresh(Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>),
    /// A fill of upload memory ([`fill_late`]): from this copy (at this
    /// offset) into this scratch chunk (at that offset); its list in the
    /// submission and the title bytes it reads (from, to).
    Fill(std::sync::Arc<crate::shadow::Shadow>, ID3D12Resource, u64, u64, usize, usize, usize),
    /// A fill of upload memory ([`fill_late`]) that is done on the CPU as
    /// before, once the flights that write `[from, to)` have landed: they
    /// are waited for before the steps of its list (the list's index in
    /// the submission, from, to), not before the submission's.
    Wait(usize, usize, usize),
}

thread_local! {
    /// The card copies of the submission the thread prepares, sent in a
    /// list of their own right behind the send-up of host copies' changes
    /// and ahead of the submission's lists ([`Host::card_before`]).
    static CARD_COPIES: std::cell::RefCell<Vec<CardCopy>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The submitting thread's plan for the submission it prepares.
    static PLANNED: std::cell::RefCell<FastMap<usize, Planned>> =
        std::cell::RefCell::new(FastMap::default());
}

/// Whether the submission's plan takes `step` to the card.
fn planned(step: &Step) -> bool {
    PLANNED.with(|p| {
        let p = p.borrow();
        !p.is_empty() && p.contains_key(&(step as *const Step as usize))
    })
}

/// Since the last frame-rate line: title buffer copies done on the card
/// ([`copy_late`]), and their bytes; such copies left to the settle;
/// refreshes followed by card copies ([`refresh_late`]), and the bytes;
/// such refreshes left to the settle; steps taken off the plan after the
/// asking ([`recheck_plan`]), and the waits that made (microseconds); card
/// copies of a title buffer copy's bytes into other copies over its
/// destination; refreshes so followed of copies not in the card's memory.
static CARD_ORDER: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];

/// Since the last frame-rate line, [`recheck_plan`]: steps taken off the
/// plan by kind (a title buffer copy, a refresh, a fill) and why their
/// source counted as written under the flights' writes (`Shadow::stale_why`:
/// the memory not write-watched, the asking not covering it, a page of it
/// written since the copy took it), at `kind * 3 + why`.
static RECHECK: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Clones the host copy named by step `step_idx` of `runs[list]`, only when
/// [`plan_card_order`] actually adds a card-planned copy or refresh for it.
fn clone_step_shadow(runs: &[&HostList], list: usize, step_idx: usize) -> Option<std::sync::Arc<crate::shadow::Shadow>> {
    let deferred = runs.get(list)?.deferred();
    match deferred.copies.get(step_idx)? {
        Step::Refresh(shadow, ..) | Step::Exact(shadow, ..) | Step::GpuWrite(shadow, ..) => Some(shadow.clone()),
        _ => None,
    }
}

/// Before a submission sent ahead is checked against the flights: which of
/// its steps the card can do in queue order instead ([`copy_late`],
/// [`refresh_late`]); and, with [`fill_late`], counts its fills that meet
/// a flight's writes now.
fn plan_card_order(runs: &[&HostList]) {
    let _cpu = crate::benchmark::cpu_zone(crate::benchmark::CpuPhase::Plan);
    let _zone = larp_tracy::zone!("plan_card_order");
    use std::sync::Arc;
    PLANNED.with(|p| p.borrow_mut().clear());
    CARD_COPIES.with(|c| c.borrow_mut().clear());
    if !(copy_late() || refresh_late() || fill_late()) {
        return;
    }
    // The card copies go in a list of the card's own work.
    let card = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    let (written, by_copy, owners) = {
        let line = line();
        if line.written.is_empty() {
            return;
        }
        let mut owners: FastMap<usize, Arc<crate::shadow::Shadow>> = FastMap::default();
        for item in &line.line {
            if let Late::Run(flight) = item {
                // (Closed ranges count as the copy's they came from.)
                for shadow in flight.back.iter().map(|(s, _)| s).chain(flight.closed.iter().map(|(_, _, from)| from)) {
                    let key = Arc::as_ptr(shadow) as usize;
                    owners.entry(key).or_insert_with(|| shadow.clone());
                }
            }
        }
        (line.written.clone(), line.by_copy.clone(), owners)
    };
    let any_written = |from: usize, to: usize| touches(&written, from, to);
    let mut other_writes = crate::write_ranges::OtherWrites::new(&by_copy);
    // The steps, one list after another: (list, step index, step address, kind,
    // the title bytes it touches, the copy pointer it names). Kinds: 0 copy
    // (and its source second), 1 fill, 2 refresh, 3 other reads, 4 shader
    // writes, 5 a step that may write title memory anywhere.
    struct Item {
        list: usize,
        step_idx: usize,
        at: usize,
        kind: u8,
        from: usize,
        to: usize,
        src: usize,
        shadow_ptr: usize,
    }
    let mut items: Vec<Item> = Vec::new();
    for (i, list) in runs.iter().enumerate() {
        for (step_idx, step) in list.deferred().copies.iter().enumerate() {
            let at = step as *const Step as usize;
            let item = |kind, from, len, src, shadow_ptr| Item {
                list: i,
                step_idx,
                at,
                kind,
                from,
                to: from + len,
                src,
                shadow_ptr,
            };
            items.push(match step {
                &Step::Copy(dst, src, len, _) => item(0, dst, len, src, 0),
                &Step::Fill(dst, src, len, _) => item(1, src, len, dst, 0),
                Step::Refresh(shadow, address, len, _) => item(2, *address, *len, 0, Arc::as_ptr(shadow) as usize),
                Step::Exact(shadow, address, len, _) => item(3, *address, *len, 0, Arc::as_ptr(shadow) as usize),
                &Step::HostRead(src, len, _) => item(3, src, len, 0, 0),
                Step::GpuWrite(shadow, address, len) => item(4, *address, *len, 0, Arc::as_ptr(shadow) as usize),
                Step::Run(_) => item(5, 0, 0, 0, 0),
                Step::Host(_) => continue,
            });
        }
    }
    // The ranges each copy's shaders write in this submission (`GpuWrite`
    // steps), by copy, as (list, from, to): asked for each fill and each
    // refresh below, where a search of all the steps cost 1.9% of the
    // submitting thread (a run's profile, `plan_card_order`'s `any`).
    let mut gpu_writes: FastMap<usize, Vec<(usize, usize, usize)>> = FastMap::default();
    for t in items.iter().filter(|t| t.kind == 4 && t.shadow_ptr != 0) {
        gpu_writes.entry(t.shadow_ptr).or_default().push((t.list, t.from, t.to));
    }
    let shaders_write = |copy: usize, before_list: usize, from: usize, to: usize| {
        gpu_writes.get(&copy).is_some_and(|w| w.iter().any(|&(l, a, b)| l < before_list && a < to && from < b))
    };
    // A step that may write title memory anywhere settles the submission
    // whatever is planned.
    if items.iter().any(|t| t.kind == 5) {
        return;
    }
    if fill_late() {
        let met = items.iter().filter(|t| t.kind == 1 && any_written(t.from, t.to)).count();
        FILL_LATE[3].fetch_add(met as u64, Ordering::Relaxed);
    }

    // (Not the fed heap: the layer puts no copy of its own into it.)
    let usable = |c: &crate::shadow::Shadow, from: usize, len: usize| {
        !c.writes_stay() && c.offset_in(from as u64).is_some() && c.left(from as u64) >= len as u64
    };
    let key = |c: &Arc<crate::shadow::Shadow>| Arc::as_ptr(c) as usize;
    // Reuse `PLANNED`'s allocation (cleared at the top of `plan_card_order`).
    let mut plan: FastMap<usize, Planned> = PLANNED.with(|p| std::mem::take(&mut *p.borrow_mut()));
    // The buffers the card copies read and write: one list does them all,
    // and a buffer is not both (each stays in one state there).
    let mut reads: Vec<usize> = Vec::new();
    let mut writes: Vec<usize> = Vec::new();
    fn take(reads: &mut Vec<usize>, writes: &mut Vec<usize>, from: &[usize], to: usize) -> bool {
        if from.iter().any(|f| writes.contains(f) || *f == to) || reads.contains(&to) {
            return false;
        }
        reads.extend(from.iter().copied());
        writes.push(to);
        true
    }
    for (n, t) in items.iter().enumerate() {
        match t.kind {
            1 if fill_late() => {
                let (src, len, dst) = (t.from, t.to - t.from, t.src);
                if !any_written(src, src + len) {
                    continue;
                }
                if let Some(owner) = other_writes.unique_owner(src, src + len)
                    && let Some(shadow) = crate::shadow::find(src as u64, len as u64)
                    && key(&shadow) == owner
                    && usable(&shadow, src, len)
                    && let Some(from) = shadow.offset_in(src as u64)
                    && let Some((chunk, at)) = runs[t.list].fill_chunk(dst, len)
                    // The prelude runs after the submission's lists before
                    // this one: none of them may write the bytes (the fill
                    // on the CPU takes them as they were before all lists).
                    && !shaders_write(owner, t.list, src, src + len)
                {
                    plan.insert(t.at, Planned::Fill(shadow, chunk, at, from, t.list, src, src + len));
                } else {
                    plan.insert(t.at, Planned::Wait(t.list, src, src + len));
                }
            }
            0 if copy_late() && card => {
                let (dst, src, len) = (t.from, t.src, t.to - t.from);
                if !any_written(src, src + len) && !any_written(dst, dst + len) {
                    continue;
                }
                let why: Result<Planned, &str> = (|| {
                    if touches(&written, dst, dst + len) {
                        return Err("flights write its destination");
                    }
                    let source = crate::shadow::find(src as u64, len as u64).ok_or("no host copy of its source")?;
                    let dest = crate::shadow::find(dst as u64, len as u64).ok_or("no host copy of its destination")?;
                    if !usable(&source, src, len) || !usable(&dest, dst, len) || key(&source) == key(&dest) {
                        return Err("the fed heap's copy, too short, or the same copy");
                    }
                    if other_writes.overlaps(key(&source), src, src + len) {
                        return Err("another copy's shaders write its source");
                    }
                    // The other steps over the destination's bytes. One before
                    // the copy that reads them reads title memory as it was
                    // before the copy, as on the CPU (title memory is not
                    // written now). A refresh after it of another copy that
                    // holds them gets them from the source on the card too
                    // (the copy on the CPU would have put them into title
                    // memory before that refresh read it); anything else
                    // after it that reads them, and anything that writes
                    // them, keeps the settle.
                    let mut extra: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
                    for (m, u) in items.iter().enumerate() {
                        if m == n {
                            continue;
                        }
                        if m > n && u.kind == 0 && u.src < dst + len && dst < u.src + (u.to - u.from) {
                            return Err("another title buffer copy after it reads its destination");
                        }
                        if !(u.from < dst + len && dst < u.to) {
                            continue;
                        }
                        match (u.kind, u.shadow_ptr) {
                            (2 | 4, c_ptr) if c_ptr != 0 && c_ptr == key(&dest) => {}
                            // (Not a fill the plan may take to the card: that
                            // reads a copy's buffer after the card copies.)
                            (1, _) if m < n && !(fill_late() && any_written(u.from, u.to)) => {}
                            (2 | 3, _) if m < n => {}
                            (2, c_ptr) if c_ptr != 0 => {
                                if c_ptr == key(&source) {
                                    return Err("its source's copy holds its destination's bytes");
                                }
                                if extra.iter().any(|e| key(&e.0) == c_ptr) {
                                    continue;
                                }
                                let Some(c) = clone_step_shadow(runs, u.list, u.step_idx) else {
                                    return Err("another step of the submission touches its destination");
                                };
                                // All the destination's bytes the copy holds.
                                let (start, n) = c.span();
                                let (a, b) = (dst.max(start as usize), (dst + len).min((start + n) as usize));
                                if a >= b || !usable(&c, a, b - a) {
                                    return Err("another copy over its destination is the fed heap's, or too short");
                                }
                                extra.push((c, a, b));
                            }
                            (4, _) => return Err("another copy's shaders write its destination in this submission"),
                            (0, _) => return Err("another title buffer copy writes its destination"),
                            (1, _) => return Err("a fill after it reads its destination"),
                            (3, _) => return Err("a texture, a read on the CPU or an exact refresh after it reads its destination"),
                            _ => return Err("another step of the submission touches its destination"),
                        }
                    }
                    // One list does the card copies: the source is read
                    // there, each destination written, none both.
                    let tos: Vec<usize> = std::iter::once(key(&dest)).chain(extra.iter().map(|e| key(&e.0))).collect();
                    if tos.iter().any(|&to| to == key(&source) || reads.contains(&to)) || writes.contains(&key(&source)) {
                        return Err("its copies meet another card copy of the list");
                    }
                    for &to in &tos {
                        take(&mut reads, &mut writes, &[key(&source)], to);
                    }
                    Ok(Planned::Copy(source, dest, src, len, extra))
                })();
                #[cfg(feature = "diagnostics")]
                say_blocked_copy(runs[t.list], dst, src, len, &by_copy, why.as_ref().err().copied());
                match why {
                    Ok(p) => {
                        plan.insert(t.at, p);
                    }
                    Err(_) => {
                        CARD_ORDER[2].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            2 if refresh_late() && card => {
                if t.shadow_ptr == 0 {
                    continue;
                }
                let (from, to) = (t.from, t.to);
                let mine = t.shadow_ptr;
                if !any_written(from, to) || !other_writes.overlaps(mine, from, to) {
                    continue;
                }
                let Some(copy) = clone_step_shadow(runs, t.list, t.step_idx) else {
                    continue;
                };
                let why: Result<Planned, &str> = (|| {
                    // Any host copy: in the card's memory (the CPU's side
                    // stays as the refresh leaves it), or one the card reads
                    // where the CPU writes it (a window in the PC's memory or
                    // mapped from the card's): either way the bytes are
                    // closed to its refreshes until this flight lands, so the
                    // CPU writes nothing there that the card copy wrote.
                    let mut pieces = Vec::new();
                    let mut sources = Vec::new();
                    for &(o, a, b) in by_copy.iter().filter(|&&(o, a, b)| o != mine && a < to && from < b) {
                        let (a, b) = (a.max(from), b.min(to));
                        if o == 0 {
                            return Err("a read-back writes those bytes");
                        }
                        if other_writes.overlaps(o, a, b) {
                            return Err("two copies' shaders write the same bytes");
                        }
                        let source = owners.get(&o).cloned().ok_or("the writing flight is being landed")?;
                        if !usable(&source, a, b - a) || !usable(&copy, a, b - a) {
                            return Err("the fed heap's copy, or too short");
                        }
                        if shaders_write(mine, usize::MAX, a, b) {
                            return Err("its own shaders write those bytes in this submission");
                        }
                        sources.push(o);
                        pieces.push((source, a, b));
                    }
                    if !take(&mut reads, &mut writes, &sources, mine) {
                        return Err("its copies meet another card copy of the list");
                    }
                    Ok(Planned::Refresh(pieces))
                })();
                #[cfg(feature = "diagnostics")]
                say_blocked_refresh(&copy, from, to, &by_copy, why.as_ref().err().copied());
                match why {
                    Ok(p) => {
                        plan.insert(t.at, p);
                    }
                    Err(_) => {
                        CARD_ORDER[5].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            _ => {}
        }
    }
    PLANNED.with(|p| *p.borrow_mut() = plan);
}

/// After the submission's write-watch asking: takes off the plan
/// ([`plan_card_order`]) each step whose source copy the title wrote under
/// the flights' declared writes since the copy took it
/// (`Shadow::stale_why`): on the card that copy holds older bytes
/// there than title memory where the flights' shaders write nothing, and
/// the card would copy those. A fill so taken off is done on the CPU once
/// its flights have landed (`Planned::Wait`); whether a copy or a refresh
/// was taken off (the submission may then be blocked).
fn recheck_plan() -> bool {
    // Whether the source piece `[a, a + n)` of `w` still holds bytes the
    // title changed after the copy took them (`kind`: 0 a copy, 1 a
    // refresh, 2 a fill; counted in `RECHECK`).
    let stale = |w: &crate::shadow::Shadow, a: usize, n: usize, kind: usize| -> bool {
        let Some(why) = w.stale_why(a, n) else {
            return false;
        };
        RECHECK[kind * 3 + why].fetch_add(1, Ordering::Relaxed);
        true
    };
    PLANNED.with(|p| {
        let mut p = p.borrow_mut();
        let before = p.len();
        let mut waits = Vec::new();
        p.retain(|at, planned| match planned {
            Planned::Copy(source, _, src, len, _) => !stale(source, *src, *len, 0),
            &mut Planned::Fill(ref shadow, _, _, _, list, from, to) => {
                if stale(shadow, from, to - from, 2) {
                    // On the CPU after all, once its flights have landed.
                    waits.push((*at, Planned::Wait(list, from, to)));
                    return false;
                }
                true
            }
            // Each piece looked at (and counted), not only up to the first
            // stale one.
            Planned::Refresh(pieces) => !pieces.iter().fold(false, |any, (w, a, b)| stale(w, *a, b - a, 1) || any),
            Planned::Wait(..) => true,
        });
        let dropped = before - p.len();
        CARD_ORDER[6].fetch_add(dropped as u64, Ordering::Relaxed);
        p.extend(waits);
        before > p.len()
    })
}

/// Diagnostics: a title buffer copy whose bytes flights write, said for
/// the first 24 (destination, source, bytes): the copies on both sides,
/// whose writes it meets, the pipelines its list binds, and why it is not
/// done on the card if it is not.
#[cfg(feature = "diagnostics")]
fn say_blocked_copy(list: &HostList, dst: usize, src: usize, len: usize, by_copy: &[(usize, usize, usize)], why: Option<&str>) {
    static SAID: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() >= 24 || said.contains(&(dst, src, len)) {
            return;
        }
        said.push((dst, src, len));
    }
    let span = |at: usize| crate::shadow::find(at as u64, len as u64).map(|c| {
        let (a, n) = c.span();
        format!("{a:#x}+{n:#x}{}", if c.carded() { " on the card" } else { "" })
    });
    let met: Vec<String> = by_copy
        .iter()
        .filter(|&&(_, a, b)| a < src + len && src < b || a < dst + len && dst < b)
        .map(|&(o, a, b)| format!("{a:#x}..{b:#x} by {o:#x}"))
        .collect();
    let pipelines: Vec<String> = list.pipelines.lock().unwrap_or_else(|e| e.into_inner()).iter().take(4).cloned().collect();
    tracing::debug!(
        dst = format_args!("{dst:#x}"),
        src = format_args!("{src:#x}"),
        len,
        source = ?span(src),
        destination = ?span(dst),
        met = ?met,
        pipelines = ?pipelines,
        on_card = why.is_none(),
        why_not = why.unwrap_or(""),
        "settles: a title buffer copy reads or writes bytes flights' shaders write (the first 24)"
    );
}

/// Diagnostics: as [`say_blocked_copy`], for a refresh over bytes another
/// copy's shaders write (the first 24 copies and ranges).
#[cfg(feature = "diagnostics")]
fn say_blocked_refresh(copy: &crate::shadow::Shadow, from: usize, to: usize, by_copy: &[(usize, usize, usize)], why: Option<&str>) {
    static SAID: Mutex<Vec<(u64, usize, usize)>> = Mutex::new(Vec::new());
    let (start, n) = copy.span();
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() >= 24 || said.contains(&(start, from, to)) {
            return;
        }
        said.push((start, from, to));
    }
    let met: Vec<String> = by_copy
        .iter()
        .filter(|&&(_, a, b)| a < to && from < b)
        .map(|&(o, a, b)| format!("{a:#x}..{b:#x} by {o:#x}"))
        .collect();
    tracing::debug!(
        copy = format_args!("{start:#x}+{n:#x}{}", if copy.carded() { " on the card" } else { "" }),
        id = format_args!("{:#x}", copy as *const _ as usize),
        range = format_args!("{from:#x}..{to:#x}"),
        met = ?met,
        on_card = why.is_none(),
        why_not = why.unwrap_or(""),
        "settles: a refresh meets bytes another copy's shaders write (the first 24)"
    );
}

/// Whether `[from, to)` touches one of `ranges` (in order, joined).
fn touches(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let at = ranges.partition_point(|r| r.1 <= from);
    ranges.get(at).is_some_and(|r| r.0 < to)
}

/// `ranges` with `more`, in order, joined where they overlap or touch.
fn join_ranges(ranges: &mut Vec<(usize, usize)>, more: impl IntoIterator<Item = (usize, usize)>) {
    ranges.extend(more.into_iter().filter(|r| r.0 < r.1));
    ranges.sort_unstable();
    let mut used = 0;
    for read in 0..ranges.len() {
        let (from, to) = ranges[read];
        if used > 0 && from <= ranges[used - 1].1 {
            ranges[used - 1].1 = ranges[used - 1].1.max(to);
        } else {
            ranges[used] = (from, to);
            used += 1;
        }
    }
    ranges.truncate(used);
}

/// `(owner, from, to)` ranges joined per `owner` where they overlap or touch.
fn join_copy_ranges(
    ranges: &mut Vec<(usize, usize, usize)>,
    more: impl IntoIterator<Item = (usize, usize, usize)>,
) {
    ranges.extend(more.into_iter().filter(|r| r.1 < r.2));
    ranges.sort_unstable();
    let mut used = 0;
    for read in 0..ranges.len() {
        let (owner, from, to) = ranges[read];
        if used > 0 && ranges[used - 1].0 == owner && from <= ranges[used - 1].2 {
            ranges[used - 1].2 = ranges[used - 1].2.max(to);
        } else {
            ranges[used] = (owner, from, to);
            used += 1;
        }
    }
    ranges.truncate(used);
}

#[cfg(test)]
#[test]
fn joining_ranges_compacts_in_place_without_changing_coverage() {
    let mut ranges = vec![(1, 4), (9, 10)];
    join_ranges(&mut ranges, [(3, 5), (5, 9), (5, 8), (20, 30), (14, 14)]);
    assert_eq!(ranges, [(1, 10), (20, 30)]);
    let mut owned = vec![(1, 1, 4), (2, 3, 5)];
    join_copy_ranges(&mut owned, [(1, 4, 9), (2, 1, 3), (2, 9, 10), (2, 7, 7)]);
    assert_eq!(owned, [(1, 1, 9), (2, 1, 5), (2, 9, 10)]);
}

/// Whether anything is in the air.
fn flying() -> bool {
    if !late() {
        return false;
    }
    let line = line();
    // (With the relay: also while flights are being landed.)
    line.settling || line.line.iter().any(|l| matches!(l, Late::Run(_)))
}

/// With flights in the air ([`late`]): why `runs` cannot be prepared
/// before they are settled, if so. Preparing reads title memory on the
/// CPU (the title's buffer copies, fills of upload memory, textures, or
/// another host copy over the same bytes) and runs steps of ours that may
/// read or write it anywhere; what the flights write is not there yet.
fn late_blocked(runs: &[&HostList]) -> Option<usize> {
    let _cpu = crate::benchmark::cpu_zone(crate::benchmark::CpuPhase::Blocked);
    let _zone = larp_tracy::zone!("late_blocked");
    let (written, by_copy) = {
        let line = line();
        if line.written.is_empty() {
            return None;
        }
        (line.written.clone(), line.by_copy.clone())
    };
    blocked_by(&written, &by_copy, runs, true)
}

/// [`blocked_by`] over one slice of steps against `written` (joined) and
/// `by_copy` (per owner): `(reason,
/// read_stat)`, with `WHY_RUN` taking precedence over an earlier `WHY_READ`.
/// Merges #191 (aliased refreshes, read-backs, late writes) and #207
/// (`Step::HostRead`, run-first ordering).
fn blocked_by_steps<'a>(
    written: &[(usize, usize)],
    other_writes: &mut crate::write_ranges::OtherWrites<'_>,
    steps: impl IntoIterator<Item = &'a Step>,
) -> Option<(usize, Option<usize>)> {
    if written.is_empty() {
        return None;
    }
    let any_written = |from: usize, to: usize| touches(written, from, to);
    let mut read_stat: Option<Option<usize>> = None;
    for step in steps {
        match step {
            &Step::Copy(dst, src, len, _) => {
                // Done on the card in queue order ([`copy_late`]).
                if planned(step) {
                    continue;
                }
                if read_stat.is_none() && (any_written(src, src + len) || any_written(dst, dst + len)) {
                    read_stat = Some(Some(15));
                }
            }
            &Step::Fill(_, src, len, _) => {
                // Done on the card in the list's prelude ([`fill_late`]).
                if read_stat.is_none() && !planned(step) && any_written(src, src + len) {
                    read_stat = Some(Some(16));
                }
            }
            &Step::HostRead(src, len, _) => {
                if read_stat.is_none() && any_written(src, src + len) {
                    read_stat = Some(Some(16));
                }
            }
            Step::Refresh(shadow, address, len, _) => {
                if read_stat.is_none() && !planned(step) {
                    let (from, to) = (*address, *address + *len);
                    let copy = std::sync::Arc::as_ptr(shadow) as usize;
                    if any_written(from, to) && other_writes.overlaps(copy, from, to) {
                        read_stat = Some(Some(17));
                    }
                }
            }
            // A refresh of exactly a range reads title memory as a refresh does.
            Step::Exact(shadow, address, len, _) => {
                if read_stat.is_none() {
                    let (from, to) = (*address, *address + *len);
                    let copy = std::sync::Arc::as_ptr(shadow) as usize;
                    if any_written(from, to) && other_writes.overlaps(copy, from, to) {
                        read_stat = Some(Some(17));
                    }
                }
            }
            Step::Run(_) => return Some((WHY_RUN, None)),
            Step::GpuWrite(..) | Step::Host(_) => {}
        }
    }
    read_stat.map(|stat| (WHY_READ, stat))
}

/// [`late_blocked`] against `written` (joined) and `by_copy` (per owner);
/// `count` whether the kind of read is
/// counted for the frame line.
fn blocked_by(
    written: &[(usize, usize)],
    by_copy: &[(usize, usize, usize)],
    runs: &[&HostList],
    count: bool,
) -> Option<usize> {
    if written.is_empty() {
        return None;
    }
    let mut read_stat: Option<Option<usize>> = None;
    let mut other_writes = crate::write_ranges::OtherWrites::new(by_copy);
    for list in runs {
        let deferred = list.deferred();
        if let Some((why, stat)) = blocked_by_steps(written, &mut other_writes, &deferred.copies) {
            if why == WHY_RUN {
                return Some(WHY_RUN);
            }
            if read_stat.is_none() {
                read_stat = Some(stat);
            }
        }
    }
    if let Some(stat) = read_stat {
        if count
            && let Some(slot) = stat
        {
            LATE_STATS[slot].fetch_add(1, Ordering::Relaxed);
        }
        return Some(WHY_READ);
    }
    None
}

/// With flights in the air, after the submission's write-watch asking:
/// whether `runs` refresh a range of a host copy that a flight's shaders
/// may write and that the title wrote since it was last copied. The
/// refresh leaves ranges shaders are writing alone (`Shadow::update`), so
/// the title's bytes there would reach the card a submission late.
fn stale_under_flights(runs: &[&HostList]) -> bool {
    use std::sync::Arc;
    // Per copy, the span of what is refreshed (a flush brings that much
    // up to date at most).
    let mut spans: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            // A range brought up to date exactly by the engine's size
            // (`Step::Exact`) leaves what shaders may be writing alone just
            // as a plain refresh does.
            let refreshed = match step {
                Step::Refresh(shadow, address, len, _) => Some((shadow, address, len)),
                Step::Exact(shadow, address, len, _) => Some((shadow, address, len)),
                _ => None,
            };
            if let Some((shadow, address, len)) = refreshed
                && shadow.writes_pending()
            {
                match spans.iter_mut().find(|s| Arc::ptr_eq(&s.0, shadow)) {
                    Some(s) => (s.1, s.2) = (s.1.min(*address), s.2.max(*address + *len)),
                    None => spans.push((shadow.clone(), *address, *address + *len)),
                }
            }
        }
    }
    // The title's bytes are put in beside the flights' writes; a settle is
    // still due where that could not be done. At most this many changed
    // runs go up to copies in the card's memory, each a copy of its own
    // there.
    let mut runs_left = 512;
    spans.iter().any(|(shadow, from, to)| shadow.merge_under_writes(*from, *to - *from, &mut runs_left))
}

/// A fence signal on a queue ([`late`]): goes behind the flights in the
/// air, if there are any, and is set when they are settled. Whether it
/// did; if not the caller sets the fence now.
pub(crate) fn late_signal(fence: crate::object::This, value: u64) -> bool {
    if !late() {
        return false;
    }
    let mut line = line();
    if !line.push_signal(fence, value) {
        return false;
    }
    LATE_STATS[14].fetch_add(1, Ordering::Relaxed);
    drop(line);
    // A signal alone (behind a settle under way) has no flight to wake
    // the helper thread for it.
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    true
}

#[cfg(test)]
mod late_signal_tests {
    use super::{Late, Line, settle_late_signal};
    use crate::object::{self, S_OK, This};

    #[test]
    fn late_signal_retains_fence_until_settled_or_dropped() {
        let make_fence = |initial: u64| -> This {
            let mut out: This = std::ptr::null();
            assert_eq!(
                crate::fence::create(
                    std::ptr::null(),
                    initial,
                    0,
                    &crate::fence::FENCE_IIDS[0],
                    &mut out,
                ),
                S_OK
            );
            out
        };
        let release_com = |obj: This| -> u32 {
            let rel: extern "system" fn(This) -> u32 =
                unsafe { std::mem::transmute(*(*obj).table().add(2)) };
            rel(obj)
        };
        let refs = |obj: This| -> u32 {
            object::add_ref(obj);
            release_com(obj)
        };

        let mut line = Line::new();
        let f1 = make_fence(0);
        let f2 = make_fence(0);
        let f3 = make_fence(0);

        // Idle line does not enqueue or retain.
        assert!(!line.push_signal(f1, 7));
        assert_eq!(refs(f1), 1);

        // While a flight is settling, late signals retain their fence.
        line.settling = true;
        assert!(line.push_signal(f1, 7));
        assert_eq!(refs(f1), 2);
        assert!(line.push_signal(f2, 9));
        assert_eq!(refs(f2), 2);

        // Title releases f1 before settle: the deferred Late::Signal keeps it alive.
        assert_eq!(release_com(f1), 1);
        assert_eq!(crate::fence::value(f1), 0);

        // Settle both signals: f1 is written safely then freed on drop; f2 reaches 9 and drops to 1.
        for item in line.line.drain(..) {
            match item {
                Late::Signal(fence, value) => settle_late_signal(fence, value),
                _ => unreachable!("only Late::Signal items queued"),
            }
        }
        assert_eq!(crate::fence::value(f2), 9);
        assert_eq!(refs(f2), 1);
        assert_eq!(release_com(f2), 0);

        // Dropping an unsettled Late::Signal also releases its fence reference.
        assert!(line.push_signal(f3, 11));
        assert_eq!(refs(f3), 2);
        line.line.clear();
        assert_eq!(refs(f3), 1);
        assert_eq!(release_com(f3), 0);
    }
}

/// A queue stands at `wait`, which memory does not meet now ([`late`]):
/// whether it is met once the flights in the air have run. A flight's
/// bottom-of-pipe write of a value that meets it says yes without a wait
/// for the card: the part behind the wait goes to the card behind the
/// write's mark (the fence signal behind the list that holds the write,
/// [`Sent`]'s `writes`), which is the order the wait asks for; on the
/// flight's own host queue that is the queue's order, on the other a wait
/// for that value of the flight's queue's fence. If the flights may write
/// the value in a way not known here (shaders, a timestamp, another
/// width), they are settled and memory is asked again. If it is met: per
/// host queue (`crate::queues`) the fence value it waits behind (0: none).
pub(crate) fn late_met(wait: &crate::list::ValueWait) -> Option<[u64; 2]> {
    let (address, bytes) = wait.place();
    {
        let line = line();
        if line.line.is_empty() && line.in_hand.is_empty() {
            return None;
        }
        let mut unsure = touches(&line.written, address, address + bytes);
        // (With the relay: first the writes of flights being landed, which
        // the card has run.)
        // A write of a flight in the air counts from its own mark: the value
        // of the flight's host queue fence signalled behind the list that
        // holds it, which is the flight's own fence unless that list ends
        // at the write.
        let mut flight = None;
        let writes = line.in_hand.iter().map(|(at, what, n)| (None, at, what, n)).chain(line.line.iter().filter_map(|item| match item {
            Late::Run(f) => {
                flight = Some((f.queue, f.fence));
                None
            }
            Late::Write(at, what, n, mark) => Some((flight.map(|(q, f)| (q, f, *mark)), at, what, n)),
            Late::Signal(..) => None,
        }));
        for (by, at, what, n) in writes {
            if *at >= address + bytes || address >= *at + *n {
                continue;
            }
            match what {
                crate::queue::Written::Value(v) if *at == address && *n >= bytes => {
                    // Apply the same predicate as for the word in guest memory.
                    if wait.holds_for(*v) {
                        LATE_STATS[13].fetch_add(1, Ordering::Relaxed);
                        let mut after = [0; 2];
                        if let Some((queue, fence, mark)) = by {
                            after[queue] = if mark == 0 { fence } else { mark.min(fence) };
                            crate::queues::met_at(mark != 0 && mark < fence);
                        }
                        return Some(after);
                    }
                }
                _ => unsure = true,
            }
        }
        if !unsure {
            return None;
        }
    }
    settle_now(WHY_VALUE);
    wait.met().then_some([0; 2])
}

/// Settles the flights in the air, if any ([`Host::settle`]), for reason
/// `why` (one of the `WHY_` places). Not from inside a submission.
pub(crate) fn settle_now(why: usize) {
    if !late() {
        return;
    }
    let Some(host) = host() else {
        return;
    };
    let locking = crate::submitzones::within(crate::submitzones::Kind::Lock);
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    drop(locking);
    host.settle(&mut submitted, why);
}

/// [`settle_now`] for a fence the title blocks on.
pub(crate) fn settle_for_fence() {
    settle_now(WHY_FENCE);
}

/// [`settle_now`] for a queue the title suspends (`crate::queue`): what it
/// was given has run when the call returns.
pub(crate) fn settle_for_suspend() {
    settle_now(WHY_SYNC);
}

/// For tests: marks the line as being landed (a settle then waits), or
/// done and tells the waiters, as the thread that lands flights does. The
/// line is the process's: a settle in another test running meanwhile waits
/// with it, for no longer than the landing lasts.
#[cfg(test)]
pub(crate) fn set_line_landing(landing: bool) {
    line().settling = landing;
    if !landing {
        LINE_LANDED.notify_all();
    }
}

/// Since the last frame-rate line, with [`late`]: the most host lists
/// waiting in [`Line::landed`] at once, and the longest time in
/// microseconds from a flight's landing to the reset of its lists.
static LAND_STATS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The lander ([`late`]): resets the host lists of landed flights and keeps
/// them for reuse, as a queue does for the lists it ran
/// (`crate::list::recycle`: descriptor slots, scratch chunks, allocator
/// leases, each behind a lock of its own). A thread of its own, so that a
/// wait elsewhere (the helper's for the card or for a queue's release)
/// never leaves landed lists piling up with what they hold. It waits only
/// on the line's lock and [`LINE_LANDED`], and takes the whole list at
/// once; it is the only thread that takes from it, so nothing is given
/// back twice. No one waits for the list to drain: the count of lists in
/// the air ([`LATE_MOST`]) leaves landed lists out. It never ends; the
/// process ends it.
fn lander() {
    frame_thread();
    loop {
        let landed = {
            let mut line = line();
            while line.landed.is_empty() {
                let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
                line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut line.landed)
        };
        let _zones = crate::submitzones::enter(crate::submitzones::Place::Land);
        for (at, lists, order) in landed {
            crate::list::recycle(lists, &order);
            LAND_STATS[1].fetch_max(at.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }
}

/// The thread that looks at what queues hold once something was landed
/// away from a queue's own calls ([`late`]; it takes locks a waiter may
/// hold). It never ends; the process ends it.
fn late_helper() {
    frame_thread();
    loop {
        {
            let mut line = line();
            while !line.poke {
                let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
                line = LINE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            line.poke = false;
        }
        let _zone = larp_tracy::zone!("queues looked at after a landing");
        crate::queue::release_held(false, crate::queue::Releaser::Helper);
    }
}

/// Starts the threads of [`late`], once: the one that looks at what
/// queues hold, the lander, and the one that lands flights.
fn late_threads() {
    static HELPER: std::sync::Once = std::sync::Once::new();
    HELPER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("larp-late-wait".into()).spawn(late_helper) {
            tracing::warn!(error = %e, "submissions: no thread to look at what queues hold once flights land");
        }
        // Without it landed lists would never come back for reuse.
        if let Err(e) = std::thread::Builder::new().name("larp-land".into()).spawn(lander) {
            fail(format_args!("no thread to reset the lists of landed submissions: {e}"));
        }
        tracing::debug!("submissions: sent to the card without a wait for each, landed by a thread of their own");
        // Without it nothing would ever land.
        if let Err(e) = std::thread::Builder::new().name("larp-relay".into()).spawn(relay_worker) {
            fail(format_args!("no thread to land submissions sent ahead: {e}"));
        }
    });
}

/// With [`late`]: waits until `done` says so of the line, looked at each
/// time flights have landed. Counted as a settle for `why`, and its time
/// as waiting for the card. The caller may hold the submission lock: the
/// thread that lands flights never takes it.
fn relay_wait(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
    LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
    if line.line.iter().any(|item| matches!(item, Late::Run(f) if f.queue == crate::queues::COMPUTE)) {
        crate::queues::settled();
    }
    let was_working = working(false);
    let zone = crate::submitzones::within(crate::submitzones::Kind::Landings);
    let waiting = std::time::Instant::now();
    let noted = crate::stall::doing(crate::stall::Doing::LineWait, why as u64);
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(noted);
    drop(line);
    drop(zone);
    stood(waiting);
    working(was_working);
    let us = waiting.elapsed().as_micros() as u64;
    LATE_STATS[12].fetch_add(us, Ordering::Relaxed);
    LATE_WAITED[why.min(10)].fetch_add(us, Ordering::Relaxed);
    SUBMISSION_US[1].fetch_add(us, Ordering::Relaxed);
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`late`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
struct RelayFetch {
    list: Prelude,
    fence: ID3D12Fence,
    event: HANDLE,
    /// The last value signalled on `fence`.
    sent: u64,
    /// Buffer, mapping, bytes.
    buffer: Option<(ID3D12Resource, usize, u64)>,
}

/// The thread that lands flights ([`late`]): as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists is left to [`lander`], looking at what queues hold to
/// [`late_helper`].
fn relay_worker() {
    frame_thread();
    let Some(host) = host() else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::own_thread();
    // Its merges spread over threads are counted apart from the submitting
    // thread's refreshes and snapshots.
    crate::shadow::wide_behind();
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that lands submissions sent ahead"));
    };
    let mut fetch: Option<RelayFetch> = None;
    loop {
        let next = {
            let mut line = line();
            loop {
                if line.line.is_empty() {
                    let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
                    line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let fences: Vec<Option<(usize, u64)>> = line
                    .line
                    .iter()
                    .map(|l| match l {
                        Late::Run(flight) => Some((flight.queue, flight.fence)),
                        _ => None,
                    })
                    .collect();
                // SAFETY: plain queries.
                let completed = host.fences.each_ref().map(|f| unsafe { f.GetCompletedValue() });
                if completed.iter().any(|&value| crate::fence::completed_fence(value).is_none()) {
                    drop(line);
                    fail(format_args!("submission retirement: fence reports device removal"));
                }
                let n = landable(&fences, completed);
                if n == 0 {
                    // The first thing is a flight the card has not run.
                    break Err(fences[0].unwrap_or((crate::queues::GRAPHICS, 0)));
                }
                line.settling = true;
                let items: Vec<Late> = line.line.drain(..n).collect();
                line.in_hand = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Write(at, what, bytes, _) => Some((*at, *what, *bytes)),
                        _ => None,
                    })
                    .collect();
                break Ok(items);
            }
        };
        match next {
            Ok(items) => host.relay_land(items, &mut fetch),
            Err((queue, target)) => {
                let waiting = std::time::Instant::now();
                // SAFETY: the flight's queue's fence and this thread's event.
                let waited = unsafe {
                    host.fences[queue].SetEventOnCompletion(target, event).map(|()| {
                        wait_card(event, "the relay");
                    })
                };
                if waited.is_err() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                RELAY_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
        }
    }
}

/// [`late`]: what shaders wrote to the declared ranges `back` of copies
/// in the PC's memory goes into title memory. As [`hand_back`], each byte
/// once, the pieces that differ found on several threads; but the merge is
/// `Shadow::relay_merge`, which does not write the copy, and the ranges
/// are not done with here (each flight's are, afterwards).
fn relay_hand_back(back: &[Declared]) {
    let _zone = larp_tracy::zone!("relay: hand back what shaders wrote");
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        join_ranges(&mut spans, declared.iter().copied());
        for &(from, to) in &spans {
            shadow.relay_compared(from, to - from);
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    if work.is_empty() {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let scanning = std::time::Instant::now();
    // Looked through without a lock: a piece that changes meanwhile (a
    // later flight writing, the title's bytes going in) is found now or by
    // that flight's landing, and the merge looks again under the lock.
    let found = crate::shadow::find_all(&work);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    let (mut now, mut title, mut runs) = (Vec::new(), Vec::new(), Vec::new());
    for ((shadow, from, to), found) in work.iter().zip(found) {
        let mut written = 0;
        for (at, n) in found {
            written += shadow.relay_merge(at, n, &mut now, &mut title, &mut runs);
        }
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::compared(*from, to - from, written);
        let _ = (from, to);
    }
}

/// For the frame-rate line, with [`late`]: what the line of flights did
/// per frame since the last one.
fn late_line(frames: f64) {
    if !late() {
        return;
    }
    let s: Vec<f64> = LATE_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::debug!(
        "submissions sent ahead per frame: {:.1} in {:.1} settles, {:.1} ms waiting for the card in them; \
         settled for: a synchronous submission or present {:.1}, a wait for a memory value {:.1}, \
         title memory changed under shader writes {:.1}, title memory read {:.1} (by a buffer copy {:.1}, a fill of upload memory {:.1}, \
         another copy {:.1}), a step of ours {:.1}, lists in the air {:.1}, \
         a blocking fence wait {:.1}; \
         {:.1} waits for memory values met by a flight's bottom-of-pipe write, {:.1} fence signals set behind flights",
        s[0],
        s[1],
        s[12] / 1000.0,
        s[WHY_SYNC],
        s[WHY_VALUE],
        s[WHY_STALE],
        s[WHY_READ],
        s[15],
        s[16],
        s[17],
        s[WHY_RUN],
        s[WHY_MOST],
        s[WHY_FENCE],
        s[13],
        s[14],
    );
    {
        let most = LAND_STATS[0].swap(0, Ordering::Relaxed);
        let longest = LAND_STATS[1].swap(0, Ordering::Relaxed) as f64 / 1000.0;
        let r = crate::queue::release_waited().map(|us| us as f64 / 1000.0 / frames);
        tracing::debug!(
            "landed lists: at most {most} waiting at once for their reset, {longest:.2} ms the longest from a landing to its reset; \
             waiting to look at what queues hold, per frame: the title's queue calls {:.2} ms, its presents {:.2}, \
             fence signals {:.2}, the thread that looks after a landing {:.2}, the memory value watcher {:.2}",
            r[0],
            r[1],
            r[2],
            r[3],
            r[4],
        );
    }
    {
        let w: Vec<f64> = LATE_WAITED.iter().map(|w| w.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        tracing::debug!(
            "of the waiting for the card in settles, per frame, by what settled: a synchronous submission or present {:.1} ms, \
             a wait for a memory value {:.1}, title memory changed under shader writes {:.1}, \
             title memory read {:.1}, a step of ours {:.1}, lists in the air {:.1}, a blocking fence wait {:.1}",
            w[WHY_SYNC],
            w[WHY_VALUE],
            w[WHY_STALE],
            w[WHY_READ],
            w[WHY_RUN],
            w[WHY_MOST],
            w[WHY_FENCE],
        );
    }
    #[cfg(feature = "diagnostics")]
    {
        let r: Vec<u64> = READ_SETTLES.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        let n = r[0].max(1) as f64;
        tracing::debug!(
            "settles for title memory read per frame (with the relay): {:.1}, each {:.1} ms; flights in the air when \
             one began {:.1}, still in the air when it ended {:.1} (the card kept busy behind it), {:.1} of them \
             left nothing in the air (the card idle until the next submission is prepared); {:.1} ms of the \
             relay's waits for fetches of card copies' pieces ended inside them (a fetch runs behind every flight \
             sent before it, so pieces come down inside their own flight where they can); \
             of the settling submissions' steps, {:.0} of {:.0} came before the first one the flights block (those \
             could be done while waiting); settles for the sweep (at least {} ms apart): {:.2} a frame, {:.1} \
             ms a frame",
            r[0] as f64 / frames,
            r[3] as f64 / 1e3 / n,
            r[1] as f64 / n,
            r[2] as f64 / n,
            r[5] as f64 / frames,
            r[4] as f64 / 1e3 / frames,
            r[8] as f64 / n,
            r[9] as f64 / n,
            SWEEP_SETTLE_MS,
            r[6] as f64 / frames,
            r[7] as f64 / 1e3 / frames,
        );
        let l: Vec<u64> = FILL_LATE.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        tracing::debug!(
            "  fills of upload memory that met flights' writes when their submission began, per frame \
             (on: {}): {:.1}; done on the card in their list's prelude {:.1} ({:.3} MB, in {:.1} \
             lists' preludes, each a barrier that waits for the work before it, the copies and a barrier for the \
             scratch); the others on the CPU after the flights they meet: before their list's steps {:.1} waits \
             ({:.1} ms), the rest found those flights landed by then",
            u8::from(fill_late()),
            l[3] as f64 / frames,
            l[0] as f64 / frames,
            l[4] as f64 / 1e6 / frames,
            l[5] as f64 / frames,
            l[1] as f64 / frames,
            l[2] as f64 / 1e3 / frames,
        );
        tracing::debug!(
            "  tables' constant views in the fed graphics heap, read in the heap view with no copy: {:.1} a frame",
            CONSTANTS_IN_PLACE.swap(0, Ordering::Relaxed) as f64 / frames,
        );
        let c: Vec<f64> = CARD_CONSTANTS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::debug!(
            "  constant views of bytes in a buffer on the card, a frame: tables' views of what flights write {:.1} \
             bound where they are, {:.1} copied on the card for not lying on 256 bytes, {:.1} for the view's room; \
             of memory the GPU owns {:.1} bound where they are, {:.1} copied for not lying on 256 bytes, {:.1} for \
             the view's room; root views of memory the GPU owns not on 256 bytes, copied {:.1}; of the tables' \
             views not on 256 bytes of their host buffer, {:.1} at a title address on 256 bytes, {:.1} inside a \
             piece: {:.1} filled on the CPU from its system copy (no copy), and copied on the card {:.1} of a \
             piece a program was declared to write, {:.1} with no scratch memory (a copy on the card is three \
             legacy barrier calls and ends an open render pass)",
            c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9], c[10], c[11],
        );
        let w: Vec<f64> = WIDE_REFRESH.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64).collect();
        let lw: Vec<f64> = crate::watch::LOCK_WAITS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64).collect();
        tracing::debug!(
            "the refreshes spread over threads per frame: {:.1} flushes, {:.1} ms of wall time, \
             {:.0} jobs (a copy each) of {:.1} ms in all (so {:.1} threads at once on average), the longest job of each \
             flush {:.1} ms summed, the submitting thread in jobs itself {:.1} ms (it stood {:.1} ms waiting for the \
             others); waits for the guards' lock {:.1} ms ({:.0} of 0.1 ms or more), for the write-watch journal's {:.1} \
             ms ({:.0}), all threads",
            w[0] / frames,
            w[1] / 1e3 / frames,
            w[2] / frames,
            w[3] / 1e3 / frames,
            w[3] / w[1].max(1.0),
            w[4] / 1e3 / frames,
            w[5] / 1e3 / frames,
            (w[1] - w[5]).max(0.0) / 1e3 / frames,
            lw[0] / 1e3 / frames,
            lw[2] / frames,
            lw[1] / 1e3 / frames,
            lw[3] / frames,
        );
        let p = crate::shadow::wide_stats().map(|v| v as f64);
        let notes = crate::stall::notes();
        tracing::debug!(
            "  the threads kept for work spread over threads, per frame: calls from the submitting side {:.1}, {:.1} ms \
             of wall time, {:.1} ms of it waiting for the kept threads after its own jobs; calls from the thread that \
             lands flights {:.1}, {:.1} ms, {:.1} ms waiting; jobs of another call run by a caller {:.1}; the stall \
             diagnostic's notes {:.0} and lock takers noted {:.0}",
            p[0] / frames,
            p[1] / 1e3 / frames,
            p[2] / 1e3 / frames,
            p[3] / frames,
            p[4] / 1e3 / frames,
            p[5] / 1e3 / frames,
            p[6] / frames,
            notes[0] as f64 / frames,
            notes[1] as f64 / frames,
        );
        let g = crate::shadow::gaps_stats().map(|v| v as f64);
        tracing::debug!(
            "  refreshes around ranges shaders of flights in the air may be writing, per frame: {:.0}, in {:.0} gaps",
            g[0] / frames,
            g[1] / frames,
        );
        let d = crate::shadow::snap_stats().map(|v| v as f64);
        tracing::debug!(
            "  shader-written ranges declared per frame: {:.0} declarations (their time: the phase \
             \"submission: shader-written ranges declared\"; {:.1} ms waiting for the copy's declared ranges' lock, {:.1} for the flights' counts', {:.1} for the snapshot's), each finding {:.1} \
             declared ranges and {:.1} flights' counted ranges in its copy on average; {:.0} found the snapshot's memory \
             without its lock, {:.1} snapshot buffers made ({:.1} ms); {:.1} MB noted for snapshots, taken in {:.1} \
             takings of {:.1} ms",
            d[0] / frames,
            d[2] / 1e3 / frames,
            d[3] / 1e3 / frames,
            d[4] / 1e3 / frames,
            d[1] / d[0].max(1.0),
            d[11] / d[0].max(1.0),
            d[12] / frames,
            d[6] / frames,
            d[7] / 1e3 / frames,
            d[10] / 1e6 / frames,
            d[8] / frames,
            d[9] / 1e3 / frames,
        );
        let k: Vec<[f64; 2]> = crate::safecopy::NOT_IN_PLACE
            .iter()
            .map(|r| [r[0].swap(0, Ordering::Relaxed) as f64 / frames, r[1].swap(0, Ordering::Relaxed) as f64 / 1e6 / frames])
            .collect();
        tracing::debug!(
            "reads of title memory through the kernel per frame, by why not in place: into title memory {:.0} \
             ({:.1} MB), the runtime changing the mapping {:.0} ({:.1} MB), the guards' lock held {:.0} ({:.1} MB), view \
             memory not read-only by us now (open for writing, absent, an alias) {:.0} ({:.1} MB), memory the guards \
             do not keep (write-watched heaps, windows) {:.0} ({:.1} MB)",
            k[0][0], k[0][1], k[2][0], k[2][1], k[3][0], k[3][1], k[4][0], k[4][1], k[5][0], k[5][1],
        );
        let c: Vec<u64> = CARD_ORDER.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        tracing::debug!(
            "  done on the card in queue order instead of settling, per frame: title buffer copies whose bytes \
             flights write (on: {}) {:.1} ({:.3} MB; with {:.1} card copies of their bytes into other \
             copies over the destination that the submission refreshes after the copy), {:.1} left to the settle; \
             refreshes over bytes another copy's shaders write (on: {}) {:.1} followed by card \
             copies ({:.3} MB; {:.1} of them of copies not in the card's memory: windows), {:.1} left to the settle \
             (the first ones of each kind are said once, with why); {:.1} steps taken off the plan after the asking \
             (the title wrote their source under the flights' writes: copies, refreshes and fills), \
             and the waits that made {:.1} ms",
            u8::from(copy_late()),
            c[0] as f64 / frames,
            c[1] as f64 / 1e6 / frames,
            c[8] as f64 / frames,
            c[2] as f64 / frames,
            u8::from(refresh_late()),
            c[3] as f64 / frames,
            c[4] as f64 / 1e6 / frames,
            c[9] as f64 / frames,
            c[5] as f64 / frames,
            c[6] as f64 / frames,
            c[7] as f64 / 1e3 / frames,
        );
        let r: Vec<f64> = RECHECK.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::debug!(
            "  steps taken off the plan after the asking, per frame, by why their source counted as written under \
             the flights' writes (not write-watched / the asking did not cover it / a 64 KiB page of it written \
             since the copy took it): title buffer copies {:.1} / {:.1} / {:.1}, refreshes (by piece) {:.1} / {:.1} / \
             {:.1}, fills {:.1} / {:.1} / {:.1}",
            r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7], r[8],
        );
        let f: Vec<u64> = READ_FIRST.iter().map(|r| r.swap(0, Ordering::Relaxed)).collect();
        tracing::debug!(
            "  the first blocked step of those settles, per frame: a fill of upload memory only one host copy's \
             shaders may write {:.1} (a copy on the card behind the flights could take it without the settle), \
             another fill {:.1}, a title buffer copy {:.1}, a read of ours {:.1}, a refresh of a copy over bytes \
             another copy's shaders write {:.1}, a step that may write title memory {:.1}; it read {:.3} MB on \
             average, and met {:.1} MB of declared shader writes",
            f[0] as f64 / frames,
            f[1] as f64 / frames,
            f[2] as f64 / frames,
            f[3] as f64 / frames,
            f[4] as f64 / frames,
            f[5] as f64 / frames,
            f[6] as f64 / 1e6 / n,
            f[7] as f64 / 1e6 / n,
        );
    }
    {
        let r: Vec<f64> = RELAY_STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::debug!(
            "the relay per frame: {:.1} flights landed in {:.1} landings by the thread that copies back, \
             beside the submitting thread; that thread waited {:.1} ms for the card with nothing to land and {:.1} ms for \
             fetches of card copies' pieces, and was {:.1} ms landing in all (the frame line's \"copying back\" is its time; \
             \"settles\" above are waits of other threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
        );
        if inflight_fetch() {
            let i: Vec<f64> = INFLIGHT_STATS.iter().map(|i| i.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            tracing::debug!(
                "card copies' pieces fetched inside their flights per frame: {:.1} pieces \
                 ({:.2} MB) merged with no fetch of their own; {:.1} landings fetched after their flight (the wait above), {:.1} of \
                 them because a flight's pieces overflowed the slots",
                i[0],
                i[1] / (1 << 20) as f64,
                i[3],
                i[2],
            );
        }
    }
    {
        let [pages, runs, bytes] = crate::shadow::merged_stats().map(|n| n as f64 / frames);
        tracing::debug!(
            "title bytes put in under flights' shader writes per frame: {pages:.0} pages looked at, \
             {runs:.0} changed runs, {:.2} MB",
            bytes / (1 << 20) as f64
        );
    }
}

/// Appends `range` to the slot for `key` in `out`, creating the slot via
/// `make` on first sight and deduplicating identical ranges within it.
fn push_declared_range<T>(
    out: &mut Vec<(T, Vec<(usize, usize)>)>,
    by_key: &mut FastMap<usize, usize>,
    key: usize,
    make: impl FnOnce() -> T,
    range: (usize, usize),
) {
    if let Some(&idx) = by_key.get(&key) {
        let ranges = &mut out[idx].1;
        if !ranges.contains(&range) {
            ranges.push(range);
        }
    } else {
        let idx = out.len();
        by_key.insert(key, idx);
        out.push((make(), vec![range]));
    }
}

/// The ranges the shaders of `runs` may write, per host copy, as declared.
/// One list's lock at a time: a submission may name a list twice.
fn declared_writes(runs: &[&HostList]) -> Vec<Declared> {
    let mut back: Vec<Declared> = Vec::new();
    let mut by_shadow: FastMap<usize, usize> = FastMap::default();
    let mut add = |shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize| {
        push_declared_range(
            &mut back,
            &mut by_shadow,
            std::sync::Arc::as_ptr(shadow) as usize,
            || shadow.clone(),
            (address, address + len),
        );
    };
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::GpuWrite(shadow, address, len) = step {
                add(shadow, *address, *len);
            }
        }
        // What the list's card copies write ([`copy_late`]).
        for (shadow, address, len) in list.card_declared.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            add(shadow, *address, *len);
        }
    }
    back
}

/// After `list` has run: the texels its read-backs copied into host
/// buffers of ours go to the title's memory (`HostList::defer_read_back`).
///
/// A submission that is waited for did this itself. One sent ahead
/// ([`late`]) did not, at any stage: the flights' lists were settled
/// without it, so the title read a buffer nobody wrote, as before read-backs
/// were made (the exposure metering's two small float targets, every frame).
fn read_backs(list: &HostList) {
    // Diagnostics: the constants the list read in the heap view, against
    // what they held at its submission.
    #[cfg(feature = "diagnostics")]
    list.deferred().heap_constants.compare();
    let texture_backs = std::mem::take(&mut list.deferred().texture_backs);
    if !texture_backs.is_empty() {
        crate::copyback::ran(texture_backs);
    }
    let readback_backs = std::mem::take(&mut list.deferred().readback_backs);
    if !readback_backs.is_empty() {
        crate::copyback::readbacks::land(readback_backs);
    }
    for (buffer, at, [row, rows, pitch]) in &list.deferred().backs {
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer of ours, written by the list that has
        // run; the title's destination holds every row (checked when the
        // copy was recorded).
        unsafe {
            if buffer.Map(0, None, Some(&mut data)).is_ok() && !data.is_null() {
                let from = data.cast::<u8>().cast_const();
                for line in 0..*rows {
                    std::ptr::copy_nonoverlapping(from.add(line * row.next_multiple_of(256)), (*at as *mut u8).add(line * pitch), *row);
                }
                buffer.Unmap(0, None);
            }
        }
    }
}

/// After the card ran what declared `back`: what shaders wrote there goes
/// into title memory, and the ranges are done with.
fn hand_back(back: &[Declared]) {
    let _zone = larp_tracy::zone!("hand back what shaders wrote");
    // Every range first (the pieces that differ, found on several threads),
    // then the merges, in order. Each byte compared once: the world
    // declares dozens of views of its 174 MB heap that overlap almost
    // entirely, and comparing every one whole was gigabytes a frame
    // (0.3-0.5 s) for the few MB shaders wrote. Only ranges that overlap or
    // touch are joined: what lies between two was not given to shaders
    // (the snapshot does not hold it).
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            // Done before (`Host::card_back`).
            continue;
        }
        let mut sorted = declared.clone();
        sorted.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (from, to) in sorted {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    #[cfg(feature = "diagnostics")]
    let scanning = std::time::Instant::now();
    let found = crate::shadow::find_all(&work);
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    for ((shadow, from, to), found) in work.iter().zip(found) {
        let written = shadow.copy_back_with(*from, to - from, found);
        COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::compared(*from, to - from, written);
    }
    for (shadow, declared) in back {
        shadow.copy_back_done(declared);
    }
}

impl Host {
    /// Whether the host runs mesh shaders at shader model 6.6 (translated
    /// mesh shaders need both); logged once.
    pub(crate) fn mesh_shaders(&self) -> bool {
        !larp_shader::emit::mesh_emulation()
    }

    /// The host device as `ID3D12Device10` if it reports relaxed format
    /// casting (`D3D12_OPTIONS12.RelaxedFormatCastingSupported`): what makes
    /// a texture castable to formats outside its family
    /// (`crate::formatviews`); with the answer and whether the device has
    /// that interface. Asked once.
    pub(crate) fn format_casting(&self) -> (Option<&'static ID3D12Device10>, bool, bool) {
        if crate::barriers::legacy::enabled() { return (None, false, false); }
        static CASTING: OnceLock<(Option<ID3D12Device10>, bool, bool)> = OnceLock::new();
        let (device, relaxed, device10) = CASTING.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS12,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let relaxed = ok && options.RelaxedFormatCastingSupported.as_bool();
            let device = self.device.cast::<ID3D12Device10>().ok();
            let device10 = device.is_some();
            (device.filter(|_| relaxed), relaxed, device10)
        });
        (device.as_ref(), *relaxed, *device10)
    }

    /// The host device as `ID3D12Device10`, whose creation calls take a
    /// texture's first layout (`crate::resource` `host_texture`).
    pub(crate) fn device10(&self) -> Option<&'static ID3D12Device10> {
        static DEVICE: OnceLock<Option<ID3D12Device10>> = OnceLock::new();
        DEVICE.get_or_init(|| self.device.cast().ok()).as_ref()
    }

    /// Whether the host GPU supports the depth bounds test; logged once.
    pub(crate) fn depth_bounds(&self) -> bool {
        static BOUNDS: OnceLock<bool> = OnceLock::new();
        *BOUNDS.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS2,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.DepthBoundsTestSupported.as_bool();
            tracing::info!(supported, "host device: depth bounds test");
            supported
        })
    }

    /// Creates a device-local UAV buffer of `size` bytes, now.
    pub(crate) fn uav_buffer_now(&self, size: u64) -> Option<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .ok()?;
        }
        buffer
    }

    /// A new list, open for recording on one of this thread's allocators.
    #[track_caller]
    pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
        self.counted_list(true)
    }

    /// A new list, closed and on no allocator, as one given back is
    /// ([`HostList::release`]): [`HostList::reset`] opens it.
    #[track_caller]
    pub(crate) fn new_closed_list(&self) -> windows::core::Result<HostList> {
        self.counted_list(false)
    }

    #[track_caller]
    fn counted_list(&self, open: bool) -> windows::core::Result<HostList> {
        crate::made::at("host list", 0);
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let before = private_bytes();
        let list = self.make_list(open);
        LISTS[0].fetch_add(1, Ordering::Relaxed);
        // (May shrink while a list is made, on another thread's account:
        // added as it is, the sum is what counts.)
        #[cfg(feature = "diagnostics")]
        LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::HostLists, 1);
            add(C::HostListNs, started.elapsed().as_nanos() as u64);
        }
        list
    }

    /// An allocator and a closed list of their own, for the card copies'
    /// lists ([`CardWork`], [`RelayFetch`]): sent and waited for on threads
    /// of their own, they keep their allocators.
    #[track_caller]
    fn own_pair(&self) -> Option<Prelude> {
        crate::made::at("allocator and list", 0);
        // SAFETY: plain object creation.
        let made: windows::core::Result<Prelude> = unsafe {
            (|| {
                let allocator: ID3D12CommandAllocator =
                    self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList =
                    self.device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.Close()?;
                Ok((allocator, list))
            })()
        };
        match made {
            Ok(pair) => Some(pair),
            Err(e) => {
                tracing::warn!(error = %e, "copies in the card's memory: no allocator and list");
                None
            }
        }
    }

    /// A closed list of `kind` (`crate::allocators`) on no allocator, for a
    /// list of ours opened on the allocators of the thread that records it
    /// (preludes, lists behind, the sends ahead of a submission).
    #[track_caller]
    fn closed_list(&self, kind: usize) -> Option<ID3D12GraphicsCommandList> {
        crate::made::at(if kind == crate::allocators::COPY { "copy list" } else { "list" }, 0);
        match crate::allocators::closed_list(kind, &self.device) {
            Ok(list) => Some(list),
            Err(e) => {
                tracing::warn!(error = %e, "host lists: no list of our own");
                None
            }
        }
    }

    /// [`Host::closed_list`] for a host list's prelude or list behind,
    /// counted as a prelude ([`LISTS`]).
    #[track_caller]
    fn prelude_list(&self) -> Option<ID3D12GraphicsCommandList> {
        LISTS[1].fetch_add(1, Ordering::Relaxed);
        self.closed_list(crate::allocators::DIRECT)
    }

    /// A host list, open on one of this thread's allocators or closed on
    /// none.
    fn make_list(&self, open: bool) -> windows::core::Result<HostList> {
        let _zone = larp_tracy::zone!("host list made");
        let (lease, list) = if open {
            let (lease, list) = crate::allocators::create(crate::allocators::DIRECT, &self.device)?;
            (Some(lease), list)
        } else {
            (None, crate::allocators::closed_list(crate::allocators::DIRECT, &self.device)?)
        };
        {
            let prelude = OnceLock::new();
            #[cfg(feature = "diagnostics")]
            crate::passes::watch(&list);
            let list7 = list.cast::<ID3D12GraphicsCommandList7>()?;
            Ok(HostList {
                list,
                list7,
                close_job: Default::default(),
                legacy_buffers: Mutex::default(),
                deferred: Mutex::default(),
                held_lately: Default::default(),
                scratch: Mutex::default(),
                named: Mutex::default(),
                entries: Mutex::default(),
                away: Mutex::default(),
                has_away: std::sync::atomic::AtomicBool::new(false),
                has_barrier: std::sync::atomic::AtomicBool::new(false),
                title: false,
                dirty: std::sync::atomic::AtomicBool::new(lease.is_some()),
                twins: Mutex::default(),
                pass_state: std::sync::atomic::AtomicBool::new(false),
                uses_changed: std::sync::atomic::AtomicU64::new(0),
                texture_writes: std::sync::atomic::AtomicU64::new(0),
                prelude,
                behind: OnceLock::new(),
                leases: Mutex::new([lease, None, None]),
                pipelines: Mutex::default(),
                budget: OnceLock::new(),
                card_budget: OnceLock::new(),
                indirect_args: Mutex::default(),
                card_constants: Mutex::default(),
                card_reads: Mutex::default(),
                repeat: std::sync::atomic::AtomicU8::new(0),
                hudless: std::sync::atomic::AtomicU64::new(0),
                card_fills: Mutex::default(),
                card_declared: Mutex::default(),
                card_closed: Mutex::default(),
                id: std::sync::atomic::AtomicU64::new(fresh_id()),
                refresh_epoch: std::sync::atomic::AtomicU64::new(0),
                _alive: Counted::new(),
                queries: crate::query::OnList::default(),
                zones: crate::cardzones::OnList::default(),
                notes: Mutex::default(),
                close_trace: Mutex::default(),
                pix_depth: std::sync::atomic::AtomicU32::new(0),
                #[cfg(feature = "diagnostics")]
                stamps: OnceLock::new(),
                #[cfg(feature = "diagnostics")]
                barrier_marks: Mutex::default(),
                mesh_emu_holding: std::sync::atomic::AtomicBool::new(false),
                mesh_emu_used: std::sync::atomic::AtomicBool::new(false),
                ambient_used: std::sync::atomic::AtomicBool::new(false),
                mesh_emu_flush_gen: std::sync::atomic::AtomicU32::new(0),
            })
        }
    }

    /// The card's clock ([`CARD_CLOCK_US`]), made at the first send.
    fn card_clock(&self) -> Option<&'static CardClock> {
        static CLOCK: OnceLock<Option<CardClock>> = OnceLock::new();
        static WATCH: std::sync::Once = std::sync::Once::new();
        let clock = CLOCK
            .get_or_init(|| {
                // SAFETY: plain fences on our device.
                let fence = || unsafe { self.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok();
                let now = std::time::Instant::now();
                Some(CardClock {
                    fences: [fence()?, fence()?],
                    host: self.fences.clone(),
                    state: Mutex::new(ClockState {
                        sent: [0; 2],
                        idle: [Some(now); 2],
                        none: None,
                        waits: Default::default(),
                        held: [None; 2],
                        both: None,
                    }),
                    sent: [std::sync::Condvar::new(), std::sync::Condvar::new()],
                    waits: [std::sync::Condvar::new(), std::sync::Condvar::new()],
                })
            })
            .as_ref()?;
        WATCH.call_once(|| {
            for queue in [crate::queues::GRAPHICS, crate::queues::COMPUTE] {
                let name = format!("larp-card-clock-{}", crate::queues::name(queue));
                if let Err(e) = std::thread::Builder::new().name(name).spawn(move || card_clock_watch(clock, queue)) {
                    tracing::warn!(error = %e, "card's clock: no thread; its idle times stay 0");
                }
                let name = format!("larp-card-clock-{}-held", crate::queues::name(queue));
                if let Err(e) = std::thread::Builder::new().name(name).spawn(move || card_clock_held(clock, queue)) {
                    tracing::warn!(error = %e, "card's clock: no thread; its held times stay 0");
                }
            }
        });
        Some(clock)
    }

    /// A list for the sends ahead of a submission ([`Host::small_send`]
    /// and the others), open on one of this thread's allocators: one whose
    /// submission has finished, or a new one. [`keep_small`] keeps it once
    /// it is closed and sent.
    fn small_list(&self) -> Option<Small> {
        let finished = FINISHED.load(Ordering::Acquire);
        let kept = {
            let mut pool = SMALL_LISTS.lock().unwrap_or_else(|e| e.into_inner());
            // Those whose submission has finished give their allocators back.
            for (_, lease, ..) in pool.iter_mut().filter(|(n, ..)| *n <= finished) {
                *lease = None;
            }
            pool.iter().position(|(n, ..)| *n <= finished).map(|i| pool.swap_remove(i).2)
        };
        let list = match kept {
            Some(list) => list,
            None => self.closed_list(crate::allocators::DIRECT)?,
        };
        match crate::submitzones::host(|| crate::allocators::open(crate::allocators::DIRECT, &list)) {
            Ok(lease) => Some((lease, list)),
            Err(e) => {
                tracing::warn!(error = %e, "submissions: a list sent ahead of one did not open");
                None
            }
        }
    }

    /// A list of ours with the title's wait for earlier work as
    /// `crate::barriers::sync_wait` records it, for a title list submitted
    /// again with no reset since ([`Repeat`]): one of the small lists, kept
    /// until submission `number` has finished, so that no list is sent
    /// again while it may be on the card. `None` where no list could be
    /// had, the wait not be recorded or the list not be closed.
    fn sync_list(&self, number: u64) -> Option<ID3D12CommandList> {
        let (lease, list) = self.small_list()?;
        crate::cardzones::layer(&list, false, "layer: title's waits for earlier work, recorded again");
        let recorded = crate::barriers::sync_on(&list).is_ok();
        // (A list not sent is not closed for the card's times: they are
        // not read.)
        if recorded {
            crate::cardzones::layer_close(&list);
        }
        // SAFETY: an open list of ours; closed also where nothing was
        // recorded, as a list kept is.
        let closed = unsafe { list.Close() }.is_ok();
        let out = if recorded && closed { list.cast().ok() } else { None };
        keep_small(number, (lease, list), Vec::new());
        out
    }

    /// Ahead of submission `number`'s lists, and of the card's other copies
    /// ([`Host::card_before`]): the bytes of taken buffers of the
    /// write-combined heap and of buffer objects waiting to go up to their
    /// copies (`crate::shadow::owned_sends`, `crate::wcheap`,
    /// `crate::bufobj`).
    ///
    /// Buffer objects' and taken buffers' go to the copy queue
    /// ([`Host::copy_send`]), in the order they were taken, and order
    /// neither host queue: every host submission from this one on goes
    /// behind them ([`Host::behind_copies`]). Each was taken at the title's
    /// event for its bytes (a write lock's close, initial data, a use under
    /// an open lock), into a buffer of its own in the card's memory. On the
    /// console a CPU write there is seen by all GPU work that has not run, so
    /// the title itself keeps lists still to run from depending on those
    /// bytes as they were: a buffer object no shader writes (it leaves the
    /// class otherwise), and a taken ring member is written by the CPU again
    /// only once the lists of its last use are behind the title's latency
    /// limit, their async work joined to the graphics queue.
    /// Nothing the layer's own work in a list does reads or writes
    /// these copies (their shader writes are not declared, compared or
    /// copied back).
    ///
    /// A readback object's (`crate::copyback`) stays on the graphics queue
    /// behind every compute flight the card may still run: the layer copies
    /// it back behind its writers, and no rule of the title's read so far
    /// orders a CPU write into it against that.
    /// Unified path (`LARP_OPT_COPY_BATCH`): drains disjoint `pieces_send`,
    /// `small_send` (non-readback), and `heapfeed` copies into a single
    /// `copy_send_refs` submission with zero per-copy COM clones and batched retirement.
    fn small_and_heap_send(&self, number: u64) {
        let _zone = larp_tracy::zone!("small_and_heap_send");
        let pieces = crate::pieces::take();
        let owned_all = if crate::shadow::owned_sends_waiting() {
            crate::shadow::owned_sends(number)
        } else {
            Vec::new()
        };
        let (owned, up): (Vec<_>, Vec<_>) = owned_all
            .into_iter()
            .partition(|send| send.copy.readback().is_some());
        let heap = if crate::heapfeed::queued() {
            crate::heapfeed::take_for_send(number)
        } else {
            None
        };
        let total = pieces.len() + up.len() + heap.as_ref().map_or(0, |(q, _)| q.len());
        if total > 0 {
            if !pieces.is_empty() {
                crate::sparse::send(self);
                self.copies_behind_tiles();
            }
            let mut copies: Vec<CopyRef<'_>> = Vec::with_capacity(total);
            for c in &pieces {
                copies.push(CopyRef {
                    class: c.class,
                    to: &c.to,
                    from: &c.from,
                    offset: c.offset,
                    at: c.at,
                    len: c.len,
                });
            }
            for send in &up {
                copies.push(CopyRef {
                    class: if send.copy.uploaded() { CopyClass::Object } else { CopyClass::Taken },
                    to: &send.copy.buffer,
                    from: &send.upload,
                    offset: send.offset,
                    at: 0,
                    len: send.len,
                });
            }
            if let Some((ref queued, ref buffer)) = heap {
                for q in queued {
                    copies.push(CopyRef {
                        class: CopyClass::Heap,
                        to: buffer,
                        from: &q.buffer,
                        offset: q.offset,
                        at: q.at,
                        len: q.len,
                    });
                }
            }
            self.copy_send_refs(number, &copies);
            drop(copies);
            if !pieces.is_empty() {
                crate::pieces::sent(&pieces);
            }
            let mut retired_bytes: usize = pieces
                .iter()
                .fold(0usize, |acc, c| acc.saturating_add(c.len as usize));
            let mut retired_up: Vec<ID3D12Resource> = Vec::new();
            let mut retired_shadows: Vec<std::sync::Arc<crate::shadow::Shadow>> =
                Vec::with_capacity(up.len());
            for send in up {
                if send.own_buffer() {
                    retired_bytes = retired_bytes.saturating_add(send.len as usize);
                    retired_up.push(send.upload);
                }
                retired_shadows.push(send.copy);
            }
            if let Some((queued, _buffer)) = heap {
                for q in queued {
                    if q.arena.is_none() {
                        retired_bytes = retired_bytes.saturating_add(q.len as usize);
                        retired_up.push(q.buffer);
                    }
                }
            }
            if !pieces.is_empty() || !retired_up.is_empty() || !retired_shadows.is_empty() {
                retire_release(retired_bytes, (pieces, retired_up, retired_shadows));
            }
        }
        if owned.is_empty() {
            return;
        }
        self.graphics_send(crate::queues::SEND_READBACK, |t| {
            owned
                .iter()
                .any(|send| t.names(std::sync::Arc::as_ptr(&send.copy) as usize))
        });
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no host list to send readback objects' bytes up"));
        };
        crate::cardzones::layer(&list, true, "layer: readback objects' bytes up");
        // SAFETY: the list's last submission finished; live buffers (held
        // with the list until this one has).
        let sent = unsafe {
            (|| -> windows::core::Result<()> {
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    ..Default::default()
                }]);
                for send in &owned {
                    list.CopyBufferRegion(&send.copy.buffer, 0, &send.upload, send.offset, send.len);
                }
                crate::cardzones::layer_close(&list);
                crate::submitzones::host(|| -> windows::core::Result<()> {
                    list.Close()?;
                    self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                    Ok(())
                })?;
                Ok(())
            })()
        };
        if let Err(e) = sent {
            fail(format_args!("readback objects' bytes could not be sent up ({e})"));
        }
        self.card_sent(crate::queues::GRAPHICS);
        let mut held: Vec<std::sync::Arc<crate::shadow::Shadow>> = Vec::with_capacity(owned.len());
        let mut retired_up: Vec<ID3D12Resource> = Vec::new();
        let mut retired_bytes: usize = 0;
        for send in owned {
            if send.own_buffer() {
                retired_bytes = retired_bytes.saturating_add(send.len as usize);
                retired_up.push(send.upload);
            }
            held.push(send.copy);
        }
        if !retired_up.is_empty() {
            retire_release(retired_bytes, retired_up);
        }
        keep_small(number, (lease, list), held);
    }

    fn small_send(&self, number: u64) {
        let _zone = larp_tracy::zone!("small_send");
        let owned = if crate::shadow::owned_sends_waiting() { crate::shadow::owned_sends(number) } else { Vec::new() };
        if owned.is_empty() {
            return;
        }
        let (owned, up): (Vec<_>, Vec<_>) = owned.into_iter().partition(|send| send.copy.readback().is_some());
        if !up.is_empty() {
            let copies: Vec<CopyUp> = up
                .iter()
                .map(|send| CopyUp {
                    class: if send.copy.uploaded() { CopyClass::Object } else { CopyClass::Taken },
                    to: send.copy.buffer.clone(),
                    from: send.upload.clone(),
                    offset: send.offset,
                    at: 0,
                    len: send.len,
                })
                .collect();
            self.copy_send(number, &copies);
            // Until this submission has finished (it is counted started),
            // whose queue runs behind the copies: the copies they go into,
            // and the upload buffers of their own (an arena's piece is kept
            // by its arena until then).
            for send in up {
                if send.own_buffer() {
                    retire(send.upload);
                }
                retire(send.copy);
            }
        }
        if owned.is_empty() {
            return;
        }
        self.graphics_send(crate::queues::SEND_READBACK, |t| owned.iter().any(|send| t.names(std::sync::Arc::as_ptr(&send.copy) as usize)));
        let Some((lease, list)) = self.small_list() else {
            fail(format_args!("no host list to send readback objects' bytes up"));
        };
        crate::cardzones::layer(&list, true, "layer: readback objects' bytes up");
        // SAFETY: the list's last submission finished; live buffers (held
        // with the list until this one has).
        let sent = unsafe {
            (|| -> windows::core::Result<()> {
                // What shaders of submissions before wrote, first.
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() }]);
                // In the order they were made: a later one holds later bytes.
                for send in &owned {
                    list.CopyBufferRegion(&send.copy.buffer, 0, &send.upload, send.offset, send.len);
                }
                crate::cardzones::layer_close(&list);
                crate::submitzones::host(|| -> windows::core::Result<()> {
                    list.Close()?;
                    self.queues[crate::queues::GRAPHICS].ExecuteCommandLists(&[Some(list.cast()?)]);
                    Ok(())
                })?;
                Ok(())
            })()
        };
        if let Err(e) = sent {
            fail(format_args!("readback objects' bytes could not be sent up ({e})"));
        }
        self.card_sent(crate::queues::GRAPHICS);
        let mut held: Vec<std::sync::Arc<crate::shadow::Shadow>> = Vec::new();
        for send in owned {
            // Until this submission has finished (it is counted started);
            // an arena's piece is kept by its arena until then.
            if send.own_buffer() {
                retire(send.upload);
            }
            held.push(send.copy);
        }
        keep_small(number, (lease, list), held);
    }

    /// A list of the copy queue's for [`Host::copy_send`], open on one of
    /// this thread's copy allocators: one whose submission has finished, or
    /// a new one. [`keep_copy`] keeps it once it is closed and sent.
    fn copy_list(&self) -> Option<Small> {
        let finished = FINISHED.load(Ordering::Acquire);
        let mut dropped_leases = Vec::new();
        let kept = {
            let mut pool = COPY_LISTS.lock().unwrap_or_else(|e| e.into_inner());
            // Those whose submission has finished give their allocators back
            // (dropped outside COPY_LISTS so allocator.Reset() does not hold the lock).
            for (_, lease, _) in pool.iter_mut().filter(|(n, ..)| *n <= finished) {
                if let Some(l) = lease.take() {
                    dropped_leases.push(l);
                }
            }
            pool.iter().position(|(n, ..)| *n <= finished).map(|i| pool.swap_remove(i).2)
        };
        drop(dropped_leases);
        let list = match kept {
            Some(list) => list,
            None => self.closed_list(crate::allocators::COPY)?,
        };
        match crate::submitzones::host(|| crate::allocators::open(crate::allocators::COPY, &list)) {
            Ok(lease) => Some((lease, list)),
            Err(e) => {
                tracing::warn!(error = %e, "copy queue: no list");
                None
            }
        }
    }

    /// Ahead of submission `number`'s lists, under the submission lock:
    /// `copies` go to the copy queue in the order given, which is the order
    /// their bytes were taken ([`copy_runs`]: a copy all of whose bytes
    /// later ones write is left out; each run is a list of its own and an
    /// `ExecuteCommandLists` call of its own, in order, its copies writing no
    /// byte another copy of the run writes; a byte two runs write is written
    /// by the later run last, the calls finishing in order on the queue).
    /// The copy queue's fence is signalled behind them where the next host
    /// submission's queue goes behind them ([`Host::behind_copies`]), so
    /// that one submission's sends of every class take one signal. The lists
    /// are used again once submission `number` has finished; what they read
    /// and write (the upload buffers and the destinations) is the caller's
    /// to keep until then.
    pub(crate) fn copy_send(&self, number: u64, copies: &[CopyUp]) {
        if copies.is_empty() {
            return;
        }
        let refs: Vec<CopyRef<'_>> = copies
            .iter()
            .map(|c| CopyRef {
                class: c.class,
                to: &c.to,
                from: &c.from,
                offset: c.offset,
                at: c.at,
                len: c.len,
            })
            .collect();
        self.copy_send_refs(number, &refs);
    }

    pub(crate) fn copy_send_refs(&self, number: u64, copies: &[CopyRef<'_>]) {
        let _zone = larp_tracy::zone!("copy_send");
        if copies.is_empty() {
            return;
        }
        let opt = crate::perf_flags::opt_copy_batch();
        let info = |i: usize| {
            let c = &copies[i];
            (c.to.as_raw() as usize, c.from.as_raw() as usize, c.at, c.offset, c.len, c.class as usize)
        };
        let mut runs = copy_stream::prepare(copies.len(), info, || copy_runs(copies));
        let count = runs.len();
        if count == 0 {
            return;
        }
        let mut emit_run = |list: &ID3D12GraphicsCommandList, k: usize, local: &mut [u64; 2 * COPY_CLASSES]| {
            runs.emit(k, info, opt, |i, len| {
                let c = &copies[i];
                // SAFETY: the list is open and the caller keeps both buffers alive.
                // Emission joins only contiguous ranges in the same pair of buffers.
                unsafe { list.CopyBufferRegion(c.to, c.at, c.from, c.offset, len) };
                local[2 * c.class as usize] += 1;
                local[2 * c.class as usize + 1] += len;
            });
        };
        let mut first_list: Option<Small> = None;
        if opt && count > 1 && !crate::barriers::legacy::enabled() {
            let Some((lease, list)) = self.copy_list() else {
                fail(format_args!("no list for the copy queue"));
            };
            if let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() {
                let global = D3D12_GLOBAL_BARRIER {
                    SyncBefore: D3D12_BARRIER_SYNC_COPY,
                    SyncAfter: D3D12_BARRIER_SYNC_COPY,
                    AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                    AccessAfter: D3D12_BARRIER_ACCESS_COPY_DEST,
                };
                let group = D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_GLOBAL,
                    NumBarriers: 1,
                    Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &global },
                };
                let mut local = [0u64; 2 * COPY_CLASSES];
                // SAFETY: `list` is open on this thread's copy allocator; buffers
                // stay live until `number` finishes; global COPY_DEST->COPY_DEST
                // enhanced barrier orders overlapping runs on a COPY queue.
                let sent = unsafe {
                    crate::submitzones::host(|| -> windows::core::Result<()> {
                        for r_idx in 0..count {
                            if r_idx > 0 {
                                list7.Barrier(&[group]);
                            }
                            emit_run(&list, r_idx, &mut local);
                        }
                        list.Close()?;
                        self.copy_queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                        Ok(())
                    })
                };
                if let Err(e) = sent {
                    fail(format_args!("copies could not be sent on the copy queue ({e})"));
                }
                keep_copy(number, (lease, list));
                for (idx, val) in local.into_iter().enumerate() {
                    if val != 0 {
                        COPY_COUNTS[idx].fetch_add(val, Ordering::Relaxed);
                    }
                }
                COPY_COUNTS[COPY_LIST_COUNT].fetch_add(1, Ordering×Í¹ãÆòµë(š+myÖÆ÷W"v—F†÷WBF†R–çFW&f6S¢6÷’F†—2Æ—7B&V6÷&FV@¢òò&Vf÷&RF†RF—FÆRw2–çFW&f6R6ö×÷6—FR—2F†Rg&ÖRw2†7&FS£¦‡VFÆW76’à¢7&FS£¦‡VFÆW73£§7V&Ö—GFVB†Æ—7BçF¶Uö‡VFÆW72‚’“°¢Ð¢òòÆ—7BF†BVæG2B&÷GFöÒÖöb×—RfÇVRw&—FRVWVRÖ¢òòv—Bf÷"VæG2w&÷W¢F†RfVæ6R—26–væÆÆVB&V†–æB—BÂæ@¢òòF†Rw&—FR6÷VçG2g&öÒF†W&RÂæ÷Bg&öÒF†RVæBöbF†RfÆ–v‡Bà¢w&÷W5ööbçW6‚†VæG2æÆVâ‚’“°¢–bÆFRbbÆ—7BæVæG5öE÷w&—FR‚’°¢VæG2çW6‚†Æ—7G2æÆVâ‚’“°¢Ð¢Ð¢òò6÷–W2öbF†RFW‡GW&W2F†RF—FÆR&VG2'’&rFG&W70¢òò†7&FS£¦6÷–&6¶’Â&V†–æBF†RÆ—7G2F†Bw&÷FRF†VÓ²WfW'¢òò†÷7BFW‡GW&Rw2Æ–÷WG2&R2F†RÆ—7G2ÆVfRF†VÒà¢–b÷vâ°¢–bÆWB6öÖR†&V†–æB’Ò7&FS£¦6÷–&6³£¦&V†–æB‡6VÆbÂ'Vç2ÂF†—5÷7V&Ö—76–öâÂf×WBæ÷FVBæÖ÷fW2’°¢Æ—7G2çW6‚…6öÖR†&V†–æB’“°¢Ð¢Ð¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¤fÇW6‚“°¢&F6‚æfÇW6‚‚“°¢&F6‚ç&Vg&W6†W2ç&WW6R‚“°¢&F6‚æ–æFW‚ç&WW6R‚“°¢$D4…õôôÂçv—F‚‡Æ'Â¦"æ&÷'&÷uö×WB‚’Ò&F6‚“°¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¥6æ6†÷G2“°¢7&FS£§vF6ƒ£¦6µööæ6UöVæB‚“°¢7&FS£§fÖ6ÆÇ3£§6WB†7&FS£§fÖ6ÆÇ3£¥†6S£¥6æ6†÷B“°¢òòF†R6æ6†÷G2öbF†R&ævW26†FW'2Ö’w&—FRÂÆVgBf÷"æ÷p¢òò†7&FS£§6†F÷s£§F¶U÷6æ6†÷G6“¢F†R&Vg&W6†W2&RFöæRÂF†P¢òòÆ—7G2†fRæ÷BvöæRFòF†R6&Bà¢°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB6æ6†÷G2Ò7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢7&FS£§6†F÷s£§F¶U÷6æ6†÷G2‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¥6æ6†÷EW2Â6æ6†÷G2æVÆ6VB‚’æ5öÖ–7&÷2‚’2ScB“°¢Ð¢7&FS£§fÖ6ÆÇ3£§6WB†7&FS£§fÖ6ÆÇ3£¥†6S£¤6&D&Vf÷&R“°¢òò6÷–W2–âF†R6&Bw2ÖVÖ÷'“¢v†B6†ævVBöâF†V—"5R6–FRvöW0¢òòW†VBöbF†RÆ—7G2ÂæB6ö×&Röbv†BF†R6†FW'2Ö¢òòw&—FRföÆÆ÷w2F†VÒ–âF†R6ÖR7V&Ö—76–öâà¢ÆWBfÆ÷vâÒÆFS°¢–bfÆ÷vâbb6VÆbæ6&E÷&W7VÇG5öÆ÷r‚’°¢ÆWB6WGFÆ–ærÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢6VÆbç6WGFÆR‚f×WB7V&Ö—GFVBÂt…•ôÔõ5B“°¢6WGFÆVB³Ò6WGFÆ–æræVÆ6VB‚“°¢Ð¢òòF†R–V6W2rWÆöG2†7&FS£§–V6W6“¢†VBöbWfW'—F†–ærö`¢òòF†—27V&Ö—76–öâ†ÖW&vVB–çFò6ÖÆÅöæEö†V÷6VæFv†Vâ6÷’&F6†–ær—2ôâ’à¢–b7&FS£§W&eöfÆw3£¦÷Eö6÷•ö&F6‚‚’°¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¥–V6W56VæB“°¢6VÆbç–V6W5÷6VæB‡F†—5÷7V&Ö—76–öâ“°¢Ð¢òòFW‡GW&W2öbF†RF—FÆRw2WfVçG2†7&FS£§FW†WfVçG6“¢F†V—"6÷–W0¢òò†VBöbF†—27V&Ö—76–öâw2Æ—7G2ÂF†VâF†R6Æ÷G2F†RWfVçG2w&÷FRà¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¥FW‡GW&U6VæB“°¢6VÆbçFW‡GW&U÷6VæB‡F†—5÷7V&Ö—76–öâ“°¢òò'VffW"ö&¦V7G2†7&FS£¦'Vfö&¦ÂF–væ÷7F–72“¢F†RÆ—7G2F†BW6V@¢òòöæRv†–ÆRw&—FRÆö6²öâ—Bv2÷VâÂv–ç7BF†RÆö6²æ÷s²æ@¢òòF†R6†V6²w27vVWÂöæ6Rg&ÖRà¢òòâö&¦V7BÆ—7BW6VBVæFW"â÷Vâw&—FRÆö6³¢F†RF—FÆRw&÷FP¢òòF†R'—FW2F†RÆ—7B&VG2&Vf÷&R—B&V6÷&FVBF†RW6RÂæBF†P¢òò6Æ÷6RF†Bv÷VÆB6VæBF†VÒW†2æ÷B6öÖR÷"6öÖW2ÆFW"â—G0¢òò'—FW22F†W’&Ræ÷rvòW†VBöbF†—27V&Ö—76–öâÂ2F†P¢òò6öç6öÆRw2uR&VG2F†VÒv†VâF†RÆ—7B'Vç2à¢òòV6‚ö&¦V7BvöW2Wöæ6R7V&Ö—76–öâ†÷vWfW"Öç’öb—G2Æ—7G2W6VB—C¢WfW'¢òòWÆöBÆæG2†VBöbÆÂöbF†VÒæB&VG2F†R6ÖRF—FÆRÖVÖ÷'’à¢ÆWB×WB6VçEöö&¦V7G2Ò7FC£¦6öÆÆV7F–öç3£¤†6…6WC£¦æWr‚“°¢f÷"Â–â'Vç2æ—FW"‚’°¢òòF–væ÷7F–73¢F†RÆ—7Bw2W6W2öbFW‡GW&W2v–ç7BF†RF—FÆRw0¢òò&'&–W'2Â–âF†R÷&FW"öb7V&Ö—76–öâà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦&'&–W'3£§7V&Ö—GFVB†Â“°¢ÆWBW6VBÒÂçF¶Uö÷Vå÷W6W2‚“°¢f÷"ö&¦V7B–âW6VBæ—FW"‚’æf–ÇFW"‡Æ÷Âòæ–åö6Æ72‚’’°¢–b6VçEöö&¦V7G2æ–ç6W'B‡7FC£§7–æ3£¤&3£¦5÷G"†ö&¦V7B’’°¢6öçF–çVS°¢Ð¢7&FS£¦'Vfö&££¦Æö6µöWfVçB†ö&¦V7B“°¢–bÖF6†W2†7&FS£§6†F÷s£¦ö&¦V7E÷w&—GFVâ†ö&¦V7B’Â7&FS£¦'Vfö&££¤6Æ÷6VC£¥6VçB’°¢7&FS£¦'Vfö&££§6VçEöE÷7V&Ö—76–öâ†ö&¦V7BæÆVâ2ScB“°¢Ð¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bW6VBæ—5öV×G’‚’°¢7&FS£¦'Vfö&££§7V&Ö—GF–ær‡W6VB“°¢Ð¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦'Vfö&££¦6†V6³£§7vVW‚“°¢òòF¶Vâ'VffW'2ræB'VffW"ö&¦V7G2r'—FW0¢òò†7&FS£§6†F÷s£¦÷væVE÷6VæG6“¢W†VBöbWfW'—F†–ærà¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¥6ÖÆÅ6VæB“°¢–b7&FS£§W&eöfÆw3£¦÷Eö6÷•ö&F6‚‚’°¢6VÆbç6ÖÆÅöæEö†V÷6VæB‡F†—5÷7V&Ö—76–öâ“°¢ÒVÇ6R°¢–b7&FS£§6†F÷s£¦÷væVE÷6VæG5÷v—F–ær‚’°¢6VÆbç6ÖÆÅ÷6VæB‡F†—5÷7V&Ö—76–öâ“°¢Ð¢òòF†RfVB†Vw26÷–W2†7&FS£¦†VfVVF’Âv†–6†WfW"F‡&VG0¢òòVWVVBF†VÓ¢FòF†R6÷’VWVRÂæBF†—27V&Ö—76–öâw2Æ—7G2&V†–æ@¢òòF†VÒv†W&RF†W’&R6VçB…¶†÷7C£¦&V†–æEö6÷–W6Ò’à¢–b7&FS£¦†VfVVC£§VWVVB‚’°¢7&FS£¦†VfVVC£§6VæB‡6VÆbÂF†—5÷7V&Ö—76–öâ“°¢Ð¢Ð¢òò6–væÂF†R6÷’fVæ6R–ÖÖVF–FVÇ’gFW"ÆÂ6÷’WÆöG2f÷"F†—0¢òò7V&Ö—76–öâ&R6VçB6òF†R6÷’VWVR6ö×ÆWFW2æB6–væÇ0¢òò6öæ7W'&VçFÇ’v—F‚7'6Rö6&Eö&Vf÷&RõF÷V6ƒ£¦öb&Wv÷&²à¢6VÆbç6–væÅö6÷–W2‚“°¢òòF–ÆRÖ–æw2öb&W6W'fVB'VffW'2†7&FS£§7'6V“¢F†RÖVÖ÷'’ö`¢òòv†BF†RÆ—7G2öbF†—27V&Ö—76–öâæBÆFW"öæW2W6RÂöâF†P¢òòw&†–72VWVR†VBöbF†VÒà¢7&FS£§7'6S£§6VæB‡6VÆb“°¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¤6&D&Vf÷&R“°¢ÆWB&6²ÒFV6Æ&VE÷w&—FW2‡'Vç2“°¢ÆWB6&BÒ6VÆbæ6&Eö&Vf÷&R‡'Vç2Âf&6²ÂfÆ÷vâ“°¢–bÆWB6öÖR†6†V6²’Ò6&Bæ5÷&Vb‚’ææE÷F†Vâ‡Æ7Â2æ6†V6²æ6ÆöæR‚’’°¢Æ—7G2çW6‚…6öÖR†6†V6²’“°¢Ð¢6VÆbç6VæG5÷6–væÂ‚f×WB7V&Ö—GFVBÂÆFR“°¢ÆWB&W&VBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢òòv†BF†RÆ—7G2F÷V6‚Â¶WBv—F‚F†RfÆ–v‡Bf÷"F†R÷F†W"VWVRw0¢òòv÷&²v†–ÆRF†W’Ö’'Vã²F†RÆ—7G2&V†–æBF†R÷F†W"VWVRw0¢òòfÆ–v‡G2F†W’æVVBâ„WfW'’6–væÂöb†÷7BVWVR—2ÖFRVæFW"F†P¢òò7V&Ö—76–öâÆö6³¢F†RæW‡BöâVWVV—2F†—27V&Ö—76–öâw2f—'7Bâ¢ÆWBF÷V6‚Ò–bÆFR°¢ÆWBg&öÒÒ7V&Ö—GFVE·VWVUÓ°¢–b÷vâ°¢ÆWBBÒ&÷ƒ£¦æWr…F÷V6ƒ£¦öb‡'Vç2Â6&Bæ5÷&Vb‚’Âfæ÷FVBÂg&öÒ’“°¢–bVWVRÓÒ7&FS£§VWVW3£¤u$„”52°¢6VÆbæw&†–75öÆ—7G2‚gBÂfÆö÷"“°¢ÒVÇ6R°¢6VÆbæ6ö×WFUöÆ—7G2‚gBÂgFW%¶7&FS£§VWVW3£¤u$„”55ÒÂfÆö÷"Â6WGW“°¢Ð¢6öÖR„fÆ–v‡EF÷V6ƒ£¥&VG’‡B’¢ÒVÇ6R–bVWVRÓÒ7&FS£§VWVW3£¤u$„”52°¢–b6VÆbæ†5öfÆ–v‡G2†7&FS£§VWVW3£¤4ôÕUDRÂfÆö÷"’°¢ÆWBBÒ&÷ƒ£¦æWr…F÷V6ƒ£¦öb‡'Vç2Â6&Bæ5÷&Vb‚’Âfæ÷FVBÂg&öÒ’“°¢6VÆbæw&†–75öÆ—7G2‚gBÂfÆö÷"“°¢6öÖR„fÆ–v‡EF÷V6ƒ£¥&VG’‡B’¢ÒVÇ6R°¢6öÖR„fÆ–v‡EF÷V6ƒ£¥VæF–ær°¢æ÷FVBÀ¢g&öÒÀ¢'V–ÇC¢7FC£§7–æ3£¤öæ6TÆö6³£¦æWr‚’À¢Ò¢Ð¢ÒVÇ6R–b6VÆbæ†5öfÆ–v‡G2†7&FS£§VWVW3£¤u$„”52ÂfÆö÷"’°¢ÆWBBÒ&÷ƒ£¦æWr…F÷V6ƒ£¦öb‡'Vç2Â6&Bæ5÷&Vb‚’Âfæ÷FVBÂg&öÒ’“°¢6VÆbæ6ö×WFUöÆ—7G2‚gBÂgFW%¶7&FS£§VWVW3£¤u$„”55ÒÂfÆö÷"Â6WGW“°¢6öÖR„fÆ–v‡EF÷V6ƒ£¥&VG’‡B’¢ÒVÇ6R°¢6VÆbæ6ö×WFUöÆ—7G5öæõöfÆ–v‡G2†gFW%¶7&FS£§VWVW3£¤u$„”55ÒÂ6WGW“°¢6öÖR„fÆ–v‡EF÷V6ƒ£¥VæF–ær°¢æ÷FVBÀ¢g&öÒÀ¢'V–ÇC¢7FC£§7–æ3£¤öæ6TÆö6³£¦æWr‚’À¢Ò¢Ð¢ÒVÇ6R°¢æöæP¢Ó°¢–bÆFR°¢ÆWBÖW6…öV×U÷W6VBÒ'Vç2æ—FW"‚’æç’‡Ç'Â"æÖW6…öV×U÷W6VBæÆöB„÷&FW&–æs£¥&VÆ†VB’“°¢ÆWBÖ&–VçE÷W6VBÒ'Vç2æ—FW"‚’æç’‡Ç'Â"æÖ&–VçE÷W6VBæÆöB„÷&FW&–æs£¥&VÆ†VB’“°¢–bÖ&–VçE÷W6VB°¢ÆWB÷F†W"Ò7&FS£§VWVW3£¦÷F†W"‡VWVR“°¢6VÆbæ÷&FW"‡VWVRÂ6VÆbæÖ&–VçEöfVæ6U¶÷F†W%ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’Â7&FS£§VWVW3£¥t…•õ4„$TB“°¢Ð¢–bÖW6…öV×U÷W6VB°¢ÆWB÷F†W"Ò7&FS£§VWVW3£¦÷F†W"‡VWVR“°¢6VÆbæ÷&FW"‡VWVRÂ6VÆbæÖW6…öV×UöfVæ6U¶÷F†W%ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’Â7&FS£§VWVW3£¥t…•õ4„$TB“°¢Ð¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¤W†V7WFR“°¢ÆWB6–væÆÆVBÒ7&FS£§7V&Ö—G¦öæW3£¦†÷7B‡ÇÂ°¢òòF†R6ö×WFRVWVRw2Æ—7G2æBF†R&VÆ’w2fWF6‚vòFòF†P¢òòVWVW2öæRBF–ÖR…¶†÷7C£¦&V†–æEöfWF6†Ò’à¢ÆWBö÷&FW"Ò‡VWVRÓÒ7&FS£§VWVW3£¤4ôÕUDR’çF†Vâ‡ÇÂ°¢ÆWB÷&FW"ÒTUTUôõ$DU"æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢6VÆbæ&V†–æEöfWF6‚‚“°¢÷&FW ¢Ò“°¢òòw&÷WF†Bv÷VÆBVæBv—F‚F†R7V&Ö—76–öâw2Æ7BÆ—7@¢òò—2F†R7V&Ö—76–öâ—G6VÆbà¢VæG2ç&WF–â‡ÂfVæGÂVæBÂÆ—7G2æÆVâ‚’“°¢òò&V†–æBWfW'’6÷’F†R6÷’VWVRv26VçB6òf"Âv†–6†WfW ¢òòF‡&VBVWVVB—C¢F†RÆ—7G2Ö’&VBv†Bç’öbF†VÐ¢òò6÷–W2à¢6VÆbæ&V†–æEö6÷–W2‡VWVR“°¢6VÆbç6VæEöw&÷W2‚f×WB7V&Ö—GFVBÂVWVRÂfÆ—7G2ÂfVæG2¢Ò“°¢6VÆbæ6&E÷6VçB‡VWVR“°¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¤gFW"“°¢ÆWB†Ö&·2ÂfVæ6R’ÒÖF6‚6–væÆÆVB°¢ö²‡6VçB’Óâ6VçBÀ¢W'"†R’Óâf–Â†f÷&ÖEö&w2‚&7V&Ö—76–öâ6VçB†VB6÷VÆBæ÷B&RföÆÆ÷vVB'’6–væÂ‡¶WÒ’"’’À¢Ó°¢–bÖW6…öV×U÷W6VB°¢6VÆbæÖW6…öV×UöfVæ6U·VWVUÒç7F÷&R†fVæ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢–bÖ&–VçE÷W6VB°¢6VÆbæÖ&–VçEöfVæ6U·VWVUÒç7F÷&R†fVæ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢ÆWB×WB6Æ÷6VC¢fV3Ä6Æ÷6VCâÒfV3£¦æWr‚“°¢ÆWB×WB&6·3¢fV3Â‡W6—¦RÂW6—¦R“âÒfV3£¦æWr‚“°¢ÆWB×WBw&—FW3¢fV3Â‡W6—¦RÂ7&FS£§VWVS£¥w&—GFVâÂW6—¦RÂScB“âÒfV3£¦æWr‚“°¢f÷"‚fÆ—7BÂfw&÷W’–â'Vç2æ—FW"‚’ç¦—‚fw&÷W5ööb’°¢f÷"†6÷’ÂFG&W72ÂÆVâÂg&öÒ’–âÆ—7Bæ6&Eö6Æ÷6VBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—FW"‚’°¢ÆWB&ævRÒ‚¦FG&W72Â¦FG&W72²¦ÆVâ“°¢ÖF6‚6Æ÷6V@¢æ—FW%ö×WB‚¢æf–æB‡Â†2ÂòÂb—Â7FC£§7–æ3£¤&3£§G%öW†2Â6÷’’bb7FC£§7–æ3£¤&3£§G%öW†bÂg&öÒ’¢°¢6öÖR‚…òÂ&ævW2Âò’’Óâ°¢–b&ævW2æ6öçF–ç2‚g&ævR’°¢&ævW2çW6‚‡&ævR“°¢Ð¢Ð¢æöæRÓâ6Æ÷6VBçW6‚‚†6÷’æ6ÆöæR‚’ÂfV2·&ævUÒÂg&öÒæ6ÆöæR‚’’’À¢Ð¢Ð¢òòV6‚w&—FR6÷VçG2g&öÒF†R6–væÂ&V†–æB—G2Æ—7Bw2w&÷Wà¢ÆWBÖ&²ÒÖ&·2ævWB†w&÷W’æ6÷–VB‚’çVçw&ö÷"†fVæ6R“°¢ÆWBFVfW'&VBÒÆ—7BæFVfW'&VB‚“°¢f÷"b…òÂBÂ·&÷rÂ&÷w2Â—F6…Ò’–âfFVfW'&VBæ&6·2°¢–b&÷râbb&÷w2â°¢ÆWB7âÒ&÷w2ç6GW&F–æu÷7V"ƒ’ç6GW&F–æuö×VÂ‡—F6‚’ç6GW&F–æuöFB‡&÷r“°¢&6·2çW6‚‚†BÂBç6GW&F–æuöFB‡7â’’“°¢Ð¢Ð¢f÷"b†BÂv†BÂ'—FW2’–âfFVfW'&VBçw&—FW2°¢w&—FW2çW6‚‚†BÂv†BÂ'—FW2ÂÖ&²’“°¢Ð¢Ð¢5T$Ô•54”ôåõU5³ÒæfWF6…öFB‚‡&W&VBÒ7F'FVB’ç6GW&F–æu÷7V"‡6WGFÆVB’æ5öÖ–7&÷2‚’2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢7V&Ö—GF–ærƒÂ“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£§7V&Ö—76–öåöVæG2†Æö6²Â&Vf÷&R“°¢ÆWB6VçBÒ6VçB°¢çVÖ&W#¢F†—5÷7V&Ö—76–öâÀ¢VWVRÀ¢fVæ6RÀ¢6&BÀ¢&6²À¢6Æ÷6VBÀ¢&6·2À¢w&—FW2À¢F÷V6‚À¢Æ–W'3¢7&FS£¦6&G¦öæW3£¦Æ–W'5÷6VçB‡'Vç2æÆVâ‚’ÂVWVR’À¢6VçEöC¢7&FS£¦6&G¦öæW3£§6VçEöB‚’À¢Ó°¢v÷&¶–ær‡v5÷v÷&¶–ær“°¢&WGW&â6öÖR‚‡7V&Ö—GFVBÂ6VçB’“°¢Ð¢òòF–væ÷7F–73¢V6‚Æ—7Böâ—G2÷vâÂF–ÖVB†Ä%ôuUõD”Ô”äv’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWBw&÷W3¢fV3Âe´÷F–öãÄ”C4C$6öÖÖæDÆ—7CåÓâÒ–bF–Ö–æuööâ‚’°¢f—'7G0¢æ—FW"‚¢ç¦—†f—'7G2æ—FW"‚’ç6¶—ƒ’æ6†–â…²fÆ—7G2æÆVâ‚•Ò’¢æÖ‡Â‚fÂf"—ÂfÆ—7G5¶âæ%Ò¢æ6öÆÆV7B‚¢ÒVÇ6R°¢fV2²fÆ—7G5²âåÕÐ¢Ó°¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWBw&÷W2Ò²fÆ—7G5²âåÕÓ°¢7&FS£§7V&Ö—G¦öæW3£§Fò†7&FS£§7V&Ö—G¦öæW3£¥Æ6S£¥7–æ2“°¢7V&Ö—GF–ærƒ"Â'Vç2æÆVâ‚’“°¢7&FS£§fÖ6ÆÇ3£§6WB†7&FS£§fÖ6ÆÇ3£¥†6S£¤6&B“°¢òò&V†–æBWfW'’6÷’F†R6÷’VWVRv26VçB6òf"Â2&÷fRà¢6VÆbæ&V†–æEö6÷–W2†7&FS£§VWVW3£¤u$„”52“°¢f÷"†’Âw&÷W’–âw&÷W2æ—FW"‚’æVçVÖW&FR‚’°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæR‚'7–æ6‡&öæ÷W27V&Ö—76–öã¢'VâæBv—B"“°¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢òò4dUE“¢6Æ÷6VBÆ—7G3²F†RfVæ6RæBWfVçB&R÷W'2à¢Vç6fR°¢ÆWBv—FVBÒ6VÆbç6VæEöÆ—7G2‚f×WB7V&Ö—GFVBÂ7&FS£§VWVW3£¤u$„”52Âw&÷W’ææE÷F†Vâ‡ÇfÇVWÂ°¢6VÆbæ6&E÷6VçB†7&FS£§VWVW3£¤u$„”52“°¢6VÆbæfVæ6W5¶7&FS£§VWVW3£¤u$„”55Òå6WDWfVçDöä6ö×ÆWF–öâ‡fÇVRÂ6VÆbæWfVçB¢Ò“°¢ÖF6‚v—FVB°¢ö²‚‚’’Óâ°¢v÷&¶–ær†fÇ6R“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB÷v—F–ærÒ7&FS£§7V&Ö—G¦öæW3£§v—F†–â†7&FS£§7V&Ö—G¦öæW3£¤¶–æC£¤ÆæF–æw2“°¢òò7V&Ö—76–öâF†R6&B†2æ÷Bf–æ—6†VB–âR2—0¢òòæÖVBv—F‚v†B—B†öÆG2ÂF†Vâv—FVBf÷"0¢òò&Vf÷&S¢F—FÆRF†Bv—G2öâ—Bv—fW2W ¢òò‡F†RF—FÆRw2vF6†FörgFW"&÷WB32¢òòæBæ÷F†–ær6–Bv†–6‚Æ—7G2vW&RöâF†R6&Bà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bv—Df÷%6–ævÆTö&¦V7B‡6VÆbæWfVçBÂS’ÓÒv–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¥t•EõD”ÔTõUB°¢ÆWB†VÆBÒ–bF–Ö–æuööâ‚’²g'Vç5¶’âãÖ•ÒÒVÇ6R²g'Vç5²âåÒÓ°¢G&6–æs£§v&â†Æ—7G2Ò†VÆBæÆVâ‚’Â7V&Ö—76–öâÒF†—5÷7V&Ö—76–öâÂ&†÷7B7V&Ö—76–öã¢æ÷Bf–æ—6†VBgFW"R3²—G2Æ—7G2föÆÆ÷r"“°¢f÷"†âÂ'Vâ’–â†VÆBæ—FW"‚’æVçVÖW&FR‚’°¢ÆWB—VÆ–æW2Ò'Vâç—VÆ–æW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆöæR‚“°¢ÆWBæ÷FW2Ò'Vâææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢G&6–æs£§v&â‚"Væf–æ—6†VBÆ—7B¶çÓ¢·Ò6öÖÖæG2Â—VÆ–æW2·—VÆ–æW3£÷Ò"Âæ÷FW2æÆVâ‚’“°¢òò†ÆÂöbF†VÓ¢F†RöæRF†R6&B7F÷VB–âÖ’&RF†P¢òòÆ—7Bw2f—'7BÂ2f¶C6B×&÷Föâw2'&VF7'VÖ'26†÷vVB¢f÷"æ÷FR–âæ÷FW2æ—FW"‚’çF¶RƒC’°¢G&6–æs£§v&â‚"Væf–æ—6†VBÆ—7B¶çÒ6öÖÖæC¢·Ò"Âæ÷FRãæ6†'2‚’çF¶Rƒc’æ6öÆÆV7C££Å7G&–æsâ‚’“°¢Ð¢Ð¢v—EöÆöær‡6VÆbæWfVçBÂ&†÷7B7V&Ö—76–öâ"“°¢G&6–æs£§v&â†×2Ò7F'FVBæVÆ6VB‚’æ5öÖ–ÆÆ—2‚’Â7V&Ö—76–öâÒF†—5÷7V&Ö—76–öâÂ&†÷7B7V&Ö—76–öã¢f–æ—6†VBgFW"ÆÂ"“°¢Ð¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢°¢ÆWB÷v—F–ærÒ7&FS£§7V&Ö—G¦öæW3£§v—F†–â†7&FS£§7V&Ö—G¦öæW3£¤¶–æC£¤ÆæF–æw2“°¢v—Df÷%6–ævÆTö&¦V7B‡6VÆbæWfVçBÂ”äd”ä•DR“°¢Ð¢7FööB‡7F'FVB“°¢v÷&¶–ær‡G'VR“°¢Ð¢òòæ÷B6VçBÂ÷"6VçBæBæ÷Bv—FVBf÷#¢v†BföÆÆ÷w0¢òò6÷VçG2F†—27V&Ö—76–öâf–æ—6†VBÂæBv†B—B&WF—&V@¢òò—2g&VVBöâF†B6÷VçBÂVæFW"Æ—7G2F†BÖ’'Vâà¢W'"†R’Óâf–Â†f÷&ÖEö&w2‚&7–æ6‡&öæ÷W27V&Ö—76–öâ6÷VÆBæ÷B&R6VçBæBv—FVBf÷"‡¶WÒ’"’’À¢Ð¢Ð¢òòv—F‚F–Ö–æröâV6‚w&÷W—2öæRöb'Vç6†æBF†R6ö×&P¢òòöb6÷–W2–âF†R6&Bw2ÖVÖ÷'’Âv—F‚F†RÆ7B“¢WfW'¢òò6öÖÖæBw2F–ÖRöâF†R6&BvöW2FòF†R7V×2'’—VÆ–æRà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bF–Ö–æuööâ‚’°¢òò4dUE“¢Æ–âVW'’à¢ÆWBg&WVVæ7’ÒVç6fR²6VÆbçVWVW5¶7&FS£§VWVW3£¤u$„”55ÒävWEF–ÖW7F×g&WVVæ7’‚’ÒçVçw&ö÷"ƒ“°¢ÆWB×WBF–ÖVBÒã°¢f÷"†×2Â÷’–â'Vç5¶•Òç6Æ÷vW7B†g&WVVæ7’ÂW6—¦S£¤Ô‚’°¢F–ÖVB³Ò×3°¢7&FS£¦6÷—7FC£¦6öÖÖæE÷Föö²‚f÷Â×2“°¢Ð¢òòv†BF†Rv—BFöö²7BF†RF–ÖVB6öÖÖæG2à¢W6R7&FS£¦6÷—7FC£¤3°¢ÆWB÷WG6–FRÒ‡7F'FVBæVÆ6VB‚’æ5÷6V75öccB‚’¢S2ÒF–ÖVB’æÖ‚ƒã“°¢7&FS£¦6÷—7FC£¦FB„3£¥F–ÖVDw&÷W2Â“°¢7&FS£¦6÷—7FC£¦FB†–b’ÓÒ²3£¥F–ÖVD÷WG6–FTf—'7EW2ÒVÇ6R²3£¥F–ÖVD÷WG6–FUW2ÒÂ†÷WG6–FR¢S2’2ScB“°¢ÆWBæ÷FW2Ò'Vç5¶•Òææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æÆVâ‚“°¢7&FS£¦6÷—7FC£¦FB„3£¥VçF–ÖVD6öÖÖæG2Âæ÷FW2ç6GW&F–æu÷7V"…5DÕ22W6—¦RÒ’2ScB“°¢Ð¢òò7V&Ö—76–öâöböæRÆ—7Bv2æWfW"æÖVB†W&R†w&÷W2æÆVâ‚¢òòâv2F†RFW7B“¢F†RGvòS×2Æ—7G2öbF†RvÖWÆ¢òòg&ÖRÂV6‚7V&Ö—76–öâöb—G2÷vâÂ&–çFVBæ÷F†–ærà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bF–Ö–æuööâ‚’bb7F'FVBæVÆ6VB‚’â7FC£§F–ÖS£¤GW&F–öã£¦g&öÕöÖ–ÆÆ—2ƒS’°¢òò4dUE“¢Æ–âVW'’à¢ÆWBg&WVVæ7’ÒVç6fR²6VÆbçVWVW5¶7&FS£§VWVW3£¤u$„”55ÒävWEF–ÖW7F×g&WVVæ7’‚’ÒçVçw&ö÷"ƒ“°¢ÆWB6öÖÖæG2Ò'Vç5¶•Òææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æÆVâ‚“°¢G&6–æs£¦FV'Vr†×2Ò7F'FVBæVÆ6VB‚’æ5öÖ–ÆÆ—2‚’Â6öÖÖæG2Â&†÷7BÆ—7G3¢6Æ÷röæR‡F–Ö–ær'Vâ’"“°¢f÷"†×2Â÷’–â'Vç5¶•Òç6Æ÷vW7B†g&WVVæ7’Âb’°¢G&6–æs£¦FV'Vr‚"6Æ÷rÆ—7B6öÖÖæBÂ¶×3¢ãÒ×3¢¶÷Ò"“°¢Ð¢Ð¢ÆWBòÒ†’Â7F'FVB“°¢Ð¢ÆWBòÒff—'7G3°¢7&FS£¦6&G¦öæW3£¦Æ–W'5÷Vç&VB‚“°¢d”ä•4„TBç7F÷&R‡F†—5÷7V&Ö—76–öâÂ÷&FW&–æs£¥6W77B“°¢ÆWBwRÒ&W&VBæVÆ6VB‚“°¢5T$Ô•54”ôåõU5³ÒæfWF6…öFB‚‡&W&VBÒ7F'FVB’æ5öÖ–7&÷2‚’2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢5T$Ô•54”ôåõU5³ÒæfWF6…öFB†wRæ5öÖ–7&÷2‚’2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦6&E÷v—FVB†wRæ5öÖ–7&÷2‚’2ScBÂÇÂ°¢ÆWB—VÆ–æW3¢7FC£¦6öÆÆV7F–öç3£¤%G&VU6WCÅ7G&–æsâÒ'Vç0¢æ—FW"‚¢æfÆEöÖ‡ÆÇÂÂç—VÆ–æW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆöæR‚’¢æ6öÆÆV7B‚“°¢ÆWBFW‡BÒf÷&ÖB‚'·ÒÆ—7G2Â—VÆ–æW2·—VÆ–æW3£÷Ò"Â'Vç2æÆVâ‚’“°¢FW‡Bæ6†'2‚’çF¶Rƒ#’æ6öÆÆV7B‚¢Ò“°¢òòF†R†÷7B&W6WG2FWf–6Rv†÷6R7V&Ö—76–öâ'Vç2f÷"&÷WB"2à¢–bwRâ7FC£§F–ÖS£¤GW&F–öã£¦g&öÕöÖ–ÆÆ—2ƒ#S’°¢ÆWB—VÆ–æW3¢7FC£¦6öÆÆV7F–öç3£¤%G&VU6WCÅ7G&–æsâÒ'Vç0¢æ—FW"‚¢æfÆEöÖ‡ÆÇÂÂç—VÆ–æW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆöæR‚’¢æ6öÆÆV7B‚“°¢G&6–æs£§v&â†×2ÒwRæ5öÖ–ÆÆ—2‚’ÂÆ—7G2Ò'Vç2æÆVâ‚’Â÷—VÆ–æW2Â&†÷7B7V&Ö—76–öã¢6Æ÷rÂ÷fW"#S×2"“°¢Ð¢òò4dUE“¢Æ–âVW'’à¢–bVç6fR²6VÆbæFWf–6RävWDFWf–6U&VÖ÷fVE&V6öâ‚’Òæ—5öW'"‚’°¢òòfÆ–v‡G26VçB†VBvW&R6WGFÆVB&Vf÷&RF†—27V&Ö—76–öâv0¢òò6VçC¢F†R6&B7FööB–âöæRöbF†W6RÆ—7G2à¢f÷"†âÂ'Vâ’–â'Vç2æ—FW"‚’æVçVÖW&FR‚’°¢ÆWB—VÆ–æW2Ò'Vâç—VÆ–æW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆöæR‚“°¢G&6–æs£¦W'&÷"‚'F†R7V&Ö—76–öâBF†R&VÖ÷fÂÂÆ—7B¶çÒöb·Ó¢—VÆ–æW2·—VÆ–æW3£÷Ò"Â'Vç2æÆVâ‚’“°¢Ð¢f–Â†f÷&ÖEö&w2€¢&†÷7BuRFWf–6R&VÖ÷fVBgFW"7V&Ö—76–öâöb·ÒÆ—7G7·×·Ò"À¢'Vç2æÆVâ‚’À¢6VÆbç&VÖ÷fÅöFF‡'Vç2’À¢Æ7Eöæ÷FW2‡'Vç2¢’“°¢Ð¢7V&Ö—GF–ærƒ2Â'Vç2æÆVâ‚’“°¢7&FS£§fÖ6ÆÇ3£§6WB†7&FS£§fÖ6ÆÇ3£¥†6S£¤&6²“°¢òòv†B6†FW'2w&÷FRvöW2&6²&Vf÷&RF†R&÷GFöÒÖöb×—Rw&—FW2À¢òòv†–6‚FVÆÂF†RF—FÆRF†RuR—2FöæS²V6‚&ævRöæ6RW ¢òò7V&Ö—76–öâÂ†÷vWfW"Öç’F—7F6†W2FV6Æ&VB—B‡F†Rv÷&ÆBw0¢òò76W2FV6Æ&RF†R6ÖR&–r&ævW2F÷¦Vç2öbF–ÖW2’à¢ÆWB6÷––ærÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢òòf÷"6÷–W2–âF†R6&Bw2ÖVÖ÷'’F†R6ö×&R†2'VâF†W&S¢F†P¢òò–V6W2F†BF–ffW"&RfWF6†VBæBÖW&vVBà¢–bÆWB6öÖR†6&B’Òf6&B°¢6VÆbæ6&Eö&6²†6&BÂf×WB7V&Ö—GFVBÂf×WB7FC£¦6öÆÆV7F–öç3£¤†6…6WC£¦æWr‚’“°¢Ð¢†æEö&6²‚f&6²“°¢–bÆWB6öÖR†6&B’Ò6&B°¢6VÆbæ6&EöFöæR†6&B“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–b&6²æ—5öV×G’‚’°¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¤&6µ7V&Ö—76–öç2Â“°¢Ð¢òòæ÷F†–æröbF†—27V&Ö—76–öâvöW2&6²FòF†RF—FÆS¢æò&ævRö`¢òò6†FW"w&—FW2ÂæòfÇVRw&—GFVâv†Vâ—B—2FöæRâF†Rv—Bf÷ ¢òò7V6‚öæR—2öæÇ’f÷"÷&FW"æBf÷"v†BF†R6&B7F–ÆÂ†öÆG2à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–b&6²æ—5öV×G’‚’bb'Vç2æ—FW"‚’æÆÂ‡ÆÇÂÂæFVfW'&VB‚’çw&—FW2æ—5öV×G’‚’’°¢W6R7&FS£¦6÷—7FC£§´2ÂFGÓ°¢FB„3£¤æ÷F†–æt&6²Â“°¢FB„3£¤æ÷F†–æt&6µW2ÂwRæ5öÖ–7&÷2‚’2ScB“°¢Ð¢4õ•ô$4µ³ÒæfWF6…öFB†6÷––æræVÆ6VB‚’æ5öÖ–7&÷2‚’2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢f÷"Æ—7B–â'Vç2°¢òò&VB&6·2f—'7C¢fÇVRw&—GFVâBF†R&÷GFöÒöbF†R—P¢òòÖ’&Rv†BFVÆÇ2F†RF—FÆRF†BF†W’&RF†W&Rà¢&VEö&6·2†Æ—7B“°¢f÷"b†BÂv†BÂ'—FW2’–âfÆ—7BæFVfW'&VB‚’çw&—FW2°¢v†Bçw&—FR†B2¦×WBS‚Â'—FW2“°¢Ð¢Ð¢6VÆbæÆöuöÖW76vW2‚“°¢7V&Ö—GF–ærƒÂ“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£§7V&Ö—76–öåöVæG2†Æö6²Â&Vf÷&R“°¢òòv—F‚F†R&VÆ“¢æ÷F†–ær—2–âF†R—"æ÷rÂ6òæòfWF6‚7F–ÆÂFð¢òò&RÖW&vVB—2öÆFW"F†âF†R6VæG2Fò6&B6÷–W26òf"Âæ@¢òòF†V—"æ÷FW26âvòà¢–b7&FS£¦†÷7C£¦ÆFR‚’°¢7&FS£§6†F÷s£§&VÆ•öfWF6†VB‚¥TUTUôõ$DU"æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’“°¢Ð¢òòv†Bv—FVBf÷"F†—27V&Ö—76–öâvöW2öæ6RF†R7V&Ö—76–öâÆö6²—0¢òòÆWBvò‡F†RG&÷2æVVBæòÆö6²öb÷W'2ÂæBæò÷F†W"7V&Ö—76–öà¢òòæVVBv—Bf÷"F†VÒ’ÂæB7F–ÆÂ&Vf÷&RF†R6ÆÆW"†V'2F†BF†P¢òò7V&Ö—76–öâ—2FöæRà¢G&÷‡7V&Ö—GFVB“°¢'W'’‡F†—5÷7V&Ö—76–öâ“°¢v÷&¶–ær‡v5÷v÷&¶–ær“°¢æöæP¢Ð ¢òòòv—F‚Ä%ôC4C%ôE$TF¢F†RfVÇF–ærFG&W72æBF†RÆÆö6F–öç0¢òòò—BÆ–W2–â†'’F†RæÖW2vRv—fRF†VÒ’÷"F†RF—FÆRÖVÖ÷'’6÷’§W7@¢òòò&VÆ÷r—C²f÷"V6‚Æ—7BF†BF–Bæ÷Bf–æ—6‚ÂF†R6öÖÖæB—B7F÷V@¢òòòBæBv†BF†RG&w2æBF—7F6†W2–âfÆ–v‡BF†W&R'Vâ‡F†Rv†öÆP¢òòò6öÖÖæB–âF–væ÷7F–72'V–ÆBÂF†R&öw&Ò–âöæRv—F†÷WC²÷"Â–à¢òòòÆ—7G2F†BæWfW"7F'FVBÂF†R—VÆ–æW2F†W’&–æB’à¢fâ&VÖ÷fÅöFF‚g6VÆbÂ'Vç3¢e²d†÷7DÆ—7EÒ’Óâ7G&–ær°¢ÆWBö²…÷&W÷'B’ÒE$TEõ$Uõ%BçG'•öÆö6²‚’VÇ6R°¢&WGW&â#²E$TB&W÷'BÇ&VG’–â&öw&W72"çFõö÷væVB‚“°¢Ó°¢G&6–æs£¦W'&÷"‚&FWf–6R&VÖ÷fÃ¢6öÆÆV7F–ærE$TBFF"“°¢ÆWBö²†G&VB’Ò6VÆbæFWf–6Ræ67C££Ä”C4C$FWf–6U&VÖ÷fVDW‡FVæFVDFFâ‚’VÇ6R°¢òòf¶C6B×&÷Föâ†2öæÇ’F†R6WGF–æw2Â27GV'3¢æòFFà¢&WGW&â–bG&VEööâ‚’²#²æòFWf–6R×&VÖ÷fVBFFg&öÒF†—2C4C""çFõö÷væVB‚’ÒVÇ6R²7G&–æs£¦æWr‚’Ó°¢Ó°¢7G'V7BÆ—7E6æ6†÷B°¢&s¢W6—¦RÀ¢Æ&VÃ¢7G&–ærÀ¢æ÷FW3¢fV3Äæ÷FSâÀ¢—VÆ–æW3¢fV3Å7G&–æsâÀ¢Ð¢ÆWB×WB6æ6†÷G3¢fV3ÄÆ—7E6æ6†÷CâÒfV3£¦æWr‚“°¢ÆWB×WBVæBÒÇ#¢d†÷7DÆ—7BÂÆ&VÃ¢7G&–æwÂ°¢ÆWB&rÒ"æÆ—7Bæ5÷&r‚’2W6—¦S°¢–b6æ6†÷G2æÆVâ‚’ãÒE$TEôÔ…ôäôDU2ÇÂ6æ6†÷G2æ—FW"‚’æç’‡Ç'Â"ç&rÓÒ&r’°¢&WGW&ã°¢Ð¢6æ6†÷G2çW6‚„Æ—7E6æ6†÷B°¢&rÀ¢Æ&VÂÀ¢æ÷FW3¢"ææ÷FW2çG'•öÆö6²‚’æö²‚’æf–ÇFW"‡ÆçÂâæÆVâ‚’ÃÒE$TEôÔ…ô„•5Dõ%’¢æÖ‡ÆçÂâæ6ÆöæR‚’’çVçw&ö÷%öFVfVÇB‚’À¢—VÆ–æW3¢"ç—VÆ–æW2çG'•öÆö6²‚’æö²‚¢æÖ‡ÇÂæ—FW"‚’æ6ÆöæVB‚’æ6öÆÆV7B‚’’çVçw&ö÷%öFVfVÇB‚’À¢Ò“°¢Ó°¢f÷"†’Â"’–â'Vç2æ—FW"‚’æVçVÖW&FR‚’°¢VæB‡"Âf÷&ÖB‚&7W'&VçBÆ—7B¶—ÒÂ–B·Ò"Â"æ–B‚’’“°¢Ð¢ÆWBVWVVBÒ–bÆWBö²†Æ–æR’ÒÄ”äRçG'•öÆö6²‚’°¢f÷"b–âfÆ–v‡G5ööb‚fÆ–æR’°¢f÷"‡÷2Âf’’–âbæ÷&FW"æ—FW"‚’æVçVÖW&FR‚’°¢–bÆWB6öÖR†Æ—7B’ÒbæÆ—7G2ævWB†’’°¢ÆWB"ÒÆ—7Bæ†÷7B‚“°¢VæB‡"Âf÷&ÖB‚'7V&Ö—76–öâ·ÒÂÆ—7B·÷7ÒÂ–B·Ò"ÂbæçVÖ&W"Â"æ–B‚’’“°¢Ð¢Ð¢Ð¢G'VP¢ÒVÇ6R°¢fÇ6P¢Ó°¢ÆWB×WBFW‡BÒ7G&–æs£¦æWr‚“°¢–bVWVVB°¢FW‡BçW6…÷7G"‚#²VWVVBÆ—7BÖWFFFVæf–Æ&ÆS¢7V&Ö—76–öâÆö6²†VÆB"“°¢Ð¢ÆWB×WBfVÇE÷fÒæöæS°¢òò4dUE“¢F†R÷WGWG2&RF†R'VçF–ÖRw2ÂfÆ–Bv†–ÆRF†RFWf–6P¢òòÆ—fW3²æöFW2&RvÆ¶VB2Æ–æ¶VBÂ†—7F÷&–W2†fRF†V—"6÷VçG2à¢Vç6fR°¢–bÆWBö²†fVÇB’ÒG&VBävWEvTfVÇDÆÆö6F–öä÷WGWC‚¢bbfVÇBåvTfVÇEdÒ ¢°¢ÆWB&rÒfVÇBåvTfVÇEd°¢òòv†BvRæÖR—2ÖF6†VBv–ç7BF†RFG&W72F†RuRW6VC ¢òò–çFVÂw2'VçF–ÖR†æG2—B&6²7WBFòC‚&—G2à¢ÆWBfÒ6–våöW‡FVæFVEöfVÇB‡&r’çVçw&ö÷"‡&r“°¢fVÇE÷fÒ6öÖR‡f“°¢FW‡BçW6…÷7G"‚ff÷&ÖB‚#²vRfVÇBB·&s¢7‡Ò"’“°¢–bfÒ&r°¢FW‡BçW6…÷7G"‚ff÷&ÖB€¢"‡&VB2·f¢7‡Ó¢F†R'VçF–ÖRvfRF†RFG&W72v—F†÷WB—G26–vâÖW‡FVæFVBF÷b&—G2’ ¢’“°¢Ð¢f÷"‡v†BÂ†VB’–â°¢‚&–ç6–FR"ÂfVÇBç†VDW†—7F–ætÆÆö6F–öäæöFR’À¢‚&–ç6–FRg&VVB"ÂfVÇBç†VE&V6VçDg&VVDÆÆö6F–öäæöFR’À¢Ò°¢ÆWB×WBæÖW2ÒfV3£¦æWr‚“°¢ÆWB×WBæöFRÒ†VC°¢v†–ÆRæÖW2æÆVâ‚’Â‚°¢ÆWB6öÖR†â’ÒG&VE÷&VB†æöFR’VÇ6R²'&V²Ó°¢ÆWBæÖRÒG&VEöæÖR†âäö&¦V7DæÖUrã“°¢æÖW2çW6‚†f÷&ÖB‚'¶æÖWÒ‡G—R·Ò’"ÂâäÆÆö6F–öåG—Rã’“°¢æöFRÒâçæW‡C°¢Ð¢–bæÖW2æ—5öV×G’‚’°¢FW‡BçW6…÷7G"‚ff÷&ÖB‚#²·v†GÒ¶æÖW3£÷Ò"’“°¢Ð¢Ð¢G&6–æs£¦W'&÷"‚$E$TBfVÇG·FW‡GÒ"“°¢FW‡BçW6…÷7G"‚f7&FS£§6†F÷s£¦æV"‡f’“°¢FW‡BçW6…÷7G"‚f7&FS£¦FW67&—F÷#£¦†÷7C£¦æV%ö†V2‡f’“°¢Ð¢òòF†RÆ–â÷WGWC¢F†RW‡FVæFVBöæR‡v—F‚Ö&¶W"FW‡G2’6ÖP¢òò&6²v—F†÷WB7F÷VBÆ—7G2öâF†—2†÷7Bà¢ÆWB7'VÖ'2ÒÖF6‚G&VBävWDWFô'&VF7'VÖ'4÷WGWB‚’°¢ö²†7'VÖ'2’Óâ7'VÖ'2À¢òòv—F†÷WBF†R6WGF–æw2F†R'VçF–ÖRç7vW'2E„t•ôU%$õ%õTå5Uõ%DT@¢òòƒƒƒƒtB’Âv†–6‚&VG2Æ–¶RF†R&VÖ÷fÂw2&V6öã¢—B—2æ÷Bà¢W'"…ò’–bG&VEööâ‚’Óâ°¢FW‡BçW6…÷7G"€¢#²æò'&VF7'VÖ'3¢FWf–6R×&VÖ÷fVBFF—2öfb„Ä%ôC4C%ôE$TCÓ&V6÷&G2F†R6öÖÖæBÀ¢V6‚Æ—7B7F÷VBBæBF†RfVÇF–ærFG&W72’"À¢“°¢&WGW&âFW‡C°¢Ð¢W'"†R’Óâ°¢FW‡BçW6…÷7G"‚ff÷&ÖB‚#²æò'&VF7'VÖ'2‡¶WÒ’"’“°¢&WGW&âFW‡C°¢Ð¢Ó°¢òòWfW'’Æ—7Bw2&öw&W72†FöæRö6÷VçB’Â–âF†R'VçF–ÖRw2÷&FW"à¢ÆWB×WB&öw&W72ÒfV3£¦æWr‚“°¢ÆWB×WBæöFRÒ7'VÖ'2ç†VDWFô'&VF7'VÖ$æöFS°¢v†–ÆRæöFRæ—5öçVÆÂ‚’bb&öw&W72æÆVâ‚’ÂE$TEôÔ…ôäôDU2°¢ÆWB6öÖR‡’ÒG&VE÷&VB†æöFR’VÇ6R°¢FW‡BçW6…÷7G"‚#²Vç&VF&ÆRE$TB'&VF7'VÖ"æöFR"“°¢'&V³°¢Ó°¢ÆWBFöæRÒG&VE÷&VB‡çÆ7D'&VF7'VÖ%fÇVR’æÖö÷"ƒÂÇgÂ§b“°¢ÆWB÷W'2Òç6öÖÖæDÆ—7Bæ5÷&Vb‚’æÖ‡ÆÇÂÂæ5÷&r‚’2W6—¦R“°¢ÆWB–æFW‚Ò6æ6†÷G2æ—FW"‚’ç÷6—F–öâ‡Ç'Â6öÖR‡"ç&r’ÓÒ÷W'2“°¢&öw&W72çW6‚†f÷&ÖB‚'¶FöæWÒ÷·Ò¶–æFWƒ£÷Ò"Âä'&VF7'VÖ$6÷VçB’“°¢æöFRÒçæW‡C°¢Ð¢–bæöFRæ—5öçVÆÂ‚’bb&öw&W72æÆVâ‚’ÓÒE$TEôÔ…ôäôDU2°¢FW‡BçW6…÷7G"‚#²E$TB'&VF7'VÖ"æöFRÆ–Ö—B&V6†VB"“°¢Ð¢FW‡BçW6…÷7G"‚ff÷&ÖB‚#²'&VF7'VÖ'2†FöæRö6÷VçBÂÆ—7B’·&öw&W73£÷Ò"’“°¢G&6–æs£¦W'&÷"‚$E$TB&öw&W73¢·&öw&W73£÷Ò"“°¢òòæòÆ—7B–âfÆ–v‡BæBæòfVÇF–ærFG&W73¢F†RuRv2æ÷@¢òò7F÷VB–â6öÖÖæBöb÷W'2âF†R&VÖ÷fÂ6ÖRg&öÒ÷WG6–FRF†P¢òòÆ—7G2‡F†RG&—fW"—G6VÆbÂRærâåd”D”w26†FW"†Vf–ÆÆVBÂ÷ ¢òò&W6WB’Âv†–6‚7v—F6‚öâv†BF†RÆ—7G2Fòv–ÆÂæ÷B6†ævRà¢–b&öw&W72æ—5öV×G’‚’bbfVÇE÷fæ—5öæöæR‚’°¢FW‡BçW6…÷7G"€¢#²æòÆ—7Bv2–âfÆ–v‡BæBæòvRfVÇC¢F†RFWf–6Rv2&VÖ÷fVB÷WG6–FR÷W"6öÖÖæBÀ¢Æ—7G2†öâåd”D”6†V6²F†R6†FW"†V¢Æ'æW†Rçb×&öf–ÆR’"À¢“°¢Ð¢ÆWB×WBÆ–âÒ7'VÖ'2ç†VDWFô'&VF7'VÖ$æöFS°¢f÷"ò–ââç&öw&W72æÆVâ‚’°¢ÆWB6öÖR‡’ÒG&VE÷&VB‡Æ–â’VÇ6R²'&V²Ó°¢ÆWB6öÖR†FöæR’ÒG&VE÷&VB‡çÆ7D'&VF7'VÖ%fÇVR’æÖ‡ÇgÂ§b’VÇ6R°¢FW‡BçW6…÷7G"‚#²Vç&VF&ÆRE$TB&öw&W726÷VçFW""“°¢Æ–âÒçæW‡C°¢6öçF–çVS°¢Ó°¢–bFöæRÂä'&VF7'VÖ$6÷VçB°¢ÆWB6öÖR††—7F÷'’’ÒG&VEö†—7F÷'’‡ç6öÖÖæD†—7F÷'’Âä'&VF7'VÖ$6÷VçB2W6—¦R’VÇ6R°¢FW‡BçW6…÷7G"‚#²Vç&VF&ÆR÷"÷fW'6—¦VBE$TB6öÖÖæB†—7F÷'’"“°¢Æ–âÒçæW‡C°¢6öçF–çVS°¢Ó°¢FW‡BçW6…÷7G"‚ff÷&ÖB€¢#²Æ—7B7F÷VBB6öÖÖæB¶FöæWÒöb·Ò†÷·Ò’"À¢ä'&VF7'VÖ$6÷VçBÂ†—7F÷'•¶FöæR2W6—¦UÒã ¢’“°¢ÆWBÆ—7BÒç6öÖÖæDÆ—7Bæ5÷&Vb‚’æÖ‡ÆÇÂÂæ5÷&r‚’2W6—¦R“°¢ÆWB'VâÒ6æ6†÷G2æ—FW"‚’æf–æB‡Ç'Â6öÖR‡"ç&r’ÓÒÆ—7B“°¢ÆWB×WBÖ&¶W'2ÒfV3£¦æWr‚“°¢–bÆWB6öÖR‡"’Ò'Vâ°¢FW‡BçW6…÷7G"‚ff÷&ÖB‚"Â·ÒÂ—VÆ–æW2³£÷Ò"Â"æÆ&VÂÂ"ç—VÆ–æW2’“°¢ÖF6‚—%öG&VEöÖ&¶W'2‚f†—7F÷'’Âg"ææ÷FW2ÂfVÇE÷f’°¢ö²‡—&VB’ÓâÖ&¶W'2Ò—&VBÀ¢W'"†6÷VçB’ÓâFW‡BçW6…÷7G"‚ff÷&ÖB‚"ÂÖ&¶W"6÷VçBÖ—6ÖF6‚‡¶6÷VçGÒ'VçF–ÖRÂ·Ò&V6÷&FVB’"Â"ææ÷FW2æÆVâ‚’’’À¢Ð¢ÒVÇ6R°¢FW‡BçW6…÷7G"‚"ÂæòÖF6†–ær6öÖÖæBÆ—7BÖWFFF"“°¢Ð¢–bFöæRâ°¢FW‡BçW6…÷7G"‚f–åöfÆ–v‡B‚f†—7F÷'’ÂfÖ&¶W'2ÂFöæR2W6—¦R’“°¢Ð¢Ð¢Æ–âÒçæW‡C°¢Ð¢Ð¢FW‡@¢Ð ¢òòòÖ÷fW2F†RFV'VrÆ–W"w2ÖW76vW2–çFò÷W"Æös²&WGW&ç2F†Rf—'7@¢òòòW'&÷"ÖöærF†VÒà¢V"†7&FR’fâÆöuöÖW76vW2‚g6VÆb’Óâ÷F–öãÅ7G&–æsâ°¢ÆWB6öÖR‡VWVR’Òg6VÆbæÖW76vW2VÇ6R°¢&WGW&âæöæS°¢Ó°¢ÆWB×WBf—'7EöW'&÷"ÒæöæS°¢òò4dUE“¢V6‚ÖW76vR—2&VB–çFò'VffW"öbF†R6—¦RF†RVWVP¢òò&W÷'G2ÂF†VâF†RVWVR—2V×F–VBà¢Vç6fR°¢f÷"’–ââçVWVRävWDçVÕ7F÷&VDÖW76vW2‚’°¢ÆWB×WB6—¦RÒ°¢–bVWVRävWDÖW76vR†’ÂæöæRÂf×WB6—¦R’æ—5öW'"‚’ÇÂ6—¦RÓÒ°¢6öçF–çVS°¢Ð¢ÆWB×WB'VffW"ÒfV2³ScC²6—¦RæF—eö6V–Âƒ‚•Ó°¢ÆWBÖW76vRÒ'VffW"æ5ö×WE÷G"‚’æ67C££ÄC4C%ôÔU54tSâ‚“°¢–bVWVRävWDÖW76vR†’Â6öÖR†ÖW76vR’Âf×WB6—¦R’æ—5öö²‚’°¢ÆWBÒÒb¦ÖW76vS°¢ÆWBFW‡BÒ7FC£§6Æ–6S£¦g&öÕ÷&u÷'G2†ÒçFW67&—F–öâÂÒäFW67&—F–öä'—FTÆVæwF‚“°¢ÆWBFW‡BÒ7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‡FW‡B“°¢ÆWBFW‡BÒFW‡BçG&–ÕöVæEöÖF6†W2‚uÃr“°¢G&6–æs£§v&â†–BÒÒä”BãÂ6WfW&—G’ÒÒå6WfW&—G’ãÂ$C4C"FV'VrÆ–W#¢·FW‡GÒ"“°¢–bÒå6WfW&—G’ãÃÒC4C%ôÔU54tUõ4UdU$•E•ôU%$õ"ãbbf—'7EöW'&÷"æ—5öæöæR‚’°¢f—'7EöW'&÷"Ò6öÖR‡FW‡BçFõö÷væVB‚’“°¢Ð¢Ð¢Ð¢VWVRä6ÆV%7F÷&VDÖW76vW2‚“°¢Ð¢f—'7EöW'&÷ ¢Ð ¢òòòF†—2F‡&VBw2÷vâf–Wr†V2…¶F&vWEf–Ww6Ò“¢F†R7F'BöbV6‚À¢òòò&VæFW"F&vWBæBFWF‚à¢fâF&vWE÷f–Ww2‚g6VÆb’Óâ„C4C%ô5UôDU45$•Dõ%ô„äDÄRÂC4C%ô5UôDU45$•Dõ%ô„äDÄR’°¢D$tUEõd”Uu2çv—F‚‡Çf–Ww7Â°¢ÆWBf–Ww2Òf–Ww2ævWEö÷%ö–æ—B‡ÇÂ°¢ÆWB†VÒÆ¶–æBÂ6÷VçGÂ°¢òò4dUE“¢Æ–â7&VF–öâöâ÷W"FWf–6Rà¢Vç6fR°¢6VÆbæFWf–6Rä7&VFTFW67&—F÷$†V££Ä”C4C$FW67&—F÷$†Vâ‚dC4C%ôDU45$•Dõ%ô„TôDU42°¢G—S¢¶–æBÀ¢çVÔFW67&—F÷'3¢6÷VçBÀ¢âäFVfVÇC£¦FVfVÇB‚¢Ò¢Ð¢çVçw&ö÷%öVÇ6R‡ÆWÂf–Â†f÷&ÖEö&w2‚&æò†Vf÷"F‡&VBw2F&vWBf–Ww2‡¶WÒ’"’’¢Ó°¢F&vWEf–Ww2°¢'Gg3¢†V„C4C%ôDU45$•Dõ%ô„TõE•Uõ%EbÂD$tUEõ4ÄõE2’À¢G7g3¢†V„C4C%ôDU45$•Dõ%ô„TõE•UôE5bÂ’À¢Ð¢Ò“°¢òò4dUE“¢Æ–âVW&–W2öbÆ—fR†V2à¢Vç6fR²‡f–Ww2ç'Gg2ävWD5TFW67&—F÷$†æFÆTf÷$†V7F'B‚’Âf–Ww2æG7g2ävWD5TFW67&—F÷$†æFÆTf÷$†V7F'B‚’’Ð¢Ò¢Ð ¢òòò†÷7B&VæFW"F&vWBf–Wröb&W6÷W&6V–âF†—2F‡&VBw2&VæFW ¢òòòF&vWB6Æ÷B6Æ÷F†&VÆ÷r¶D$tUEõ4ÄõE6Ò’ÂfÆ–BVçF–Â—B—0¢òòò&V6÷&FVB÷"F†—2F‡&VBÖ¶W2æ÷F†W"f–WrBF†B6Æ÷@¢òòò…¶F&vWEf–Ww6Ò’à¢V"†7&FR’fâ'Gb€¢g6VÆbÀ¢6Æ÷C¢S3"À¢&W6÷W&6S¢÷F–öãÂd”C4C%&W6÷W&6SâÀ¢FW63¢÷F–öãÂdC4C%õ$TäDU%õD$tUEõd”UuôDU43âÀ¢’ÓâC4C%ô5UôDU45$•Dõ%ô„äDÄR°¢FV'Vuö76W'B‡6Æ÷BÂD$tUEõ4ÄõE2Â'&VæFW"F&vWB6Æ÷B·6Æ÷GÒ"“°¢òò„Æ—7B&–æG2æòÖ÷&RF&vWG2F†âF†W&R&R6Æ÷G2â¢ÆWB6Æ÷BÒ6Æ÷BRD$tUEõ4ÄõE3°¢òòf–WröbÖ—÷"6Æ–6RF†R†÷7BFW‡GW&RFöW2æ÷B†fR—2¢òòG—VBçVÆÂf–Wr–ç7FVB†FW67&—F÷#£¦†÷7C£¦–å÷FW‡GW&V¢&VæFW ¢òòF&vWBf–Wrw2FW67&—F–öâ—2Æ–B÷WB2âVæ÷&FW&VB66W70¢òòf–Wrw2“¢F†R†÷7Bv÷VÆBG&r–çFòÖVÖ÷'’F†B—2æ÷BF†P¢òòFW‡GW&Rw2à¢ÆWB&W6÷W&6RÒÖF6‚‡&W6÷W&6RÂFW62’°¢…6öÖR‡FW‡GW&R’Â6öÖR†B’¢–b7&FS£¦FW67&—F÷#£¦†÷7C£¦–å÷FW‡GW&R€¢FW‡GW&RÀ¢f7&FS£¦FW67&—F÷#£¦†÷7C£§f–Wu÷v÷&G2†B’À¢"À¢G'VRÀ¢’Óà¢°¢æöæP¢Ð¢òÓâ&W6÷W&6RÀ¢Ó°¢òò4dUE“¢6Æ÷BöbF†—2F‡&VBw2†VæBÆ—fR&W6÷W&6RÂ÷"æöæP¢òòv—F‚FW67&—F–öâ†G—VBçVÆÂf–Wr’à¢Vç6fR°¢ÆWB×WB†æFÆRÒ6VÆbçF&vWE÷f–Ww2‚’ã°¢†æFÆRçG"³Ò‡6Æ÷B¢6VÆbç'Ge÷6—¦R’2W6—¦S°¢6VÆbæFWf–6P¢ä7&VFU&VæFW%F&vWEf–Wr‡&W6÷W&6RÂFW62æÖ‡ÆGÂB2¦6öç7Bò’Â†æFÆR“°¢†æFÆP¢Ð¢Ð ¢òòò†÷7BFWF‚f–Wröb&W6÷W&6V–âF†—2F‡&VBw2FWF‚6Æ÷BÂfÆ–@¢òòòVçF–Â—B—2&V6÷&FVB÷"F†—2F‡&VBÖ¶W2æ÷F†W"FWF‚f–Wp¢òòò…¶F&vWEf–Ww6Ò’à¢V"†7&FR’fâG7b€¢g6VÆbÀ¢&W6÷W&6S¢d”C4C%&W6÷W&6RÀ¢FW63¢÷F–öãÂdC4C%ôDUD…õ5DTä4”Åõd”UuôDU43âÀ¢’ÓâC4C%ô5UôDU45$•Dõ%ô„äDÄR°¢òò4dUE“¢F†—2F‡&VBw2FWF‚6Æ÷BæBÆ—fR&W6÷W&6Rà¢Vç6fR°¢ÆWB†æFÆRÒ6VÆbçF&vWE÷f–Ww2‚’ã°¢6VÆbæFWf–6P¢ä7&VFTFWF…7FVæ6–Åf–Wr‡&W6÷W&6RÂFW62æÖ‡ÆGÂB2¦6öç7Bò’Â†æFÆR“°¢†æFÆP¢Ð¢Ð§Ð ¦–×ÂG&÷f÷"†÷7DÆ—7B°¢fâG&÷‚f×WB6VÆb’°¢6VÆbçv—Eö6Æ÷6R‚“°¢Ð§Ð ¦–×Â†÷7DÆ—7B°¢òòòF†RF–ÖW7F×†VæB—G2&VBÖ&6²'VffW"†F–væ÷7F–72ÂF–Ö–æröâ’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢fâ7F×2‚g6VÆb’Óâ÷F–öãÂb„”C4C%VW'”†VÂ”C4C%&W6÷W&6R“â°¢–bF–Ö–æuööâ‚’°¢&WGW&âæöæS°¢Ð¢6VÆbç7F×0¢ævWEö÷%ö–æ—B‡ÇÂ°¢ÆWBFWf–6RÒf†÷7B‚“òæFWf–6S°¢ÆWB×WB†V¢÷F–öãÄ”C4C%VW'”†VâÒæöæS°¢ÆWB×WB&6³¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢ÆWB&VF&6²ÒC4C%ô„Tõ$õU%D”U2²G—S¢C4C%ô„TõE•Uõ$TD$4²ÂâäFVfVÇC£¦FVfVÇB‚’Ó°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU42°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢ScC£¦g&öÒ…5DÕ2’¢‚À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42²6÷VçC¢ÂVÆ—G“¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢òò4dUE“¢Æ–âö&¦V7B7&VF–öâà¢Vç6fR°¢FWf–6P¢ä7&VFUVW'”†V€¢dC4C%õTU%•ô„TôDU42²G—S¢C4C%õTU%•ô„TõE•UõD”ÔU5DÕÂ6÷VçC¢5DÕ2ÂæöFTÖ6³¢ÒÀ¢f×WB†VÀ¢¢æö²‚“ó°¢FWf–6P¢ä7&VFT6öÖÖ—GFVE&W6÷W&6R€¢g&VF&6²À¢C4C%ô„TôdÄuôäôäRÀ¢fFW62À¢C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÀ¢æöæRÀ¢f×WB&6²À¢¢æö²‚“ó°¢Ð¢7&FS£¦†÷7FÖVÓ£¦6öÖÖ—GFVB…ööÃ£¤F–væ÷7F–72Âg&VF&6²Â&6²æ5÷&Vb‚“ò“°¢6öÖR‚††VòÂ&6³ò’¢Ò¢æ5÷&Vb‚¢Ð ¢òòòF†Ræ÷FVB6öÖÖæG2F†BFöö²ÆöævW7BöâF†RuRÂÆöævW7Bf—'7BÂ0¢òòò†Ö–ÆÆ—6V6öæG2ÂFW‡B’†F–væ÷7F–72ÂF–Ö–æröâÂgFW"F†RÆ—7B&â’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢fâ6Æ÷vW7B‚g6VÆbÂg&WVVæ7“¢ScBÂã¢W6—¦R’ÓâfV3Â†ccBÂ7G&–ær“â°¢ÆWBæ÷FW2Ò6VÆbææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWB…6öÖR‚…òÂ&6²’’Â6÷VçB’Ò‡6VÆbç7F×2‚’Âæ÷FW2æÆVâ‚’æÖ–â…5DÕ22W6—¦RÒ’’VÇ6R°¢&WGW&âfV3£¦æWr‚“°¢Ó°¢ÆWB×WBFFÒ7FC£§G#£¦çVÆÅö×WB‚“°¢ÆWB&ævRÒC4C%õ$ätR²&Vv–ã¢ÂVæC¢†6÷VçB²’¢‚Ó°¢òò4dUE“¢&VBÖ&6²'VffW"F†Rf–æ—6†VBÆ—7B&W6öÇfVB–çFòà¢ÆWB7F×3¢fV3ÇScCâÒVç6fR°¢–b&6²äÖƒÂ6öÖR‚g&ævR’Â6öÖR‚f×WBFF’’æ—5öW'"‚’°¢&WGW&âfV3£¦æWr‚“°¢Ð¢ÆWB2Ò7FC£§6Æ–6S£¦g&öÕ÷&u÷'G2†FFæ67C££ÇScCâ‚’Â6÷VçB²’çFõ÷fV2‚“°¢&6²åVæÖƒÂæöæR“°¢0¢Ó°¢ÆWB×WBF–ÖW3¢fV3Â†ccBÂ7G&–ær“âÒƒâæ6÷VçB¢æÖ‡Æ—Â°¢ÆWBF–6·2Ò7F×5¶’²Òç6GW&F–æu÷7V"‡7F×5¶•Ò“°¢òòF†R†VBÂæBF†RÆ6VÖVçG2F†Ræ÷FRVæG2v—F‚†¶ÖVÐ¢òòââçÖÂv†–6‚F†R7V×2'’Æ6VÖVçB&VB“¢F—7F6‚w0¢òòæ÷FR'Vç2FòF†÷W6æG2öb6†&7FW'2ÂæB7WBB3 ¢òòF†÷6R7V×26röæÇ’F†R6†÷'FW7Bæ÷FW2à¢ÆWBgVÆÂÒfæ÷FW5¶•Òã°¢ÆWB×WBFW‡C¢7G&–ærÒgVÆÂæ6†'2‚’çF¶Rƒ3’æ6öÆÆV7B‚“°¢–bFW‡BæÆVâ‚’ÂgVÆÂæÆVâ‚¢bbÆWB6öÖR†B’ÒgVÆÂç&f–æB‚"¶ÖVÒ"¢°¢FW‡BçW6…÷7G"‚fgVÆÅ¶BâåÒ“°¢Ð¢‡F–6·22ccB¢S2òg&WVVæ7’æÖ‚ƒ’2ccBÂFW‡B¢Ò¢æ6öÆÆV7B‚“°¢F–ÖW2ç6÷'Eö'’‡ÆÂ'Â"ãçF÷FÅö6×‚fã’“°¢F–ÖW2çG'Væ6FR†â“°¢F–ÖW0¢Ð ¢V"†7&FR’fâÆVv7•ö'VffW%÷W6R‚g6VÆbÂ'VffW#¢d”C4C%&W6÷W&6RÂv†ó¢v†ò’°¢–b7&FS£¦&'&–W'3£¦ÆVv7“£¦Væ&ÆVB‚’°¢6VÆbæÆVv7•ö'VffW'2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çW6Uö'VffW"‚g6VÆbæÆ—7BÂ'VffW"Âv†ò“°¢Ð¢Ð ¢V"†7&FR’fâ6Æ÷6R‚g6VÆb’°¢6VÆbæ6Æ÷6U÷&V6÷&F–ær†fÇ6R“°¢Ð ¢V"†7&FR’fâ6Æ÷6U÷F—FÆR‚g6VÆb’°¢7FF–2Tä$ÄTC¢öæ6TÆö6³Æ&ööÃâÒöæ6TÆö6³£¦æWr‚“°¢ÆWBVæ&ÆVBÒ¤Tä$ÄTBævWEö÷%ö–æ—B‡ÇÂ7FC£¦Vçc£§f"‚$Ä%ôDTdU%ôÄ•5E2"’æö²‚’æ5öFW&Vb‚’ÓÒ6öÖR‚#"’“°¢6VÆbæ6Æ÷6U÷&V6÷&F–ær†Væ&ÆVBbb6VÆbçF—FÆR“°¢Ð ¢fâ6Æ÷6U÷&V6÷&F–ær‚g6VÆbÂFVfW#¢&ööÂ’°¢6VÆbçv—Eö6Æ÷6R‚“°¢òòfÇW6‚ç’FVfW'&VBV×VÆFVBÖW6‚G&w2æB&WGW&âF†V—"&–æp¢òò6Æ÷G2Fò4ôÔÔôæ–âöæR&F6†VB&'&–W"&Vf÷&RF†RÆ—7Bw26Æ÷6Rà¢6VÆbæfÇW6…öÖW6…öV×R‚“°¢6VÆbæÖW6…öV×Uö6öÖÖöâ‚“°¢7&FS£§VW'“£¦6Æ÷6R‡6VÆb“°¢6VÆbæ6&Eö'VFvWEö÷WB‚“°¢òòF†Rf–ÆÇ2†VÆBf÷"F†R6Æ÷6R†7&FS£¦f–ÆÆ6Æ÷6V’ÂöâF†RF‡&V@¢òòF†B6Æ÷6W2F†RÆ—7Bà¢6VÆbæFVfW'&VB‚’æEö6Æ÷6Rç'Vâ‡G'VR“°¢òògFW"WfW'—F†–ærVÇ6RF†RÆ—7B&V6÷&G2à¢6VÆbæ÷våö&6²‚“°¢–b7&FS£¦&'&–W'3£¦ÆVv7“£¦Væ&ÆVB‚’°¢6VÆbæÆVv7•ö'VffW'2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æf–æ—6‚‚g6VÆbæÆ—7B“°¢Ð¢7&FS£¦6&G¦öæW3£¦6Æ÷6R‡6VÆb“°¢ÆWB÷VâÒ6VÆbç—…öFWF‚ç7vƒÂ÷&FW&–æs£¥&VÆ†VB“°¢f÷"ò–ââæ÷Vâ°¢òò4dUE“¢â÷Vâ†÷7BÆ—7C²&Ææ6W2÷Vâ&Vv–äWfVçB6ÆÇ2&Vf÷&R6Æ÷6Rà¢Vç6fR²6VÆbæÆ—7BäVæDWfVçB‚’Ó°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bÆWB6öÖR‚††VÂ&6²’’Ò6VÆbç7F×2‚’°¢ÆWB6÷VçBÒ‡6VÆbææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æÆVâ‚’2S3"’æÖ–â…5DÕ2Ò“°¢òò4dUE“¢â÷VâÆ—7BÂ÷W"†VæB&VBÖ&6²'VffW"à¢Vç6fR°¢6VÆbæÆ—7BäVæEVW'’††VÂC4C%õTU%•õE•UõD”ÔU5DÕÂ6÷VçB“°¢6VÆbæÆ—7Bå&W6öÇfUVW'”FF††VÂC4C%õTU%•õE•UõD”ÔU5DÕÂÂ6÷VçB²Â&6²Â“°¢Ð¢Ð¢–bFVfW"°¢ÆWBÆ—7BÒ6VÆbæÆ—7Bæ6ÆöæR‚“°¢6VÆbæ6Æ÷6Uö¦ö"ç7F'B†Ö÷fRÇÂVç6fR²Æ—7Bä6Æ÷6R‚’ÒæÖö÷%öVÇ6R‡ÆWÂRæ6öFR‚’ãÂÅ÷Â’“°¢ÒVÇ6R°¢6VÆbæf–æ—6…ö6Æ÷6R‡Vç6fR²6VÆbæÆ—7Bä6Æ÷6R‚’Ò“°¢Ð¢Ð ¢V"†7&FR’fâv—Eö6Æ÷6R‚g6VÆb’°¢6VÆbæ6Æ÷6Uö¦ö"æf–æ—6‚‡Ç&W7VÇGÂ°¢ÆWB6öFRÒ&W7VÇBçVçw&ö÷%öVÇ6R‡Å÷Âf–Â†f÷&ÖEö&w2‚&FVfW'&VB6öÖÖæBÆ—7B6Æ÷6Rv÷&¶W"7F÷VB"’’“°¢6VÆbæf–æ—6…ö6Æ÷6R‡v–æF÷w3£¦6÷&S£¤…$U5TÅB†6öFR’æö²‚’“°¢Ò“°¢Ð ¢fâf–æ—6…ö6Æ÷6R‚g6VÆbÂ&W7VÇC¢v–æF÷w3£¦6÷&S£¥&W7VÇCÂ‚“â’°¢–bÆWBW'"†R’Ò&W7VÇB°¢ÆWBG&6RÒ6VÆbæ6Æ÷6U÷G&6RæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢f÷"†–æFW‚Â÷’–âgG&6Rã°¢G&6–æs£¦W'&÷"†Æ—7BÒ6VÆbæ–B‚’ÂWfVçBÒ¦–æFW‚Â÷W&F–öâÒV÷Â&6Æ÷6RG&6R"“°¢Ð¢G&÷‡G&6R“°¢f–Â†f÷&ÖEö&w2€¢&†÷7B6öÖÖæBÆ—7BF–Bæ÷B6Æ÷6R‡¶WÒ“¢6öÖÖæB&V6÷&FVB–çFò—Bv2–çfÆ–B†Æ—7C×·ÒÂÖW6…÷W6VC×·ÒÂÖW6…öfÇW6†W3×·ÒÂÖW6…ö&F6ƒ×·ÒÂÖW6…ö6ö×7C×·Ò’"À¢6VÆbæ–B‚’Â6VÆbæÖW6…öV×U÷W6VBæÆöB„÷&FW&–æs£¥&VÆ†VB’Â6VÆbæÖW6…öV×UöfÇW6…övVâ‚’À¢7&FS£¦ÖW6…öV×S£¦&F6…öVæ&ÆVB‚’Â7&FS£¦ÖW6…öV×S£¦6ö×7EöVæ&ÆVB‚¢’“°¢Ð¢6VÆbæ6Æ÷6VE÷6–FR„ÄT4UôÄ•5B“°¢Ð ¢òòòFVfW'2&7FW&—¦W"ôôÒ7FFR6†ævR–çFòF†R÷VâV×VÆFVBÖW6‚&F6‚6ð¢òòòf–Ww÷'B÷66—76÷"÷7FVæ6–Âö&ÆVæBöFWF‚Ö&÷VæG26†ævW2æWfW"f÷&6RfÇW6‚à¢òòò&WGW&ç2fÇ6V–bæòÖW6‚&F6‚—2÷Vâ†6ÆÆW"6†÷VÆBVÖ—B–ÖÖVF–FVÇ’’à¢V"†7&FR’fâÖW6…öV×UöFVfW%ööÒ‚g6VÆbÂ6†ævS¢7&FS£¦ÖW6…öV×S£¤öÔ6†ævR’Óâ&ööÂ°¢–b6VÆbæÖW6…öV×Uö†öÆF–æræÆöB„÷&FW&–æs£¥&VÆ†VB’°¢&WGW&âfÇ6S°¢Ð¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–bBæÖW6…öV×Uö&F6‚æ—5öV×G’‚’°¢&WGW&âfÇ6S°¢Ð¢BæÖW6…öV×UööÕ÷F–ÂçW6‚†6†ævR“°¢G'VP¢Ð ¢òòò7F6‚âV×VÆFVBÖW6‚G&rf÷"&F6†VB2×†6R&ö6W76–æröà¢òòò¶†÷7DÆ—7C£¦fÇW6…öÖW6…öV×VÒâWFöÖF–6ÆÇ’fÇW6†W2f—'7B–bF†R6Æ÷@¢òòòv÷VÆB6öÆÆ–FR÷"F†R&F6‚&V6†VB$”äv—FV×2à¢V"†7&FR’fâÖW6…öV×U÷W6‚‚g6VÆbÂ×WB—FVÓ¢7&FS£¦ÖW6…öV×S£¥VæF–ætÖW6„G&r’°¢ÆWB&—BÒScBÃÂ—FVÒç6Æ÷Eö–æFWƒ°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–b†BæÖW6…öV×Uö&F6…öÖ6²b&—B’ÒÇÂBæÖW6…öV×Uö&F6‚æÆVâ‚’ãÒ7&FS£¦ÖW6…öV×S£¦&F6…öÆ–Ö—B‚’°¢ÆWB×WB—FV×2Ò7FC£¦ÖVÓ£§F¶R‚f×WBBæÖW6…öV×Uö&F6‚“°¢ÆWB×WBF–ÂÒ7FC£¦ÖVÓ£§F¶R‚f×WBBæÖW6…öV×UööÕ÷F–Â“°¢BæÖW6…öV×Uö&F6…öÖ6²Ò°¢G&÷†B“°¢–b—FV×2æ—5öV×G’‚’ÇÂF–Âæ—5öV×G’‚’°¢6VÆbçG&6Uö6Æ÷6R‡ÇÂf÷&ÖB‚&ÖW6‚&F6‚fÇW6ƒ×·Ò—FV×3×·ÒF–Ã×·Ò"Â6VÆbæÖW6…öV×UöfÇW6…övVâ‚’Â—FV×2æÆVâ‚’ÂF–ÂæÆVâ‚’’“°¢7&FS£¦ÖW6…öV×S£¦fÇW6…ö&F6‚‡6VÆbÂf—FV×2ÂgF–Â“°¢6VÆbæÖW6…öV×UöfÇW6…övVâæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢—FV×2æ6ÆV"‚“°¢F–Âæ6ÆV"‚“°¢BÒ6VÆbæFVfW'&VB‚“°¢–bBæÖW6…öV×Uö&F6‚æ—5öV×G’‚’bbBæÖW6…öV×Uö&F6‚æ66—G’‚’Â—FV×2æ66—G’‚’°¢BæÖW6…öV×Uö&F6‚Ò—FV×3°¢Ð¢–bBæÖW6…öV×UööÕ÷F–Âæ—5öV×G’‚’bbBæÖW6…öV×UööÕ÷F–Âæ66—G’‚’ÂF–Âæ66—G’‚’°¢BæÖW6…öV×UööÕ÷F–ÂÒF–Ã°¢Ð¢Ð¢–bBæÖW6…öV×UööÕ÷F–Âæ—5öV×G’‚’°¢—FVÒç&UööÒÒ7FC£¦ÖVÓ£§F¶R‚f×WBBæÖW6…öV×UööÕ÷F–Â“°¢Ð¢BæÖW6…öV×Uö&F6…öÖ6²ÃÒ&—C°¢BæÖW6…öV×Uö&F6‚çW6‚†—FVÒ“°¢6VÆbæÖW6…öV×Uö†öÆF–ærç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢G&÷†B“°¢–b7&FS£¦ÖW6…öV×S£¦&F6…öVæ&ÆVB‚’°¢6VÆbæfÇW6…öÖW6…öV×R‚“°¢Ð¢Ð ¢òòòçVÖ&W"öbF–ÖW2¶†÷7DÆ—7C£¦fÇW6…öÖW6…öV×VÒ†2VÖ—GFVB6öÖÖæG2–çFð¢òòòF†—2Æ—7B6òG&s£¥7FFV6â–çfÆ–FFR66†VB&ö÷Bõ4ò÷F÷öÆöw’7FFRà¢V"†7&FR’fâÖW6…öV×UöfÇW6…övVâ‚g6VÆb’ÓâS3"°¢6VÆbæÖW6…öV×UöfÇW6…övVâæÆöB„÷&FW&–æs£¥&VÆ†VB¢Ð ¢òòòfÇW6†W2ç’VWVVBV×VÆFVBÖW6‚G&w2–çFò6VÆbæÆ—7F–â2uR†6W2à¢V"†7&FR’fâfÇW6…öÖW6…öV×R‚g6VÆb’°¢–b6VÆbæÖW6…öV×Uö†öÆF–ærç7v†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB’°¢&WGW&ã°¢Ð¢ÆWB†×WB—FV×2Â×WBF–Â’Ò°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢BæÖW6…öV×Uö&F6…öÖ6²Ò°¢€¢7FC£¦ÖVÓ£§F¶R‚f×WBBæÖW6…öV×Uö&F6‚’À¢7FC£¦ÖVÓ£§F¶R‚f×WBBæÖW6…öV×UööÕ÷F–Â’À¢¢Ó°¢–b—FV×2æ—5öV×G’‚’ÇÂF–Âæ—5öV×G’‚’°¢6VÆbçG&6Uö6Æ÷6R‡ÇÂf÷&ÖB‚&ÖW6‚&F6‚fÇW6ƒ×·Ò—FV×3×·ÒF–Ã×·Ò"Â6VÆbæÖW6…öV×UöfÇW6…övVâ‚’Â—FV×2æÆVâ‚’ÂF–ÂæÆVâ‚’’“°¢7&FS£¦ÖW6…öV×S£¦fÇW6…ö&F6‚‡6VÆbÂf—FV×2ÂgF–Â“°¢6VÆbæÖW6…öV×UöfÇW6…övVâæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢—FV×2æ6ÆV"‚“°¢F–Âæ6ÆV"‚“°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–bBæÖW6…öV×Uö&F6‚æ—5öV×G’‚’bbBæÖW6…öV×Uö&F6‚æ66—G’‚’Â—FV×2æ66—G’‚’°¢BæÖW6…öV×Uö&F6‚Ò—FV×3°¢Ð¢–bBæÖW6…öV×UööÕ÷F–Âæ—5öV×G’‚’bbBæÖW6…öV×UööÕ÷F–Âæ66—G’‚’ÂF–Âæ66—G’‚’°¢BæÖW6…öV×UööÕ÷F–ÂÒF–Ã°¢Ð¢Ð ¢V"†7&FR’fâÖ&–VçE÷W6VB‚g6VÆb’°¢6VÆbæÖ&–VçE÷W6VBç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòò&WGW&ç2F†R7W'&VçBC4C"7FFRöbÖW6…öV×V6Æ÷B–G†w2÷WGWF ¢òòò'VffW"öâF†—2Æ—7B†4ôÔÔôæöâf—'7BW6RÂVÇ6Räôåõ•„TÅõ4„DU%õ$U4õU$4V¢òòòæBÖ&·2—B2äôåõ•„TÅõ4„DU%õ$U4õU$4Và¢V"†7&FR’fâÖW6…öV×U÷F¶Uö÷WGWB‚g6VÆbÂ–Gƒ¢W6—¦R’ÓâC4C%õ$U4õU$4Uõ5DDU2°¢6VÆbæÖW6…öV×U÷W6VBç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢ÆWB&—BÒScBÃÂ–Gƒ°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–b†BæÖW6…öV×Uö÷WE÷7'bb&—B’Ò°¢C4C%õ$U4õU$4Uõ5DDUôäôåõ•„TÅõ4„DU%õ$U4õU$4P¢ÒVÇ6R°¢BæÖW6…öV×Uö÷WE÷7'bÃÒ&—C°¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôà¢Ð¢Ð ¢òòò&WGW&ç2F†R7W'&VçBC4C"7FFRöbÖW6…öV×V6Æ÷B–G†w2–æF—&V7F ¢òòò'VffW"öâF†—2Æ—7B†4ôÔÔôæöâf—'7BW6RÂVÇ6R”äD•$T5Eô$uTÔTåF¢òòòæBÖ&·2—B2”äD•$T5Eô$uTÔTåFà¢V"†7&FR’fâÖW6…öV×U÷F¶Uö–æF—&V7B‚g6VÆbÂ–Gƒ¢W6—¦R’ÓâC4C%õ$U4õU$4Uõ5DDU2°¢ÆWB&—BÒScBÃÂ–Gƒ°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–b†BæÖW6…öV×Uö–æEö&rb&—B’Ò°¢C4C%õ$U4õU$4Uõ5DDUô”äD•$T5Eô$uTÔTå@¢ÒVÇ6R°¢BæÖW6…öV×Uö–æEö&rÃÒ&—C°¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôà¢Ð¢Ð ¢òòò&WGW&ç2F†R7W'&VçBC4C"7FFRöbÖW6…öV×V6Æ÷B–G†w26Æ÷EöÖ ¢òòò'VffW"öâF†—2Æ—7B†4ôÔÔôæöâf—'7BW6RÂVÇ6Räôåõ•„TÅõ4„DU%õ$U4õU$4V¢òòòæBÖ&·2—B2äôåõ•„TÅõ4„DU%õ$U4õU$4Và¢V"†7&FR’fâÖW6…öV×U÷F¶U÷6Æ÷EöÖ‚g6VÆbÂ–Gƒ¢W6—¦R’ÓâC4C%õ$U4õU$4Uõ5DDU2°¢ÆWB&—BÒScBÃÂ–Gƒ°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–b†BæÖW6…öV×UöÖ÷7'bb&—B’Ò°¢C4C%õ$U4õU$4Uõ5DDUôäôåõ•„TÅõ4„DU%õ$U4õU$4P¢ÒVÇ6R°¢BæÖW6…öV×UöÖ÷7'bÃÒ&—C°¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôà¢Ð¢Ð ¢òòò&WGW&ç2F†R7W'&VçBC4C"7FFRöbÖW6…öV×V6Æ÷B–G†w26ö×7F ¢òòò'VffW"öâF†—2Æ—7B†4ôÔÔôæöâf—'7BW6RÂVÇ6R”äDU…ô%TddU"Â”äD•$T5Eô$uTÔTåF¢òòòæBÖ&·2—B2”äDU…ô%TddU"Â”äD•$T5Eô$uTÔTåFà¢V"†7&FR’fâÖW6…öV×U÷F¶Uö6ö×7B‚g6VÆbÂ–Gƒ¢W6—¦R’ÓâC4C%õ$U4õU$4Uõ5DDU2°¢ÆWB&—BÒScBÃÂ–Gƒ°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–b†BæÖW6…öV×Uö6ö×7E÷&VBb&—B’Ò°¢C4C%õ$U4õU$4Uõ5DDUô”äDU…ô%TddU"ÂC4C%õ$U4õU$4Uõ5DDUô”äD•$T5Eô$uTÔTå@¢ÒVÇ6R°¢BæÖW6…öV×Uö6ö×7E÷&VBÃÒ&—C°¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôà¢Ð¢Ð ¢òòòG&ç6—F–öç2ÆÂÖW6…öV×V'VffW'2F÷V6†VB'’F†—2&V6÷&F–ær&6²Fð¢òòò4ôÔÔôæ–â6–ævÆR&F6†VB&W6÷W&6T&'&–W&6ÆÂBÆ—7B6Æ÷6Rà¢fâÖW6…öV×Uö6öÖÖöâ‚g6VÆb’°¢ÆWB†÷WEöÖ6²Â–æEöÖ6²ÂÖöÖ6²Â6ö×7EöÖ6²’Ò°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢ÆWBÖ6·2Ò€¢BæÖW6…öV×Uö÷WE÷7'bÀ¢BæÖW6…öV×Uö–æEö&rÀ¢BæÖW6…öV×UöÖ÷7'bÀ¢BæÖW6…öV×Uö6ö×7E÷&VBÀ¢“°¢BæÖW6…öV×Uö÷WE÷7'bÒ°¢BæÖW6…öV×Uö–æEö&rÒ°¢BæÖW6…öV×UöÖ÷7'bÒ°¢BæÖW6…öV×Uö6ö×7E÷&VBÒ°¢Ö6·0¢Ó°¢–b†÷WEöÖ6²Â–æEöÖ6²ÂÖöÖ6²Â6ö×7EöÖ6²’ÓÒ°¢&WGW&ã°¢Ð¢ÆWB6öÖR†'Vg2’Ò7&FS£¦ÖW6…öV×S£¦'VffW'2‚’VÇ6R°¢&WGW&ã°¢Ó°¢ÆWB×WB&'&–W'2ÒfV3£¦æWr‚“°¢f÷"’–ââæ'Vg2ç6Æ÷Eö6÷VçB‚’°¢ÆWB&—BÒScBÃÂ“°¢ÆWB6Æ÷BÒ'Vg2ç6Æ÷B†’“°¢–b†÷WEöÖ6²b&—B’Ò°¢&'&–W'2çW6‚‚€¢g6Æ÷Bæ÷WGWBÀ¢C4C%õ$U4õU$4Uõ5DDUôäôåõ•„TÅõ4„DU%õ$U4õU$4RÀ¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢’“°¢Ð¢–b†–æEöÖ6²b&—B’Ò°¢&'&–W'2çW6‚‚€¢g6Æ÷Bæ–æF—&V7BÀ¢C4C%õ$U4õU$4Uõ5DDUô”äD•$T5Eô$uTÔTåBÀ¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢’“°¢Ð¢–b†ÖöÖ6²b&—B’Ò°¢&'&–W'2çW6‚‚€¢g6Æ÷Bç6Æ÷EöÖÀ¢C4C%õ$U4õU$4Uõ5DDUôäôåõ•„TÅõ4„DU%õ$U4õU$4RÀ¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢’“°¢Ð¢–b†6ö×7EöÖ6²b&—B’Ò°¢&'&–W'2çW6‚‚€¢g6Æ÷Bæ6ö×7BÀ¢C4C%õ$U4õU$4Uõ5DDUô”äDU…ô%TddU"ÂC4C%õ$U4õU$4Uõ5DDUô”äD•$T5Eô$uTÔTåBÀ¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢’“°¢Ð¢Ð¢7&FS£¦ÖW6…öV×S£§G&ç6—F–öç2‚g6VÆbæÆ—7BÂf&'&–W'2“°¢Ð ¢òòò÷Vç2F†RÆ—7Bf÷"&V6÷&F–æröâöæRöbF†—2F‡&VBw2ÆÆö6F÷'2À¢òòòv—F‚æ÷F†–æröb—G2Æ7B&V6÷&F–ær¶WBâöæÇ’gFW"F†RÆ—7Bw2Æ7@¢òòò7V&Ö—76–öâf–æ—6†VB††÷7BÆ—7B—27V&Ö—GFVBv–âöæÇ’gFW ¢òòòF†B’ÂæBv—F‚F†RÆ—7B6Æ÷6VBà¢V"†7&FR’fâ&W6WB‚g6VÆb’°¢6VÆbçv—Eö6Æ÷6R‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢6VÆbåöÆ—fRçW6VB‚“°¢–b7&FS£§W&eöfÆw3£¦÷EöÆ—7E÷&WW6R‚’ÇÂ6VÆbæF—'G’æÆöB„÷&FW&–æs£¥&VÆ†VB’°¢6VÆbæ6ÆV"‚“°¢Ð¢6VÆbæ÷Vâ‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¥&W6WDç2Â7F'FVBæVÆ6VB‚’æ5öææ÷2‚’2ScB“°¢Ð ¢òòò¶†÷7DÆ—7C£§&W6WFÒf÷"Æ—7Bv—fVâ&6²…¶†÷7DÆ—7C£§&VÆV6VÒ’÷ ¢òòòv—F‚æ÷F†–ær&V6÷&FVB6–æ6S¢—B—2÷VæVBÂæB†öÆG2æ÷F†–æröbv†@¢òòò—B†VÆB&Vf÷&Rà¢V"†7&FR’fâ÷Vâ‚g6VÆb’°¢6VÆbçv—Eö6Æ÷6R‚“°¢–bÆWBW'"†R’Ò6VÆbæ÷Vå÷6–FR„ÄT4UôÄ•5BÂg6VÆbæÆ—7B’°¢f–Â†f÷&ÖEö&w2‚&†÷7B6öÖÖæBÆ—7BF–Bæ÷B&W6WB‡¶WÒ’"’“°¢Ð¢Ð ¢òòòöæ6RF†RÆ—7Bw2Æ7B7V&Ö—76–öâf–æ—6†VBÂv—F‚F†RÆ—7B6Æ÷6VC¢v†@¢òòò—B¶WBf÷"—G26öÖÖæG2vöW2Â2B¶†÷7DÆ—7C£§&W6WFÒÂæB—G0¢òòò&V6÷&F–ærÂ—G2&VÇVFRw2æB—G2Æ—7B&V†–æBw2v—fRF†V— ¢òòòÆÆö6F÷'2&6²â—B7F—26Æ÷6VBæB†öÆG2æ÷F†–ærFò'Và¢òòò…¶†÷7DÆ—7C£§&VÆV6VFÒ’VçF–Â—B—2÷VæVBv–âà¢V"†7&FR’fâ&VÆV6R‚g6VÆb’°¢6VÆbæ6ÆV"‚“°¢§6VÆbæÆV6W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’Ò´æöæRÂæöæRÂæöæUÓ°¢Ð ¢òòòv†WF†W"F†RÆ—7Bv2v—fVâ&6²…¶†÷7DÆ—7C£§&VÆV6VÒ’æBæ÷@¢òòò÷VæVB6–æ6S¢—B†öÆG2æ÷F†–ærÂæB—G2ÆÆö6F÷"Ö’†fR&VVà¢òòò&W6WBÂ6ò—B—2æ÷BFò&R'Vâà¢V"†7&FR’fâ&VÆV6VB‚g6VÆb’Óâ&ööÂ°¢6VÆbæÆV6W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’•´ÄT4UôÄ•5EÒæ—5öæöæR‚¢Ð ¢òòò÷Vç2Æ—7F‡F†—2Æ—7BÂ—G2&VÇVFR÷"—G2Æ—7B&V†–æC¢6–FVÂ¢òòòÆ6R–â¶†÷7DÆ—7C£¦ÆV6W6Ò’öâöæRöbF†—2F‡&VBw2ÆÆö6F÷'3°¢òòòF†R6–FRw2Æ7B&V6÷&F–ærv—fW2—G2ÆÆö6F÷"&6²f—'7BâöæÇ’öæ6P¢òòòF†R6–FRw2Æ7B7V&Ö—76–öâ†2f–æ—6†VBà¢fâ÷Vå÷6–FR‚g6VÆbÂ6–FS¢W6—¦RÂÆ—7C¢d”C4C$w&†–746öÖÖæDÆ—7B’Óâv–æF÷w3£¦6÷&S£¥&W7VÇCÂ‚“â°¢ÆWB×WBÆV6W2Ò6VÆbæÆV6W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆV6W5·6–FUÒÒæöæS°¢ÆWBÆV6RÒ7&FS£§7V&Ö—G¦öæW3£¦†÷7B‡ÇÂ7&FS£¦ÆÆö6F÷'3£¦÷Vâ†7&FS£¦ÆÆö6F÷'3£¤D•$T5BÂÆ—7B’“ó°¢ÆV6W5·6–FUÒÒ6öÖR†ÆV6R“°¢–b6–FRÓÒÄT4UôÄ•5B°¢6VÆbæF—'G’ç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢ö²‚‚’¢Ð ¢òòòF†R6–FR6–FVv26Æ÷6VB…¶†÷7DÆ—7C£¦÷Vå÷6–FVÒ’à¢fâ6Æ÷6VE÷6–FR‚g6VÆbÂ6–FS¢W6—¦R’°¢–bÆWB6öÖR†ÆV6R’Òg6VÆbæÆV6W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’•·6–FUÒ°¢ÆV6Ræ6Æ÷6VB‚“°¢Ð¢Ð ¢òòòv†BF†RÆ—7B¶WBf÷"—G2Æ7B&V6÷&F–ærvöW2âöæÇ’gFW"F†P¢òòòÆ—7Bw2Æ7B7V&Ö—76–öâf–æ—6†VBà¢fâ6ÆV"‚g6VÆb’°¢6VÆbçv—Eö6Æ÷6R‚“°¢6VÆbåöÆ—fRçW6VB‚“°¢6VÆbæ–Bç7F÷&R†g&W6…ö–B‚’Â÷&FW&–æs£¥&VÆ†VB“°¢6VÆbæÖW6…öV×Uö†öÆF–ærç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbæÖW6…öV×U÷W6VBç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbæÖ&–VçE÷W6VBç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbæÖW6…öV×UöfÇW6…övVâç7F÷&RƒÂ÷&FW&–æs£¥&VÆ†VB“°¢°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢FVfW'&VBæ6ÆV"‚“°¢FVfW'&VBæÖW6…öV×Uö&F6‚æ6ÆV"‚“°¢FVfW'&VBæÖW6…öV×Uö&F6…öÖ6²Ò°¢FVfW'&VBæÖW6…öV×UööÕ÷F–Âæ6ÆV"‚“°¢FVfW'&VBæÖW6…öV×Uö÷WE÷7'bÒ°¢FVfW'&VBæÖW6…öV×Uö–æEö&rÒ°¢FVfW'&VBæÖW6…öV×UöÖ÷7'bÒ°¢FVfW'&VBæÖW6…öV×Uö6ö×7E÷&VBÒ°¢f÷"†VÆB–âg6VÆbæ†VÆEöÆFVÇ’°¢†VÆBç7F÷&RƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§FW†ÆWfVÇ3£§&W6WB‡7FC£§G#£¦g&öÕ÷&Vb‡6VÆb’2W6—¦R“°¢7&FS£§VW'“£§&W6WB‡6VÆb“°¢6VÆbç¦öæW2ç&W6WB‚“°¢6VÆbææÖVBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢6VÆbæVçG&–W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢6VÆbæv’æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢6VÆbæ†5öv’ç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbæ†5ö&'&–W"ç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbæF—'G’ç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbçGv–ç2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢6VÆbç75÷7FFRç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbç—VÆ–æW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢6VÆbæ6&E÷&VG2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢–b7&FS£¦&'&–W'3£¦ÆVv7“£¦Væ&ÆVB‚’°¢6VÆbæÆVv7•ö'VffW'2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢Ð¢6VÆbç&WVBç7F÷&RƒÂ÷&FW&–æs£¥&VÆ†VB“°¢6VÆbæ‡VFÆW72ç7F÷&RƒÂ÷&FW&–æs£¥&VÆ†VB“°¢–bÆWB6öÖR†2’Ò6VÆbæ6&Eö6öç7FçG2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ5ö×WB‚’°¢òòWfW'’7V&Ö—76–öâöbF†RÆ—7B†2'Vã¢F†R'VffW"—2g&VRÂæ@¢òò–âF†R6öÖÖöâ7FFRv–âà¢†2ãÂ2ã"’ÒƒÂfÇ6R“°¢Ð¢6VÆbææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢§6VÆbæ6Æ÷6U÷G&6RæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’ÒFVfVÇC£¦FVfVÇB‚“°¢6VÆbç—…öFWF‚ç7F÷&RƒÂ÷&FW&–æs£¥&VÆ†VB“°¢°¢ÆWB×WB67&F6‚Ò6VÆbç67&F6‚æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢‡67&F6‚æ7W'&VçBÂ67&F6‚çW6VB’ÒƒÂ“°¢òòWfW'’7V&Ö—76–öâöbF†RÆ—7B†2'Vã¢æ÷F†–ær&VG2—G0¢òò67&F6‚ÖVÖ÷'’ç’Ö÷&RÂæBF†RæW‡BÆ—7BFò6²F¶W2—Bà¢v—fUö6‡Væ·2‡7FC£¦ÖVÓ£§F¶R‚f×WB67&F6‚æ6‡Væ·2’“°¢Ð¢Ð ¢òòò6öÖÖæBöbF†RF—FÆRw2&÷WBFò&R&V6÷&FVBW6W2F—FÆRFW‡GW&P¢òòò&W6÷W&6VÂ†÷7B6÷’6÷–Â–âv’F†BæVVG2ÆVv7’7FFP¢òòòvçFVF†F&vWBÂFWF‚F&vWB&VB÷"w&—GFVâÂ6†FW"w2&V@¢òòò÷"Væ÷&FW&VB66W72Â6÷’w2÷"&W6öÇfRw26–FR’âF†RÆ—7B&V6÷&G0¢òòòæòÆ–÷WB6†ævRf÷"—C¢F†RF—FÆRw2&'&–W'2†fRF†RFW‡GW&R–â¢òòòÆ–÷WBF†B†öÆG2F†RW6R†7&FS£¦&'&–W'6²F–væ÷7F–726÷VçB¢òòòW6RF†W’Fòæ÷BÂ7&FS£¦&'&–W'3£§W6VF’âæ÷FVC¢F†BF†RÆ—7@¢òòòæÖW2F†RFW‡GW&RæBv†WF†W"—Bw&—FW2—B…¶F÷V6†Ò’ÂæBw&—FP¢òòòf÷"F†R6÷’&6²†7&FS£¦6÷–&6¶’âFW‡GW&RöbF†RÆ–W"w2÷và¢òòò†âö&¦V7BBÆöFVB†æFÆR’—2Ö÷fVBf÷"F†RW6P¢òòò…¶†÷7DÆ—7C£¦÷vå÷W6VÒ’à¢òòð¢òòòv†WF†W"F†RW6R—2æ÷F†W"F†âF†RÆ—7Bw2Æ7BöbF†RFW‡GW&S¢¢òòòw&—FRgFW"&VB÷"æ÷F†W"w&—FRÂ&VBgFW"w&—FRÂ÷"F†P¢òòòf—'7B…¶æÖVC£¦Æ7FÒ’à¢5¶6fuöGG"†fVGW&RÒ&F–væ÷7F–72"ÂG&6µö6ÆÆW"•Ð¢V"†7&FR’fâW6W2‚g6VÆbÂ&W6÷W&6S¢7&FS£¦ö&¦V7C£¥F†—2Â6÷“¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SâÂvçFVC¢S3"’Óâ&ööÂ°¢ÆWBÆVvÂÒÆVvÅöf÷"†6÷’æfÆw2‚’ÂvçFVB“°¢–b6÷’ç&W7B‚’æ—5÷6öÖR‚’°¢6VÆbæ÷vå÷W6R†6÷’ÂvçFVB“°¢Ð¢–b7&FS£¦6÷–&6³£§w&—FW2†ÆVvÂ’°¢6VÆbæFVfW'&VB‚’çw&÷FRæVçG'’‡&W6÷W&6R2W6—¦R’æ÷%ö–ç6W'E÷v—F‚‡ÇÂ6÷’æ6ÆöæR‚’“°¢òòF–væ÷7F–73¢uRw&—FW"öbFW‡GW&Rv†÷6RÆö6²w&—FW2vð¢òò–çFò—G2†÷7B6÷’†7&FS£§FW†WfVçG6Æö6µ÷w&—GFVæ’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢6÷’ææ÷FUöÆ—7E÷w&—FR‚“°¢Ð¢òò„'’v†BF†RF—FÆR6·3¢Væ÷&FW&VB66W72FòFWF‚FW‡GW&RÀ¢òòv†–6‚—G2†÷7B6÷’w2fÆw2Fòæ÷BÆÆ÷rÂw&—FW2—G2Gv–ââ¢ÆWBw&—FRÒvçFVBbu$•DUõ5DDU2Ò°¢ÆWB6Æ72ÒW6Uö6Æ72‡vçFVB“°¢ÆWB†&Vf÷&RÂöæWr’Ò°¢ÆWB×WBæÖVBÒ6VÆbææÖVBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWBâÒæÖVBæVçG'’‡7FC£§7–æ3£¤&3£¦5÷G"†6÷’’2W6—¦R’æ÷%ö–ç6W'E÷v—F‚‡ÇÂæÖVC£¦öb†6÷’’“°¢ÆWB&Vf÷&RÒ7FC£¦ÖVÓ£§&WÆ6R‚f×WBâæÆ7BÂ6Æ72“°¢–b&Vf÷&RÒ6Æ72°¢âç6VVâÒ°¢Ð¢ÆWBæWrÒâç6VVâbvçFVBÒvçFVBÇÂvçFVBÓÒbb&Vf÷&RÒ6Æ73°¢âç6VVâÃÒvçFVC°¢âçw&—FRÃÒw&—FS°¢†&Vf÷&RÂæWr¢Ó°¢òòF–væ÷7F–73¢v†BF†RF—FÆRw2&'&–W'26’öbF†RFW‡GW&Rv†W&P¢òòF†RW6R7FæG2â…Væ÷&FW&VB66W726¶VBöbFWF‚FW‡GW&R—0¢òò—G2Gv–âw3¢F†RF—FÆR†2F†RFW‡GW&R–âF†BÆ–÷WBÆÂF†P¢òò6ÖRâ¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–böæWrbb6÷’ç&W7B‚’æ—5öæöæR‚’°¢6öç7BTäõ$DU$TEô44U53¢S3"Òƒƒ°¢ÆWBæVVFVBÒ–bvçFVBÓÒTäõ$DU$TEô44U52²vçFVBÒVÇ6R²ÆVvÂÓ°¢7&FS£¦&'&–W'3£§W6VB‡6VÆbÂ&W6÷W&6R2W6—¦RÂæVVFVBÂ7FC£§æ–3£¤Æö6F–öã£¦6ÆÆW"‚’“°¢Ð¢–b&Vf÷&RÓÒ6Æ72°¢&WGW&âfÇ6S°¢Ð¢6VÆbçW6W5ö6†ævVBæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢òò„FW‡GW&RF†RÆ—7BæÖW2f—'7B†2æòG&röbF†RÆ—7BF†@¢òòÖFR—B&VF&ÆRâ¢–bw&—FRbb&Vf÷&RÒ°¢6VÆbçFW‡GW&U÷w&—FW2æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢G'VP¢Ð ¢òòò†÷rögFVâFW‡GW&RF†RÆ—7BæÖW2vVçBg&öÒæ÷F†W"W6RFòöæP¢òòòF†Bw&—FW2—B†F&vWBÂVæ÷&FW&VB66W72Â6÷’÷"&W6öÇfP¢òòòFW7F–æF–öâÂ6ÆV"“¢v†–ÆR—BæB¶†÷7DÆ—7C£¦–FÒ7FæBÂv†B¢òòòG&rF–BFòÖ¶RFW‡GW&R&VF&ÆRf÷"—G26†FW'27F–ÆÂ†öÆG0¢òòò†7&FS£¦G&vw26VVæ’à¢V"†7&FR’fâFW‡GW&U÷w&—FW2‚g6VÆb’ÓâScB°¢6VÆbçFW‡GW&U÷w&—FW2æÆöB„÷&FW&–æs£¥&VÆ†VB¢Ð ¢òòòF†RÆ—7Bw2Æ7BW6Röb6÷–…¶†÷7DÆ—7C£§W6W6Ò’Â–b—B†2öæS ¢òòòf÷"F†RF–væ÷7F–72F†B&VBFW‡GW&R–ç6–FRF†RÆ—7Bà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâÆ7E÷W6R‚g6VÆbÂ6÷“¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&Sâ’Óâ÷F–öãÇS3#â°¢ÆWBæÖVBÒ6VÆbææÖVBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢æÖVBævWB‚b‡7FC£§7–æ3£¤&3£¦5÷G"†6÷’’2W6—¦R’’æÖ‡ÆçÂâæÆ7B’æf–ÇFW"‡ÂfÆ7GÂÆ7BÒ¢Ð ¢òòòF†RÆ—7Bw2çVÖ&W"æB†÷rögFVâF†RÆ7BW6RöbFW‡GW&R—BæÖW0¢òòò6†ævVB6–æ6S¢v†–ÆRF†R¶W’—2F†R6ÖRÂF†RÆ7BW6Ræ÷FVBö`¢òòòWfW'’FW‡GW&R—2F†RöæRæ÷FVBv†VâF†R¶W’v2&VBà¢V"†7&FR’fâW6W5ö¶W’‚g6VÆb’Óâ‡ScBÂScB’°¢‡6VÆbæ–B‚’Â6VÆbçW6W5ö6†ævVBæÆöB„÷&FW&–æs£¥&VÆ†VB’¢Ð ¢òòò&'&–W"öbF†RF—FÆRw2§W7B&VBf÷"F†—2Æ—7BÆVfW2F†P¢òòò7V'&W6÷W&6W27V&öb†÷7BFW‡GW&R6÷––â†÷7BÆ–÷WBÆ–÷WF ¢òòò†7&FS£¦&'&–W'6F—FÆUöw&÷W6“²w&—GFVæ¢F†RF—FÆRw&—FW0¢òòòF†RFW‡GW&R–âF†RÆ–÷WBF†RVçG'’vöW2Fòâ¶WBf÷"F†RÆ—7Bw0¢òòò7V&Ö—76–öâ…¶†÷7DÆ—7C£¦Æ–÷WG5÷7V&Ö—GFVFÒ“²F†RÆ—7BæÖW2F†P¢òòòFW‡GW&Rf÷"F†R÷&FW"&WGvVVâF†R†÷7BVWVW2…¶F÷V6†Ò’Â0¢òòòw&—GFVâv†W&RF†RVçG'’6—26òà¢V"†7&FR’fâ7FFVB‚g6VÆbÂ6÷“¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SâÂ7V#¢·S3#²eÒÂÆ–÷WC¢S3"Âw&—GFVã¢&ööÂ’°¢°¢ÆWB×WBæÖVBÒ6VÆbææÖVBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢æÖVBæVçG'’‡7FC£§7–æ3£¤&3£¦5÷G"†6÷’’2W6—¦R’æ÷%ö–ç6W'E÷v—F‚‡ÇÂæÖVC£¦öb†6÷’’’çw&—FRÃÒw&—GFVã°¢Ð¢6VÆbæVçG&–W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çW6‚‚†6÷’æ6ÆöæR‚’Â7V"ÂÆ–÷WB’“°¢Ð ¢òòòF†RÆ—7B—27V&Ö—GFVBÂ–âF†RF—FÆRw2÷&FW#¢—G2FW‡GW&W2&R–à¢òòòF†RÆ–÷WG2—G2&'&–W'2ÆVfRF†VÒ–à¢òòò†7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&S£§7FFVF’à¢fâÆ–÷WG5÷7V&Ö—GFVB‚g6VÆb’°¢f÷"†6÷’Â7V"ÂÆ–÷WB’–â6VÆbæVçG&–W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—FW"‚’°¢6÷’ç7FFVB‚§7V"Â¦Æ–÷WB“°¢Ð¢Ð ¢òòòF†R†÷7BÆ–÷WB6÷–—2–âBF†—2ö–çBöbF†RÆ—7Bw2&V6÷&F–æs ¢òòòF†RÆ–÷WG2F†RÆ—7G27V&Ö—GFVB6òf"ÆVgB—B–à¢òòò…¶7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&S£¦Æ–÷WG6Ò’v—F‚F†—2Æ—7Bw2÷và¢òòò&'&–W"VçG&–W2öb—BÆ–VB–â÷&FW"âöæÇ’FW‡GW&RöböæP¢òòò7V'&W6÷W&6R†&W6VçFVBg&ÖRw2“¢æöæVf÷"ç’÷F†W"à¢V"†7&FR’fâÆ–÷WEöæ÷r‚g6VÆbÂ6÷“¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&Sâ’Óâ÷F–öãÇS3#â°¢–b6÷’ç6†R‚’Ò³ÂÂÒ°¢&WGW&âæöæS°¢Ð¢6VÆbæÆ–÷WEööeöæ÷r†6÷’Â¢Ð ¢òòòF†R†÷7BÆ–÷WBöbfÆGFVæVB7V'&W6÷W&6R7V'&W6÷W&6Vöb6÷–@¢òòòF†—2ö–çBöbF†RÆ—7Bw2&V6÷&F–æs¢F†R7V&Ö—GFVBÆ–÷WBv—F‚F†—0¢òòòÆ—7Bw2÷vâ&'&–W"VçG&–W26÷fW&–ær7V'&W6÷W&6VÆ–VB–â÷&FW"à¢V"†7&FR’fâÆ–÷WEööeöæ÷r€¢g6VÆbÀ¢6÷“¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SâÀ¢7V'&W6÷W&6S¢S3"À¢’Óâ÷F–öãÇS3#â°¢ÆWB–æ—F–ÂÒ6÷’æÆ–÷WEööb‡7V'&W6÷W&6R“ó°¢ÆWB6†RÒ6÷’ç6†R‚“°¢ÆWBVçG&–W2Ò6VÆbæVçG&–W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWB&VÆWfçBÒVçG&–W2æ—FW"‚’æf–ÇFW%öÖ‡Â††VÆBÂ7V"Â7FFVB—Â°¢7FC£§7–æ3£¤&3£§G%öW††VÆBÂ6÷’’çF†Vå÷6öÖR‚‚§7V"Â§7FFVB’¢Ò“°¢7&FS£¦&'&–W'3£§&W6öÇfU÷7V'&W6÷W&6UöÆ–÷WB‡6†RÂ–æ—F–ÂÂ&VÆWfçBÂ7V'&W6÷W&6R¢Ð ¢òòòFW‡GW&RöbF†RÆ–W"w2÷vâ†7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&S£§&W7F¢òòò—2&÷WBFò&RW6VB–âF†—2Æ—7B–âv’F†BæVVG2ÆVv7’7FFP¢òòòvçFVF¢Ö÷fVBF†W&Rg&öÒF†R7FFRF†RÆ—7B†2—B–âÂ—G2&W7F–æp¢òòò7FFRv†W&RF†B†öÆG2F†RW6Râ¶†÷7DÆ—7C£¦÷våö&6¶Ò'&–æw2—@¢òòò&6²&Vf÷&RF†RÆ—7B6Æ÷6W2Â6òWfW'’Æ—7Bf–æG2—B&W7F–ærà¢fâ÷vå÷W6R‚g6VÆbÂ6÷“¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SâÂvçFVC¢S3"’°¢ÆWB6öÖR‡&W7B’Ò6÷’ç&W7B‚’VÇ6R²&WGW&âÓ°¢ÆWBvçFVBÒÆVvÅöf÷"†6÷’æfÆw2‚’ÂvçFVB“°¢ÆWBFòÒ–bvçFVBb&W7BÓÒ²&W7BÒVÇ6R²vçFVBÓ°¢ÆWBg&öÒÒ°¢ÆWB×WBv’Ò6VÆbæv’æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWBBÒv’æ—FW"‚’ç÷6—F–öâ‡Â†2Âò—Â7FC£§7–æ3£¤&3£§G%öW†2Â6÷’’“°¢ÆWBg&öÒÒBæÖö÷"‡&W7BÂÆGÂv•¶EÒã“°¢ÖF6‚B°¢ò–bg&öÒÓÒFòÓâ&WGW&âÀ¢6öÖR†B’–bFòÓÒ&W7BÓâG&÷†v’ç7v÷&VÖ÷fR†B’’À¢6öÖR†B’Óâv•¶EÒãÒFòÀ¢æöæRÓâ°¢v’çW6‚‚†6÷’æ6ÆöæR‚’ÂFò’“°¢6VÆbæ†5öv’ç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢Ð¢g&öÐ¢Ó°¢ÆWB&'&–W"ÒG&ç6—F–öâ‚f6÷’çFW‡GW&RÂC4C%õ$U4õU$4Uõ5DDU2†g&öÒ2“3"’ÂC4C%õ$U4õU$4Uõ5DDU2‡Fò2“3"’“°¢òò4dUE“¢â÷VâÆ—7BæBÆ—fRFW‡GW&Rà¢Vç6fR²6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e¶&'&–W%Ò’Ó°¢Ð ¢òòò&Vf÷&RF†R6Æ÷6S¢WfW'’FW‡GW&RöbF†RÆ–W"w2÷vâF†RÆ—7B†2÷W@¢òòòöb—G2&W7F–ær7FFRvöW2&6²Fò—B…¶†÷7DÆ—7C£¦÷vå÷W6VÒ’à¢fâ÷våö&6²‚g6VÆb’°¢–b7&FS£§W&eöfÆw3£¦÷EöÆ—7E÷&WW6R‚’bb6VÆbæ†5öv’ç7v†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB’°¢&WGW&ã°¢Ð¢ÆWBv’Ò7FC£¦ÖVÓ£§F¶R‚f×WB§6VÆbæv’æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’“°¢ÆWB&'&–W'3¢fV3ÄC4C%õ$U4õU$4Uô$%$”U#âÒv¢æ—FW"‚¢æf–ÇFW%öÖ‡Â†6÷’Â7FFR—Â°¢ÆWB&W7BÒ6÷’ç&W7B‚“ó°¢6öÖR‡G&ç6—F–öâ‚f6÷’çFW‡GW&RÂC4C%õ$U4õU$4Uõ5DDU2‚§7FFR2“3"’ÂC4C%õ$U4õU$4Uõ5DDU2‡&W7B2“3"’’¢Ò¢æ6öÆÆV7B‚“°¢–b&'&–W'2æ—5öV×G’‚’°¢òò4dUE“¢â÷VâÆ—7BæBÆ—fRFW‡GW&W2†v–’à¢Vç6fR²6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚f&'&–W'2’Ó°¢Ð¢Ð ¢òòòF†RÆ—7Bw26öÖÖæG2æÖRF†RGv–âöbFWF‚FW‡GW&R†f–Wröb—BÀ¢òòò6÷’“¢†VÆBVçF–ÂF†RÆ—7B—2&W6WBÂv†FWfW"F†RF—FÆR&VÆV6W2à¢V"†7&FR’fâ†öÆG5÷Gv–â‚g6VÆbÂGv–ã¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¥Gv–ãâ’°¢6VÆbçGv–ç2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æVçG'’‡7FC£§7–æ3£¤&3£¦5÷G"‡Gv–â’2W6—¦R’æ÷%ö–ç6W'E÷v—F‚‡ÇÂGv–âæ6ÆöæR‚’“°¢Ð ¢òòò&V6÷&G2F†R6÷’öbF†R7V'&W6÷W&6W27V&öbFWF‚FW‡GW&RFWF† ¢òòò–çFò—G26öÆ÷W"Gv–â†6öÆ÷W&’÷"öbF†RGv–âw2–çFòF†RFWF€¢òòòFW‡GW&RÂF†RFWF‚FW‡GW&R–âF†R6öÖÖöâÆ–÷W@¢òòò†7&FS£¦&'&–W'6“²F†RGv–âg&öÒ—G2&W7F–ær7FFRæB&6²à¢òòòfÇ6RÂ6÷VçFVBæB6–Böæ6RÂf÷"&ævRöbFWF‚FW‡GW&Rv—F‚¢òòò7FVæ6–ÂÆæS¢—G2ÆæW2rGv–ç2&R6÷–VBv†öÆRà¢fâGv–åö6÷’€¢g6VÆbÀ¢FWFƒ¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SâÀ¢Gv–ã¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¥Gv–ãâÀ¢7V#¢·S3#²eÒÀ¢6öÆ÷W#¢&ööÂÀ¢’Óâ&ööÂ°¢6öç7BTäõ$DU$TEô44U53¢S3"Òƒƒ°¢6öç7B4õ•ôDU5C¢S3"ÒƒC°¢6öç7B4õ•õ4õU$4S¢S3"Òƒƒ°¢–bGv–âçF‡&÷Vv‚æ—5÷6öÖR‚’bb7V"Ò7&FS£¦&'&–W'3£¥t„ôÄR°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦&'&–W'3£§7FG3£¦FB†7&FS£¦&'&–W'3£§7FG3£¥Et”å5ôäõBÂ“°¢7FF–24”C¢7FC£§7–æ3£¤öæ6RÒ7FC£§7–æ3£¤öæ6S£¦æWr‚“°¢4”Bæ6ÆÅööæ6R‡ÇÂ°¢G&6–æs£§v&â€¢÷7V"À¢'F—FÆR&'&–W'3¢öæRF¶W2&ævRöbFWF‚FW‡GW&Rv—F‚7FVæ6–ÂÆæR–çFò÷"÷WBöbÀ¢Væ÷&FW&VB66W73²F†RÆæW2rGv–ç2&R6÷–VBv†öÆRÂæBF†—2öæR—2æ÷B‡6–Böæ6S²6÷VçFVB’ ¢“°¢Ò“°¢&WGW&âfÇ6S°¢Ð¢6VÆbæ†öÆG5÷Gv–â‡Gv–â“°¢–b6öÆ÷W"°¢ÆWB×WBæÖVBÒ6VÆbææÖVBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢æÖVBæVçG'’‡7FC£§7–æ3£¤&3£¦5÷G"†FWF‚’2W6—¦R’æ÷%ö–ç6W'E÷v—F‚‡ÇÂæÖVC£¦öb†FWF‚’’çw&—FRÒG'VS°¢Ð¢7&FS£¦6&G¦öæW3£¦÷vâ‡6VÆbÂ&Æ–W#¢FWF‚FW‡GW&W2æBF†V—"Gv–ç2"“°¢6VÆbæ÷vå÷W6R‚gGv–âæ6öÆ÷W"Â–b6öÆ÷W"²4õ•ôDU5BÒVÇ6R²4õ•õ4õU$4RÒ“°¢&V6÷&E÷Gv–åö6÷’‚g6VÆbæÆ—7BÂFWF‚ÂGv–âÂ7V"Â6öÆ÷W"“°¢6VÆbæ÷vå÷W6R‚gGv–âæ6öÆ÷W"ÂTäõ$DU$TEô44U52“°¢G'VP¢Ð ¢òòò&V†–æB&'&–W"öbF†RF—FÆRw2F†BF¶W2F†R7V'&W6÷W&6W27V& ¢òòòöbFWF‚FW‡GW&RFWF†–çFòTäõ$DU$TEô44U53¢—G2Gv–âÂv†–6‚F†P¢òòò6†FW'2w&—FRæB&VBg&öÒ†W&RÂ—2v—fVâv†BF†RFW‡GW&R†öÆG2à¢V"†7&FR’fâGv–åö–â€¢g6VÆbÀ¢FWFƒ¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SâÀ¢Gv–ã¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¥Gv–ãâÀ¢7V#¢·S3#²eÒÀ¢’°¢–b6VÆbçGv–åö6÷’†FWF‚ÂGv–âÂ7V"ÂG'VR’°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦&'&–W'3£§7FG3£¦FB†7&FS£¦&'&–W'3£§7FG3£¥Et”å5ô”âÂ“°¢Ð¢Ð ¢òòò†VBöb&'&–W"öbF†RF—FÆRw2F†BF¶W2F†R7V'&W6÷W&6W27V& ¢òòòöbFWF‚FW‡GW&RFWF†÷WBöbTäõ$DU$TEô44U53¢F†RFW‡GW&R—0¢òòòv—fVâv†BF†R6†FW'2w&÷FRFò—G2Gv–ââFWF‚ÆæRw2Gv–â—0¢òòòG&vâ–çFòF†RÆæR'’72…¶&V6÷&E÷ÆæU÷76Ò’Â÷WG6–FRF†P¢òòòF—FÆRw2ö66ÇW6–öâVW&–W2ÂF†Rv†öÆRFW‡GW&RF¶VâFð¢òòòDUD…õ5DTä4”Åõu$•DRf÷"—BæB&6³²F†R72ÆVfW2F†RÆ—7Bv—F€¢òòò—G2÷vâ7FFRÂv†–6‚F†RæW‡BG&r÷"F—7F6‚&WÆ6W2v—F‚F†P¢òòòF—FÆRw2&Vf÷&R—B6WG2ç—F†–ær…¶†÷7DÆ—7C£§75÷7FFUöÆVgFÒ’à¢V"†7&FR’fâGv–åö÷WB€¢g6VÆbÀ¢FWFƒ¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SâÀ¢Gv–ã¢g7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¥Gv–ãâÀ¢7V#¢·S3#²eÒÀ¢’°¢6öç7BTäõ$DU$TEô44U53¢S3"Òƒƒ°¢6öç7B•„TÅõ4„DU%õ$U4õU$4S¢S3"Òƒƒ°¢–b6VÆbçGv–åö6÷’†FWF‚ÂGv–âÂ7V"ÂfÇ6R’°¢&WGW&ã°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦&'&–W'3£§7FG3£¦FB†7&FS£¦&'&–W'3£§7FG3£¥Et”å5ôõUBÂ“°¢ÆWB6öÖR‡ÆæR’ÒgGv–âçÆæRVÇ6R²&WGW&âÓ°¢7&FS£§VW'“£¦÷WG6–FR‡6VÆbÂÇÂ°¢ÆWB·w&—FRÂ&6µÒÒ7&FS£¦&'&–W'3£¦FWF…÷w&—GFVâ†FWF‚“°¢7&FS£¦&'&–W'3£§&V6÷&E÷FW‡GW&W2‚g6VÆbæÆ—7BÂe·w&—FUÒ“°¢6VÆbæ÷vå÷W6R‡ÆæRÂ•„TÅõ4„DU%õ$U4õU$4R“°¢&V6÷&E÷ÆæU÷72‚g6VÆbæÆ—7BÂfFWF‚çFW‡GW&RÂgÆæRçFW‡GW&R“°¢6VÆbæ÷vå÷W6R‡ÆæRÂTäõ$DU$TEô44U52“°¢7&FS£¦&'&–W'3£§&V6÷&E÷FW‡GW&W2‚g6VÆbæÆ—7BÂe¶&6µÒ“°¢Ò“°¢6VÆbç75÷7FFRç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòò&Vf÷&RG&r÷"F—7F6‚6WG2ç—F†–æröâF†RÆ—7C¢v†WF†W"F†P¢òòòÆ—7B†öÆG2F†R7FFRöbF†R72F†BG&w2FWF‚ÆæRw2Gv–à¢òòò–çFòF†RÆæR…¶†÷7DÆ—7C£§Gv–åö÷WFÒ’Âv†–6‚F†R6ÆÆW"&WÆ6W0¢òòòv—F‚F†RF—FÆRw2à¢V"†7&FR’fâ75÷7FFUöÆVgB‚g6VÆb’Óâ&ööÂ°¢6VÆbç75÷7FFRæÆöB„÷&FW&–æs£¥&VÆ†VB’bb6VÆbç75÷7FFRç7v†fÇ6RÂ÷&FW&–æs£¥&VÆ†VB¢Ð ¢òòòB7V&Ö—76–öã¢F†RÆ—7BF†B'Vç2§W7B&Vf÷&RF†—2öæRv—F‚F†P¢òòòf–ÆÇ2FöæRöâF†R6&B…¶f–ÆÅöÆFVÒ’Â–b—B†2ç’âv†B—@¢òòò&VG2vöW2–çFòæ÷FVFà¢fâ&VÇVFR‚g6VÆbÂæ÷FVC¢f×WB&VÇVFTæ÷FW2’Óâ÷F–öãÄ”C4C$6öÖÖæDÆ—7Câ°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæR‚&Æ—7B&VÇVFR"“°¢ÆWBf–ÆÇ2Ò7FC£¦ÖVÓ£§F¶R‚f×WB§6VÆbæ6&Eöf–ÆÇ2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’“°¢æ÷FVBç&VBæW‡FVæB†f–ÆÇ2æ—FW"‚’æÖ‡Â…òÂòÂ6†F÷rÂòÂò—Â7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦R’“°¢–bf–ÆÇ2æ—5öV×G’‚’°¢&WGW&âæöæS°¢Ð¢ÆWB6öÖR†Æ—7B’Ò6VÆbç&VÇVFRævWEö÷%ö–æ—B‡ÇÂ†÷7B‚’ææE÷F†Vâ‡Æ‡Â‚ç&VÇVFUöÆ—7B‚’’’æ5÷&Vb‚’VÇ6R°¢f–Â†f÷&ÖEö&w2‚&æò†÷7BÆ—7Bf÷"&VÇVFR"’“°¢Ó°¢òò4dUE“¢F†R&VÇVFRw2Æ7B7V&Ö—76–öâ†2f–æ—6†VB‡F†RÆ—7Bw0¢òò†3¢†÷7BÆ—7B—27V&Ö—GFVBv–âöæÇ’gFW"F†B“²F†P¢òò'VffW'2&RÆ—fRà¢ÆWB&V6÷&FVBÒVç6fR°¢6VÆbæ÷Vå÷6–FR„ÄT4Uõ$TÅTDRÂÆ—7B’ææE÷F†Vâ‡Â‚—Â°¢7&FS£¦6&G¦öæW3£¦Æ–W"†Æ—7BÂfÇ6RÂ&Æ–W#¢&VÇVFW2"“°¢òò&V†–æBv†BF†RfÆ–v‡G2r6†FW'2w&÷FRFòF†R6÷–W2À¢òò–çFòF†R67&F6‚†uRWÆöB†Vw2'VffW"Â–âF†P¢òò6öÖÖöâ7FFRÂF¶VâFòF†R6÷’7FFR'’F†R6÷’’À¢òòv†–6‚F†RÆ—7Bw2G&w2F†Vâ&VBà¢d”ÄÅôÄDU³UÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Æ—7Bå&W6÷W&6T&'&–W"‚e´C4C%õ$U4õU$4Uô$%$”U"°¢G—S¢C4C%õ$U4õU$4Uô$%$”U%õE•UõTbÀ¢âäFVfVÇC£¦FVfVÇB‚¢ÕÒ“°¢ÆWB×WB6‡Væ·3¢fV3Âd”C4C%&W6÷W&6SâÒfV3£¦æWr‚“°¢f÷"†6‡Væ²ÂBÂ6†F÷rÂg&öÒÂÆVâ’–âff–ÆÇ2°¢Æ—7Bä6÷”'VffW%&Vv–öâ†6‡Væ²Â¦BÂg6†F÷ræ'VffW"Â¦g&öÒÂ¦ÆVâ“°¢–b6‡Væ·2æ—FW"‚’æç’‡Æ7Â2æ5÷&r‚’ÓÒ6‡Væ²æ5÷&r‚’’°¢6‡Væ·2çW6‚†6‡Væ²“°¢Ð¢Ð¢ÆWB&VC¢fV3ÄC4C%õ$U4õU$4Uô$%$”U#âÒ6‡Væ·0¢æ—FW"‚¢æÖ‡Æ7ÂG&ç6—F–öâ†2ÂC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÂC4C%õ$U4õU$4Uõ5DDUôtTäU$”5õ$TB’¢æ6öÆÆV7B‚“°¢Æ—7Bå&W6÷W&6T&'&–W"‚g&VB“°¢7&FS£¦6&G¦öæW3£¦Æ–W%ö6Æ÷6R†Æ—7B“°¢Æ—7Bä6Æ÷6R‚¢Ò¢Ó°¢–bÆWBW'"†R’Ò&V6÷&FVB°¢f–Â†f÷&ÖEö&w2‚&†÷7B&VÇVFRF–Bæ÷B&V6÷&B‡¶WÒ’"’“°¢Ð¢6VÆbæ6Æ÷6VE÷6–FR„ÄT4Uõ$TÅTDR“°¢òòF†R6÷–W2&R†VÆB'’F†RÆ—7Bw27FW2VçF–Â—B—2&W6WBà¢G&÷†f–ÆÇ2“°¢Æ—7Bæ67B‚’æö²‚¢Ð ¢òòòæ÷FW2v†BF†R6öÖÖæB&÷WBFò&R&V6÷&FVBFöW2Â2Ö&¶W ¢òòò6öÖÖæBv†÷6RFW‡BF†RÆ—7B¶VW2†F–væ÷7F–72Âv—F‚FWf–6R×&VÖ÷fV@¢òòòFFöâ“¢F†R&W÷'B—'2F†R'&VF7'VÖ'2rÖ&¶W"6öÖÖæG2v—F‚F†P¢òòòFW‡G2–â÷&FW"æBæÖW2F†R6öÖÖæG2fVÇB7F÷VBÖöærà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâæ÷FUö÷‚g6VÆbÂv†C¢–×Âfäöæ6R‚’Óâ7G&–ær’°¢6VÆbææ÷FR‡v†BÂæöæR“°¢Ð ¢òòò2¶†÷7DÆ—7C£¦æ÷FUö÷ÒÂf÷"6÷’F†B&VG2F†R†÷7BuR&ævP¢òòò†FG&W72Â'—FW2–¢F†R&W÷'BÆ6W2F†RfVÇF–ærFG&W72–â—Bà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâæ÷FU÷&VB‚g6VÆbÂv†C¢–×Âfäöæ6R‚’Óâ7G&–ærÂ&ævS¢‡ScBÂScB’’°¢6VÆbææ÷FR‡v†BÂ6öÖR‡&ævR’“°¢Ð ¢V"†7&FR’fâ6Æ÷6U÷G&6UöVæ&ÆVB‚’Óâ&ööÂ°¢7FF–2ôã¢öæ6TÆö6³Æ&ööÃâÒöæ6TÆö6³£¦æWr‚“°¢¤ôâævWEö÷%ö–æ—B‡ÇÂÆ'ö6÷&S£§7v—F6ƒ£¦öâ‚$Ä%ô4Äõ4UõE$4R"’’ÇÂG&VEööâ‚¢Ð ¢V"†7&FR’fâG&6Uö6Æ÷6R‚g6VÆbÂv†C¢–×Âfäöæ6R‚’Óâ7G&–ær’°¢–b6VÆc£¦6Æ÷6U÷G&6UöVæ&ÆVB‚’°¢&WGW&ã°¢Ð¢ÆWB×WBG&6RÒ6VÆbæ6Æ÷6U÷G&6RæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWB–æFW‚ÒG&6Rã°¢G&6RãÒ–æFW‚ç6GW&F–æuöFBƒ“°¢–bG&6RãæÆVâ‚’ãÒ3"°¢G&6Rãç÷ög&öçB‚“°¢Ð¢ÆWB×WBFW‡BÒv†B‚“°¢–bÆWB6öÖR‚†BÂò’’ÒFW‡Bæ6†%ö–æF–6W2‚’æçF‚ƒS"’°¢FW‡BçG'Væ6FR†B“°¢Ð¢G&6RãçW6…ö&6²‚†–æFW‚ÂFW‡B’“°¢Ð ¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢fâæ÷FR‚g6VÆbÂv†C¢–×Âfäöæ6R‚’Óâ7G&–ærÂ&ævS¢÷F–öãÂ‡ScBÂScB“â’°¢–bG&VEööâ‚’°¢–b6VÆc£¦6Æ÷6U÷G&6UöVæ&ÆVB‚’°¢ÆWBv†BÒv†B‚“°¢6VÆbçG&6Uö6Æ÷6R‡ÇÂv†Bæ6ÆöæR‚’“°¢7&FS£¦6GW&S£¦÷‡7FC£§G#£¦g&öÕ÷&Vb‡6VÆb’2W6—¦RÂÇÂv†B“°¢ÒVÇ6R°¢7&FS£¦6GW&S£¦÷‡7FC£§G#£¦g&öÕ÷&Vb‡6VÆb’2W6—¦RÂv†B“°¢Ð¢&WGW&ã°¢Ð¢°¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢ÆWBBÒ6VÆbææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æÆVâ‚’2S3#°¢–bÆWB6öÖR‚††VÂò’’Ò6VÆbç7F×2‚’bbBÂ5DÕ2Ò°¢òò4dUE“¢â÷VâÆ—7BæB÷W"VW'’†Và¢Vç6fR²6VÆbæÆ—7BäVæEVW'’††VÂC4C%õTU%•õE•UõD”ÔU5DÕÂB’Ó°¢Ð¢ÆWBv†BÒv†B‚“°¢6VÆbçG&6Uö6Æ÷6R‡ÇÂv†Bæ6ÆöæR‚’“°¢7&FS£¦6GW&S£¦÷‡7FC£§G#£¦g&öÕ÷&Vb‡6VÆb’2W6—¦RÂÇÂv†Bæ6ÆöæR‚’“°¢6VÆbæÖ&¶W"‡v†BÂ&ævR“°¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¤æ÷FTç2Â7F'FVBæVÆ6VB‚’æ5öææ÷2‚’2ScB“°¢Ð¢Ð ¢òòò–â'V–ÆBv—F†÷WBF–væ÷7F–72Âv—F‚FWf–6R×&VÖ÷fVBFFöã¢æ÷FW0¢òòòF†R&öw&ÒF†RF—FÆRw2G&r÷"F—7F6‚&÷WBFò&R&V6÷&FVB'Vç0¢òòò†v†F¢—G2¶–æBæBF†R—VÆ–æRw2æÖR’Â2¶†÷7DÆ—7C£¦æ÷FUö÷Ð¢òòòæ÷FW2F†Rv†öÆR6öÖÖæB–âF–væ÷7F–72'V–ÆBâ6ÆÆVBv†W&RF†@¢òòò—2Â6òF†R&W÷'B&VG2F†RGvòÆ–¶S²v—F‚æ÷F†–ærVÇ6Ræ÷FVBÂ¢òòò6öÖÖæBöbF†RÆ–W"w2÷vâ†2æòÖ&¶W"&Vf÷&R—Bà¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢V"†7&FR’fâæ÷FU÷&öw&Ò‚g6VÆbÂv†C¢–×Âfäöæ6R‚’Óâ7G&–ær’°¢–bG&VEööâ‚’°¢ÆWBv†BÒv†B‚“°¢6VÆbçG&6Uö6Æ÷6R‡ÇÂv†Bæ6ÆöæR‚’“°¢6VÆbæÖ&¶W"‡v†BÂæöæR“°¢ÒVÇ6R°¢6VÆbçG&6Uö6Æ÷6R‡v†B“°¢Ð¢Ð ¢òòòÖ&¶W"6öÖÖæBv—F‚v†F2—G2FW‡BÂæBF†RFW‡B¶WB–âF†P¢òòò÷&FW"&V6÷&FVC¢F†R'VçF–ÖRw2†—7F÷'’öbÆ—7B†2F†RÖ&¶W ¢òòò6öÖÖæG2æBæ÷BF†V—"FW‡G2Â6òF†R²×F‚Ö&¶W"—2F†R²×F‚æ÷FRà¢fâÖ&¶W"‚g6VÆbÂv†C¢7G&–ærÂ&ævS¢÷F–öãÂ‡ScBÂScB“â’°¢ÆWBFW‡C¢fV3ÇScâÒv†BæVæ6öFU÷WFcb‚’æ6†–â…³Ò’æ6öÆÆV7B‚“°¢6öç7BTä”4ôDS¢S3"Ò°¢òò4dUE“¢â÷VâÆ—7C²F†RÖ&¶W"—26÷–VBv†Vâ&V6÷&FVBà¢Vç6fR°¢6VÆbæÆ—7Bå6WDÖ&¶W"…Tä”4ôDRÂ6öÖR‡FW‡Bæ5÷G"‚’æ67B‚’’Â"¢FW‡BæÆVâ‚’2S3"¢Ó°¢6VÆbææ÷FW0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚‚‡v†BÂ&ævR’“°¢Ð ¢òòò&V6÷&G2F—FÆR•‚6WDÖ&¶W&v—F‚UDbÓdÄRåTÂ×FW&Ö–æFVBæÖVà¢òòòVæFW"Ä%ôC4C%ôE$TFÂ¶VW2æ÷FW6†æBF–ÖW7F×7F×2’Æ–væV@¢òòòv—F‚C4C"w2C4C%ôUDõô%$TD5%TÔ%ôõõ4UDÔ$´U&'&VF7'VÖ"†—7F÷'’à¢V"†7&FR’fâ—…÷6WEöÖ&¶W"‚g6VÆbÂæÖS¢g7G"’°¢ÆWBæ÷FW2ÒG&VEööâ‚’çF†Vâ‡ÇÂ6VÆbææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’“°¢ÆWBFW‡BÒ–bÆWB6öÖR…öæ÷FW2’Òæ÷FW2æ5÷&Vb‚’°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢ÆWBBÒöæ÷FW2æÆVâ‚’2S3#°¢–bÆWB6öÖR‚††VÂò’’Ò6VÆbç7F×2‚’bbBÂ5DÕ2Ò°¢òò4dUE“¢â÷VâÆ—7BæB÷W"VW'’†Và¢Vç6fR²6VÆbæÆ—7BäVæEVW'’††VÂC4C%õTU%•õE•UõD”ÔU5DÕÂB’Ó°¢Ð¢Ð¢7FC£¦&÷'&÷s£¤6÷s£¤÷væVB†f÷&ÖB‚'—ƒ¢¶æÖWÒ"’¢ÒVÇ6R°¢7FC£¦&÷'&÷s£¤6÷s£¤&÷'&÷vVB†æÖR¢Ó°¢7&FS£§—ƒ£§v—F…÷WFceöçVÂ‚gFW‡BÂÇv–FWÂ°¢òò4dUE“¢â÷Vâ†÷7BÆ—7C²F†R'VçF–ÖR6÷–W2F†RUDbÓdÄR'VffW"öâ&V6÷&Bà¢Vç6fR°¢6VÆbæÆ—7Bå6WDÖ&¶W"€¢7&FS£§—ƒ£¤ÔUDDDõTä”4ôDRÀ¢6öÖR‡v–FRæ5÷G"‚’æ67B‚’’À¢‡v–FRæÆVâ‚’¢"’2S3"À¢“°¢Ð¢Ò“°¢–bÆWB6öÖR†×WBæ÷FW2’Òæ÷FW2°¢æ÷FW2çW6‚‚‡FW‡Bæ–çFõö÷væVB‚’ÂæöæR’“°¢Ð¢Ð ¢òòò&V6÷&G2F—FÆR•‚&Vv–äWfVçFv—F‚UDbÓdÄRåTÂ×FW&Ö–æFVBæÖVà¢V"†7&FR’fâ—…ö&Vv–åöWfVçB‚g6VÆbÂæÖS¢g7G"’°¢7&FS£§—ƒ£§v—F…÷WFceöçVÂ†æÖRÂÇv–FWÂ°¢òò4dUE“¢â÷Vâ†÷7BÆ—7C²F†R'VçF–ÖR6÷–W2F†RUDbÓdÄR'VffW"öâ&V6÷&Bà¢Vç6fR°¢6VÆbæÆ—7Bä&Vv–äWfVçB€¢7&FS£§—ƒ£¤ÔUDDDõTä”4ôDRÀ¢6öÖR‡v–FRæ5÷G"‚’æ67B‚’’À¢‡v–FRæÆVâ‚’¢"’2S3"À¢“°¢Ð¢Ò“°¢6VÆbç—…öFWF‚æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòò&V6÷&G2ÖF6†–ær•‚VæDWfVçF–bâ÷Vâ•‚&Vv–äWfVçFW†—7G2öâF†—2Æ—7Bà¢V"†7&FR’fâ—…öVæEöWfVçB‚g6VÆb’°¢–b6VÆ`¢ç—…öFWF€¢æfWF6…÷WFFR„÷&FW&–æs£¥&VÆ†VBÂ÷&FW&–æs£¥&VÆ†VBÂÆGÂBæ6†V6¶VE÷7V"ƒ’¢æ—5öö²‚¢°¢òò4dUE“¢â÷Vâ†÷7BÆ—7Bv—F‚ÖF6†–ær÷Vâ&Vv–äWfVçBöâF†—2Æ—7Bà¢Vç6fR²6VÆbæÆ—7BäVæDWfVçB‚’Ó°¢Ð¢Ð ¢5¶6fr‡FW7B•Ð¢V"†7&FR’fâ—…öFWF‚‚g6VÆb’ÓâS3"°¢6VÆbç—…öFWF‚æÆöB„÷&FW&–æs£¥&VÆ†VB¢Ð ¢òòò7V&Ö—76–öâF¶W2F†—2†÷7BÆ—7Bf÷"F—FÆRÆ—7B†öÆF–ær&WVFà¢V"†7&FR’fâÖ&²‚g6VÆbÂ&WVC¢&WVB’°¢ÆWB&—G2ÒSƒ£¦g&öÒ‡&WVBç7–æ72’Â‡Sƒ£¦g&öÒ‡&WVBæv–â’ÃÂ’Â‡Sƒ£¦g&öÒ‡&WVBçv÷&¶VB’ÃÂ"“°¢6VÆbç&WVBç7F÷&R†&—G2Â÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòòv†B¶†÷7DÆ—7C£¦Ö&¶Òv2FöÆBà¢fâ&WVB‚g6VÆb’Óâ&WVB°¢ÆWB&—G2Ò6VÆbç&WVBæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢&WVB²7–æ73¢&—G2bÒÂv–ã¢&—G2b"ÒÂv÷&¶VC¢&—G2bBÒÐ¢Ð ¢òòò‡VFÆW726÷’öbF†R6öÆ÷W"v—F†÷WBF†R–çFW&f6Rv2&V6÷&FVB–çFòF†RÆ—7@¢òòò†7&FS£¦‡VFÆW76&Vf÷&U÷F&vWEöG&v“¢—G2–BÂF¶VâBF†R7V&Ö—76–öâà¢V"†7&FR’fâÖ&µö‡VFÆW72‚g6VÆbÂ–C¢ScB’°¢6VÆbæ‡VFÆW72ç7F÷&R†–BÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòòF†R‡VFÆW726÷’F†RÆ—7B&V6÷&FVBÂ–bç’à¢V"†7&FR’fâ‡VFÆW72‚g6VÆb’ÓâScB°¢6VÆbæ‡VFÆW72æÆöB„÷&FW&–æs£¥&VÆ†VB¢Ð ¢òòò2¶†÷7DÆ—7C£¦‡VFÆW76ÒÂF¶Vâà¢V"†7&FR’fâF¶Uö‡VFÆW72‚g6VÆb’ÓâScB°¢6VÆbæ‡VFÆW72ç7vƒÂ÷&FW&–æs£¥&VÆ†VB¢Ð ¢òòòÖ&·2F†—2†÷7BÆ—7B2F—FÆRÖ÷væVB6ò†÷7C£§7V&Ö—FÖ’6¶——Bv†VâVçF÷V6†VBà¢V"†7&FR’fâÖ&µ÷F—FÆR‚f×WB6VÆb’°¢6VÆbçF—FÆRÒG'VS°¢Ð ¢òòòv†WF†W"F†—2†÷7BÆ—7B—2÷væVB'’F—FÆR6öÖÖæBÆ—7B†7&FS£¦Æ—7F’à¢V"†7&FR’fâ—5÷F—FÆR‚g6VÆb’Óâ&ööÂ°¢6VÆbçF—FÆP¢Ð ¢òòòæ÷FW2F†B'VffW"÷"vÆö&Â&'&–W"v2&V6÷&FVBöâF†—2Æ—7Bà¢V"†7&FR’fâæ÷FVEö&'&–W"‚g6VÆb’°¢6VÆbæ†5ö&'&–W"ç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòòv†WF†W"æ÷F†–ær&V6÷&FVB6–æ6RF†RÆ—7Bv2÷VæVBFöW2ç’v÷&³ ¢òòòæòG&r÷"F—7F6‚‡F†Rf—'7B¶VW2—G2—VÆ–æR’Âæò6÷’Â6ÆV"À¢òòòWÆöB÷"&W6öÇfR‡F†W’FVfW"7FW÷"æÖRFW‡GW&R’Âæò&'&–W ¢òòòöbFW‡GW&RÂæò&÷GFöÒÖöb×—Rw&—FRâ7FFR6WBöâF†RÆ—7BFöW2æ÷B6÷VçBà¢V"†7&FR’fâVçF÷V6†VB‚g6VÆb’Óâ&ööÂ°¢°¢ÆWBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢–b†FVfW'&VBæ6÷–W2æ—5öV×G’‚¢bbFVfW'&VBçWÆöG2æ—5öV×G’‚¢bbFVfW'&VBæ¶WBæ—5öV×G’‚¢bbFVfW'&VBæ6÷–W5ö†VÆBæ—5öV×G’‚¢bbFVfW'&VBæ†VÆBæ—5öV×G’‚¢bbFVfW'&VBçFW‡GW&W2æ—5öV×G’‚¢bbFVfW'&VBçw&—FW2æ—5öV×G’‚¢bbFVfW'&VBæ&6·2æ—5öV×G’‚¢bbFVfW'&VBæEö6Æ÷6Ræ—5öV×G’‚’¢°¢&WGW&âfÇ6S°¢Ð¢Ð¢6VÆbææÖVBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5öV×G’‚¢Ð ¢òòòv†WF†W"æ÷F†–ær&V6÷&FVB6–æ6RF†RÆ—7Bv2÷VæVBFöW2ç’v÷&°¢òòò‡6VR¶†÷7DÆ—7C£§VçF÷V6†VFÒ’ÂæBæò'VffW"÷"vÆö&Â&'&–W"÷ ¢òòòö66ÇW6–öâVW'’v2&V6÷&FVBV—F†W#¢F†RÆ—7BÖ’&RÆVgB÷WBöb—G0¢òòò7V&Ö—76–öââ6†V6¶VB–â¶†÷7C£§7V&Ö—FÒÆöæw6–FR†EöFVfW'&VFg&öÐ¢òòò¶†÷7DÆ—7C£§'VåöFVfW'&VFÒFòfö–B&RÖÆö6¶–ær6VÆbæFVfW'&VFgFW ¢òòòEö6Æ÷6Rç'Vâ†fÇ6R–à¢fâ6¶—&ÆUögFW%÷7FW2‚g6VÆb’Óâ&ööÂ°¢6VÆbæ†5ö&'&–W"æÆöB„÷&FW&–æs£¥&VÆ†VB¢bb6VÆbçVW&–W2æ†5÷v÷&²‚¢bb6VÆbææÖVBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5öV×G’‚¢Ð ¢òòòæ÷FW2—VÆ–æRF†RÆ—7B&–æG2à¢V"†7&FR’fâW6VE÷—VÆ–æR‚g6VÆbÂæÖS¢g7G"’°¢ÆWB×WB—VÆ–æW2Ò6VÆbç—VÆ–æW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢–b—VÆ–æW2æ6öçF–ç2†æÖR’°¢—VÆ–æW2æ–ç6W'B†æÖRçFõö÷væVB‚’“°¢Ð¢Ð ¢fâFVfW'&VB‚g6VÆb’Óâ7FC£§7–æ3£¤×WFW„wV&CÂuòÂFVfW'&VCâ°¢6VÆbæFVfW'&VBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢Ð ¢òòò6÷–W2ÆVæ'—FW2g&öÒ7&6FòG7Fv†VâF†RÆ—7B—27V&Ö—GFVBà¢òòð¢òòòV6‚6÷’—2FöæRB7V&Ö—76–öâF‡&÷Vv‚F†R¶W&æVÂÂv†–6‚&W÷'G2¢òòòvRF†B—2æ÷BF†W&R–ç7FVBöbfVÇF–ær†6÷•öÖVF’ÂFVÆÇ0¢òòòF†Rw&—FRvF6‚æBF†RwV&G2ÂæBVæG2F†R&Vg&W6†W2vF†W&VB6ð¢òòòf#¢6ÆÂ–çFòF†R¶W&æVÂf÷"6öÖRCƒ'—FW2ÂBÃC"F–ÖW2g&ÖP¢òòò–âöæR'Vâƒbã‚Ô#²&Ö÷fW2’×2"v—F‚F†R&Vg&W6†W2r÷vâ&VG2’à¢V"†7&FR’fâFVfW%ö6÷’‚g6VÆbÂG7C¢¦×WBS‚Â7&3¢¦6öç7BS‚ÂÆVã¢W6—¦RÂg&öÓ¢7FWg&öÒ’°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢FVfW'&V@¢æ6÷–W0¢çW6‚…7FW£¤6÷’†G7B2W6—¦RÂ7&22W6—¦RÂÆVâÂg&öÒ’“°¢FVfW'&VBç&Vg&W6†VBæ6ÆV"‚“°¢6VÆbç&Vg&W6…öWö6‚æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòòÆVæ'—FW2öbF†R†÷7B6÷’6†F÷vg&öÒF—FÆP¢òòòFG&W72FG&W76Â6÷–VBöâF†R6&Bv†W&RF†RÆ—7B7FæG2–çFò—G0¢òòòFWf–6RÖÆö6Â6öç7FçG2'VffW#¢F†RuRFG&W72öbF†R'—FW2F†W&R†öà¢òòò#Sb'—FW2Âf÷"6öç7FçB'VffW"f–Wr’Â÷"æöæV†æò'VffW"Âæò&ööÒ’à¢òòð¢òòòf–ÆÂöbWÆöBÖVÖ÷'’&VG2F—FÆRÖVÖ÷'’öâF†R5RB7V&Ö—76–öâÀ¢òòòæB7V&Ö—76–öâv†÷6Rf–ÆÂ&VG2v†BfÆ–v‡Bw26†FW'2w&—FRv—G0¢òòòf÷"F†RfÆ–v‡BFòÆæBƒS"Óƒ×2g&ÖR–âF†Rv÷&ÆBÂöæRF&ÆP¢òòò6öç7FçB'VffW"öbS"'—FW2’â&VBöâF†R6&BÂ&V†–æBF†RfÆ–v‡B†öà¢òòòF†R6ÖR†÷7BVWVR'’—G2÷&FW"ÂöâF†R÷F†W"'’v—Bf÷"v†BF†P¢òòòÆ—7Bw26÷–W2öâF†R6&B&VBÂ¶ÖVWFÒ’ÂF†÷6R'—FW2&Rv†BF†P¢òòò6†FW'2w&÷FRv—F†÷WBF†Rv—C²F—FÆRw&—FW2FòF†VÒ&V6‚F†R6÷¢òòòf—'7BÂF‡&÷Vv‚—G2&Vg&W6‚à¢V"†7&FR’fâ6&Eö6öç7FçG2‚g6VÆbÂ6†F÷s¢f7&FS£§6†F÷s£¥6†F÷rÂFG&W73¢ScBÂÆVã¢ScB’Óâ÷F–öãÇScCâ°¢ÆWB†'VffW"ÂB’Ò6VÆbæ6&Eö6öç7FçG5öB‡6†F÷rÂFG&W72ÂÆVâ“ó°¢òò4dUE“¢Æ—fR'VffW"à¢6öÖR‡Vç6fR²'VffW"ävWDuUf—'GVÄFG&W72‚’Ò²B¢Ð ¢òòò¶6VÆc£¦6&Eö6öç7FçG6ÒÂ2F†R'VffW"æBF†R'—FR–â—B†öâ#S`¢òòò'—FW2’F†R6÷’—2C¢v†B&rf–WröbF†R'—FW2—2ÖFRg&öÒ†¢òòòF&ÆRw26öç7FçG2Â7&FS£¦G&v’à¢V"†7&FR’fâ6&Eö6öç7FçG5öB€¢g6VÆbÀ¢6†F÷s¢f7&FS£§6†F÷s£¥6†F÷rÀ¢FG&W73¢ScBÀ¢ÆVã¢ScBÀ¢’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂScB“â°¢6öç7B4•¤S¢ScBÒÃÂ#°¢ÆWB†÷7BÒ†÷7B‚“ó°¢ÆWBöfg6WBÒ6†F÷ræöfg6WEö–â†FG&W72“ó°¢–bÆVâÓÒÇÂ6†F÷ræÆVgB†FG&W72’ÂÆVâ°¢&WGW&âæöæS°¢Ð¢ÆWB&ööÒÒÆVâææW‡Eö×VÇF—ÆUööbƒ#Sb“°¢ÆWB×WB2Ò6VÆbæ6&Eö6öç7FçG2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢–b2æ—5öæöæR‚’°¢ÆWB'VffW"Ò†÷7BçVeö'VffW"…ööÃ£¤&–æBÂ4•¤R“ó°¢æÖR‚f'VffW"ÂÇÂ&Æ—7B6öç7FçG2öâF†R6&B"æ–çFò‚’“°¢¦2Ò6öÖR‚†'VffW"ÂÂfÇ6R’“°¢Ð¢ÆWB†'VffW"ÂW6VBÂ&VF&ÆR’Ò2æ5ö×WB‚“ó°¢ÆWB'VffW#¢d”C4C%&W6÷W&6RÒ'VffW#°¢–b§W6VB²&ööÒâ4•¤R°¢&WGW&âæöæS°¢Ð¢ÆWBBÒ§W6VC°¢§W6VB³Ò&ööÓ°¢òò&VB26öç7FçB'VffW"†&ö÷Bf–Wr’æBF‡&÷Vv‚&rf–Wr†¢òòF&ÆRw26öç7FçG2“¢WfW'’&VB7FFR6†FW"w2'VffW"F¶W2à¢ÆWB6öç7FçG2ÒC4C%õ$U4õU$4Uõ5DDUõdU%DU…ôäEô4ôå5DåEô%TddU ¢ÂC4C%õ$U4õU$4Uõ5DDUôäôåõ•„TÅõ4„DU%õ$U4õU$4P¢ÂC4C%õ$U4õU$4Uõ5DDUõ•„TÅõ4„DU%õ$U4õU$4S°¢òò4dUE“¢â÷VâÆ—7C²&÷F‚'VffW'2&RÆ—fRæBF†R&ævW2–ç6–FP¢òòF†VÒ†6†V6¶VB&÷fR’à¢Vç6fR°¢–b§&VF&ÆR°¢6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ†'VffW"Â6öç7FçG2ÂC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5B•Ò“°¢Ð¢òòv†B6†FW'2öbF†—2Æ—7Bw&÷FRFòF†R6÷’&Vf÷&RÂf—'7Bà¢6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e´C4C%õ$U4õU$4Uô$%$”U"°¢G—S¢C4C%õ$U4õU$4Uô$%$”U%õE•UõTbÀ¢âäFVfVÇC£¦FVfVÇB‚¢ÕÒ“°¢6VÆbæÆ—7Bä6÷”'VffW%&Vv–öâ†'VffW"ÂBÂg6†F÷ræ'VffW"Âöfg6WBÂÆVâ“°¢6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ†'VffW"ÂC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÂ6öç7FçG2•Ò“°¢§&VF&ÆRÒG'VS°¢6VÆbæ6&E÷&VG2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çW6‚‚€¢7FC£§G#£¦g&öÕ÷&Vb‡6†F÷r’2W6—¦RÀ¢FG&W722W6—¦RÀ¢†FG&W72²ÆVâ’2W6—¦RÀ¢’“°¢6öÖR‚†'VffW"æ6ÆöæR‚’ÂB’¢Ð¢Ð ¢òòò¶6÷•öÆFVÒÂBF—FÆR'VffW"6÷’F†R7V&Ö—76–öâw2ÆâF¶W2Fð¢òòòF†R6&C¢&÷F‚6÷–W2r&ævW2'&÷Vv‡BWFòFFRÂF†RFW7F–æF–öâw0¢òòòFV6Æ&VBw&—GFVâ'’F†—27V&Ö—76–öâÂæBF†R6÷’&V6÷&FVBf÷"F†P¢òòòÆ—7Bw2&VÇVFRà¢fâ6÷•ööåö6&B€¢g6VÆbÀ¢6÷W&6S¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÀ¢FW7C¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÀ¢G7C¢W6—¦RÀ¢7&3¢W6—¦RÀ¢ÆVã¢W6—¦RÀ¢&F6ƒ¢f×WB&F6‚À¢’°¢ÆWB…6öÖR†g&öÒ’Â6öÖR‡Fò’’Ò‡6÷W&6Ræöfg6WEö–â‡7&22ScB’ÂFW7Bæöfg6WEö–â†G7B2ScB’’VÇ6R°¢&WGW&ã°¢Ó°¢òòF†R6÷W&6Rw2F—FÆR'—FW2&÷VæBv†BF†RfÆ–v‡G2r6†FW'2w&—FRà¢&F6‚æFB‡6÷W&6RÂ7&2ÂÆVâÂ6³£§6—¦VB…v†ó£¤f–ÆÂÂÆVâ2ScB’“°¢òòF†RFW7F–æF–öâ2F—FÆRÖVÖ÷'’†2—BÂF†VâFV6Æ&VBw&—GFVã ¢òòv†B6†ævW2F†W&R—2f÷VæBgFW"F†RfÆ–v‡BæBWB&6²Â0¢òòf÷"6†FW"w2w&—FR†7FW£¤wUw&—FV’à¢&F6‚æFB†FW7BÂG7BÂÆVâÂ6³£§6—¦VB…v†ó£¤f–ÆÂÂÆVâ2ScB’“°¢&F6‚æfÇW6…ööæR†FW7B“°¢°¢ÆWB÷†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†7&FS£§fÖ6ÆÇ3£¥†6S£¤FV6Æ&R“°¢FW7Bçw&—F–ær†G7BÂÆVâ“°¢Ð¢6VÆbæ6&EöFV6Æ&VBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çW6‚‚†FW7Bæ6ÆöæR‚’ÂG7BÂÆVâ’“°¢4$Eô4õ”U2çv—F‚‡Æ7Â°¢2æ&÷'&÷uö×WB‚’çW6‚„6&D6÷’°¢7&3¢6÷W&6Ræ6ÆöæR‚’À¢g&öÒÀ¢G7C¢FW7Bæ6ÆöæR‚’À¢FòÀ¢ÆVã¢ÆVâ2ScBÀ¢Ò¢Ò“°¢Ð ¢òòòF†R67&F6‚6‡Væ²öbF†—2Æ—7B–âuRWÆöB†VF†B†öÆG0¢òòò¶G7BÂG7B²ÆVâ–ÂæBF†Röfg6WBF†W&R…¶f–ÆÅöÆFVÒ’à¢fâf–ÆÅö6‡Væ²‚g6VÆbÂG7C¢W6—¦RÂÆVã¢W6—¦R’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂScB“â°¢ÆWB2Ò6VÆbç67&F6‚æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢2æ6‡Væ·0¢æ—FW"‚¢æf–æB‡Â†2Â6—¦R—Â2æ6&Bbb2æFFÃÒG7BbbG7B²ÆVâÃÒ2æFF²§6—¦R2W6—¦R¢æÖ‡Â†2Âò—Â†2æ'VffW"æ6ÆöæR‚’Â†G7BÒ2æFF’2ScB’¢Ð ¢òòò6÷–W2ÆVæ'—FW2öbF—FÆRÖVÖ÷'’B7&6–çFòF†RÆ—7Bw2WÆö@¢òòòÖVÖ÷'’BG7Fv†VâF†RÆ—7B—27V&Ö—GFVBà¢òòò„÷"BF†RÆ—7Bw26Æ÷6RÂöâF†R&V6÷&F–ærF‡&VBÂf÷"F&ÆRw0¢òòò6öç7FçBf–Wrv†÷6R6÷W&6R—2–âF†RG&ç6–VçBööÃ ¢òòò7&FS£¦f–ÆÆ6Æ÷6Vâ¢V"†7&FR’fâFVfW%öf–ÆÂ‚g6VÆbÂG7C¢¦×WBS‚Â7&3¢¦6öç7BS‚ÂÆVã¢W6—¦RÂg&öÓ¢7FWg&öÒ’°¢òò–V6Rw2FG&W72—2æ÷BÖVÖ÷'“¢—G27—7FVÒ6÷’—2&V@¢òò†7&FS£§–V6W6’à¢ÆWB7&2Ò7&FS£§–V6W3£§&VF&ÆR‡7&22ScBÂÆVâ2ScBÂ7&FS£§–V6W3£¥&VFW#£¤f–ÆÂ’2¦6öç7BSƒ°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢–bFVfW'&VBæEö6Æ÷6Ræ†öÆB†G7B2W6—¦RÂ7&22W6—¦RÂÆVâÂg&öÒ’°¢&WGW&ã°¢Ð¢FVfW'&VBæ6÷–W2çW6‚…7FW£¤f–ÆÂ†G7B2W6—¦RÂ7&22W6—¦RÂÆVâÂg&öÒ’“°¢Ð ¢òòòF–væ÷7F–73¢&–æBöb—VÆ–æVæÖW26—¦V'—FW2öb6öç7FçG2@¢òòòF—FÆRFG&W72FG&W76F†BF†R6&B&VG2–âF†R†Vf–Wp¢òòò†7&FS£¦6öç7F6†V6¶’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâ†Vö6öç7FçG2‚g6VÆbÂFG&W73¢ScBÂ6—¦S¢S3"Â—VÆ–æS¢W6—¦R’°¢6VÆbæFVfW'&VB‚’æ†Vö6öç7FçG2ææ÷FR†FG&W72Â6—¦RÂ—VÆ–æR“°¢Ð ¢òòòF–væ÷7F–72Âv—F‚F†RfVB†Vw26†V6³¢&–æB&VG2ÆVæ'—FW2@¢òòòF—FÆRFG&W72FG&W76öbF†RfVB†V†7&FS£¦†VfVVC£¥&VG6’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâfVE÷&VB‚g6VÆbÂFG&W73¢ScBÂÆVã¢ScBÂ6³¢7&FS£¦6·v‡“£¤6²’°¢6VÆbæFVfW'&VB‚’æfVE÷&VG2ææ÷FR†FG&W72ÂÆVâÂ6²“°¢Ð ¢òòò'&–æw2¶FG&W72ÂFG&W72²ÆVâ–öb'VffW"w2†÷7B6÷’WFòFFP¢òòòv†VâF†RÆ—7B—27V&Ö—GFVB†öæ6RW"&ævRVçF–ÂF—FÆR6÷¢òòò–çFW'fVæW2’Â¶VW–ærF†R6÷’Æ—fRVçF–ÂF†RÆ—7B—2&W6WBà¢V"†7&FR’fâFVfW%÷&Vg&W6‚€¢g6VÆbÀ¢6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÀ¢FG&W73¢W6—¦RÀ¢ÆVã¢W6—¦RÀ¢6³¢6²À¢’°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢ÆWB¶W’Ò‡7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦RÂFG&W72ÂÆVâ“°¢–bFVfW'&VBç&Vg&W6†VBæ–ç6W'B†¶W’’°¢FVfW'&V@¢æ6÷–W0¢çW6‚…7FW£¥&Vg&W6‚‡6†F÷ræ6ÆöæR‚’ÂFG&W72ÂÆVâÂ6²’“°¢Ð¢Ð ¢òòò'&–æw2W†7FÇ’¶FG&W72ÂFG&W72²ÆVâ–öb'VffW"w2†÷7B6÷’W ¢òòòFòFFRv†VâF†RÆ—7B—27V&Ö—GFVBÂ6÷–VBv†öÆR†7FW£¤W†7F’À¢òòòöæ6RW"&ævRVçF–ÂF—FÆR6÷’–çFW'fVæW3²¶VW2F†R6÷’Æ—fP¢òòòVçF–ÂF†RÆ—7B—2&W6WBà¢V"†7&FR’fâFVfW%öW†7B€¢g6VÆbÀ¢6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÀ¢FG&W73¢W6—¦RÀ¢ÆVã¢W6—¦RÀ¢6³¢6²À¢’°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢òò'Bg&öÒÆ–â&Vg&W6‚öbF†R6ÖR&ævRà¢ÆWB¶W’Ò‡7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦RÂFG&W72ÂÆVâÂÃÂc2“°¢–bFVfW'&VBç&Vg&W6†VBæ–ç6W'B†¶W’’°¢FVfW'&VBæ6÷–W2çW6‚…7FW£¤W†7B‡6†F÷ræ6ÆöæR‚’ÂFG&W72ÂÆVâÂ6²’“°¢Ð¢Ð ¢òòò6†FW'2öbF†RÆ—7Bw&—FR¶FG&W72ÂFG&W72²ÆVâ–öb'VffW"w0¢òòò†÷7B6÷“¢6÷–VB&6²–çFòF—FÆRÖVÖ÷'’öæ6RF†RÆ—7B†2'Vâà¢V"†7&FR’fâFVfW%öwU÷w&—FR€¢g6VÆbÀ¢6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÀ¢FG&W73¢W6—¦RÀ¢ÆVã¢W6—¦RÀ¢’°¢6VÆbæFVfW'&VB‚¢æ6÷–W0¢çW6‚…7FW£¤wUw&—FR‡6†F÷ræ6ÆöæR‚’ÂFG&W72ÂÆVâ’“°¢Ð ¢òòò&VB&6³¢öæ6RF†RÆ—7B†2'VâÂ&÷w6&÷w2öb&÷v'—FW2vð¢òòòg&öÒ'VffW&‡&÷w2#SbÖ'—FR—F6†VBÂ6VRÆ6VDfö÷G&–çC£¦†÷7E÷&÷w6¢òòòFòF—FÆRÖVÖ÷'’BG7FÂ—F6†VB—F6†âF†R'VffW"Æ—fW2VçF–À¢òòòF†RÆ—7B—2&W6WBà¢V"†7&FR’fâFVfW%÷&VEö&6²‚g6VÆbÂ'VffW#¢”C4C%&W6÷W&6RÂG7C¢¦×WBS‚Â·&÷rÂ&÷w2Â—F6…Ó¢·W6—¦S²5Ò’°¢6VÆbæFVfW'&VB‚’æ&6·2çW6‚‚†'VffW"ÂG7B2W6—¦RÂ·&÷rÂ&÷w2Â—F6…Ò’“°¢Ð ¢òòòf÷"7&FS£¦6÷–&6¶¢F†RFW‡GW&W2F†RÆ—7BÖ÷fVB–çFòw&—FP¢òòò7FFR6–æ6R—G2&W6WBÂ'’&W6÷W&6RÂv—F‚F†V—"†÷7B6÷–W2à¢V"†7&FR’fâw&÷FR‚g6VÆb’ÓâfV3Â‡W6—¦RÂ7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&Sâ“â°¢6VÆbæFVfW'&VB‚’çw&÷FRæ—FW"‚’æÖ‡Â‚f²Â2—Â†²Â2æ6ÆöæR‚’’’æ6öÆÆV7B‚¢Ð ¢òòòf÷"7&FS£¦6÷–&6¶¢&V6÷&G2F†RÆ—7BF†B'Vç2&V†–æBF†P¢òòò7V&Ö—76–öâF†—2Æ—7BVæG2†&V6÷&Ff–ÆÇ2—B’æB&WGW&ç2—B6Æ÷6VBà¢òòò2f÷"F†R&VÇVFRÂF†RÆ—7B—2æ÷BW†V7WF–æs¢†÷7BÆ—7B—0¢òòò7V&Ö—GFVBv–âöæÇ’öæ6R—G2Æ7B7V&Ö—76–öâ†2'Vâà¢V"†7&FR’fâ&V6÷&Eö&V†–æB‚g6VÆbÂ&V6÷&C¢–×Âfäöæ6R‚d”C4C$w&†–746öÖÖæDÆ—7B’’Óâ÷F–öãÄ”C4C$6öÖÖæDÆ—7Câ°¢ÆWBÆ—7BÒ6VÆbæ&V†–æBævWEö÷%ö–æ—B‡ÇÂ†÷7B‚’ææE÷F†Vâ‡Æ‡Â‚ç&VÇVFUöÆ—7B‚’’’æ5÷&Vb‚“ó°¢òò4dUE“¢2&÷fS²F†R6ÆÆW"&V6÷&G26öÖÖæG2öâÆ—fRö&¦V7G2à¢ÆWB&V6÷&FVBÒVç6fR°¢6VÆbæ÷Vå÷6–FR„ÄT4Uô$T„”äBÂÆ—7B’ææE÷F†Vâ‡Â‚—Â°¢7&FS£¦6&G¦öæW3£¦Æ–W"†Æ—7BÂfÇ6RÂ&Æ–W#¢6÷–W2&6²&V†–æBF†RÆ—7G2"“°¢&V6÷&B†Æ—7B“°¢7&FS£¦6&G¦öæW3£¦Æ–W%ö6Æ÷6R†Æ—7B“°¢Æ—7Bä6Æ÷6R‚¢Ò¢Ó°¢–bÆWBW'"†R’Ò&V6÷&FVB°¢f–Â†f÷&ÖEö&w2‚&†÷7BÆ—7BöbFW‡GW&R6÷–W2&6²F–Bæ÷B&V6÷&B‡¶WÒ’"’“°¢Ð¢6VÆbæ6Æ÷6VE÷6–FR„ÄT4Uô$T„”äB“°¢Æ—7Bæ67B‚’æö²‚¢Ð ¢òòòf÷"7&FS£¦6÷–&6¶¢6÷–W2–çFòFW‡GW&W2r&VF&6²'VffW'0¢òòò&V6÷&FVB&V†–æBF†—27V&Ö—76–öâöbF†RÆ—7BÂ6÷VçFVBöæ6R—B†2'Và¢òòò†&VEö&6·6’à¢V"†7&FR’fâFVfW%÷FW‡GW&Uö&6·2‚g6VÆbÂ&6·3¢fV3Æ7&FS£¦6÷–&6³£¤&6³â’°¢6VÆbæFVfW'&VB‚’çFW‡GW&Uö&6·2æW‡FVæB†&6·2“°¢Ð ¢òòòf÷"7&FS£¦6÷–&6¶¢F†RÆ—7BFV6Æ&W2¶FG&W72ÂFG&W72²ÆVâ– ¢òòòöbF†R&VF&6²ö&¦V7Bv†÷6R6÷’—26†F÷vw&—GFVâ‡6†FW ¢òòòw&—FW2Â6÷’–çFò—B“¢6÷–VB&6²&V†–æB—G27V&Ö—76–öâà¢V"†7&FR’fâæ÷FU÷&VF&6²‚g6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÂFG&W73¢W6—¦RÂÆVã¢W6—¦R’°¢ÆWBVæBÒFG&W72ç6GW&F–æuöFB†ÆVâ“°¢–bFG&W72ÓÒVæB°¢&WGW&ã°¢Ð¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢ÖF6‚Bç&VF&6·2æ—FW%ö×WB‚’æf–æB‡Çw&—FW7Â7FC£§7–æ3£¤&3£§G%öW‚gw&—FW2ç6†F÷rÂ6†F÷r’’°¢6öÖR‡w&—FW2’Óâw&—FW2æ–ç6W'B†FG&W72ÂVæB’À¢æöæRÓâ°¢Bç&VF&6·2çW6‚†7&FS£¦6÷–&6³£§&VF&6·3£¥w&—FW2°¢6†F÷s¢6†F÷ræ6ÆöæR‚’À¢&ævW3¢fV2²†FG&W72ÂVæB•ÒÀ¢Ò“°¢Ð¢Ð¢Ð ¢òòòf÷"7&FS£¦6÷–&6¶¢F†R&VF&6²ö&¦V7G2r&ævW2F†RÆ—7@¢òòòFV6Æ&VBw&—GFVâ6–æ6R—G2&W6WB…¶†÷7DÆ—7C£¦æ÷FU÷&VF&6¶Ò’à¢V"†7&FR’fâ&VF&6µ÷w&—FW2‚g6VÆb’ÓâfV3Æ7&FS£¦6÷–&6³£§&VF&6·3£¥w&—FW3â°¢6VÆbæFVfW'&VB‚’ç&VF&6·2æ6ÆöæR‚¢Ð ¢òòòf÷"7&FS£¦6÷–&6¶¢6÷–W2öb&VF&6²ö&¦V7G2&V6÷&FVB&V†–æ@¢òòòF†—27V&Ö—76–öâöbF†RÆ—7BÂÆæFVBöæ6R—B†2'Vâ†&VEö&6·6’à¢V"†7&FR’fâFVfW%÷&VF&6µö&6·2‚g6VÆbÂ&6·3¢fV3Æ7&FS£¦6÷–&6³£§&VF&6·3£¤&6³â’°¢6VÆbæFVfW'&VB‚’ç&VF&6µö&6·2æW‡FVæB†&6·2“°¢Ð ¢5¶6fr‡FW7B•Ð¢V"†7&FR’fâÆæE÷&VF&6·5öf÷%÷FW7B‚g6VÆb’°¢&VEö&6·2‡6VÆb“°¢Ð ¢òòò7F÷&W2v†F†'—FW6öb—B’BG7Föæ6RF†RÆ—7B†2'Vâà¢V"†7&FR’fâFVfW%÷w&—FR‚g6VÆbÂG7C¢¦×WBS‚Âv†C¢7&FS£§VWVS£¥w&—GFVâÂ'—FW3¢W6—¦R’°¢6VÆbæFVfW'&VB‚’çw&—FW2çW6‚‚†G7B2W6—¦RÂv†BÂ'—FW2’“°¢Ð ¢òòòF†RÆ—7BVæG2B&÷GFöÒÖöb×—RfÇVRw&—FRVWVRÖ’v—Bf÷ ¢òòò†7&FS£¦Æ—7Fw27WBF†W&R“¢—G27V&Ö—76–öâ6–væÇ2F†R†÷7BVWVRw0¢òòòfVæ6R&V†–æB—BÂæBF†Rw&—FR6÷VçG2g&öÒF†B6–væÂà¢V"†7&FR’fâVæEöE÷w&—FR‚g6VÆb’°¢6VÆbæFVfW'&VB‚’æVæG5öE÷w&—FRÒG'VS°¢Ð ¢òòòv†WF†W"¶†÷7DÆ—7C£¦VæEöE÷w&—FVÒv26–B6–æ6RF†RÆ—7Bw2&W6WBà¢V"†7&FR’fâVæG5öE÷w&—FR‚g6VÆb’Óâ&ööÂ°¢6VÆbæFVfW'&VB‚’æVæG5öE÷w&—FP¢Ð ¢òòòÖVBWÆöB'VffW"öb6—¦V'—FW2ÂÆ—fRVçF–ÂF†RÆ—7B—0¢òòò&W6WBà¢òòð¢òòò6†÷'F7WC¢öæR'VffW"W"6÷“²ööÂF†VÒöæ6RWÆöG2&Rg&WVVçBà¢V"†7&FR’fâWÆöB‚g6VÆbÂ†÷7C¢d†÷7BÂ6—¦S¢ScB’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂ¦×WBS‚“â°¢ÆWB†'VffW"ÂFF’Ò†÷7BçWÆöEö'VffW"…ööÃ£¥WÆöBÂ6—¦R“ó°¢æÖR‚f'VffW"ÂÇÂf÷&ÖB‚&Æ—7BWÆöB·6—¦S¢7‡Ò"’“°¢6VÆbæFVfW'&VB‚’æ†öÆE÷WÆöB†'VffW"æ6ÆöæR‚’Â6—¦R“°¢6öÖR‚†'VffW"ÂFF’¢Ð ¢òòòÆVæ'—FW2öbWÆöBÖVÖ÷'’ƒ#SbÖ'—FRÆ–væVB’VçF–ÂF†RÆ—7B—0¢òòò&W6WC¢F†R†÷7BuRFG&W72æBF†R5Rö–çFW"à¢V"†7&FR’fâ67&F6‚‚g6VÆbÂÆVã¢ScB’Óâ÷F–öãÂ‡ScBÂ¦×WBS‚“â°¢6VÆbç67&F6…öB†ÆVâÂfÇ6R’æÖ‡Â…òÂwRÂFF—Â†wRÂFF’¢Ð ¢òòò2¶6VÆc£§67&F6†ÒÂf÷"f–WröbF†R'—FW3¢F†R'VffW"F†W’&P¢òòò–âæBF†V—"öfg6WBF†W&RÂF†R†÷7BuRFG&W72æBF†R5Rö–çFW"à¢òòð¢òòòF†R'VffW"—2ÆVçBÂæ÷B6÷VçFVB†æòFE&VbÂæBæò&VÆV6Rv†VâF†P¢òòò6ÆÆW"—2FöæS¢6÷VçBWfW'’&V6÷&F–ærF‡&VBw2&–æG26†ævV@¢òòòVæFW"f¶C6B×&÷Föâ’âF†RÆ—7B†öÆG2—BVçF–Â—B—2&W6WB÷"&VÆV6V@¢òòò††÷7DÆ—7C£¦6ÆV&¢—G26‡Væ·2v—fVâ&6²Â—G2WÆöG2ÆWBvò’Âæ@¢òòòF†B—2FöæRöæÇ’v—F‚F†RÆ—7B6Æ÷6VBgFW"—G27V&Ö—76–öç2&âÀ¢òòòæWfW"v†–ÆR&V6÷&F–ær6ÆÂ†öÆG2F†RÆ—7C¢v—F†–âF†R6ÆÆW"w0¢òòò&V6÷&F–ær6ÆÂF†R'VffW"Æ—fW2â6ÆÆW"F†B¶VW2—B7BF†@¢òòòF¶W26÷VçBöb—G2÷vâ†–çFW&f6U&Vc£§Fõö÷væVF’à¢5¶ÆÆ÷r†6Æ—“£§G—Uö6ö×ÆW†—G’•Ð¢V"†7&FR’fâ67&F6…÷f–Wr‚g6VÆbÂÆVã¢ScB’Óâ÷F–öãÂ‡v–æF÷w3£¦6÷&S£¤–çFW&f6U&VcÂuòÂ”C4C%&W6÷W&6SâÂScBÂScBÂ¦×WBS‚“â°¢ÆWB‡Æ6RÂwRÂFF’Ò6VÆbç67&F6…öB†ÆVâÂG'VR“ó°¢ÆWB†'VffW"Âöfg6WB’ÒÆ6Só°¢6öÖR‚†'VffW"Âöfg6WBÂwRÂFF’¢Ð ¢òòò¶6VÆc£§67&F6†Ó²v—F‚Æ6VÂÇ6òF†R'VffW"ÂÆVçB0¢òòò¶6VÆc£§67&F6…÷f–WvÒ6—2ÂæBF†Röfg6WB–â—Bà¢5¶ÆÆ÷r†6Æ—“£§G—Uö6ö×ÆW†—G’•Ð¢fâ67&F6…öB‚g6VÆbÂÆVã¢ScBÂÆ6S¢&ööÂ’Óâ÷F–öãÂ„÷F–öãÂ‡v–æF÷w3£¦6÷&S£¤–çFW&f6U&VcÂuòÂ”C4C%&W6÷W&6SâÂScB“âÂScBÂ¦×WBS‚“â°¢òò4dUE“¢'VffW"F†RÆ—7B†öÆG2VçF–Â—G2&W6WB÷"&VÆV6RÂv†–6€¢òò&V6÷&F–ær6ÆÂF†B&÷'&÷w2F†RÆ—7BFöW2æ÷B6VR†Và¢òò…¶6VÆc£§67&F6…÷f–WvÒ’à¢ÆWBÆVçBÒÆ'VffW#¢d”C4C%&W6÷W&6WÂVç6fR°¢v–æF÷w3£¦6÷&S£¤–çFW&f6U&Vc£¦g&öÕ÷&r‡7FC£§G#£¤æöäçVÆÃ£¦æWu÷Væ6†V6¶VB†'VffW"æ5÷&r‚’’¢Ó°¢ÆWB†÷7BÒ†÷7B‚“ó°¢ÆWB×WB2Ò6VÆbç67&F6‚æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWBÆVâÒÆVâæÖ‚ƒ’ææW‡Eö×VÇF—ÆUööbƒ#Sb“°¢–bÆVââ45$D4…ô4…Tä²°¢ÆWB†'VffW"ÂFFÂò’Ò67&F6…ö'VffW"††÷7BÂÆVâ“ó°¢æÖR‚f'VffW"ÂÇÂf÷&ÖB‚&Æ—7B67&F6‚¶ÆVã¢7‡Ò"’“°¢òò4dUE“¢Æ—fR'VffW"à¢ÆWBwRÒVç6fR²'VffW"ävWDuUf—'GVÄFG&W72‚’Ó°¢ÆWBÆ6RÒÆ6RçF†Vâ‡ÇÂ†ÆVçB‚f'VffW"’Â’“°¢6VÆbæFVfW'&VB‚’æ†öÆE÷WÆöB†'VffW"ÂÆVâ“°¢&WGW&â6öÖR‚‡Æ6RÂwRÂFF’“°¢Ð¢òòF†R6‡Væ²–âW6Rv†–ÆRÆVæf—G2–âv†B—2ÆVgBöb—BÂVÇ6RF†P¢òòæW‡BöæR†Æ—7Bw2f—'7B6‡Væ²Ö’&R6ÖÆÂöæR’à¢v†–ÆR2æ7W'&VçBÂ2æ6‡Væ·2æÆVâ‚’bb2çW6VB²ÆVââ2æ6‡Væ·5·2æ7W'&VçEÒã°¢‡2æ7W'&VçBÂ2çW6VB’Ò‡2æ7W'&VçB²Â“°¢Ð¢–b2æ7W'&VçBÓÒ2æ6‡Væ·2æÆVâ‚’°¢ÆWB6—¦RÒ–b2æ6‡Væ·2æ—5öV×G’‚’bbÆVâÃÒ45$D4…ôd•%5B°¢45$D4…ôd•%5@¢ÒVÇ6R°¢45$D4…ô4…Tä°¢Ó°¢ÆWB6‡Væ²ÒF¶Uö6‡Væ²††÷7BÂ6—¦R“ó°¢2æ6‡Væ·2çW6‚‚†6‡Væ²Â6—¦R’“°¢2çW6VBÒ°¢Ð¢ÆWB†FFÂwR’Ò‡2æ6‡Væ·5·2æ7W'&VçEÒãæFFÂ2æ6‡Væ·5·2æ7W'&VçEÒãæwR“°¢ÆWBBÒ2çW6VC°¢2çW6VB³ÒÆVã°¢ÆWBÆ6RÒÆ6RçF†Vâ‡ÇÂ†ÆVçB‚g2æ6‡Væ·5·2æ7W'&VçEÒãæ'VffW"’ÂB’“°¢6öÖR‚‡Æ6RÂwR²BÂ†FF²B2W6—¦R’2¦×WBS‚’¢Ð ¢òòòF†R'—FW2öb67&F6‚6‡Væ·2F†RÆ—7B†öÆG2æ÷r†gFW"&W6WC ¢òòòæöæR’à¢V"†7&FR’fâ67&F6…ö¶WB‚g6VÆb’ÓâScB°¢ÆWB67&F6‚Ò6VÆbç67&F6‚æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢67&F6‚æ6‡Væ·2æ—FW"‚’æÖ‡Æ7Â2ã’ç7VÒ‚¢Ð ¢òòòF†R†÷7BFG&W72öbF†RÆ—7Bw2–æF—&V7B×v÷&²'VFvWBÂ¦W&öVBBV6€¢òòò7V&Ö—76–öâöbF†RÆ—7Bg&öÒF†Rf—'7BW6RgFW"&W6WBöâà¢V"†7&FR’fâ'VFvWB‚g6VÆb’Óâ÷F–öãÇScCâ°¢ÆWB†'VffW"ÂFF’Ò6VÆ`¢æ'VFvW@¢ævWEö÷%ö–æ—B‡ÇÂ°¢ÆWB†"ÂB’Ò†÷7B‚“òç6†&VEö'VffW"…ööÃ£¤&–æBÂ#Sb“ó°¢6öÖR‚†"ÂB2W6—¦R’¢Ò¢æ5÷&Vb‚“ó°¢ÆWB6&BÒ6VÆbæ6&Eö'VFvWBævWEö÷%ö–æ—B‡ÇÂ6VÆbæÖ¶Uö6&Eö'VFvWB‚’’æ5÷&Vb‚“°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢–bFVfW'&VBæ'VFvWE÷¦W&öVB°¢FVfW'&VBæ'VFvWE÷¦W&öVBÒG'VS°¢ÆWBBÒ¦FF°¢òò4dUE“¢F†RÆ—7Bw2÷vâÖVBv÷&G2Âw&—GFVâ&Vf÷&R—B'Vç2à¢òòF†Rv÷&G2gFW"F†R'VFvWB†öÆBv†BF†R6Æ×æ÷FVB&÷WBF†P¢òòÆ—7Bw2Æ7B'Vâ†ÖW6‚F—7F6†W3¢F†RÆ&vW7Bw&÷W6÷Vç@¢òò6¶VBf÷"ÂF†Rw&÷W26¶VB–âÆÃ²v—F‚F†R6&Bw26÷’Â0¢òòF†RÆ—7Bw2VæB6÷–VBF†VÒ†W&R“¢F¶VâÂF†Vâ¦W&öVBà¢FVfW'&VBæ6÷–W2çW6‚…7FW£¤†÷7B„&÷ƒ£¦æWr†Ö÷fRÇÂVç6fR°¢ÆWBv÷&G2ÒB2¦×WBS3#°¢ÆWB†Æ&vW7BÂÆÂ’Ò‡v÷&G2æFBƒ’ç&VE÷föÆF–ÆR‚’Âv÷&G2æFBƒ"’ç&VE÷föÆF–ÆR‚’“°¢ÔU4…ôu$õU5³ÒæfWF6…öÖ‚‡ScC£¦g&öÒ†Æ&vW7B’Â÷&FW&–æs£¥&VÆ†VB“°¢ÔU4…ôu$õU5³ÒæfWF6…öFB‡ScC£¦g&öÒ†ÆÂ’Â÷&FW&–æs£¥&VÆ†VB“°¢òòv÷&B¢F†R'VFvWBF†RÆ7B'Vâ7VçB‡v—F‚F†R6&Bw0¢òò6÷’Â2F†RÆ—7Bw2VæB6÷–VB—B†W&R’à¢ÆWB7VçBÒScC£¦g&öÒ‡v÷&G2ç&VE÷föÆF–ÆR‚’“°¢%TDtUEõ5TåE³ÒæfWF6…öÖ‚‡7VçBÂ÷&FW&–æs£¥&VÆ†VB“°¢–b7VçBãÒÃÂ#r°¢%TDtUEõ5TåE³ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢f÷"†²Âæ÷FR’–â4ÄÕôäõDU2æ—FW"‚’æVçVÖW&FR‚’°¢æ÷FRæfWF6…öFB‡ScC£¦g&öÒ‡v÷&G2æFBƒR²²’ç&VE÷föÆF–ÆR‚’’Â÷&FW&–æs£¥&VÆ†VB“°¢Ð¢òòv÷&G2ræBƒ¢F†R6†V6²öb&V6÷&G2W†V7WFVB2ÖFP¢òò†7&FS£¦–æF—&V7C£§&V6÷&Eö6†V6¶’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢ÆWB6¶VBÒf7&FS£¦–æF—&V7C£¤U„TÕEô4´TC°¢6¶VE³ÒæfWF6…öFB‡ScC£¦g&öÒ‡v÷&G2æFBƒr’ç&VE÷föÆF–ÆR‚’’Â÷&FW&–æs£¥&VÆ†VB“°¢6¶VE³ÒæfWF6…öÖ‚‡ScC£¦g&öÒ‡v÷&G2æFBƒ‚’ç&VE÷föÆF–ÆR‚’’Â÷&FW&–æs£¥&VÆ†VB“°¢6¶VE³%ÒæfWF6…öÖ‚‡ScC£¦g&öÒ‡v÷&G2æFBƒ’’ç&VE÷föÆF–ÆR‚’’Â÷&FW&–æs£¥&VÆ†VB“°¢Ð¢f÷"²–ââã°¢v÷&G2æFB†²’çw&—FU÷föÆF–ÆRƒ“°¢Ð¢Ò’’“°¢G&÷†FVfW'&VB“°¢–bÆWB6öÖR†6&B’Ò6&B°¢6VÆbç¦W&õö6&Eö'VFvWB†6&B“°¢Ð¢Ð¢òò4dUE“¢Æ—fR'VffW"à¢6öÖR‡Vç6fR²6&BçVçw&ö÷"†'VffW"’ävWDuUf—'GVÄFG&W72‚’Ò¢Ð ¢òòòF†R'VFvWBw2v÷&G2–âF†R6&Bw2÷vâÖVÖ÷'’Â–bF†RÆ—7B6â¦W&ð¢òòòF†VÒ—G6VÆb†w&—FT'VffW$–ÖÖVF–FV’âF†R6Æ×6†&vW2F†VÒv—F€¢òòòFöÖ–72ÂBÆV7BGvò–â&÷rf÷"WfW'’6Æ×²–âÖVBÖVÖ÷'’öà¢òòò6&Böb—G2÷vâV6‚öbF†VÒ7&÷76W2F†R'W2à¢fâÖ¶Uö6&Eö'VFvWB‚g6VÆb’Óâ÷F–öãÄ”C4C%&W6÷W&6Sâ°¢6VÆbæÆ—7Bæ67C££Ä”C4C$w&†–746öÖÖæDÆ—7C#â‚’æö²‚“ó°¢ÆWB'VffW"Ò†÷7B‚“òçVeö'VffW"…ööÃ£¤&–æBÂ#Sb“ó°¢æÖR‚f'VffW"ÂÇÂ&–æF—&V7B'VFvWB"çFõö÷væVB‚’“°¢6öÖR†'VffW"¢Ð ¢òòò&V6÷&G2Â&Vf÷&RF†RÆ—7Bw2f—'7B6Æ×ÂF†R¦W&ö–æröbF†R6&Bw0¢òòò6÷’öbF†R'VFvWC¢6öÖÖöâÂw&—GFVâ26÷’ÂF†VâÆVgBf÷ ¢òòòVæ÷&FW&VB66W72VçF–ÂF†RÆ—7B6Æ÷6W2…¶†÷7DÆ—7C£¦6&Eö'VFvWEö÷WFÒ’à¢fâ¦W&õö6&Eö'VFvWB‚g6VÆbÂ6&C¢d”C4C%&W6÷W&6R’°¢ÆWBö²†Æ—7C"’Ò6VÆbæÆ—7Bæ67C££Ä”C4C$w&†–746öÖÖæDÆ—7C#â‚’VÇ6R°¢&WGW&ã°¢Ó°¢òò4dUE“¢Æ—fR'VffW"à¢ÆWBBÒVç6fR²6&BävWDuUf—'GVÄFG&W72‚’Ó°¢ÆWB¦W&÷2Ò³ScBÂBÂ‚Â"ÂbÂ#Â#BÂ#‚Â3"Â3eÒæÖ‡Æöfg6WGÂC4C%õu$•DT%TddU$”ÔÔTD”DUõ$ÔUDU"°¢FW7C¢B²öfg6WBÀ¢fÇVS¢À¢Ò“°¢òò4dUE“¢â÷VâÆ—7C²F†R'VffW"—2F†RÆ—7Bw2÷vâæB–âF†P¢òò6öÖÖöâ7FFRBF†R7F'BöbWfW'’&V6÷&F–ærà¢Vç6fR°¢6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ€¢6&BÀ¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÀ¢•Ò“°¢Æ—7C"åw&—FT'VffW$–ÖÖVF–FR‡¦W&÷2æÆVâ‚’2S3"Â¦W&÷2æ5÷G"‚’ÂæöæR“°¢6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ€¢6&BÀ¢C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÀ¢C4C%õ$U4õU$4Uõ5DDUõTäõ$DU$TEô44U52À¢•Ò“°¢Ð¢Ð ¢òòò&Vf÷&RF†RÆ—7B6Æ÷6W2Â–bF†—2&V6÷&F–ær6†&vVBF†R6&Bw26÷¢òòòöbF†R'VFvWC¢—G2æ÷FW2öâÖW6‚&V6÷&G2vòFòF†RÖVBv÷&G0¢òòò‡&VBBF†RæW‡B7V&Ö—76–öâ’ÂæB—BvöW2&6²Fò6öÖÖöâà¢fâ6&Eö'VFvWEö÷WB‚g6VÆb’°¢–b6VÆbæFVfW'&VB‚’æ'VFvWE÷¦W&öVB°¢&WGW&ã°¢Ð¢ÆWB…6öÖR…6öÖR†6&B’’Â6öÖR…6öÖR‚†ÖVBÂò’’’’Ð¢‡6VÆbæ6&Eö'VFvWBævWB‚’Â6VÆbæ'VFvWBævWB‚’¢VÇ6R°¢&WGW&ã°¢Ó°¢òò4dUE“¢â÷VâÆ—7C²&÷F‚'VffW'2&RF†RÆ—7Bw2÷vââF†P¢òòÖVBöæR—2&öÖ÷FVBg&öÒ6öÖÖöâFòF†R6÷’FW7F–æF–öâà¢Vç6fR°¢6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ€¢6&BÀ¢C4C%õ$U4õU$4Uõ5DDUõTäõ$DU$TEô44U52À¢C4C%õ$U4õU$4Uõ5DDUô4õ•õ4õU$4RÀ¢•Ò“°¢òòF†R'VFvWB7VçBFöòÂf÷"F†Rg&ÖRÆ–æR†%TDtUEõ5TåF’à¢6VÆbæÆ—7Bä6÷”'VffW%&Vv–öâ†ÖVBÂÂ6&BÂÂC“°¢6VÆbæÆ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ€¢6&BÀ¢C4C%õ$U4õU$4Uõ5DDUô4õ•õ4õU$4RÀ¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢•Ò“°¢Ð¢Ð ¢òòòFWf–6RÖÆö6ÂVæ÷&FW&VBÖ66W72'VffW"öbBÆV7B6—¦V'—FW2f÷ ¢òòò6Æ×VB–æF—&V7B&wVÖVçG2Â&WW6VB7&÷72W†V7WF–öç2æB&W6WG2öbF†P¢òòòÆ—7Bâ6ÖÆÆW"'VffW'2&WÆ6VBÖ–BÖÆ—7B7F’Æ—fRVçF–À¢òòò¶†÷7DÆ—7C£§&W6WFÒà¢V"†7&FR’fâ–æF—&V7E÷67&F6‚‚g6VÆbÂ6—¦S¢ScB’Óâ÷F–öãÄ”C4C%&W6÷W&6Sâ°¢ÆWBæVVFVBÒ6—¦RæÖ‚ƒcBÃÂ“°¢ÆWB×WB6Æ÷BÒ6VÆbæ–æF—&V7Eö&w2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢–bÆWB6öÖR‚†'VffW"Â6’’Òb§6Æ÷@¢bb¦6ãÒæVVFV@¢°¢&WGW&â6öÖR†'VffW"æ6ÆöæR‚’“°¢Ð¢ÆWB&WbÒ6Æ÷Bæ5÷&Vb‚’æÖö÷"ƒÂÂ…òÂ6—Â¦6“°¢ÆWBÆÆö2Ò&W`¢ç6GW&F–æuö×VÂƒ"¢æÖ‚†æVVFVB¢ææW‡Eö×VÇF—ÆUööbƒcBÃÂ“°¢òò–V6Röb†Vöb÷W'2†7&FS£¦†V6“¢6Æ×w&—FW2Æ6P¢òòöb—B&Vf÷&RF†RW†V7WF–öâ—B—2f÷"fWF6†W2F†W&Rà¢ÆWB†÷7BÒ†÷7B‚“ó°¢ÆWB'VffW"Ò7&FS£¦†V3£¦'VffW"€¢f†÷7BæFWf–6RÀ¢7&FS£¦†V3£¤¶–æC£¤6&BÀ¢ööÃ£¤&–æBÀ¢ÆÆö2À¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢C4C%õ$U4õU$4UôdÄuôÄÄõuõTäõ$DU$TEô44U52À¢¢æ÷%öVÇ6R‡ÇÂ†÷7BçVeö'VffW"…ööÃ£¤&–æBÂÆÆö2’“ó°¢æÖR‚f'VffW"ÂÇÂf÷&ÖB‚&–æF—&V7B&wVÖVçG2¶ÆÆö3¢7‡Ò"’“°¢ÆWBöÆBÒ6Æ÷Bç&WÆ6R‚†'VffW"æ6ÆöæR‚’ÂÆÆö2’“°¢G&÷‡6Æ÷B“°¢–bÆWB6öÖR‚†öÆEö'VbÂò’’ÒöÆB°¢6VÆbæ¶VW‚föÆEö'Vb“°¢Ð¢6öÖR†'VffW"¢Ð ¢òòòÆ6Röb6—¦V'—FW2–âF†RÆ—7Bw2–æF—&V7B67&F6‚'VffW ¢òòò…¶†÷7DÆ—7C£¦–æF—&V7E÷67&F6†Ò’F†BæòV&Æ–W"6Æ×öbF†—0¢òòò&V6÷&F–ærw&÷FS¢g&öÒv†W&RF†RÆ7BöæRw2VæFVBÂ–â&–vvW"'VffW ¢òòòv†VâF†RöæR–âW6R—2gVÆÂ†æ÷F†–æröbF†—2&V6÷&F–ær&VBF†@¢òòòöæR’â6Æ×w2w&—FR—2÷&FW&VBgFW"æ÷F†–ærÂ6ò—B×W7Bæ÷BÆæ@¢òòòv†W&RâV&Æ–W"W†V7WF–öâöbF†RÆ—7BfWF6†W2âF†R'VffW"æBF†P¢òòòöfg6WBà¢V"†7&FR’fâ–æF—&V7E÷6Æ÷B‚g6VÆbÂ6—¦S¢ScB’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂScB“â°¢ÆWBBÒ6VÆbæFVfW'&VB‚’æ–æF—&V7E÷W6VC°¢ÆWB'VffW"Ò6VÆbæ–æF—&V7E÷67&F6‚†Bæ6†V6¶VEöFB‡6—¦R“ò“ó°¢6VÆbæFVfW'&VB‚’æ–æF—&V7E÷W6VBÒB²6—¦S°¢6öÖR‚†'VffW"ÂB’¢Ð ¢òòòF†RÆ—7BW6W2F†R'VffW"ö&¦V7Bö&¦V7F†7&FS£¦'Vfö&¦’v†–ÆR¢òòòw&—FRÆö6²öâ—B—2÷Vã¢æ÷FVBöæ6RW"ö&¦V7BÂæB6÷VçFVBà¢òòòv†WF†W"F†—2v2F†RÆ—7Bw2f—'7B7V6‚W6Röb—Bà¢V"†7&FR’fâæ÷FUö÷Vå÷W6R‚g6VÆbÂö&¦V7C¢g7FC£§7–æ3£¤&3Æ7&FS£¦'Vfö&££¤ö&¦V7Câ’Óâ&ööÂ°¢ÆWB×WBBÒ6VÆbæFVfW'&VB‚“°¢–bBæ÷Vå÷W6W2æ—FW"‚’æç’‡Æ÷Â7FC£§7–æ3£¤&3£§G%öW†òÂö&¦V7B’’°¢&WGW&âfÇ6S°¢Ð¢Bæ÷Vå÷W6W2çW6‚†ö&¦V7Bæ6ÆöæR‚’“°¢G&÷†B“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦'Vfö&££§W6VEö÷Vâ†ö&¦V7B“°¢G'VP¢Ð ¢òòòF–væ÷7F–72‡F†R&WVB6†V6²“¢v†WF†W"F†RÆ—7Bæ÷FVBW6Rö`¢òòòö&¦V7FVæFW"â÷Vâw&—FRÆö6²…¶†÷7DÆ—7C£¦æ÷FUö÷Vå÷W6VÒ’æ÷@¢òòò–WBF¶Vâà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâæ÷FVEö÷Vå÷W6R‚g6VÆbÂö&¦V7C¢g7FC£§7–æ3£¤&3Æ7&FS£¦'Vfö&££¤ö&¦V7Câ’Óâ&ööÂ°¢6VÆbæFVfW'&VB‚’æ÷Vå÷W6W2æ—FW"‚’æç’‡Æ÷Â7FC£§7–æ3£¤&3£§G%öW†òÂö&¦V7B’¢Ð ¢òòòF†R'VffW"ö&¦V7G2æ÷FVB'’¶†÷7DÆ—7C£¦æ÷FUö÷Vå÷W6VÒ6–æ6RF†P¢òòò&W6WBÂF¶Vâ†BF†RÆ—7Bw27V&Ö—76–öâ’à¢V"†7&FR’fâF¶Uö÷Vå÷W6W2‚g6VÆb’ÓâfV3Ç7FC£§7–æ3£¤&3Æ7&FS£¦'Vfö&££¤ö&¦V7Cãâ°¢7FC£¦ÖVÓ£§F¶R‚f×WB6VÆbæFVfW'&VB‚’æ÷Vå÷W6W2¢Ð ¢òòòv†BF†RÆ—7Bw2&Vg&W6†W2&RC¢—G2çVÖ&W"æB†÷rögFVà¢òòò&Vg&W6†VFv2V×F–VB6–æ6Râv†–ÆRF†R¶W’—2F†R6ÖRÂ&Vg&W6€¢òòòF†RÆ—7B6¶VBf÷"—2–â&Vg&W6†VFà¢V"†7&FR’fâ&Vg&W6…ö¶W’‚g6VÆb’Óâ‡ScBÂScB’°¢‡6VÆbæ–B‚’Â6VÆbç&Vg&W6…öWö6‚æÆöB„÷&FW&–æs£¥&VÆ†VB’¢Ð ¢òòòF–væ÷7F–72‡F†R&WVB6†V6²“¢v†WF†W"F†RÆ—7B6¶VB&Vg&W6‚ö`¢òòòÆVæ'—FW2BFG&W76öb6†F÷v6–æ6R&Vg&W6†VFv2Æ7@¢òòòV×F–VBà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâ&Vg&W6…ö6¶VB‚g6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÂFG&W73¢W6—¦RÂÆVã¢W6—¦R’Óâ&ööÂ°¢6VÆbæFVfW'&VB‚’ç&Vg&W6†VBæ6öçF–ç2‚b‡7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦RÂFG&W72ÂÆVâ’¢Ð ¢òòò†öÆG2†÷7B6÷’6†F÷v†öæRv†÷6R6&B'VffW"—2F†RÆ–W"w2À¢òòò7&FS£§6†F÷s£¥6†F÷s£¦öæÇ•ö†VÆF’VçF–ÂF†RÆ—7B—2&W6WBÂöæ6P¢òòò†÷vWfW"ögFVâ—B—26¶VC¢F†R6÷’†öÆG2—G2'VffW"ÂæBF†P¢òòò7V&Ö—76–öâw2Æâ6÷VçG2—B2&VB'’F†RÆ—7Bâv†WF†W"F†—2v0¢òòòF†RÆ—7Bw2f—'7B†öÆBöb—Bâ6÷’6¶VBv–âv†–ÆR—B—2B—G0¢òòòÆ6R–â†VÆEöÆFVÇ–F¶W2æòÆö6²†F&ÆRw2VçG&–W26²öæ6RW ¢òòòÆ—7BæBf–WrÂ7&FS£¦G&vw26VVæ²&ö÷Bf–Ww2ÂfW'FW‚'VffW'0¢òòòæBF†R†V726²BF†V—"WfW'’W6R’à¢V"†7&FR’fâ†öÆEö6÷’‚g6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâ’Óâ&ööÂ°¢ÆWB6÷’Ò7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦S°¢òò„6÷’—2—G2÷vâÆ–æRöbÖVÖ÷'’BÆV7C¢F†R&—G2&÷fRbâ¢ÆWBÆFVÇ’Òg6VÆbæ†VÆEöÆFVÇ•²†6÷’ãâb’R„TÄEôÄDTÅ•Ó°¢ÆWBf—'7BÒ–bÆFVÇ’æÆöB„÷&FW&–æs£¥&VÆ†VB’ÓÒ6÷’°¢fÇ6P¢ÒVÇ6R°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢ÆWBf—'7BÒÖF6‚FVfW'&VBæ6÷–W5ö†VÆBæVçG'’†6÷’’°¢7FC£¦6öÆÆV7F–öç3£¦†6…öÖ£¤VçG'“£¥f6çB‡b’Óâ°¢bæ–ç6W'B‡6†F÷ræ6ÆöæR‚’“°¢G'VP¢Ð¢7FC£¦6öÆÆV7F–öç3£¦†6…öÖ£¤VçG'“£¤ö67W–VB…ò’ÓâfÇ6RÀ¢Ó°¢ÆFVÇ’ç7F÷&R†6÷’Â÷&FW&–æs£¥&VÆ†VB“°¢f—'7@¢Ó°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢W6R7&FS£¦FW67&—F÷#£¦†÷7C£¦G&w7FC°¢G&w7FC£¦FB†–bf—'7B²G&w7FC£¤4õ”U5ô„TÄBÒVÇ6R²G&w7FC£¤4õ”U5ô„TÄEôt”âÒÂ“°¢Ð¢f—'7@¢Ð ¢òòòF–væ÷7F–72‡F†R&WVB6†V6²“¢v†WF†W"F†RÆ—7B†öÆG26†F÷và¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâ†öÆG5ö6÷’‚g6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâ’Óâ&ööÂ°¢6VÆbæFVfW'&VB‚’æ6÷–W5ö†VÆBæ6öçF–ç5ö¶W’‚b‡7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦R’¢Ð ¢òòò¶VW2ö&¦V7FÆ—fRVçF–ÂF†RÆ—7B—2&W6WBà¢V"†7&FR’fâ¶VW‚g6VÆbÂö&¦V7C¢f–×Â–çFW&f6R’°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢òòöæ6RW"Æ—7C¢—VÆ–æRæB—G2&ö÷B6–væGW&R&RæÖVB@¢òòWfW'’6†ævRöb—VÆ–æRÂæBöæR†öÆB¶VW2F†VÒà¢–bFVfW'&VBæ¶WEö–G2æ–ç6W'B†ö&¦V7Bæ5÷&r‚’2W6—¦R¢bbÆWBö²†ö&¦V7B’Òö&¦V7Bæ67C££Çv–æF÷w3£¦6÷&S£¤•Væ¶æ÷vãâ‚¢°¢FVfW'&VBæ¶WBçW6‚†ö&¦V7B“°¢Ð¢Ð ¢5¶6fr‡FW7B•Ð¢V"†7&FR’fâ¶WEöf÷%÷FW7B‚g6VÆbÂö&¦V7C¢f–×Â–çFW&f6R’Óâ&ööÂ°¢6VÆbæFVfW'&VB‚’æ¶WEö–G2æ6öçF–ç2‚b†ö&¦V7Bæ5÷&r‚’2W6—¦R’¢Ð ¢òòòv†WF†W"F†—2—2F†RÆ—7Bw2f—'7B6–v‡Böb–F6–æ6R—G2&W6WC¢F†P¢òòòFG&W72öbF†–ærÆ—fRF†BF†RÆ—7BF†Vâ†öÆG22öæP¢òòò…¶†÷7DÆ—7C£¦†öÆFÒ’ÂÖöærF†Rö&¦V7G2r÷vâ…¶†÷7DÆ—7C£¦¶VWÒ’à¢V"†7&FR’fâf—'7B‚g6VÆbÂ–C¢W6—¦R’Óâ&ööÂ°¢6VÆbæFVfW'&VB‚’æ¶WEö–G2æ–ç6W'B†–B¢Ð ¢òòò¶VW2F†–ævVçF–ÂF†RÆ—7B—2&W6WB†gFW"—B†2'VâÂ÷"v—F†÷W@¢òòò'Vææ–ær’à¢V"†7&FR’fâ†öÆB‚g6VÆbÂF†–æs¢&÷ƒÆG–â7FC£¦ç“£¤ç’²6VæCâ’°¢6VÆbæFVfW'&VB‚’æ†VÆBçW6‚‡F†–ær“°¢Ð ¢òòòF†RF—FÆRw2ö66ÇW6–öâVW&–W2öâF†RÆ—7B†7&FS£§VW'–’à¢V"†7&FR’fâVW&–W2‚g6VÆb’Óâf7&FS£§VW'“£¤öäÆ—7B°¢g6VÆbçVW&–W0¢Ð ¢òòòF†RÆ—7Bw2çVÖ&W"6–æ6R—G2Æ7B&W6WB…¶†÷7DÆ—7C£¦–FÒ’à¢V"†7&FR’fâ–B‚g6VÆb’ÓâScB°¢6VÆbæ–BæÆöB„÷&FW&–æs£¥&VÆ†VB¢Ð ¢òòòv†B7&FS£¦&'&–W'6¶VW2öbF†RÆ—7Bw2G&w2æB&'&–W"6ÆÇ2à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢V"†7&FR’fâ&'&–W%öÖ&·2‚g6VÆb’Óâ7FC£§7–æ3£¤×WFW„wV&CÂuòÂ7&FS£¦&'&–W'3£¤Ö&·3â°¢6VÆbæ&'&–W%öÖ&·2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢Ð ¢òòòv†WF†W"F†—2—2F†Rf—'7BF–ÖR6–æ6RF†R&W6WBF†BF†RÆ—7B6·0¢òòò&÷WB¶W–†FW‡GW&RFò'&–ærWFòFFR’à¢V"†7&FR’fâf—'7E÷W6R‚g6VÆbÂ¶W“¢W6—¦R’Óâ&ööÂ°¢6VÆbæFVfW'&VB‚’çFW‡GW&W2æ–ç6W'B†¶W’¢Ð ¢òòò'Vç2v÷&¶v†VâF†RÆ—7B—27V&Ö—GFVBÂ–â÷&FW"v—F‚—G26÷–W2à¢òòòv÷&¶Ö’w&—FRF—FÆRÖVÖ÷'’‡&Vg&W6†W2gFW"—B6÷’v–â’à¢V"†7&FR’fâFVfW"‚g6VÆbÂv÷&³¢–×Âfâ‚’²6VæB²w7FF–2’°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢FVfW'&VBæ6÷–W2çW6‚…7FW£¥'Vâ„&÷ƒ£¦æWr‡v÷&²’’“°¢FVfW'&VBç&Vg&W6†VBæ6ÆV"‚“°¢6VÆbç&Vg&W6…öWö6‚æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð ¢òòò2¶†÷7DÆ—7C£¦FVfW&ÒÂf÷"v÷&²F†Bw&—FW2öæÇ’†÷7BÖVÖ÷'’à¢V"†7&FR’fâFVfW%ö†÷7B‚g6VÆbÂv÷&³¢–×Âfâ‚’²6VæB²w7FF–2’°¢6VÆbæFVfW'&VB‚’æ6÷–W2çW6‚…7FW£¤†÷7B„&÷ƒ£¦æWr‡v÷&²’’“°¢Ð ¢òòò2¶†÷7DÆ—7C£¦FVfW%ö†÷7FÒÂ&V6÷&F–ærF†RF—FÆRÖÖVÖ÷'’&ævP¢òòò·7&2Â7&2²ÆVâ–&VB'’v÷&¶6òÆFR×v—Bò&VÆ’v—G2f÷ ¢òòò–âÖfÆ–v‡Bw&—FW2FòF†B&ævRà¢V"†7&FR’fâFVfW%ö†÷7E÷&VB‚g6VÆbÂ7&3¢¦6öç7BS‚ÂÆVã¢W6—¦RÂv÷&³¢–×Âfâ‚’²6VæB²w7FF–2’°¢6VÆbæFVfW'&VB‚¢æ6÷–W0¢çW6‚…7FW£¤†÷7E&VB‡7&22W6—¦RÂÆVâÂ&÷ƒ£¦æWr‡v÷&²’’“°¢Ð ¢òòò'Vç2F†RÆ—7Bw27V&Ö—76–öâ×F–ÖR7FW3²&Vg&W6†W2vò–çFò&F6† ¢òòò‡F†RF—FÆRw2&–r'VffW'2ÂsBÔ"öæRÖöærF†VÒÂ&R&VB'’Ö÷7@¢òòòÆ—7G2öb7V&Ö—76–öâÂF‡&÷Vv‚Öç’&ævW2’à¢òòò'Vç2FVfW'&VB†÷7B7FW2öâF†—2Æ—7BæB&WGW&ç2v†WF†W"FVfW'&VF ¢òòò6öçF–æVBç’VWVVBv÷&²†6†V6¶VB&Vf÷&REö6Æ÷6Rç'Vâ†fÇ6R–6ÆV'0¢òòò6Æ÷6R×F–ÖRf–ÆÇ2’à¢fâ'VåöFVfW'&VB‚g6VÆbÂ&F6ƒ¢f×WB&F6‚’Óâ&ööÂ°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢W6R7&FS£¦6÷—7FC£§´2ÂFGÓ°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæR‚'7FW2öbÆ—7B"“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§FW†ÆWfVÇ3£§7V&Ö—GFVB‡7FC£§G#£¦g&öÕ÷&Vb‡6VÆb’2W6—¦RÂ7F'FVB‚’“°¢ÆWB†EöFVfW'&VBÒ°¢ÆWB×WBFVfW'&VBÒ6VÆbæFVfW'&VB‚“°¢ÆWB†E÷v÷&²Ò†FVfW'&VBæ6÷–W2æ—5öV×G’‚¢bbFVfW'&VBçWÆöG2æ—5öV×G’‚¢bbFVfW'&VBæ¶WBæ—5öV×G’‚¢bbFVfW'&VBæ6÷–W5ö†VÆBæ—5öV×G’‚¢bbFVfW'&VBæ†VÆBæ—5öV×G’‚¢bbFVfW'&VBçFW‡GW&W2æ—5öV×G’‚¢bbFVfW'&VBçw&—FW2æ—5öV×G’‚¢bbFVfW'&VBæ&6·2æ—5öV×G’‚¢bbFVfW'&VBæEö6Æ÷6Ræ—5öV×G’‚’“°¢òòf–ÆÇ2†VÆBf÷"6Æ÷6RF†BF–Bæ÷B6öÖS²v—F‚F†R6†V6²À¢òòF†÷6RFöæRBF†R6Æ÷6Rv–ç7BF†V—"6÷W&6W2æ÷rà¢FVfW'&VBæEö6Æ÷6Rç'Vâ†fÇ6R“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢FVfW'&VBæEö6Æ÷6Ræ6†V6²‚“°¢òòF–væ÷7F–73¢F†R6öç7FçG2&VB–âF†R†Vf–WrÂ2f–ÆÀ¢òòFöæRæ÷rv÷VÆB6÷’F†VÒà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢FVfW'&VBæ†Vö6öç7FçG2çF¶R‚“°¢òòF–væ÷7F–72Âv—F‚F†RfVB†Vw26†V6³¢v†BF†RÆ—7B&VG2–à¢òòF†RfVB†Vv–ç7Bv†BvVçBWÂ&Vf÷&RF†—27V&Ö—76–öâw0¢òò6÷–W2&R6VçBà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢FVfW'&VBæfVE÷&VG2æ6†V6²‚“°¢†E÷v÷&°¢Ó°¢òòF–væ÷7F–73¢F†R72&V6÷&FW"w2W†V7WF–öç2öâF†RÆ—7BvWBF†V— ¢òò7V&Ö—76–öâ†7&FS£§77&V6’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§77&V3£§7V&Ö—GFVB‡6VÆb“°¢6VÆbæ6&EöFV6Æ&VBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢6VÆbæ6&Eö6Æ÷6VBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢–b†EöFVfW'&VB°¢&WGW&âfÇ6S°¢Ð¢f÷"7FW–âg6VÆbæFVfW'&VB‚’æ6÷–W2°¢òòF†R&öf–ÆW"w2¦öæRöbF†R7FWÂ'’¶–æB†f–æR¦öæW2’à¢ÆWB÷¦öæRÒ–bÆ'÷G&7“£¦f–æR‚’°¢W6RÆ'÷G&7“£¦Æö6F–öâ2C°¢Æ'÷G&7“£¥¦öæS£¦B†ÖF6‚7FW°¢7FW£¤6÷’‚ââ’ÓâB‚'7FW¢F—FÆR'VffW"6÷’"’À¢7FW£¤f–ÆÂ‚ââ’ÓâB‚'7FW¢f–ÆÂöbWÆöBÖVÖ÷'’"’À¢7FW£¥&Vg&W6‚‚ââ’ÓâB‚'7FW¢&Vg&W6‚"’À¢7FW£¤W†7B‚ââ’ÓâB‚'7FW¢W†7B&Vg&W6‚"’À¢7FW£¥'Vâ…ò’ÓâB‚'7FW¢v÷&²F†BÖ’w&—FRF—FÆRÖVÖ÷'’"’À¢7FW£¤†÷7B…ò’Â7FW£¤†÷7E&VB‚ââ’ÓâB‚'7FW¢†÷7Bv÷&²"’À¢7FW£¤wUw&—FR‚ââ’ÓâB‚'7FW¢6†FW"w&—FW2FV6Æ&VB"’À¢Ò¢ÒVÇ6R°¢Æ'÷G&7“£¥¦öæS£¦öfb‚¢Ó°¢òòF–ÖVBöæÇ’v†W&R—B—26÷VçFVB‡F†R5Rw26÷–W2Âf–ÆÇ2æ@¢òò7FW2öb÷W'2“¢Ö÷7B7FW2&R&Vg&W6†W2æB6†FW"×w&—FP¢òòFV6Æ&F–öç2ÂBÃg&ÖRÂæB6Æö6²&VBV6‚v2'@¢òòöb'Vâw2"ã2RöbF†R7V&Ö—GF–ærF‡&VB–âF†R6Æö6²à¢ÆWB7F'FVBÒÖF6†W2‡7FWÂ7FW£¤6÷’‚ââ’Â7FW£¤f–ÆÂ‚ââ’Â7FW£¥'Vâ…ò’Â7FW£¤†÷7B…ò’Â7FW£¤†÷7E&VB‚ââ’¢çF†Vâ‡7FC£§F–ÖS£¤–ç7FçC£¦æ÷r“°¢ÆWB6–æ6RÒÇÂ7F'FVBæÖö÷"ƒÂÇ7Â2æVÆ6VB‚’æ5öÖ–7&÷2‚’2ScB“°¢ÆWB6÷–VBÒÖF6‚7FW°¢e7FW£¤6÷’†G7BÂ7&2ÂÆVâÂÖFR’Óâ°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢FB„3£¤6÷–W2Â“°¢FB„3£¤6÷”'—FW2ÂÆVâ2ScB“°¢Ð¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWBòÒÖFS°¢òòöâF†R6&BÂ&V†–æBF†RfÆ–v‡G2…¶6÷•öÆFVÒ’à¢–bÆWB6öÖR‚‡6÷W&6RÂFW7BÂW‡G&’’ÒÄääTBçv—F‚‡ÇÂÖF6‚æ&÷'&÷r‚’ævWB‚b‡7FW2¦6öç7B7FW2W6—¦R’’°¢6öÖR…ÆææVC£¤6÷’†Â"ÂòÂòÂW‡G&’’Óâ6öÖR‚†æ6ÆöæR‚’Â"æ6ÆöæR‚’ÂW‡G&æ6ÆöæR‚’’’À¢òÓâæöæRÀ¢Ò’°¢6VÆbæ6÷•ööåö6&B‚g6÷W&6RÂfFW7BÂG7BÂ7&2ÂÆVâÂ&F6‚“°¢4$Eôõ$DU%³ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢4$Eôõ$DU%³ÒæfWF6…öFB†ÆVâ2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢òò÷F†W"6÷–W2÷fW"F†RFW7F–æF–öâw2'—FW2F†BF†P¢òò7V&Ö—76–öâ&Vg&W6†W2gFW"F†R6÷“¢F†R6ÖRà¢f÷"†÷F†W"ÂÂ"’–âfW‡G&°¢6VÆbæ6÷•ööåö6&B‚g6÷W&6RÂ÷F†W"Â¦Â7&2²†ÒG7B’Â"ÒÂ&F6‚“°¢4$Eôõ$DU%³…ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§6fV6÷“£¦6÷VçE÷7FW†ÖFRÂ7&FS£§6fV6÷“£¦†÷s£¤4$BÂÆVâ“°¢6öçF–çVS°¢Ð¢&F6‚çF—FÆU÷w&—GFVâ‚“°¢ÆWB÷†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†7&FS£§fÖ6ÆÇ3£¥†6S£¥7FW2“°¢ÆWB&VBÒ7&FS£§6fV6÷“£§7FW‚“°¢6÷•öÖVB†G7B2¦×WBS‚Â7&22¦6öç7BS‚ÂÆVâÂG'VR“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§6fV6÷“£¦6÷VçE÷7FW†ÖFRÂ&VBæ†÷r‚’ÂÆVâ“°¢G&÷‡&VB“°¢òòv—F‚F†R7V&Ö—76–öâw2öæR6¶–æs¢F†R¦÷W&æÂÆV&ç2—Bà¢7&FS£§vF6ƒ£§w&÷FR†G7BÂÆVâ“°¢ÆVà¢Ð¢e7FW£¤f–ÆÂ†G7BÂ7&2ÂÆVâÂÖFR’Óâ°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢FB„3£¤6÷–W2Â“°¢FB„3£¤6÷”'—FW2ÂÆVâ2ScB“°¢Ð¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWBòÒÖFS°¢òòöâF†R6&BÂ–âF†RÆ—7Bw2&VÇVFR…¶f–ÆÅöÆFVÒ’à¢–bÆWB6öÖR‚‡6†F÷rÂ6‡Væ²ÂBÂg&öÒ’’ÒÄääTBçv—F‚‡ÇÂÖF6‚æ&÷'&÷r‚’ævWB‚b‡7FW2¦6öç7B7FW2W6—¦R’’°¢6öÖR…ÆææVC£¤f–ÆÂ‡6†F÷rÂ6‡Væ²ÂBÂg&öÒÂââ’’Óâ6öÖR‚‡6†F÷ræ6ÆöæR‚’Â6‡Væ²æ6ÆöæR‚’Â¦BÂ¦g&öÒ’’À¢òÓâæöæRÀ¢Ò’°¢òòF†RF—FÆRw2'—FW2F†W&Rf—'7B‡F†R&Vg&W6‚ÆVfW0¢òòv†BF†R6†FW'2&Rw&—F–ærÆöæR“²F†W’vòW ¢òò†VBöbF†RÆ—7G2à¢&F6‚æFB‚g6†F÷rÂ7&2ÂÆVâÂ6³£§6—¦VB…v†ó£¤f–ÆÂÂÆVâ2ScB’“°¢6VÆbæ6&Eöf–ÆÇ2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çW6‚‚†6‡Væ²ÂBÂ6†F÷rÂg&öÒÂÆVâ2ScB’“°¢d”ÄÅôÄDU³ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢d”ÄÅôÄDU³EÒæfWF6…öFB†ÆVâ2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§6fV6÷“£¦6÷VçE÷7FW†ÖFRÂ7&FS£§6fV6÷“£¦†÷s£¤4$BÂÆVâ“°¢6öçF–çVS°¢Ð¢ÆWB÷†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†7&FS£§fÖ6ÆÇ3£¥†6S£¥7FW2“°¢òò—G26÷W&6R–âÆ6Rv†W&Rf–Ww2F†R'VçF–ÖRÖV@¢òò6†÷r—B†7&FS£§6fV6÷“£§&VF’à¢ÆWB&VBÒ7&FS£§6fV6÷“£§7FW‚“°¢6÷•öÖVB†G7B2¦×WBS‚Â7&22¦6öç7BS‚ÂÆVâÂfÇ6R“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§6fV6÷“£¦6÷VçE÷7FW†ÖFRÂ&VBæ†÷r‚’ÂÆVâ“°¢G&÷‡&VB“°¢ÆVà¢Ð¢7FW£¥&Vg&W6‚‡6†F÷rÂFG&W72ÂÆVâÂ6²’Óâ°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢FB„3£¥&Vg&W6†W2Â“°¢FB„3£¥&Vg&W6„'—FW2Â¦ÆVâ2ScB“°¢Ð¢òòv†B÷F†W"6÷–W2r6†FW'2w&—FRF†W&RÂg&öÒF†VÒöà¢òòF†R6&B&V†–æBF†RfÆ–v‡G2…¶&Vg&W6…öÆFVÒ“¢F†÷6P¢òò'—FW26Æ÷6VBFòF†—26÷’w2&Vg&W6†W2f—'7B‡F†P¢òò&Vg&W6‚ÆVfW2F†VÒ2F†W’&R’ÂVçF–ÂF†—2fÆ–v‡@¢òòÆæG2à¢ÄääTBçv—F‚‡ÇÂ°¢–bÆWB6öÖR…ÆææVC£¥&Vg&W6‚‡–V6W2’’Òæ&÷'&÷r‚’ævWB‚b‡7FW2¦6öç7B7FW2W6—¦R’’°¢f÷"‡6÷W&6RÂÂ"’–â–V6W2°¢–bÆWB…6öÖR†g&öÒ’Â6öÖR‡Fò’’Ò‡6÷W&6Ræöfg6WEö–â‚¦2ScB’Â6†F÷ræöfg6WEö–â‚¦2ScB’’°¢°¢ÆWB÷†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†7&FS£§fÖ6ÆÇ3£¥†6S£¤FV6Æ&R“°¢6†F÷ræ6Æ÷6–ær‚¦Â"Ò“°¢Ð¢6VÆbæ6&Eö6Æ÷6VBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çW6‚‚€¢6†F÷ræ6ÆöæR‚’À¢¦À¢"ÒÀ¢6÷W&6Ræ6ÆöæR‚’À¢’“°¢4$Eô4õ”U2çv—F‚‡Æ7Â°¢2æ&÷'&÷uö×WB‚’çW6‚„6&D6÷’°¢7&3¢6÷W&6Ræ6ÆöæR‚’À¢g&öÒÀ¢G7C¢6†F÷ræ6ÆöæR‚’À¢FòÀ¢ÆVã¢†"Ò’2ScBÀ¢Ò¢Ò“°¢4$Eôõ$DU%³EÒæfWF6…öFB‚†"Ò’2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢Ð¢4$Eôõ$DU%³5ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢–b6†F÷ræ6&FVB‚’°¢4$Eôõ$DU%³•ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢Ð¢Ò“°¢&F6‚æFB‡6†F÷rÂ¦FG&W72Â¦ÆVâÂ¦6²“°¢6öçF–çVS°¢Ð¢7FW£¤W†7B‡6†F÷rÂFG&W72ÂÆVâÂ6²’Óâ°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢FB„3£¥&Vg&W6†W2Â“°¢FB„3£¥&Vg&W6„'—FW2Â¦ÆVâ2ScB“°¢Ð¢&F6‚æFEöW†7B‡6†F÷rÂ¦FG&W72Â¦ÆVâÂ¦6²“°¢6öçF–çVS°¢Ð¢7FW£¥'Vâ‡v÷&²’Â7FW£¤†÷7B‡v÷&²’Â7FW£¤†÷7E&VB…òÂòÂv÷&²’Óâ°¢–bÖF6†W2‡7FWÂ7FW£¥'Vâ…ò’’°¢&F6‚çF—FÆU÷w&—GFVâ‚“°¢Ð¢ÆWB†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†7&FS£§fÖ6ÆÇ3£¥†6S£¥7FW2“°¢v÷&²‚“°¢G&÷‡†6R“°¢òò—Bw&÷FRF—FÆRÖVÖ÷'’Âv†W&R—2æ÷B¶æ÷vâ†W&S¢F†P¢òò7V&Ö—76–öâw2öæR6¶–ærVæG2ÂÆFW"&Vg&W6†W26²æWrà¢–bÖF6†W2‡7FWÂ7FW£¥'Vâ…ò’’°¢7&FS£§vF6ƒ£¦6µööæ6UöVæB‚“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢FB„3£¥'Vç2Â“°¢FB„3£¥'VåW2Â6–æ6R‚’“°¢Ð¢6öçF–çVS°¢Ð¢7FW£¤wUw&—FR‡6†F÷rÂFG&W72ÂÆVâ’Óâ°¢òòF†R6†FW'27F'Bg&öÒF†RF—FÆRw2FF¢F†—26÷’w0¢òòVæF–ær&Vg&W6‚f—'7BâF†R÷F†W"6÷–W2rv—Bf÷ ¢òòF†RæW‡BfÇW6‚öbÆÂ†fÇW6†–ærÆÂöbF†VÒBWfW'¢òò&ævRF—7F6‚w&—FW2ÖFRF†÷W6æG2öbw&—FR×vF6€¢òò6¶–æw2g&ÖR’à¢–b&F6‚æ†2‡6†F÷r’°¢ÆWB÷†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†7&FS£§fÖ6ÆÇ3£¥†6S£¥&Vg&W6„öæR“°¢&F6‚æfÇW6…ööæR‡6†F÷r“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB6æ6†÷BÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢ÆWB÷†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†7&FS£§fÖ6ÆÇ3£¥†6S£¤FV6Æ&R“°¢6†F÷rçw&—F–ær‚¦FG&W72Â¦ÆVâ“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢FB„3£¤wUw&—FW2Â“°¢FB„3£¥6æ6†÷EW2Â6æ6†÷BæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScB“°¢Ð¢6öçF–çVS°¢Ð¢Ó°¢$U$”äu³ÒæfWF6…öFB‡6–æ6R‚’Â÷&FW&–æs£¥&VÆ†VB“°¢$U$”äu³ÒæfWF6…öFB†6÷–VB2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢†EöFVfW'&V@¢Ð§Ð ¢òòò7V&Ö—76–öâw2&Vg&W6†W2öb†÷7B6÷–W2'Vâöâ6WfW&ÂF‡&VG2Â6÷¢òòòFòF‡&VBÂv†VâfÇW6‚†öÆG2f÷W"÷"Ö÷&Rà¢òòð¢òòò7V&Ö—76–öâ'&–æw26öÖR6—‡G’6÷–W2WFòFFS¢f÷"V6‚ÂF†RvW0¢òòòF†RF—FÆRw&÷FR&R6¶VBf÷"æB&VBF‡&÷Vv‚F†R¶W&æVÂ–çFòF†P¢òòò6÷’âöæRgFW"F†R÷F†W"öâF†R7V&Ö—GF–ærF‡&VBF†Bv2F†Rg&ÖP¢òòòÆ–æRw2&6÷–W2"ÂCRÓS×2g&ÖRÂæBF†R6÷–W2†fRæ÷F†–ærFòFð¢òòòv—F‚öæRæ÷F†W#¢V6‚&Vg&W6‚w&—FW2—G2÷vâ6÷’æB—G2÷vâæ÷FW2À¢òòòæB&VG2F—FÆRÖVÖ÷'’â6òF†R6÷–W2öbfÇW6‚&R7&VB÷fW"F†P¢òòòF‡&VG2¶WBf÷"F†R6æ6†÷G2†7&FS£§6†F÷s£§v–FV’âF†Rw&—FR×vF6€¢òòò¦÷W&æÂæBF†RwV&G2&R&V†–æBF†V—"÷vâÆö6·2Â2F†W’&Rf÷"F†P¢òòòF—FÆRw2F‡&VG2à¦6öç7Bt”DUôe$ôÓ¢W6—¦RÒC° ¢òòò6–æ6RF†RÆ7Bg&ÖR×&FRÆ–æS¢fÇW6†W27&V@¢òòò÷fW"F‡&VG2ÂF†V—"vÆÂF–ÖR‡W2’ÂF†V—"¦ö'2†6÷’V6‚’ÂF†R¦ö'2p¢òòò7VÖÖVBF–ÖRÂF†RÆöævW7B¦ö"öbV6‚fÇW6‚7VÖÖVBÂæBF†RF–ÖRF†P¢òòò7V&Ö—GF–ærF‡&VB7VçB–â¦ö'2—G6VÆbà§7FF–2t”DUõ$Te$U4ƒ¢·7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC²eÒÒ¶6öç7B²7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ’Ó²eÓ° ¢òòò7V&Ö—76–öâw2&Vg&W6†W2æ÷BFöæR–WBÂÖW&vVBW"'VffW"6÷’–çFòF†P¢òòò&ævRF†B6÷fW'2F†VÓ¢FöæR&Vf÷&R7FWF†Bw&—FW2F—FÆRÖVÖ÷'’÷ ¢òòòv—fW2&ævRFò6†FW'2ÂæB&Vf÷&RF†RÆ—7G2'Vâà¢òòð¢òòòÇ6òF†RFW‡GW&W2'&÷Vv‡BWFòFFR–âF†R7V&Ö—76–öâ6òf#¢Ö÷7@¢òòòÆ—7G2öbv÷&ÆB7V&Ö—76–öâ6×ÆRF†R6ÖRFW‡GW&W2ÂæBFW‡GW&R–à¢òòò‡—6–6Â×vRÖVÖ÷'’—2†6†VBv†öÆRV6‚F–ÖR—B—26†V6¶VBâ6†V6¶V@¢òòòöæ6RÂ—B—26†V6¶VBv–âöæÇ’gFW"7FWF†Bw&—FW2F—FÆRÖVÖ÷'’à¢5¶FW&—fR„FVfVÇB•Ð§7G'V7B&F6‚°¢&Vg&W6†W3¢fV3ÄvF†W&VCâÀ¢òòòv†W&RV6‚6÷’†'’FG&W72’—2–â&Vg&W6†W6¢F†RÆ—7BF†BÖ¶W0¢òòòF†R†Vw2'VffW'2&VG’FG26öÖRBÃ6÷–W2ÂæB6V&6†–ærF†VÐ¢òòòf÷"WfW'’&Vg&W6‚öb7V&Ö—76–öâv2FVç2öbÖ–ÆÆ–öç2ö`¢òòò6ö×&—6öç2g&ÖRà¢–æFWƒ¢f7DÖÇW6—¦RÂW6—¦SâÀ§Ð ¢òòòv†B&F6‚†2vF†W&VBf÷"öæR6÷’à§7G'V7BvF†W&VB°¢6†F÷s¢7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÀ¢òòòF†R7âF†B6÷fW'2—G2Æ–â&Vg&W6†W2†7FW£¥&Vg&W6†²g&öÒà¢òòòFö¢æöæR’à¢g&öÓ¢W6—¦RÀ¢Fó¢W6—¦RÀ¢òòòF†R&ævW2Fò'&–ærWFòFFRW†7FÇ’†7FW£¤W†7F’à¢W†7C¢fV3Â‡W6—¦RÂW6—¦R“âÀ¢òòòv—F‚Ä%ô4µõt…“Ó¢F†RÆ–â&Vg&W6†W2†FG&W72Â'—FW2Âv†ð¢òòò6¶VB’æBF†RW†7BöæW2†7&FS£¦6·v‡–’Â–â÷&FW"à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÖVÖ&W'3¢fV3Â‡W6—¦RÂW6—¦RÂ6²“âÀ¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢W†7EöÖVÖ&W'3¢fV3Â‡W6—¦RÂW6—¦RÂ6²“âÀ§Ð ¦–×Â&F6‚°¢òòòF†R6÷’w2VçG'’ÂÖFR–b—B†2æöæRà¢fâVçG'’‚f×WB6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâ’Óâf×WBvF†W&VB°¢ÆWB¶W’Ò7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦S°¢ÆWBBÒÖF6‚6VÆbæ–æFW‚ævWB‚f¶W’’°¢6öÖR‚fB’ÓâBÀ¢æöæRÓâ°¢6VÆbæ–æFW‚æ–ç6W'B†¶W’Â6VÆbç&Vg&W6†W2æÆVâ‚’“°¢6VÆbç&Vg&W6†W2çW6‚„vF†W&VB°¢6†F÷s¢6†F÷ræ6ÆöæR‚’À¢g&öÓ¢W6—¦S£¤Ô‚À¢Fó¢À¢W†7C¢fV3£¦æWr‚’À¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÖVÖ&W'3¢fV3£¦æWr‚’À¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢W†7EöÖVÖ&W'3¢fV3£¦æWr‚’À¢Ò“°¢6VÆbç&Vg&W6†W2æÆVâ‚’Ò¢Ð¢Ó°¢f×WB6VÆbç&Vg&W6†W5¶EÐ¢Ð ¢fâFB‚f×WB6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÂFG&W73¢W6—¦RÂÆVã¢W6—¦RÂ6³¢6²’°¢ÆWBVæBÒFG&W72²ÆVã°¢ÆWB"Ò6VÆbæVçG'’‡6†F÷r“°¢‡"æg&öÒÂ"çFò’Ò‡"æg&öÒæÖ–â†FG&W72’Â"çFòæÖ‚†VæB’“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–b7&FS£¦6·v‡“£¦öâ‚’°¢"æÖVÖ&W'2çW6‚‚†FG&W72ÂÆVâÂ6²’“°¢Ð¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWBòÒ6³°¢Ð ¢òòò&ævRöb6†F÷vw26÷’Fò'&–ærWFòFFRW†7FÇ¢òòò†7FW£¤W†7F’à¢fâFEöW†7B‚f×WB6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâÂFG&W73¢W6—¦RÂÆVã¢W6—¦RÂ6³¢6²’°¢ÆWB"Ò6VÆbæVçG'’‡6†F÷r“°¢"æW†7BçW6‚‚†FG&W72ÂFG&W72²ÆVâ’“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–b7&FS£¦6·v‡“£¦öâ‚’°¢"æW†7EöÖVÖ&W'2çW6‚‚†FG&W72ÂÆVâÂ6²’“°¢Ð¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWBòÒ6³°¢Ð ¢òòòv†WF†W"&Vg&W6‚öb6†F÷vw26÷’—2vF†W&VBà¢fâ†2‚g6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâ’Óâ&ööÂ°¢6VÆbæ–æFW‚æ6öçF–ç5ö¶W’‚b‡7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦R’¢Ð ¢òòò&Vf÷&R6†FW'2&Rv—fVâ&ævRöb6†F÷vw26÷“¢—G2VæF–æp¢òòò&Vg&W6‚—2FöæRÂF†R÷F†W'27F’VæF–ærà¢fâfÇW6…ööæR‚f×WB6VÆbÂ6†F÷s¢g7FC£§7–æ3£¤&3Æ7&FS£§6†F÷s£¥6†F÷sâ’°¢ÆWB6öÖR†B’Ò6VÆbæ–æFW‚ç&VÖ÷fR‚b‡7FC£§7–æ3£¤&3£¦5÷G"‡6†F÷r’2W6—¦R’’VÇ6R°¢&WGW&ã°¢Ó°¢ÆWBvF†W&VBÒ6VÆbç&Vg&W6†W2ç7v÷&VÖ÷fR†B“°¢òòF†RÆ7BVçG'’Föö²—G2Æ6Rà¢–bÆWB6öÖR†Ö÷fVB’Ò6VÆbç&Vg&W6†W2ævWB†B’°¢6VÆbæ–æFW‚æ–ç6W'B‡7FC£§7–æ3£¤&3£¦5÷G"‚fÖ÷fVBç6†F÷r’2W6—¦RÂB“°¢Ð¢6VÆc£§WFFR†vF†W&VB“°¢Ð ¢òòò'&–æw2v†Bv2vF†W&VBf÷"6÷’WFòFFRÂF–ÖVBà¢fâWFFR†vF†W&VC¢vF†W&VB’°¢ÆWBvF†W&VB²6†F÷rÂg&öÒÂFòÂââÒÒfvF†W&VC°¢òò…Æ–â&Vg&W6†W2F†W&RvW&S¢g&öÖ—2F†V—"Æ÷vW7BFG&W72â¢–bg&öÒÃÒFò°¢òòv‡’—B6·2†7&FS£¦6·v‡–’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWBv‡’ÒvF†W&VBæÖVÖ&W'2æ—5öV×G’‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bv‡’°¢7&FS£¦6·v‡“£¦&Vv–â‚“°¢Ð¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢ÆWB6÷–VBÒ6†F÷rçWFFR‚¦g&öÒÂFòÒg&öÒ“°¢ÆWBW2Ò7F'FVBæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScC°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bv‡’°¢7&FS£¦6·v‡“£¦VæB‡6†F÷rÂ¦g&öÒÂ§FòÂfvF†W&VBæÖVÖ&W'2Â7&FS£¦6·v‡“£¥Væ—C£¥WFFR“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£§&ævR‚¦g&öÒÂFòÒg&öÒÂW2Â“°¢$U$”äu³ÒæfWF6…öFB‡W2Â÷&FW&–æs£¥&VÆ†VB“°¢$U$”äu³ÒæfWF6…öFB†6÷–VB2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢–bvF†W&VBæW†7Bæ—5öV×G’‚’°¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢ÆWB‡&ævW2Â6÷–VBÂ'W7’’Ò6†F÷rçF¶UöW†7B‚fvF†W&VBæW†7B“°¢ÆWBW2Ò7F'FVBæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScC°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§&ö÷G6—¦S£§F¶VåöW†7B‡&ævW2Â6÷–VB2ScBÂ'W7’2ScBÂW2“°¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWBòÒ‡&ævW2Â'W7’“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bvF†W&VBæW†7EöÖVÖ&W'2æ—5öV×G’‚’°¢ÆWBÆ÷rÒvF†W&VBæW†7Bæ—FW"‚’æÖ‡Ç'Â"ã’æÖ–â‚’çVçw&ö÷"ƒ“°¢ÆWB†–v‚ÒvF†W&VBæW†7Bæ—FW"‚’æÖ‡Ç'Â"ã’æÖ‚‚’çVçw&ö÷"ƒ“°¢7&FS£¦6·v‡“£¦VæB‡6†F÷rÂÆ÷rÂ†–v‚ÂfvF†W&VBæW†7EöÖVÖ&W'2Â7&FS£¦6·v‡“£¥Væ—C£¤W†7B“°¢Ð¢$U$”äu³ÒæfWF6…öFB‡W2Â÷&FW&–æs£¥&VÆ†VB“°¢$U$”äu³ÒæfWF6…öFB†6÷–VB2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢Ð ¢òòò&Vf÷&R7FWF†Bw&—FW2F—FÆRÖVÖ÷'“¢VæF–ær&Vg&W6†W2&RFöæP¢òòòf—'7Bà¢fâF—FÆU÷w&—GFVâ‚f×WB6VÆb’°¢6VÆbæfÇW6‚‚“°¢Ð ¢fâfÇW6‚‚f×WB6VÆb’°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæR‚&fÇW6ƒ¢&Vg&W6†W2"“°¢6VÆbæ–æFW‚æ6ÆV"‚“°¢ÆWB÷†6RÒ7&FS£§fÖ6ÆÇ3£¦VçFW"†–b6VÆbç&Vg&W6†W2æÆVâ‚’ãÒt”DUôe$ôÒ°¢7&FS£§fÖ6ÆÇ3£¥†6S£¥&Vg&W6…v–FP¢ÒVÇ6R°¢7&FS£§fÖ6ÆÇ3£¥†6S£¥&Vg&W6…6ÖÆÀ¢Ò“°¢òòöæRw&—FR×vF6‚6¶–ærf÷"F†R6÷–W2F†BÆ–R6Æ÷6RFövWF†W"À¢òòæ÷BöæRW"6÷’‡6¶—VBv†Vâ6µööæ6VÇ&VG’6÷fW'2F†R7V&Ö—76–öâ’à¢ÆWB†VBÒ6VÆbç&Vg&W6†W2æÆVâ‚’âbb7&FS£§vF6ƒ£¦¶WB‚“°¢–b†VB°¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢ÆWB&ævW3¢fV3Â‡W6—¦RÂW6—¦R“âÒ6VÆ`¢ç&Vg&W6†W0¢æ—FW"‚¢æf–ÇFW"‡Ç'Â"æg&öÒÃÒ"çFòbb"ç6†F÷rçVçvF6†VB‚’¢æÖ‡Ç'Â‡"æg&öÒÂ"çFò’¢æ6öÆÆV7B‚“°¢7&FS£§vF6ƒ£¦6µö†VB‚g&ævW2“°¢$U$”äu³ÒæfWF6…öFB‡7F'FVBæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScBÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢–b6VÆbç&Vg&W6†W2æÆVâ‚’ãÒt”DUôe$ôÒ°¢òòV6‚6÷’öâ—G2÷vâÂ6WfW&ÂBF–ÖS¢6÷’w2&Vg&W6€¢òòw&—FW2F†B6÷’æB&VG2F—FÆRÖVÖ÷'’Âæ÷F†–æröbæ÷F†W"w2à¢òòF†RF–ÖR6÷VçFVB—2F†RF–ÖR—BFöö²Âæ÷BF†RF‡&VG2r7VÒà¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢ÆWB&Vf÷&RÒ$U$”äu³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢òòF–væ÷7F–72…¶t”DUõ$Te$U4†Ò“¢V6‚¦ö"w2F–ÖRÂF†RÆöævW7BÀ¢òòæBF†R7V&Ö—GF–ærF‡&VBw2÷vâ6†&Rà¢ÆWBÖRÒ7FC£§F‡&VC£¦7W'&VçB‚’æ–B‚“°¢ÆWBF–ÖW2Ò7FC£§7–æ3£¤&3£¦æWr…¶6öç7B²7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ’Ó²5Ò“°¢ÆWBâÒ6VÆbç&Vg&W6†W2æÆVâ‚’2ScC°¢ÆWB¦ö'3¢fV3Ä&÷ƒÆG–âfäöæ6R‚’²6VæCãâÒ6VÆ`¢ç&Vg&W6†W0¢æG&–â‚ââ¢æÖ‡ÆvF†W&VGÂ°¢ÆWBF–ÖW2ÒF–ÖW2æ6ÆöæR‚“°¢&÷ƒ£¦æWr†Ö÷fRÇÂ°¢ÆWBBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢6VÆc£§WFFR†vF†W&VB“°¢ÆWBW2ÒBæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScC°¢F–ÖW5³ÒæfWF6…öFB‡W2Â÷&FW&–æs£¥&VÆ†VB“°¢F–ÖW5³ÒæfWF6…öÖ‚‡W2Â÷&FW&–æs£¥&VÆ†VB“°¢–b7FC£§F‡&VC£¦7W'&VçB‚’æ–B‚’ÓÒÖR°¢F–ÖW5³%ÒæfWF6…öFB‡W2Â÷&FW&–æs£¥&VÆ†VB“°¢Ð¢Ò’2&÷ƒÆG–âfäöæ6R‚’²6VæCà¢Ò¢æ6öÆÆV7B‚“°¢7&FS£§6†F÷s£§v–FU÷'Vâ†¦ö'2“°¢ÆWBvÆÂÒ7F'FVBæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScC°¢f÷"†’Âb’–â³ÂvÆÂÂâÂF–ÖW5³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’ÂF–ÖW5³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’ÂF–ÖW5³%ÒæÆöB„÷&FW&–æs£¥&VÆ†VB•Ð¢æ–çFõö—FW"‚¢æVçVÖW&FR‚¢°¢t”DUõ$Te$U4…¶•ÒæfWF6…öFB‡bÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢ÆWB7VÖÖVBÒ$U$”äu³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’ç6GW&F–æu÷7V"†&Vf÷&R“°¢$U$”äu³ÒæfWF6…÷7V"‡7VÖÖVBç6GW&F–æu÷7V"‡7F'FVBæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScB’Â÷&FW&–æs£¥&VÆ†VB“°¢ÒVÇ6R°¢f÷"vF†W&VB–â6VÆbç&Vg&W6†W2æG&–â‚ââ’°¢6VÆc£§WFFR†vF†W&VB“°¢Ð¢Ð¢–b†VB°¢7&FS£§vF6ƒ£¦6µö†VEöFöæR‚“°¢Ð¢Ð§Ð ¢òòò6÷–W2F—FÆRÖVÖ÷'’B7V&Ö—76–öââF†R&ævW2vW&R6†V6¶VBv–ç7BF†V— ¢òòò&W6÷W&6W2v†Vâ&V6÷&FVBÂ'WBF†RF—FÆRÖ’6–æ6R†fRVæÖVBvW2ö`¢òòòF†VÒ‡F–ÆVBÖVÖ÷'’ÂvRÖ–æw2’Âv†–6‚&VB2¦W&÷2†W&S²F—FÆP¢òòòFW7F–æF–öâ†F—FÆUöG7F’F†B—2æ÷BÆÂÖVB—2ÆVgBÆöæRà¢òòð¢òòòF†R6÷W&6R—2&VBF‡&÷Vv‚F†R¶W&æVÂ†&VE&ö6W74ÖVÖ÷'–’Âv†–6€¢òòò&W÷'G2âVæÖVBvR–ç7FVBöbfVÇF–ærâ6¶–ærf—'GVÅVW'–f—'7@¢òòò6÷7B&÷WB"×2W"6÷’–âF†RF—FÆRw2&–rööÇ2†—BvÆ·2F†RvP¢òòòF&ÆW2FòF†R&Vv–öâw2VæB’Âv†–6‚ÖFR6÷–W2'VâBÓ#Ô"÷2à¢5·G&6µö6ÆÆW%Ð§V"†7&FR’fâ6÷•öÖVB†G7C¢¦×WBS‚Â7&3¢¦6öç7BS‚ÂÆVã¢W6—¦RÂF—FÆUöG7C¢&ööÂ’°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæUöf–æR‚&6÷’öbF—FÆRÖVÖ÷'’"“°¢òòF—FÆR6÷’Fò÷"g&öÒ–V6Rw2FG&W72†7&FS£§–V6W6’—2ÖFP¢òòöâF†R6&B†7&FS£¦Æ—7F6÷•ö÷væVF“²†W&R—B—2&VgW6VBà¢–bF—FÆUöG7Bbb†7&FS£§–V6W3£¦†öÆG2†G7B2ScBÂÆVâ2ScB’ÇÂ7&FS£§–V6W3£¦†öÆG2‡7&22ScBÂÆVâ2ScB’’°¢7&FS£§–V6W3£§&VgW6VB†7&FS£§–V6W3£¥&VgW6VC£¥F—FÆT6÷’ÂG7B2ScBÂÆVâ2ScB“°¢&WGW&ã°¢Ð¢òò–çFòÆ—fR–V6Rw27—7FVÒ6÷“¢F†R–V6RFöW2æ÷B6VR—B†6÷VçFVB’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bF—FÆUöG7B°¢7&FS£§–V6W3£¦÷W'2†G7B2W6—¦RÂÆVâÂ7&FS£§–V6W3£¤÷W'3£¥F—FÆT6÷’“°¢Ð¢òò6÷W&6R–â'VffW"F†RuR÷vç2†7&FS£§v6†V“¢—G2'—FW2F†W&P¢òò&Ræ÷BF†RuRw3²6÷VçFVB'’&VFW"à¢–b7&FS£§&Vv–öç3£§F÷V6†W5÷F¶Vâ‡7&22W6—¦RÂÆVâ’°¢7&FS£§&Vv–öç3£§7FÆU÷&VB‡7&22W6—¦RÂÆVâÂ7FC£§æ–3£¤Æö6F–öã£¦6ÆÆW"‚’“°¢Ð¢–bÆVâÓÒ°¢&WGW&ã°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§&Vv–öç3£§&VEöç’‡7&22W6—¦RÂÆVâ“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–bF—FÆUöG7B°¢7&FS£§&Vv–öç3£¦–çFò†G7B2W6—¦RÂÆVâ“°¢Ð¢òòF—FÆRFW7F–æF–öâF†B—2æ÷BÆÂÖVB—2ÆVgBÆöæRâ6¶–æp¢òòv–æF÷w2f—'7B†f—'GVÅVW'–’vÆ·2F†RvRF&ÆW2FòF†RVæBö`¢òòF†RFW7F–æF–öâw2&Vv–öã¢–âF†RF—FÆRw2&–r&Æö6·2F†B—0¢òòÖ–ÆÆ—6V6öæG26÷’ÂæB—Bv26WfVçF‚öbF†R7V&Ö—GF–ærF‡&VBw0¢òòF–ÖR–âvÖWÆ’†öæR'Vã¢söbSÆöö·2’âF†R¶W&æVÂw26÷’&VÆ÷p¢òò6—2F†R6ÖRv†Vâ—Bf–Ç2Â6òF†RVW7F–öâ—2öæÇ’6¶VBF†Vâà¢òòF†R¶W&æVÂw&—FW2F†RFW7F–æF–öã¢—B×W7Bæ÷B&RwV&FVBâ—G0¢òò6öç7VÖW'2&RFöÆBv†VâF†—2—2G&÷VBÂBF†RgVæ7F–öâw2VæBÀ¢òòv†–6†WfW"v’&VÆ÷rF†R'—FW2vVçB–âà¢ÆWB÷w&—GFVâÒF—FÆUöG7BçF†Vâ‡ÇÂ°¢òòF—FÆR6÷’6'&–VB÷WB–âF—FÆRÖVÖ÷'“¢'VffW"ö&¦V7G2ö`¢òò7&FS£¦'Vfö&¦w26Æ72F†W&RÆVfR—Bà¢7&FS£¦'Vfö&££¦Æ–W%÷w&—FW2†G7B2W6—¦RÂÆVâ“°¢7&FS£§vF6ƒ£§w&—F–ær†G7B2W6—¦RÂÆVâ¢Ò“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWBÖ÷fVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢òò–çFòF—FÆRÖVÖ÷'“¢F‡&÷Vv‚F†R¶W&æVÂ†—G2&÷FV7F–öâ—2F†P¢òòF—FÆRw2Â÷"÷W'2§W7Bv—fVâ&6³²7&FS£§6fV6÷–&VG2–âÆ6P¢òòöæÇ’–çFòÖVÖ÷'’öb÷W'2’à¢ÆWBv†öÆRÒ&VE÷Fò‡7&2ÂG7BÂÆVâÂF—FÆUöG7B“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¤Ö÷fUW2ÂÖ÷fVBæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScB“°¢–bv†öÆR°¢&WGW&ã°¢Ð¢òòF†R6÷’f–ÆVC¢6÷W&6RvR—2æ÷BF†W&RÂ÷"F†RFW7F–æF–öâ—0¢òòæ÷BÆÂÖVBâF†VâF†RFW7F–æF–öâ7F—22—B—2‡F†R¶W&æVÂÖ¢òò†fRw&—GFVâ—G2f—'7BvW2’à¢–bF—FÆUöG7Bbb7&FS£§FW‡GW&S£¦6öÖÖ—GFVB†G7BÂÆVâ’°¢&WGW&ã°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¤fÆÆ&6·2Â“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB7'6RÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢–bF—FÆUöG7BbbÆVâãÒcBÃÂ°¢&VE÷7'6R‡7&2ÂG7BÂÆVâ“°¢ÒVÇ6R°¢&VE÷–V6W2‡7&2ÂG7BÂÆVâÂF—FÆUöG7B“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¥7'6UW2Â7'6RæVÆ6VB‚’æ5öÖ–7&÷2‚’2ScB“°§Ð ¢òòògFW"f–ÆVB'VÆ²&VB–çFò†÷7BÖVÖ÷'’Â6¶—6öçF–wV÷W2†öÆW2âæWfW ¢òòò66†RF†RVW'’7&÷726÷–W3¢F†RF—FÆRÖ’&VÖF†R6ÖRFG&W72à¦fâ&VE÷7'6R‡7&3¢¦6öç7BS‚ÂG7C¢¦×WBS‚ÂÆVã¢W6—¦R’°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæR‚'&VB&÷VæBVæÖVBvW2"“°¢W6Rv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¤ÖVÖ÷'“£§°¢ÔTÕô4ôÔÔ•BÂÔTÔõ%•ô$4”5ô”ädõ$ÔD”ôâÂtUôäô44U52Âf—'GVÅVW'’À¢Ó°¢ÆWB×WBöfg6WBÒ°¢v†–ÆRöfg6WBÂÆVâ°¢ÆWBBÒ7&2çw&–æuöFB†öfg6WB“°¢ÆWBFòÒG7Bçw&–æuöFB†öfg6WB“°¢ÆWB&VÖ–æ–ærÒÆVâÒöfg6WC°¢òò4dUE“¢F†RVW'’–ç7V7G2âFG&W72æBf–ÆÇ2Æö6Â7G'V7GW&Rà¢ÆWB×WB–æfó¢ÔTÔõ%•ô$4”5ô”ädõ$ÔD”ôâÒVç6fR²7FC£¦ÖVÓ£§¦W&öVB‚’Ó°¢ÆWB6—¦RÒVç6fR²f—'GVÅVW'’†Bæ67B‚’Âf×WB–æfòÂ6—¦Uööe÷fÂ‚f–æfò’’Ó°¢ÆWBâÒ†–æfòä&6TFG&W722W6—¦R’ç6GW&F–æuöFB†–æfòå&Vv–öå6—¦R¢ç6GW&F–æu÷7V"†B2W6—¦R’æÖ–â‡&VÖ–æ–ær“°¢–b6—¦RÒ6—¦Uööe÷fÂ‚f–æfò’ÇÂâÓÒ°¢&VE÷–V6W2†BÂFòÂ&VÖ–æ–ærÂG'VR“°¢'&V³°¢Ð¢òòF–væ÷7F–73¢wV&BvR–â6÷’w2&ævR†F‡&VBw27F6°¢òò&W6–FRF—FÆRÖVÖ÷'’’Â6–Böæ6RW"&Vv–öâà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–b–æfòå7FFRÓÒÔTÕô4ôÔÔ•Bbb–æfòå&÷FV7Bbv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¤ÖVÖ÷'“£¥tUôuT$BÒ°¢7FF–24”C¢×WFWƒÅfV3ÇW6—¦SãâÒ×WFWƒ£¦æWr…fV3£¦æWr‚’“°¢ÆWB×WB6–BÒ4”BæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢–b6–BæÆVâ‚’ÂcBbb6–Bæ6öçF–ç2‚b†–æfòäÆÆö6F–öä&6R2W6—¦R’’°¢6–BçW6‚†–æfòäÆÆö6F–öä&6R2W6—¦R“°¢G&6–æs£¦FV'Vr€¢6÷’Òf÷&ÖEö&w2‚'³¢7‡Ò·³¢7‡Ò"Â7&22W6—¦RÂÆVâ’À¢&Vv–öâÒf÷&ÖEö&w2‚'³¢7‡Ò·³¢7‡Ò"Â–æfòä&6TFG&W722W6—¦RÂ–æfòå&Vv–öå6—¦R’À¢ÆÆö6F–öâÒf÷&ÖEö&w2‚'³¢7‡Ò"Â–æfòäÆÆö6F–öä&6R2W6—¦R’À¢'F—FÆRÖVÖ÷'’6÷–W3¢6÷’7ç2wV&BvRÂ&VB2¦W&÷2‡6–Böæ6RW"&Vv–öâÂF†Rf—'7BcB’ ¢“°¢Ð¢Ð¢òòwV&BvR†F‡&VBw27F6²&W6–FRF—FÆRÖVÖ÷'’¢òò†öÆG2æ÷F†–æröbF†RF—FÆRw2uRFF¢¦W&÷2Âv—F†÷WBF÷V6†–ær—@¢òò‡&VF–ær—BF¶W2F†RwV&BöfbÂ÷"÷fW&fÆ÷w27F6²’âGvò'Vç0¢òòf÷VæB6÷–W2öbF—FÆRÖVÖ÷'’&V6†–ærFVâwV&BvW2@¢òòF†R&÷GFöÒöbF‡&VB7F6·2†v–æF÷rBÂv–æF÷w2–âF†RÆ÷p¢òò†V2’ÂV6‚&VBF‡&÷Vv‚F†R¶W&æVÂà¢ÆWBwV&BÒ–æfòå&÷FV7Bbv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¤ÖVÖ÷'“£¥tUôuT$BÒ°¢–b–æfòå7FFRÒÔTÕô4ôÔÔ•BÇÂ–æfòå&÷FV7BÓÒtUôäô44U52ÇÂwV&B°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¥VæÖVBÂâ2ScB“°¢òò4dUE“¢F†—2F‚—2öæÇ’W6VBv—F‚w&—F&ÆR†÷7BFW7F–æF–öâà¢Vç6fR²Fòçw&—FUö'—FW2ƒÂâ’Ó°¢ÒVÇ6R–b&VB†BÂFòÂâ’°¢òòÖ–ærÖ’6†ævR&WGvVVâVW'’æB&VBà¢&VE÷–V6W2†BÂFòÂâÂG'VR“°¢Ð¢öfg6WB³Òã°¢Ð§Ð ¦fâ&VE÷–V6W2‡7&3¢¦6öç7BS‚ÂG7C¢¦×WBS‚ÂÆVã¢W6—¦RÂ–å÷Æ6S¢&ööÂ’°¢òò6öÖWF†–ær—2VæÖVC¢vR'’vRƒcB¶”"ÂF†VâB¶”"–â–V6P¢òòF†Bf–Ç2’Â¦W&÷2f÷"v†B6ææ÷B&R&VBà¢f÷%÷–V6W2‡7&22W6—¦RÂÆVâÂcBÃÂÂÆBÂçÂ°¢ÆWBFòÒG7Bçw&–æuöFB†BÒ7&22W6—¦R“°¢–b&VE÷Fò†B2¦6öç7BS‚ÂFòÂâÂ–å÷Æ6R’°¢f÷%÷–V6W2†BÂâÂBÃÂÂÆBÂçÂ°¢ÆWBFòÒG7Bçw&–æuöFB†BÒ7&22W6—¦R“°¢–b&VE÷Fò†B2¦6öç7BS‚ÂFòÂâÂ–å÷Æ6R’°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£¦FB†7&FS£¦6÷—7FC£¤3£¥VæÖVBÂâ2ScB“°¢òò4dUE“¢–ç6–FRF†RFW7F–æF–öâÂv†–6‚—2ÖVBà¢Vç6fR²Fòçw&—FUö'—FW2ƒÂâ’Ó°¢Ð¢Ò“°¢Ð¢Ò“°§Ð ¢òòòF†RfÆ–v‡G2–âÆ–æVÂöÆFW7Bf—'7Bà¦fâfÆ–v‡G5ööb†Æ–æS¢dÆ–æR’ÓâfV3ÂdfÆ–v‡Câ°¢Æ–æRæÆ–æP¢æ—FW"‚¢æf–ÇFW%öÖ‡ÆÇÂÖF6‚Â°¢ÆFS£¥'Vâ†fÆ–v‡B’Óâ6öÖR†fÆ–v‡B’À¢òÓâæöæRÀ¢Ò¢æ6öÆÆV7B‚§Ð ¢òòò6—2fÆ–v‡G6†öÆFW7Bf—'7BÂF†R÷&FW"F†W’ÆæB–ã²V6‚†÷7BVWVP¢òòò'Vç2—G2÷vâ–âF†B÷&FW"“¢F†V—"çVÖ&W'2ÂF†VâV6‚öæRw2Æ—7G2–à¢òòòF†R÷&FW"F†W’'VâÂV6‚v—F‚—G0¢òòò—VÆ–æW2‡F†RF—FÆRw2&öw&×2—B&–æG2ÂæBöbF†RÆ–W"w2÷vâ76W0¢òòòF†R†÷7B&’×G&6–ær'V–ÆG2æB÷6—F–öâ6÷–W2’æBÂf÷"F†P¢òòòf—'7Bæ÷FVFfÆ–v‡G2–âF–væ÷7F–72'V–ÆBÂF†R6öÖÖæG2—Bæ÷FV@¢òòò†Ä%ôC4C%ôE$TF’âv†F†VG2WfW'’Æ–æS²W'&÷&6—2F†VÒ0¢òòòW'&÷'2ÂVÇ6R2v&æ–æw2à¦fâ6•öfÆ–v‡G2†fÆ–v‡G3¢e²dfÆ–v‡EÒÂv†C¢g7G"Âæ÷FVC¢W6—¦RÂW'&÷#¢&ööÂ’°¢Ö7&õ÷'VÆW26’°¢‚B‚GC§GB’¢’Óâ°¢–bW'&÷"²G&6–æs£¦W'&÷"‚B‚GB’¢’ÒVÇ6R²G&6–æs£§v&â‚B‚GB’¢’Ð¢Ó°¢Ð¢ÆWBçVÖ&W'3¢fV3ÇScCâÒfÆ–v‡G2æ—FW"‚’æÖ‡ÆgÂbæçVÖ&W"’æ6öÆÆV7B‚“°¢6’‚'·v†GÓ¢·ÒfÆ–v‡G2ÂöÆFW7Bf—'7B‡F†R÷&FW"F†W’ÆæB–â“¢7V&Ö—76–öç2¶çVÖ&W'3£÷Ò"ÂfÆ–v‡G2æÆVâ‚’“°¢f÷"†’Âb’–âfÆ–v‡G2æ—FW"‚’æVçVÖW&FR‚’°¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWBòÒ†’Âæ÷FVB“°¢f÷"†²Âfâ’–âbæ÷&FW"æ—FW"‚’æVçVÖW&FR‚’°¢ÆWB6öÖR†Æ—7B’ÒbæÆ—7G2ævWB†â’æÖ†7&FS£¦Æ—7C£¤FWF6†VC£¦†÷7B’VÇ6R²6öçF–çVRÓ°¢ÆWB—VÆ–æW2ÒÆ—7Bç—VÆ–æW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆöæR‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWBæ÷FW2ÒÆ—7Bææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB6÷VçBÒf÷&ÖB‚'·Ò6öÖÖæG2æ÷FVBÂ"Âæ÷FW2æÆVâ‚’“°¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWB6÷VçBÒ"#°¢6’€¢'·v†GÒÂ7V&Ö—76–öâ·Ò‡·ÒVWVRÂfVæ6R·Ò’ÂÆ—7B¶çÒ‡·Òöb·Ò2F†W’'Vâ“¢¶6÷VçG×—VÆ–æW2·—VÆ–æW3£÷Ò"À¢bæçVÖ&W"À¢7&FS£§VWVW3£¦æÖR†bçVWVR’À¢bæfVæ6RÀ¢²²À¢bæ÷&FW"æÆVâ‚¢“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢–b’Âæ÷FVB°¢f÷"æ÷FR–âæ÷FW2æ—FW"‚’çF¶RƒC’°¢6’‚'·v†GÒÂ7V&Ö—76–öâ·ÒÂÆ—7B¶çÒ6öÖÖæC¢·Ò"ÂbæçVÖ&W"Âæ÷FRãæ6†'2‚’çF¶Rƒc’æ6öÆÆV7C££Å7G&–æsâ‚’“°¢Ð¢Ð¢Ð¢Ð§Ð ¢òòòF–væ÷7F–73¢F†RfÆ–v‡G2F†R6&B†2æ÷Bf–æ—6†VBÂ2F†RÆ–æR†öÆG0¢òòòF†VÒæ÷rÂV6‚v—F‚—G2Æ—7G2r—VÆ–æW2æB†÷7BVWVRÂæBF†Rf—'7@¢òòòöæRw2æ÷FVB6öÖÖæG2†V6‚†÷7BVWVR'Vç2—G2fÆ–v‡G2–â÷&FW"Â6òF†P¢òòò6&B7FæG2–âF†BöæR÷"–âF†Rf—'7BöbF†R÷F†W"VWVRw2’â6–@¢òòòv†Vâv—Bf÷"F†R6&BFöW2æ÷BVæB…¶v—Eö6&FÒ’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¦fâVæf–æ—6†VEöfÆ–v‡G2‚’°¢ÆWBÆ–æRÒÆ–æR‚“°¢ÆWBfÆ–v‡G2ÒfÆ–v‡G5ööb‚fÆ–æR“°¢–bfÆ–v‡G2æ—5öV×G’‚’°¢G&6–æs£§v&â‚'Væf–æ—6†VC¢æòfÆ–v‡B–âF†RÆ–æR"“°¢&WGW&ã°¢Ð¢6•öfÆ–v‡G2‚ffÆ–v‡G2Â'Væf–æ—6†VB"ÂÂfÇ6R“°§Ð ¢òòòF–væ÷7F–73¢F†R&W7Böbv—Bf÷"F†R6&BF†BÇ&VG’Föö²ÆöærÂ–à¢òòò26Æ–6W3²&VÖ÷fVB†÷7BFWf–6RVæG2F†R'Vâ†W&Râv—F‚f¶C6B×&÷Föâw0¢òòòfVÇB&W÷'B÷"'&VF7'VÖ'2öâ†d´C4Eô4ôäd”sÖfVÇFÂ'&VF7'VÖ'6’¢òòò&VÖ÷fVBFWf–6Rw2fVæ6W27F’v†W&RF†W’vW&R†—G26öÖÖæBæ6À¢òòòC6C%öFWf–6U÷&VÖ÷fVE÷Væ&Æö6·5öfVæ6W6’Â6òF†Rv—Bv÷VÆBæWfW"VæBà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¦fâv—EöÆöær†WfVçC¢„äDÄRÂv†C¢g7G"’°¢Æö÷°¢òò4dUE“¢âWfVçBöb÷W'2à¢–bVç6fR²v—Df÷%6–ævÆTö&¦V7B†WfVçBÂ’ÒÒv–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¥t•EõD”ÔTõUB°¢&WGW&ã°¢Ð¢òò4dUE“¢Æ–âVW'’à¢–bÆWB6öÖR††÷7B’Ò†÷7B‚¢bbVç6fR²†÷7BæFWf–6RävWDFWf–6U&VÖ÷fVE&V6öâ‚’Òæ—5öW'"‚¢°¢f–Â†f÷&ÖEö&w2‚&†÷7BuRFWf–6R&VÖ÷fVBv†–ÆR·v†GÒv—FVBf÷"F†R6&B"’“°¢Ð¢Ð§Ð ¢òòòv—G2f÷"WfVçFÂv†–6‚F†R6&B6WG2BfVæ6RfÇVRâv—F‚F†P¢òòòFV'Vvv–ær–G2Âv—BöbÖ÷&RF†â2—26–B†öæ6RW"v—BÂæ@¢òòòv–âv†Vâ—BVæG2“¢F—FÆRF†B7F÷2Ö¶–ærg&ÖW2v—F‚æò÷F†W ¢òòòÆ–æRF†Vâ6†÷w2v†WF†W"F†R6&B—2v†B—Bv—G2f÷"†6†FW"F†@¢òòòFöW2æ÷BVæBÂfVæ6Ræ÷F†–ær6–væÇ2’÷"æ÷C²&VÖ÷fVBFWf–6Rf÷Væ@¢òòògFW"F†BVæG2F†R'Vâ…¶v—EöÆöævÒ’à¦fâv—Eö6&B†WfVçC¢„äDÄRÂv†C¢bw7FF–27G"’°¢ÆWBöæ÷FVBÒ7&FS£§7FÆÃ£¦Fö–ær†7&FS£§7FÆÃ£¤Fö–æs£¤6&Ev—BÂ“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢ÆWB7F'FVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢òò4dUE“¢âWfVçBöb÷W'2à¢–bVç6fR²v—Df÷%6–ævÆTö&¦V7B†WfVçBÂó’ÒÒv–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¥t•EõD”ÔTõUB°¢&WGW&ã°¢Ð¢G&6–æs£§v&â‡v†BÂ&6&Bv—C¢æ÷BVæFVBgFW"2"“°¢Væf–æ—6†VEöfÆ–v‡G2‚“°¢v—EöÆöær†WfVçBÂv†B“°¢G&6–æs£§v&â‡v†BÂ×2Ò7F'FVBæVÆ6VB‚’æ5öÖ–ÆÆ—2‚’2ScBÂ&6&Bv—C¢VæFVBgFW"ÆÂ"“°¢Ð¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢°¢ÆWBòÒv†C°¢òò4dUE“¢âWfVçBöb÷W'2à¢Vç6fR²v—Df÷%6–ævÆTö&¦V7B†WfVçBÂ”äd”ä•DR’Ó°¢Ð§Ð ¢òòò&VG2F—FÆRÖVÖ÷'’B7&6–çFòG7F²fÇ6R–bvRöb—B—2æ÷@¢òòò&VF&ÆRà¢5·G&6µö6ÆÆW%Ð§V"†7&FR’fâ&VEö–çFò‡7&3¢¦6öç7BS‚ÂG7C¢f×WB·S…Ò’Óâ&ööÂ°¢òò–â'VffW"F†RuR÷vç2†7&FS£§v6†V“¢6÷VçFVB'’&VFW"à¢–b7&FS£§&Vv–öç3£§F÷V6†W5÷F¶Vâ‡7&22W6—¦RÂG7BæÆVâ‚’’°¢7&FS£§&Vv–öç3£§7FÆU÷&VB‡7&22W6—¦RÂG7BæÆVâ‚’Â7FC£§æ–3£¤Æö6F–öã£¦6ÆÆW"‚’“°¢Ð¢&VE÷F—FÆR‡7&2ÂG7B§Ð ¢òòò¶&VEö–çFöÒv—F‚æò6÷VçBöb&VG2–ç6–FR'VffW'2F†RuR÷vç3¢f÷ ¢òòòF†RöæR&VFW"F†B—2ÖVçBFò&VBF†VÒÂF†RWÆöBöbF¶Và¢òòò'VffW"w2'—FW2Fò—G26÷’öâF†R6&B†7&FS£§6†F÷v’à§V"†7&FR’fâ&VE÷F—FÆR‡7&3¢¦6öç7BS‚ÂG7C¢f×WB·S…Ò’Óâ&ööÂ°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§&Vv–öç3£§&VEöç’‡7&22W6—¦RÂG7BæÆVâ‚’“°¢&VB‡7&2ÂG7Bæ5ö×WE÷G"‚’ÂG7BæÆVâ‚’§Ð ¢òòò6÷–W2ÆVæ'—FW2g&öÒ7&6FòG7FVæÆW726÷W&6RvR—2æ÷@¢òòò&VF&ÆRà¦fâ&VB‡7&3¢¦6öç7BS‚ÂG7C¢¦×WBS‚ÂÆVã¢W6—¦R’Óâ&ööÂ°¢&VE÷Fò‡7&2ÂG7BÂÆVâÂG'VR§Ð ¢òòò¶&VFÓ²–âÆ6R…¶7&FS£§6fV6÷–Ò’öæÇ’v—F‚–å÷Æ6V‡F†P¢òòòFW7F–æF–öâ—2ÖVÖ÷'’öb÷W'2’æBv†W&RF†R6÷W&6R—2¶æ÷vâ&VF&ÆRà¦fâ&VE÷Fò‡7&3¢¦6öç7BS‚ÂG7C¢¦×WBS‚ÂÆVã¢W6—¦RÂ–å÷Æ6S¢&ööÂ’Óâ&ööÂ°¢W6Rv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¤F–væ÷7F–73£¤FV'Vs£¥&VE&ö6W74ÖVÖ÷'“°¢W6Rv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¥F‡&VF–æs£¤vWD7W'&VçE&ö6W73°¢òò–âÆ6RÂv—F‚æò6ÆÂ–çFòF†R7—7FVÒ†7&FS£§6fV6÷–’Âv†W&P¢òòF†R6÷W&6R—2¶æ÷vâ&VF&ÆS²VÇ6RF†R¶W&æVÂÂ2&Vf÷&Rà¢–b–å÷Æ6Rbb7&FS£§6fV6÷“£§&VB‡7&2ÂG7BÂÆVâ’°¢&WGW&âG'VS°¢Ð¢–b–å÷Æ6R°¢7&FS£§6fV6÷“£¦æ÷Eö–å÷Æ6RƒÂÆVâ“°¢7&FS£§6fV6÷“£§7FW÷&VB†7&FS£§6fV6÷“£¦†÷s£¥D•DÄUôE5B“°¢Ð¢ÆWB×WBFöæRÒ°¢òò4dUE“¢F†RFW7F–æF–öâ—2ÖVBw&—F&ÆRÖVÖ÷'’öbÆVæ'—FW3²F†P¢òò¶W&æVÂ6†V6·2F†R6÷W&6Rà¢òò‡F–ÖVBv—F‚7&FS£§fÖ6ÆÇ6–âF–væ÷7F–72'V–ÆG2¢7&FS£§fÖ6ÆÇ3£§F–ÖVB€¢ÇÂVç6fR²&VE&ö6W74ÖVÖ÷'’„vWD7W'&VçE&ö6W72‚’Â7&2æ67B‚’ÂG7Bæ67B‚’ÂÆVâÂf×WBFöæR’ÒÀ¢Å÷Â7&FS£§fÖ6ÆÇ3£¥fÓ£¥&VBÀ¢’Ò §Ð ¢5¶Æ–æ²†æÖRÒ&çFFÆÂ"Â¶–æBÒ'&rÖG–Æ–""•Ð§Vç6fRW‡FW&â'7—7FVÒ"°¢òòòF†R¶W&æVÂw2w&—FR–çFò&ö6W72w2ÖVÖ÷'’Â‡&ö6W72ÂFG&W72À¢òòò'—FW2ÂÆVæwF‚Âw&—GFVâ÷WB–¢âåE5DEU2ÂæVvF—fRv†VâvRö`¢òòòF†R&ævR—2æ÷BF†W&R÷"æ÷Bw&—F&ÆRâ—B6†ævW2æò&÷FV7F–öâà¢fâçEw&—FUf—'GVÄÖVÖ÷'’€¢&ö6W73¢¦×WB7FC£¦ff“£¦5÷fö–BÀ¢&6S¢¦×WB7FC£¦ff“£¦5÷fö–BÀ¢'VffW#¢¦6öç7B7FC£¦ff“£¦5÷fö–BÀ¢6—¦S¢W6—¦RÀ¢w&—GFVã¢¦×WBW6—¦RÀ¢’Óâ“3#°§Ð ¢òòòv†WF†W"vR'VâVæFW"v–æR†çFFÆÂW‡÷'G2v–æUövWE÷fW'6–öæ’à§V"†7&FR’fâöå÷v–æR‚’Óâ&ööÂ°¢7FF–2t”äS¢öæ6TÆö6³Æ&ööÃâÒöæ6TÆö6³£¦æWr‚“°¢¥t”äRævWEö÷%ö–æ—B‡ÇÂ°¢W6Rv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¤Æ–'&'”ÆöFW#£§´vWDÖöGVÆT†æFÆTÂvWE&ö4FG&W77Ó°¢òò4dUE“¢Æ–âÆöö·W2–âçFFÆÂÂÇv—2ÆöFVBà¢Vç6fR°¢ÆWBçFFÆÂÒvWDÖöGVÆT†æFÆT†2&çFFÆÂæFÆÂ"æ5÷G"‚’æ67B‚’“°¢çFFÆÂæ—5öçVÆÂ‚’bbvWE&ö4FG&W72†çFFÆÂÂ2'v–æUövWE÷fW'6–öâ"æ5÷G"‚’æ67B‚’’æ—5÷6öÖR‚¢Ð¢Ò§Ð ¢òòò6÷–W2†÷7BÖVÖ÷'’–çFòF—FÆRÖVÖ÷'’gFW"7V&Ö—76–öâ‡v†B6†FW'0¢òòòw&÷FR’ÂÆVf–ærvW2F†B&Ræ÷BÖVBÆöæRà§V"†7&FR’fâw&—FUöÖVB†G7C¢¦×WBS‚Â7&3¢¦6öç7BS‚ÂÆVã¢W6—¦R’°¢W6Rv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¤F–væ÷7F–73£¤FV'Vs£¥&VE&ö6W74ÖVÖ÷'“°¢W6Rv–æF÷w5÷7—3£¥v–ã3#£¥7—7FVÓ£¥F‡&VF–æs£¤vWD7W'&VçE&ö6W73°¢òòVæFW"v–æRÂw&—FW2–çFò÷W"÷vâ&ö6W72†çEw&—FUf—'GVÄÖVÖ÷'–À¢òòw&—FU&ö6W74ÖVÖ÷'–’&Rv–æW6W'fW"&WVW7G2ÂF†÷W6æG26V6öæ@¢òò–âvÖWÆ’&V†–æBöæR'W7’6W'fW"F‡&VC²&VBöb÷W"÷vâ&ö6W70¢òò—26÷–VB–âÆ6RÂæB6†V6·2F†B—G2FW7F–æF–öâ—2w&—F&ÆP¢òòf—'7Bâ6òF†W&RF†Rw&—FR—2&VBg&öÒF†R†÷7B6÷’–çFòF†P¢òòF—FÆRvRà¢ÆWBv–æRÒöå÷v–æR‚“°¢ÆWBw&—FRÒÆC¢W6—¦RÂã¢W6—¦WÂ°¢ÆWBg&öÒÒ7&2çw&–æuöFB†BÒG7B2W6—¦R“°¢ÆWB×WBFöæRÒ°¢–bv–æR°¢òò4dUE“¢F†R6÷W&6R—2÷W"ÖVB†÷7B6÷“²v–æR6†V6·2F†P¢òòFW7F–æF–öâ&Vf÷&R—B6÷–W2à¢&WGW&âVç6fR°¢&VE&ö6W74ÖVÖ÷'’„vWD7W'&VçE&ö6W72‚’Âg&öÒæ67B‚’ÂB2òÂâÂf×WBFöæR’Ò ¢Ó°¢Ð¢òòVÇ6Wv†W&Rv—F‚F†R¶W&æVÂw2÷vâ6ÆÂ†çEw&—FUf—'GVÄÖVÖ÷'–’æ@¢òòæ÷Bw&—FU&ö6W74ÖVÖ÷'–Âv†–6‚f—'7B6·2v†BF†RvW2&R†0¢òòf—'GVÅVW'–FöW3¢&÷WB"×26ÆÂ–âF†RF—FÆRw2&–rööÇ2À¢òò6VR¶6÷•öÖVFÒ“¢WGF–ær&6²v†B6†FW'2w&÷FR6÷7@¢òòã"Óã’2g&ÖRf÷"C3Óƒ–V6W2Â"×2V6‚v†FWfW"F†V— ¢òò6—¦Rà¢òò4dUE“¢F†R6÷W&6R—2÷W"ÖVB†÷7B6÷“²F†R¶W&æVÂ6†V6·2F†P¢òòFW7F–æF–öâæBw&—FW2æ÷F†–ær—B6ææ÷B‡F†R6ÆÆW"÷VæVB—G0¢òòwV&G3¢7&FS£§vF6ƒ£§w&—F–æv’à¢Vç6fR²çEw&—FUf—'GVÄÖVÖ÷'’„vWD7W'&VçE&ö6W72‚’ÂB2òÂg&öÒæ67B‚’ÂâÂf×WBFöæR’ãÒÐ¢Ó°¢òò‡F–ÖVBv—F‚7&FS£§fÖ6ÆÇ6–âF–væ÷7F–72'V–ÆG2¢ÆWBw&—FRÒÆC¢W6—¦RÂã¢W6—¦WÂ7&FS£§fÖ6ÆÇ3£§F–ÖVB‡ÇÂw&—FR†BÂâ’ÂÅ÷Â7&FS£§fÖ6ÆÇ3£¥fÓ£¥w&—FR“°¢–bÆVâÓÒÇÂw&—FR†G7B2W6—¦RÂÆVâ’°¢&WGW&ã°¢Ð¢f÷%÷–V6W2†G7B2W6—¦RÂÆVâÂcBÃÂÂÆBÂçÂ°¢–bw&—FR†BÂâ’°¢f÷%÷–V6W2†BÂâÂBÃÂÂÆBÂçÂ°¢–bw&—FR†BÂâ’°¢7&FS£§6†F÷s£§&6RƒrÂÇÂf÷&ÖB‚&÷W"w&—FR–çFòF—FÆRÖVÖ÷'’B¶C¢7‡Ò·¶ã¢7‡Òf–ÆVB"’“°¢Ð¢Ò“°¢Ð¢Ò“°§Ð ¢òòò6ÆÇ2fv—F‚F†R–V6W2öb·7F'BÂ7F'B²ÆVâ–7WBB×VÇF—ÆW2ö`¢òòò7FWà¦fâf÷%÷–V6W2‡7F'C¢W6—¦RÂÆVã¢W6—¦RÂ7FW¢W6—¦RÂ×WBc¢–×Âfä×WB‡W6—¦RÂW6—¦R’’°¢ÆWBVæBÒ7F'B²ÆVã°¢ÆWB×WBBÒ7F'C°¢v†–ÆRBÂVæB°¢ÆWBæW‡BÒ‚†Bò7FW²’¢7FW’æÖ–â†VæB“°¢b†BÂæW‡BÒB“°¢BÒæW‡C°¢Ð§Ð ¦–×Â†÷7B°¢òòò'VffW"öb6—¦V'—FW2F†R6&Bw&—FW2æBvR&VB†&VB&6²’À¢òòò–âF†R7FFR6÷–W2–çFò—BæVVBÂ6÷VçFVB–âööÆ ¢òòò†7&FS£¦†÷7FÖVÖ’à¢5·G&6µö6ÆÆW%Ð¢V"†7&FR’fâ&VEö&6µö'VffW"‚g6VÆbÂööÃ¢ööÂÂ6—¦S¢ScB’Óâ÷F–öãÄ”C4C%&W6÷W&6Sâ°¢òò–V6Röb†Vöb÷W'2†7&FS£¦†V6“¢6÷’f–ÆÇ2v†B—0¢òò&VBg&öÒ—Bà¢–bÆWB6öÖR†'VffW"’Ò7&FS£¦†V3£¦'VffW"€¢g6VÆbæFWf–6RÀ¢7&FS£¦†V3£¤¶–æC£¥&VD&6²À¢ööÂÀ¢6—¦RÀ¢C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÀ¢C4C%õ$U4õU$4UôdÄuôäôäRÀ¢’°¢æ÷FUö'VffW"‚'&VBÖ&6²"Âf'VffW"Â6—¦R“°¢&WGW&â6öÖR†'VffW"“°¢Ð¢7&FS£¦ÖFS£¦B‚'&VBÖ&6²'VffW""Â6—¦R“°¢ÆWB†VÒC4C%ô„Tõ$õU%D”U2°¢G—S¢C4C%ô„TõE•Uõ$TD$4²À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU42°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢6—¦RæÖ‚ƒ’À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42°¢6÷VçC¢À¢VÆ—G“¢À¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWB×WB'VffW#¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢òò4dUE“¢Æ–â7&VF–öâöb&VBÖ&6²'VffW"à¢ÆWBÖFRÒVç6fR°¢6VÆbæFWf–6Rä7&VFT6öÖÖ—GFVE&W6÷W&6R€¢f†VÀ¢C4C%ô„TôdÄuôäôäRÀ¢fFW62À¢C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÀ¢æöæRÀ¢f×WB'VffW"À¢¢Ó°¢ÖF6‚ÖFR°¢ö²‚‚’’Óâ'VffW"æ–ç7V7B‡Æ'Â°¢7&FS£¦†÷7FÖVÓ£¦6öÖÖ—GFVB‡ööÂÂf†VÂ"“°¢7&FS£§&W6–FVæ7“£§6WE÷&W6÷W&6R‚g6VÆbæFWf–6RÂ"Â7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤Æ÷r“°¢æ÷FUö'VffW"‚'&VBÖ&6²"Â"Â6—¦R“°¢Ò’À¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂ6—¦RÂ&†÷7B'VffW'3¢æò&VBÖ&6²'VffW""“°¢æöæP¢Ð¢Ð¢Ð ¢òòò'VffW"–âF†RWÆöB†VÂÖVBf÷"w&—F–ærÂ6÷VçFVB–âööÆ ¢òòò†7&FS£¦†÷7FÖVÖ’à¢5·G&6µö6ÆÆW%Ð¢V"†7&FR’fâWÆöEö'VffW"‚g6VÆbÂööÃ¢ööÂÂ6—¦S¢ScB’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂ¦×WBS‚“â°¢ÔDU³ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢ÔDU³ÒæfWF6…öFB‡6—¦RÂ÷&FW&–æs£¥&VÆ†VB“°¢òò–V6Röb†Vöb÷W'2†7&FS£¦†V6“¢F†R5Rf–ÆÇ2v†B—@¢òò6VæG2Â6òv†BF†R–V6R†VÆB&Vf÷&RFöW2æ÷BÖGFW"à¢–bÆWB6öÖR†'VffW"’Ò7&FS£¦†V3£¦'VffW"€¢g6VÆbæFWf–6RÀ¢7&FS£¦†V3£¤¶–æC£¥WÆöBÀ¢ööÂÀ¢6—¦RÀ¢C4C%õ$U4õU$4Uõ5DDUôtTäU$”5õ$TBÀ¢C4C%õ$U4õU$4UôdÄuôäôäRÀ¢’°¢ÆWB×WBFFÒ7FC£§G#£¦çVÆÅö×WB‚“°¢òò4dUE“¢Æ—fRWÆöB'VffW"ÂÖVBv†öÆRà¢–bVç6fR²'VffW"äÖƒÂæöæRÂ6öÖR‚f×WBFF’’Òæ—5öö²‚’°¢æ÷FUö'VffW"‚'WÆöB"Âf'VffW"Â6—¦R“°¢&WGW&â6öÖR‚†'VffW"ÂFFæ67B‚’’“°¢Ð¢Ð¢7&FS£¦ÖFS£¦B‚'WÆöB'VffW""Â6—¦R“°¢ÆWB†VÒC4C%ô„Tõ$õU%D”U2°¢G—S¢C4C%ô„TõE•UõUÄôBÀ¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU42°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢6—¦RæÖ‚ƒ’À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42°¢6÷VçC¢À¢VÆ—G“¢À¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWB×WB'VffW#¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢ÆWB×WBFFÒ7FC£§G#£¦çVÆÅö×WB‚“°¢òò4dUE“¢Æ–â7&VF–öâæBÖ–æröbâWÆöB'VffW"à¢ÆWBÖFRÒVç6fR°¢6VÆbæFWf–6P¢ä7&VFT6öÖÖ—GFVE&W6÷W&6R€¢f†VÀ¢C4C%ô„TôdÄuôäôäRÀ¢fFW62À¢C4C%õ$U4õU$4Uõ5DDUôtTäU$”5õ$TBÀ¢æöæRÀ¢f×WB'VffW"À¢¢ææE÷F†Vâ‡Â‚—Â°¢ÆWB"Ò'VffW"æ5÷&Vb‚’æöµö÷%öVÇ6R‡v–æF÷w3£¦6÷&S£¤W'&÷#£¦V×G’“ó°¢"äÖƒÂæöæRÂ6öÖR‚f×WBFF’¢Ò¢Ó°¢ÖF6‚ÖFR°¢ö²‚‚’’Óâ6öÖR‚€¢'VffW"æ–ç7V7B‡Æ'Â°¢7&FS£¦†÷7FÖVÓ£¦6öÖÖ—GFVB‡ööÂÂf†VÂ"“°¢7&FS£§&W6–FVæ7“£§6WE÷&W6÷W&6R‚g6VÆbæFWf–6RÂ"Â7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤Æ÷r“°¢æ÷FUö'VffW"‚'WÆöB"Â"Â6—¦R“°¢Ò“òÀ¢FFæ67B‚’À¢’’À¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂ6—¦RÂ&†÷7B'VffW'3¢æòWÆöB'VffW""“°¢æöæP¢Ð¢Ð¢Ð§Ð ¢òòòF†R7v6†–âf÷&ÖG2&W6VçFVBFW‡GW&R6â&R6÷–VB–çFó¢—G2÷và¢òòòfÖ–Ç’w2à§V"†7&FR’fâ7vöf÷&ÖB†f÷&ÖC¢E„t•ôdõ$ÔB’Óâ÷F–öãÄE„t•ôdõ$ÔCâ°¢6öÖR†ÖF6‚f÷&ÖBã°¢#râãÓ3"ÓâE„t•ôdõ$ÔEõ#„s„#„…õTäõ$ÒÀ¢ƒrÂ“Â“ÓâE„t•ôdõ$ÔEô#„s…#„…õTäõ$ÒÀ¢#2âãÓ#RÓâE„t•ôdõ$ÔEõ#s#%õTäõ$ÒÀ¢’âãÓBÓâE„t•ôdõ$ÔEõ#dsd#deôdÄôBÀ¢òÓâ&WGW&âæöæRÀ¢Ò§Ð ¦6öç7B%TddU%3¢S3"Ò#° ¢òòòF†R7v6†–âw2&6²'VffW'3¢¶%TddU%6ÒÂ÷"Ö÷&Rv†W&R7G&VÖÆ–æRw0¢òòòg&ÖRvVæW&F–öâ÷vç2—B†7&FS£§6Æfs£¦'VffW'6’à¦fâ'VffW'2‚’ÓâS3"°¢–b7&FS£§6Æfs£§&VG’‚’²7&FS£§6Æfs£¦'VffW'2‚’ÒVÇ6R²%TddU%2Ð§Ð ¢òòòv†WF†W"F†R7v6†–âv2ÖFRFò&W6VçBv—F†÷WBv—F–ærf÷"F†P¢òòò67&VVâw2&Vg&W6‚æBv—F‚FV&–ærÆÆ÷vVB‡F†R7—7FVÒ6—2—B6ã ¢òòòE„t•ôdTEU$Uõ$U4TåEôÄÄõuõDT$”äv’â&W6VçBF†BæÖW2—BvöW2FòF†P¢òòò67&VVâv†Vâ—B—2ÖFRÂv†–6‚67&VVâöbf&–&ÆR&Vg&W6‚föÆÆ÷w0¢òòò„rÕ5”ä2Âg&VU7–æ2“²öæRF†BFöW2æ÷B—2†VÆBFòF†Rf—†VB&Vg&W6‚Â–â¢òòòv–æF÷r2öâF†Rv†öÆR67&VVââ6WBv†W&RF†R7v6†–â—2ÖFRà§7FF–2DT$”äs¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÂÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R“°§7FF–2õdU%4•¤TEõ5t4„”ã¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÂÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R“° ¢òòòF†R7v6†–âw2v–æF÷r†—G2…täF’Â&Vf÷&RF†R7v6†–â—2ÖFRà§7FF–2$U4TåEõt”äDõs¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4—6—¦RÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4—6—¦S£¦æWrƒ“° ¢òòòF†R7v6†–âw26—¦Ræ÷rÂrÃÂ3"Â†¢6WBv†W&R—B—2ÖFRæB@¢òòòWfW'’&W6—¦Rà§7FF–2õUEUEõ4•¤S¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScBÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ“° ¢òòò†÷râ÷WGWF×6—¦VB–7GW&R—26†÷vâ–â6Æ–VçF×6—¦VBv–æF÷rÂ–b—@¢òòò—266ÆVBF÷vâF†W&RÆöærV—F†W"†—3¢F†R66ÆRöbV6‚†—2†BÖ÷7@¢òòòÂv†B—2¶WBöb—G26×ÆW2’æBF†R6†&RöbF†R–7GW&Rw2—†VÇ0¢òòò&W–öæBv†BF†Rv–æF÷r6†÷w2ÂÒ¶WBv–GF‚‚¶WB†V–v‡BâF†R7v ¢òòò6†–â&W6×ÆW2—G2v†öÆR–7GW&R–çFòF†R6Æ–VçB&V¢òòò†E„t•õ44Ä”äuõ5E$UD4†ÂF†RFVfVÇB’ÂV6‚†—2'’—G6VÆc¢æ÷F†–ær—27W@¢òòòöfbÂ'WBÆöærâ†—2—B66ÆW2F÷vâÂfWvW"6×ÆW2&R6†÷vâF†âvW&P¢òòòÖFRâ3ƒCƒ#c–7GW&R–âS#ƒCCv–æF÷r—266ÆVBW7&÷72æ@¢òòòFòGvòF†—&G2F÷vã¢F†—&BÖ÷&R—†VÇ2ÖFRF†â6†÷vâà¦fâF÷vç66ÆVB†÷WGWC¢‡S3"ÂS3"’Â6Æ–VçC¢‡S3"ÂS3"’’Óâ÷F–öãÂ†ccBÂccBÂccB“â°¢ÆWB†÷rÂö‚’Ò÷WGWC°¢ÆWB†7rÂ6‚’Ò6Æ–VçC°¢–b÷rÓÒÇÂö‚ÓÒÇÂ7rÓÒÇÂ6‚ÓÒÇÂ†÷rÃÒ7rbbö‚ÃÒ6‚’°¢&WGW&âæöæS°¢Ð¢ÆWB¶WBÒÆ3¢S3"Âó¢S3'Â†ccC£¦g&öÒ†2’òccC£¦g&öÒ†ò’’æÖ–âƒã“°¢ÆWB†·rÂ¶‚’Ò†¶WB†7rÂ÷r’Â¶WB†6‚Âö‚’“°¢6öÖR‚†·rÂ¶‚ÂãÒ·r¢¶‚’§Ð ¢òòòF†Rv&æ–ærf÷"g&ÖRvVæW&F–öâÖ¶–ær÷WGWF×6—¦VBg&ÖW26†÷vâ–â¢òòò6Æ–VçF×6—¦VBv–æF÷rÂ–b—B66ÆW2F†VÒF÷vâ‚3#CCR’à¦fâ÷fW'6—¦VEövVæW&F–öå÷v&æ–ær†÷WGWC¢‡S3"ÂS3"’Â6Æ–VçC¢‡S3"ÂS3"’’Óâ÷F–öãÅ7G&–æsâ°¢ÆWB†·rÂ¶‚Â7W'ÇW2’ÒF÷vç66ÆVB†÷WGWBÂ6Æ–VçB“ó°¢6öÖR†f÷&ÖB€¢&g&ÖRvVæW&F–öâ—2Ö¶–ær·×‡·Òg&ÖW26†÷vâ–â·×‡·Òv–æF÷rÂv†–6‚66ÆW2F†VÒF÷vâ‡Fò³¢ãÒRöbF†V—"v–GF‚æB³¢ãÒRöbF†V—"†V–v‡B“¢³¢ãÒRöbV6‚vVæW&FVBg&ÖRw2—†VÇ2&RÖFR&W–öæBv†BF†Rv–æF÷r6†÷w2ÂæBvVæW&F–ærF†VÒ6âÆ÷vW"F†Rg&ÖR&FR–ç7FVBöb&—6–ær—Bâ6WBF†R÷WGWBFòF†Rv–æF÷rw26—¦S¢Ä%õ$U4ôÅUD”ôã×·×‡·Ò÷"F†Rc&W6öÇWF–öâ&÷r‚3#CCR’"À¢÷WGWBãÀ¢÷WGWBãÀ¢6Æ–VçBãÀ¢6Æ–VçBãÀ¢·r¢ãÀ¢¶‚¢ãÀ¢7W'ÇW2¢ãÀ¢6Æ–VçBãÀ¢6Æ–VçBã¢’§Ð ¢òòòF†R6Æ–VçB&Vöbv–æF÷r‡væF–â—G2÷vâ—†VÇ2†2F†R7v6†–âw0¢òòò&RÂv†FWfW"E’v&VæW72F†R&ö6W72FV6Æ&VB’Â–b—B6â&R&VBà¦fâ6Æ–VçE÷6—¦R†‡væC¢—6—¦R’Óâ÷F–öãÂ‡S3"ÂS3"“â°¢W6Rv–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£§´…täBÂ$T5GÓ°¢W6Rv–æF÷w3£¥v–ã3#£¥T“£¥v–æF÷w4æDÖW76v–æs£¤vWD6Æ–VçE&V7C°¢5¶Æ–æ²†æÖRÒ'W6W#3""•Ð¢Vç6fRW‡FW&â'7—7FVÒ"°¢fâ6WEF‡&VDG”v&VæW746öçFW‡B†6öçFW‡C¢—6—¦R’Óâ—6—¦S°¢Ð¢òòòE•ôt$TäU55ô4ôåDU…EõU%ôÔôä•Dõ%ôt$Uõc&à¢6öç7BU%ôÔôä•Dõ#¢—6—¦RÒÓC°¢ÆWB×WB&V7BÒ$T5C£¦FVfVÇB‚“°¢òò4dUE“¢Æ–âVW&–W3²F†Rv–æF÷rÖ’&RvöæRÂv†–6‚öæÇ’f–Ç2F†VÒà¢ÆWB&VBÒVç6fR°¢ÆWBv2Ò6WEF‡&VDG”v&VæW746öçFW‡B…U%ôÔôä•Dõ"“°¢ÆWB&VBÒvWD6Æ–VçE&V7B„…täB†‡væB2¦×WB7FC£¦ff“£¦5÷fö–B’Âf×WB&V7B’æ—5öö²‚“°¢–bv2Ò°¢6WEF‡&VDG”v&VæW746öçFW‡B‡v2“°¢Ð¢&V@¢Ó°¢&VBçF†Vâ‡ÇÂ°¢€¢‡&V7Bç&–v‡BÒ&V7BæÆVgB’æÖ‚ƒ’2S3"À¢‡&V7Bæ&÷GFöÒÒ&V7BçF÷’æÖ‚ƒ’2S3"À¢¢Ò§Ð ¢òòò6ÆÆVBv†Vâg&ÖRvVæW&F–öâÖFRg&ÖS¢öæ6R'VâÂv&ç2–bF†P¢òòò7v6†–â—2Æ&vW"F†âF†Rv–æF÷r—B—26†÷vâ–à¢òòò…¶÷fW'6—¦VEövVæW&F–öå÷v&æ–ævÒ’ÂF†Rv–æF÷r&VBWfW'’#SgF‚g&ÖP¢òòò†—BÖ’&R&W6—¦VBÂ÷"ÖFRF†Rv†öÆR67&VVâÂv†–ÆRg&ÖW2&RÖFR’à§V"†7&FR’fâg&ÖW5övVæW&FVB‚’°¢7FF–24”C¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÂÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R“°¢7FF–24ÄÅ3¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScBÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ“°¢–b4”BæÆöB„÷&FW&–æs£¥&VÆ†VB’ÇÂ4ÄÅ2æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB’æ—5ö×VÇF—ÆUööbƒ#Sb’°¢&WGW&ã°¢Ð¢ÆWB†‡væBÂ6—¦R’Ò€¢$U4TåEõt”äDõræÆöB„÷&FW&–æs£¥&VÆ†VB’À¢õUEUEõ4•¤RæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢“°¢–b‡væBÓÒÇÂ6—¦RÓÒ°¢&WGW&ã°¢Ð¢ÆWB÷WGWBÒ‚‡6—¦Rãâ3"’2S3"Â6—¦R2S3"“°¢–bÆWB6öÖR‡v&æ–ær’Ð¢6Æ–VçE÷6—¦R†‡væB’ææE÷F†Vâ‡Æ6Æ–VçGÂ÷fW'6—¦VEövVæW&F–öå÷v&æ–ær†÷WGWBÂ6Æ–VçB’¢bb4”Bç7v‡G'VRÂ÷&FW&–æs£¥&VÆ†VB¢°¢G&6–æs£§v&â‚'·v&æ–æwÒ"“°¢Ð§Ð ¢òòòF†R7v6†–âw2fÆw2ÂB—G2Ö¶–æræBBWfW'’&W6—¦R‡v†–6‚×W7@¢òòòæÖRF†VÒv–â’à¦fâ7vö6†–åöfÆw2‚’ÓâE„t•õ5tô4„”åôdÄr°¢–bDT$”äræÆöB„÷&FW&–æs£¥&VÆ†VB’²E„t•õ5tô4„”åôdÄuôÄÄõuõDT$”ärÒVÇ6R²E„t•õ5tô4„”åôdÄrƒ’Ð§Ð ¢òòòF†RfÆw2öb&W6VçBB–çFW'fÂ…¶DT$”ävÒ’à§V"†7&FR’fâ&W6VçEöfÆw2‚’ÓâE„t•õ$U4TåB°¢–bDT$”äræÆöB„÷&FW&–æs£¥&VÆ†VB’²E„t•õ$U4TåEôÄÄõuõDT$”ärÒVÇ6R²E„t•õ$U4TåBƒ’Ð§Ð §7G'V7B&W6VçFW"°¢7vö6†–ã¢”E„t•7v6†–ã2À¢v–GFƒ¢S3"À¢†V–v‡C¢S3"À¢f÷&ÖC¢E„t•ôdõ$ÔBÀ¢6÷“¢†÷7DÆ—7BÀ¢òòòv—F‚&W6VçG26VçB†VB…¶ÆFVÒ“¢Æ—7Bf÷"V6€¢òòò&W6VçB–âF†R—"ÂæBF†R7V&Ö—76–öâ—BÆ7BfÆWr2†—B—2W6V@¢òòòv–âöæ6RF†BöæR†2f–æ—6†VB’à¢†VC¢fV3Â„†÷7DÆ—7BÂScB“âÀ¢‡væC¢…täBÀ¢ÖWFW#¢ÖWFW"À§Ð ¢òòòF†R&öf–ÆW"w2Æ÷G2†Æ'÷G&7–’ÂBV6‚&W6VçC¢F†Rg&ÖRw0¢òòòF–ÖRæB—G26†&Röb6÷VçFW'2Â6öÖRöbv†–6‚F†RÆ–æW2&VÆ÷rF¶P¢òòòWfW'’6V6öæB†6V6öæF’÷"WfW'’f—fR†Æ–æW6ÂF–væ÷7F–72'V–ÆG2’à¢òòòV6‚—2&VBBWfW'’&W6VçBæBF†RF–ffW&Væ6RÆ÷GFVC²6÷VçFW ¢òòòF¶Vâ'’Æ–æR6÷VçG2g&öÒv–âà§7G'V7BÆ÷G2°¢C¢÷F–öãÇ7FC£§F–ÖS£¤–ç7FçCâÀ¢Æ7C¢·ScC²ÄõEDTEÒÀ§Ð ¢òòò¶Æ÷G3£§&VFÒw2f–wW&W2ÂæBF†÷6RöbF†VÒF†RöæR×6V6öæBÆ–æW2F¶Rà¦6öç7BÄõEDTC¢W6—¦RÒs°¦6öç7BD´TåôT4…õ4T4ôäC¢·W6—¦S²uÒÒ³"ÂBÂRÂbÂrÂ‚Â•Ó°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¦6öç7BD´Tåô%•ôÄ”äU3¢·W6—¦S²uÒÒ³ÂÂ"Â2ÂBÂRÂeÓ° ¦–×ÂÆ÷G2°¢fâæWr‚’ÓâÆ÷G2°¢Æ÷G2²C¢æöæRÂÆ7C¢Æ÷G3£§&VB‚’Ð¢Ð ¢fâ&VB‚’Óâ·ScC²ÄõEDTEÒ°¢ÆWB×WBbÒ³²ÄõEDTEÓ°¢–bÆ'÷G&7“£¤ôâ°¢&WGW&âc°¢Ð¢e³ÒÒ7&FS£¦G&s£¦G&vâ‚“°¢e³ÒÒ7&FS£¦G&s£¦F—7F6†VB‚“°¢e³%ÒÒ7&FS£¦G&s£¦G&÷VEöæ÷r‚“°¢e³5ÒÒ5D%DTBæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢e³EÒÒ5T$Ô•54”ôåõU5³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢e³UÒÒ5T$Ô•54”ôåõU5³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢f÷"’–ââã"°¢e³b²•ÒÒ$U$”äu¶•ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢Ð¢e³…ÒÒ4õ•ô$4µ³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢e³•ÒÒ4õ•ô$4µ³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢W6R7&FS£¦6÷—7FC£§´2Â6÷VçGÓ°¢f÷"†’Â2’–â´3£¤6÷–W2Â3£¤6÷”'—FW2Â3£¥&Vg&W6†W2Â3£¥&Vg&W6„'—FW2Â3£¥&V6÷&D6ÆÇ2Â3£¥&V6÷&Dç2Â3£¥vF6…W5Ð¢æ–çFõö—FW"‚¢æVçVÖW&FR‚¢°¢e³²•ÒÒ6÷VçB†2“°¢Ð¢Ð¢`¢Ð ¢òòòg&ÖRv2&W6VçFVC¢—G2Æ÷G2à¢fâg&ÖR‚f×WB6VÆb’°¢–bÆ'÷G&7“£¤ôâ°¢&WGW&ã°¢Ð¢ÆWBæ÷rÒÆ÷G3£§&VB‚“°¢ÆWBC¢¶ccC²ÄõEDTEÒÒ7FC£¦'&“£¦g&öÕöfâ‡Æ—Âæ÷u¶•Òç6GW&F–æu÷7V"‡6VÆbæÆ7E¶•Ò’2ccB“°¢6VÆbæÆ7BÒæ÷s°¢ÆWBBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢–bÆWB6öÖR†&Vf÷&R’Ò6VÆbæBç&WÆ6R†B’°¢Æ'÷G&7“£§Æ÷B‚&g&ÖR×2"Â†BÒ&Vf÷&R’æ5÷6V75öccB‚’¢S2“°¢Ð¢Æ'÷G&7“£§Æ÷B‚&G&w2"ÂE³Ò“°¢Æ'÷G&7“£§Æ÷B‚&F—7F6†W2"ÂE³Ò“°¢Æ'÷G&7“£§Æ÷B‚&G&w2G&÷VB"ÂE³%Ò“°¢Æ'÷G&7“£§Æ÷B‚'—VÆ–æW2&V–ærÖFR"Â7&FS£§—VÆ–æS£¦Ö¶–ær‚’2ccB“°¢Æ'÷G&7“£§Æ÷B‚'7V&Ö—76–öç2"ÂE³5Ò“°¢Æ'÷G&7“£§Æ÷B‚'7V&Ö—76–öç3¢&W&–ær×2"ÂE³EÒòS2“°¢Æ'÷G&7“£§Æ÷B‚'7V&Ö—76–öç3¢v—F–ærf÷"F†R6&B×2"ÂE³UÒòS2“°¢Æ'÷G&7“£§Æ÷B‚&6÷–W2×2"ÂE³eÒòS2“°¢Æ'÷G&7“£§Æ÷B‚&6÷–W2Ô""ÂE³uÒòSb“°¢Æ'÷G&7“£§Æ÷B‚&6÷––ær&6²×2"ÂE³…ÒòS2“°¢Æ'÷G&7“£§Æ÷B‚&6÷––ær&6²Ô""ÂE³•ÒòSb“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢Æ'÷G&7“£§Æ÷B‚'F—FÆR6÷–W2"ÂE³Ò“°¢Æ'÷G&7“£§Æ÷B‚'F—FÆR6÷–W2Ô""ÂE³ÒòSb“°¢Æ'÷G&7“£§Æ÷B‚'&Vg&W6†W2"ÂE³%Ò“°¢Æ'÷G&7“£§Æ÷B‚'&Vg&W6†W2Ô""ÂE³5ÒòSb“°¢Æ'÷G&7“£§Æ÷B‚&Æ—7B6ÆÇ2"ÂE³EÒ“°¢Æ'÷G&7“£§Æ÷B‚&Æ—7B6ÆÇ2×2"ÂE³UÒòSb“°¢Æ'÷G&7“£§Æ÷B‚'w&—FR×vF6‚6¶–æw2×2"ÂE³eÒòS2“°¢Ð¢Ð ¢òòòF†R6÷VçFW'2v†–6†vW&RF¶Vâ‡6WBFò’'’Æ–æRà¢fâF¶Vâ‚f×WB6VÆbÂv†–6ƒ¢e·W6—¦UÒ’°¢f÷"f’–âv†–6‚°¢6VÆbæÆ7E¶•ÒÒ°¢Ð¢Ð§Ð ¢òòòF†Rf–wW&W2öbF†RÆövvVBg&ÖR×&FRÆ–æRÂ7VÖÖVB÷fW"WfW'’6V6öæ@¢òòò6–æ6R—Bv2Æ7BÆövvVB…¶ÖWFW#£¦g&ÖVÒ“¢V6‚6V6öæBFG2—G2F÷FÇ2À¢òòò6òF†RÆ–æR—2öbÆÂF†÷6R6V6öæG2æBæ÷BöbF†RÆ7BöæRÆöæRà¢5¶FW&—fR„FVfVÇBÂ6ÆöæRÂ6÷’ÂFV'VrÂ'F–ÄW•Ð§7G'V7B†VFÆ–æR°¢6V73¢ccBÀ¢g&ÖW3¢ccBÀ¢òòòW"¶„TDÄ”äUôd”uU$U6Ó¢F†RF÷FÇ2à¢7V×3¢¶ccC²„TDÄ”äUôd”uU$U5ÒÀ¢òòòF†R6&Bw2'W7’W&6VçBF–ÖW2F†R6V6öæG2—Bv26÷VçFVBf÷"Âæ@¢òòòF†÷6R6V6öæG2à¢'W7“¢ccBÀ¢'W7•÷6V73¢ccBÀ§Ð ¢òòòF†RW"Ög&ÖRf–wW&W2öbF†RÆ–æRÂ–â÷&FW#¢×2&W&–ærÂ×2v—F–æp¢òòòf÷"F†RuRÂ×2öb6÷–W2æBF†V—"Ô"Â×26÷––ær&6²æB—G2Ô"À¢òòòG&w2ÂG&w2G&÷VBÂ–æF—&V7BW†V7WF–öç2à¦6öç7B„TDÄ”äUôd”uU$U3¢W6—¦RÒ“° ¦–×Â†VFÆ–æR°¢òòò6V6öæB6V76Æöæröbg&ÖW6g&ÖW2Âv—F‚F†W6RW"Ög&ÖP¢òòòf–wW&W2æBF†R6&Bw2'W7’W&6VçBv†W&R—Bv26÷VçFVBà¢fâFB‚f×WB6VÆbÂ6V73¢ccBÂg&ÖW3¢ccBÂW%ög&ÖS¢¶ccC²„TDÄ”äUôd”uU$U5ÒÂ'W7“¢÷F–öãÆccCâ’°¢6VÆbç6V72³Ò6V73°¢6VÆbæg&ÖW2³Òg&ÖW3°¢f÷"‡7VÒÂf–wW&R’–â6VÆbç7V×2æ—FW%ö×WB‚’ç¦—‡W%ög&ÖR’°¢§7VÒ³Òf–wW&R¢g&ÖW3°¢Ð¢–bÆWB6öÖR†'W7’’Ò'W7’°¢6VÆbæ'W7’³Ò'W7’¢6V73°¢6VÆbæ'W7•÷6V72³Ò6V73°¢Ð¢Ð ¢òòò÷fW"ÆÂ—G26V6öæG3¢g&ÖW26V6öæBÂ×2g&ÖRÂF†RW"Ög&ÖP¢òòòf–wW&W2ÂF†R6&Bw2'W7’W&6VçB†–bç’6V6öæB6÷VçFVB—B’à¢fâf–wW&W2‚g6VÆb’Óâ†ccBÂccBÂ¶ccC²„TDÄ”äUôd”uU$U5ÒÂ÷F–öãÆccCâ’°¢ÆWBg&ÖW2Ò6VÆbæg&ÖW2æÖ‚ƒã“°¢ÆWBg2Ò–b6VÆbç6V72âã²6VÆbæg&ÖW2ò6VÆbç6V72ÒVÇ6R²ãÓ°¢ÆWB×2Ò6VÆbç6V72¢ãòg&ÖW3°¢ÆWB'W7’Ò‡6VÆbæ'W7•÷6V72âã’çF†Vâ‡ÇÂ6VÆbæ'W7’ò6VÆbæ'W7•÷6V72“°¢†g2Â×2Â6VÆbç7V×2æÖ‡Ç7V×Â7VÒòg&ÖW2’Â'W7’¢Ð§Ð ¢òòòF†Rg&ÖR&FRÂ6†÷vâ–âF†Rv–æF÷rw26F–öâWfW'’6V6öæBæBÆövvV@¢òòòWfW'’fWr6V6öæG2à§7G'V7BÖWFW"°¢6–æ6S¢7FC£§F–ÖS£¤–ç7FçBÀ¢g&ÖW3¢S3"À¢òòòF†Rg&ÖW2&W6VçFVB6–æ6RF†RÆ7BÆövvVBÆ–æS¢v†BF†R6÷VçFW'0¢òòòF†BöæÇ’F†BÆ–æRF¶W2&RF—f–FVB'’âg&ÖW6—2F†RÆ7@¢òòò6V6öæBw2ÂæBF†RÆ–æR—2ÆövvVBWfW'’f–gF‚6V6öæBà¢Æ–æUög&ÖW3¢ScBÀ¢òòòF†RÆövvVBÆ–æRw2f–wW&W26–æ6R—Bv2Æ7BÆövvVBà¢†VFÆ–æS¢†VFÆ–æRÀ¢G&vã¢ScBÀ¢ÆövvVC¢7FC£§F–ÖS£¤–ç7FçBÀ¢òòòv†VâF†Rg&ÖR&Vf÷&Rv2&W6VçFVBÂæBF†RF–ÖW2&WGvVVà¢òòò&W6VçG26–æ6RF†RÆ7BÆövvVBÆ–æRÂ–âÖ–7&÷6V6öæG0¢òòò…¶ÖWFW#£¦–çFW'fÇ5öÆ–æVÒ’à¢&W6VçFVC¢÷F–öãÇ7FC£§F–ÖS£¤–ç7FçCâÀ¢–çFW'fÇ3¢fV3ÇS3#âÀ¢òòòF†R6F–öâF†Rv–æF÷r†BÂöæ6R&VBà¢6F–öã¢÷F–öãÅfV3ÇScãâÀ¢Æ÷G3¢Æ÷G2À§Ð ¦–×ÂÖWFW"°¢fâæWr‚’Óâ6VÆb°¢ÆWBæ÷rÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢ÖWFW"°¢6–æ6S¢æ÷rÀ¢g&ÖW3¢À¢Æ–æUög&ÖW3¢À¢†VFÆ–æS¢†VFÆ–æS£¦FVfVÇB‚’À¢G&vã¢7&FS£¦G&s£¦G&vâ‚’À¢ÆövvVC¢æ÷rÀ¢&W6VçFVC¢æöæRÀ¢–çFW'fÇ3¢fV3£¦æWr‚’À¢6F–öã¢æöæRÀ¢Æ÷G3¢Æ÷G3£¦æWr‚’À¢Ð¢Ð ¢òòòF†RÆ–æRöbF†RF–ÖW2&WGvVVâF†RF—FÆRw2&W6VçG26–æ6RF†RÆ7@¢òòò7V6‚Æ–æRÂV6‚F¶Vâv†W&RF†R&W6VçB6ÆÂ&WGW&æVC¢†÷rWfVà¢òòòF†Rg&ÖW2&V6‚F†R67&VVâÂv†–6‚F†Rg&ÖRÆ–æRw2fW&vRFöW0¢òòòæ÷B6’âF†RF—FÆRÖ÷fW2—G2v÷&ÆB'’F†RF–ÖR—G2g&ÖR&Vf÷&RFöö²À¢òòò6òv†B6†÷w22VæWfVâÖ÷F–öâ—2F†R6†ævRg&öÐ¢òòòöæRF–ÖRFòF†RæW‡Bà¢fâ–çFW'fÇ5öÆ–æR‚f×WB6VÆb’°¢ÆWB×WBF–ÖW2Ò7FC£¦ÖVÓ£§F¶R‚f×WB6VÆbæ–çFW'fÇ2“°¢–bF–ÖW2æÆVâ‚’ãÒ"°¢ÆWB×WB7FW3¢fV3ÇS3#âÒF–ÖW2çv–æF÷w2ƒ"’æÖ‡ÇwÂu³Òæ'5öF–fb‡u³Ò’’æ6öÆÆV7B‚“°¢F–ÖW2ç6÷'E÷Vç7F&ÆR‚“°¢7FW2ç6÷'E÷Vç7F&ÆR‚“°¢ÆWBBÒÇ6÷'FVC¢e·S3%ÒÂ6†&S¢ccGÂ°¢ccC£¦g&öÒ‡6÷'FVE²‚‡6÷'FVBæÆVâ‚’Ò’2ccB¢6†&R’ç&÷VæB‚’2W6—¦UÒ’òS0¢Ó°¢G&6–æs£¦–æfò€¢'F–ÖW2&WGvVVâ&W6VçG2÷fW"·Òg&ÖW3¢6†÷'FW7B³¢ãÒ×2ÂÖVF–â³¢ãÒÂ“WF‚W&6VçF–ÆR³¢ãÒÂ“—F‚À¢³¢ãÒÂÆöævW7B³¢ãÓ²6†ævRg&öÒöæRFòF†RæW‡C¢ÖVF–â³¢ãÒ×2Â“WF‚W&6VçF–ÆR³¢ãÒÂÆ&vW7B³¢ãÒ"À¢F–ÖW2æÆVâ‚’À¢B‚gF–ÖW2Âã’À¢B‚gF–ÖW2ÂãR’À¢B‚gF–ÖW2Âã“R’À¢B‚gF–ÖW2Âã“’’À¢B‚gF–ÖW2Âã’À¢B‚g7FW2ÂãR’À¢B‚g7FW2Âã“R’À¢B‚g7FW2Âã’À¢“°¢Ð¢F–ÖW2æ6ÆV"‚“°¢6VÆbæ–çFW'fÇ2ÒF–ÖW3°¢Ð ¢òòò6÷VçG2&W6VçFVBg&ÖRà¢fâg&ÖR‚f×WB6VÆbÂ‡væC¢…täB’°¢6VÆbæg&ÖUöB†‡væBÂ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚’“°¢Ð ¢òòò6÷VçG2g&ÖRBæ÷vÂÇ6òÆÆ÷v–ærF†RÖWFW"w2–çFW'fÂ&÷VæF&–W0¢òòòFò&RFW7FVBv—F†÷WBFWVæF–æröâ†÷rÆöærF†RFW7BÖ6†–æRF¶W2à¢fâg&ÖUöB‚f×WB6VÆbÂ‡væC¢…täBÂæ÷s¢7FC£§F–ÖS£¤–ç7FçB’°¢–bÆWB6öÖR†&Vf÷&R’Ò6VÆbç&W6VçFVBç&WÆ6R†æ÷r’°¢ÆWB–çFW'fÂÒæ÷rç6GW&F–æuöGW&F–öå÷6–æ6R†&Vf÷&R“°¢6VÆbæ–çFW'fÇ2çW6‚†–çFW'fÂæ5öÖ–7&÷2‚’æÖ–â‡S#ƒ£¦g&öÒ‡S3#£¤Ô‚’’2S3"“°¢7&FS£¦&Væ6†Ö&³£§&V6÷&B†‡væBã2W6—¦RÂæ÷rÂ–çFW'fÂ“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢G&6–æs£§G&6R‡F&vWC¢&Æ'öwS£¦g&ÖR"ÂFö¶VâÒ7&FS£¦g&ÖS£¦7W'&VçB‚’Â'&W6VçC¢6÷VçFVB"“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6÷—7FC£§&W6VçFVB‚“°¢6VÆbæg&ÖW2³Ò°¢6VÆbæÆ–æUög&ÖW2³Ò°¢6VÆbçÆ÷G2æg&ÖR‚“°¢7&FS£¦÷fW&Æ“£§W&c£¦g&ÖR‚“°¢7&FS£¦6&G¦öæW3£¦g&ÖR‚“°¢ÆWBVÆ6VBÒæ÷rç6GW&F–æuöGW&F–öå÷6–æ6R‡6VÆbç6–æ6R“°¢–bVÆ6VBÂ7FC£§F–ÖS£¤GW&F–öã£¦g&öÕ÷6V72ƒ’°¢&WGW&ã°¢Ð¢ÆWBG&vâÒ7&FS£¦G&s£¦G&vâ‚“°¢ÆWBg&ÖW2ÒccC£¦g&öÒ‡6VÆbæg&ÖW2“°¢ÆWBg2Òg&ÖW2òVÆ6VBæ5÷6V75öccB‚“°¢ÆWB×2ÒVÆ6VBæ5÷6V75öccB‚’¢ãòg&ÖW3°¢ÆWBG&w2Ò†G&vâÒ6VÆbæG&vâ’2ccBòg&ÖW3°¢‡6VÆbç6–æ6RÂ6VÆbæg&ÖW2Â6VÆbæG&vâ’Ò†æ÷rÂÂG&vâ“°¢òòöbg&ÖRÂ×2&W&–ær7V&Ö—76–öç2æB×2v—F–ærf÷"F†RuRà¢ÆWB¶7RÂwUÒÒ³ÂÒæÖ‡Æ—Â°¢5T$Ô•54”ôåõU5¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòãòg&ÖW0¢Ò“°¢ÆWB¶6÷•ö×2Â6÷•öÖ%ÒÒ³ÂÒæÖ‡Æ—Â°¢ÆWB66ÆRÒ–b’R"ÓÒ²S2ÒVÇ6R²SbÓ°¢$U$”äu¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBò66ÆRòg&ÖW0¢Ò“°¢ÆWB¶&6µö×2Â&6µöÖ%ÒÒ³ÂÒæÖ‡Æ—Â°¢4õ•ô$4µ¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBò³S2ÂSeÕ¶•Òòg&ÖW0¢Ò“°¢ÆWBG&÷VBÒ7&FS£¦G&s£§F¶UöG&÷VB‚’2ccBòg&ÖW3°¢6VÆbçÆ÷G2çF¶Vâ‚eD´TåôT4…õ4T4ôäB“°¢ÆWB–æF—&V7BÒ7&FS£¦Æ—7C£§F¶Uö–æF—&V7B‚’2ccBòg&ÖW3°¢ÆWBÖW6…öÆ&vW7BÒÔU4…ôu$õU5³Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB“°¢ÆWBÖW6…öw&÷W2ÒÔU4…ôu$õU5³Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW3°¢ÆWB·7VçBÂgVÆÅÒÒ³ÂÒæÖ‡Æ—Â%TDtUEõ5TåE¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’“°¢G&6–æs£¦FV'Vr€¢&–æF—&V7BÖW6‚F—7F6†W3¢F†RÆ&vW7Bw&÷W6÷VçB6¶VBf÷"¶ÖW6…öÆ&vW7GÒ‡'Vã¢BÖ÷7BcSS3R’Â¶ÖW6…öw&÷W3¢ãÒw&÷W26¶VBW"g&ÖRÀ¢'’&V6÷&G26Æ×VBf÷"F†V—"÷vâG&r†ÆöæR÷"&WÆ–VB“²F†RÖ÷7BöbÆ—7Bw2–æF—&V7B'VFvWBöæR'Vâ7VçB³¢ã'ÒRÂÀ¢¶gVÆÇÒ'Vç27VçBÆÂöb—B‡F†V—"ÆFW"&V6÷&G2&âV×G’’"À¢7VçB2ccB¢ãòccC£¦g&öÒƒS3"ÃÂ#r’À¢“°¢°¢ÆWBâÒ4ÄÕôäõDU2æV6…÷&Vb‚’æÖ‡Æ7Â2ç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW2“°¢G&6–æs£¦FV'Vr€¢&–æF—&V7B&V6÷&G2F†R6Æ×&÷VæFVBW"g&ÖS¢f÷"F†V—"÷vâW†V7WF–öâ³¢ãÒÂF†R6÷VçG2öb³¢ã'ÒöbF†VÒÀ¢6†ævVB†&÷VæG2÷"'VFvWB’"À¢å³ÒÀ¢å³ÒÀ¢“°¢Ð¢°¢ÆWBÒÒÆ“¢W6—¦WÂ7&FS£§6†F÷s£¤ÔTE¶•ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢ÆWB2ÒÆ“¢W6—¦WÂ45$D4…ôôåô4$E¶•ÒæÆöB„÷&FW&–æs£¥&VÆ†VB“°¢G&6–æs£¦FV'Vr€¢&'VffW'2–âF†R6&Bw2ÖVÖ÷'’F†BF†R5RÖ2„uRWÆöB†V2’Â6–æ6RF†R7F'C¢v–æF÷w2÷WG6–FR'VffW'2À¢·ÒÔ"Æ—fR‡·ÒÖFRÂ·ÒÆVgB–âF†R2w2ÖVÖ÷'’f÷"&ööÒ’Â·ÒFV6Æ&F–öç2öbÀ¢6†FW"w&—FW2FòF†VÒ‡F†R5R&VG2F†÷6R÷fW"F†R'W2“²Æ—7B67&F6‚·Ò6‡Væ·2·ÒÔ""À¢Òƒ’ãâ#À¢Òƒ’À¢Òƒ"’À¢Òƒ2’À¢2ƒ’À¢2ƒ’ãâ# ¢“°¢ÆWB"Ò7&FS£§6†F÷s£¤ÔTEõ$TBæV6…÷&Vb‚’æÖ‡Ç'Â"ç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòSbòg&ÖW2“°¢G&6–æs£¦FV'Vr€¢"&VB'’F†R5Rg&öÒ6÷–W2ÖVB–âF†R6&Bw2ÖVÖ÷'’‡w&—FRÖ6öÖ&–æVBÂ÷fW"F†R'W3²V6‚ÖVv'—FRÀ¢6÷7G26öÖRFVç2öbÖ–ÆÆ—6V6öæG2’ÂÔ"W"g&ÖS¢6æ6†÷G2öbFV6Æ&VB&ævW2³¢ã7ÒÂF†R6ö×&RgFW"À¢F†R6&B³¢ã7ÒÂF†RÆæF–ærw2ÖW&vW2³¢ã7ÒÂF–væ÷7F–72³¢ã7Ò"À¢%³ÒÀ¢%³ÒÀ¢%³5ÒÀ¢%³EÒÀ¢“°¢Ð¢°¢ÆWB"Ò7&FS£§6†F÷s£¥$4RæV6…÷&Vb‚’æÖ‡Ç'Â"ç7vƒÂ÷&FW&–æs£¥&VÆ†VB’“°¢G&6–æs£¦FV'Vr€¢"6†FW"×w&—GFVâ'—FW2B&—6²6–æ6RF†RÆ7BÆ–æR†V6‚¶–æBv&æVBF†Rf—'7B‚F–ÖW2“¢FV6Æ&VB&ævW2À¢&VÆV6VBv†–ÆRfÆ–v‡B–âF†R—"7F–ÆÂFV6Æ&VBF†VÒ·Ò†F–væ÷7F–72'V–ÆG2’Â&VÆV6VBGv–6R'’öæRÀ¢ÆæF–ær·ÒÂ6æ6†÷G2v—fVâ&6²v—F‚'G2æ÷B–WBF¶Vâ·ÒÂ6ö×&W2÷"ÖW&vW2F†BÀ¢f÷VæBæò6æ6†÷B·ÒÂÖW&vW2ÆVgBv—F‚F—FÆRÖVÖ÷'’æ÷BF†W&R·Ó²6æ6†÷B'G2F¶Vâ·Ó²À¢B¶”"–V6W2öb÷W"w&—FW2–çFòF—FÆRÖVÖ÷'’F†Bf–ÆVB·Ò"À¢%³ÒÀ¢%³ÒÀ¢%³%ÒÀ¢%³EÒÀ¢%³UÒÀ¢%³eÒÀ¢%³uÒÀ¢“°¢Ð¢ÆFUöÆ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§VWVW3£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§6fV6÷“£§7FW5öÆ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦f–ÆÆ6Æ÷6S£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦6öç7F6†V6³£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§77&V3£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦FW67&—F÷#£¦†÷7C£¦G&w7FC£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦FW67&—F÷#£§7FvS£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦Æ—7C£¦F—7F6…÷…öÆ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§6¶–ç7FC£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦çVÆÇf–Ww3£¦Æ–æR†g&ÖW2“°¢ÆWB'W7’Ò6&Eö6Æö6µöÆ–æR†g&ÖW2Â×2“°¢6VÆbæ†VFÆ–æRæFB€¢VÆ6VBæ5÷6V75öccB‚’À¢g&ÖW2À¢¶7RÂwRÂ6÷•ö×2Â6÷•öÖ"Â&6µö×2Â&6µöÖ"ÂG&w2ÂG&÷VBÂ–æF—&V7EÒÀ¢'W7’À¢“°¢7&FS£¦÷fW&Æ“£§W&c£§6V6öæB†'W7’Â6÷•öÖ"“°¢7&FS£¦†÷7FÖVÓ£§6V6öæB‚“°¢7&FS£§6W76–öçvF6ƒ£§6V6öæB†VÆ6VBæ5÷6V75öccB‚’Âg2ÂwRÂG&w2“°¢7&FS£¦†VfVVC£¦Æ–æR†g&ÖW2“°¢6÷•öÆ–æR†g&ÖW2“°¢&W6VçG5ö†VEöÆ–æR‚“°¢7&FS£§6†F÷s£¦&6µöÆ–æR†g&ÖW2Â&6µö×2“°¢°¢ÆWB·76W2Â–V6W2Â6ö×&W5ÒÒ³ÂÂ%ÒæÖ‡Æ—Â4$Eõ54U5¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW2“°¢–b76W2²6ö×&W2âã°¢G&6–æs£¦FV'Vr€¢&÷W"76W2÷fW"6÷–W2–âF†R6&Bw2ÖVÖ÷'’W"g&ÖS¢·76W3¢ãÒ†6‚76W2÷fW"·–V6W3¢ãÒ–V6W2gFW"À¢&ævW2vW&R6VçBWÂ¶6ö×&W3¢ãÒ6ö×&R76W2 ¢“°¢Ð¢Ð¢°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§FW‡GW&S£§VæfVEöÆ–æR†g&ÖW2“°¢ÆWB¶6†ævW2Âv—F–ærÂVæFW%÷v•ÒÒ³ÂÂ%ÒæÖ‡Æ—Â°¢7&FS£§vF6ƒ£¥$TÔ5¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBò³ãÂS2ÂS5Õ¶•Òòg&ÖW0¢Ò“°¢–b6†ævW2âã°¢ÆWB¶Ö2ÂÖVBÂVæÖ2ÂVæÖVBÂ7WG2Âv–âÂfVÇG2ÂÆFRÂ6V7F–öâÂÆ6RÂ6–ævÇ’Â¦ö–æVEÒÐ¢7&FS£§vF6ƒ£¥d”Uuô4ÄÅ2æV6…÷&Vb‚’æÖ‡Æ7Â2ç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW2“°¢G&6–æs£¦FV'Vr€¢&6†ævW2öbF—FÆRÖVÖ÷'’w2Ö–ærW"g&ÖS¢¶6†ævW3¢ãÒÂ·v—F–æs¢ãÒ×2öbF†VÒv—F–ærf÷"&VG2–âÆ6RÂÀ¢·VæFW%÷v“¢ãÒ×2VæFW"v’†V6‚†öÆG2F†R'—FW2—B6†ævW2“²f–Ww2ÖVB¶Ö3¢ãÒ6†÷v–ær¶ÖVC¢ãÒÀ¢vW2ÂF¶Vâv’·VæÖ3¢ãÒ6†÷v–ær·VæÖVC¢ãÒvW2ÂöbF†VÒ¶7WG3¢ãÒf÷"'BöæÇ’‡¶v–ã¢ãÒÀ¢vW2ÖVBv–â’æB¶¦ö–æVC¢ãÒFò&RÖVBv–â2'BöbÆöævW"f–Ws²f–Ww2F†BÀ¢VæFVB6†÷'BöbF†RvW26¶VBf÷#¢·6V7F–öã¢ãÒBvRöbæ÷F†W"6V7F–öâÂ·Æ6S¢ãÒBvRæ÷BBF†RæW‡BÆ6RöbF†R6V7F–öâÂ·6–ævÇ“¢ãÒvW2À¢ÖVBöæR'’öæR÷fW"Æ6V†öÆFW'2F†Bv÷VÆBæ÷B¦ö–ã²F—FÆRF‡&VG2rfVÇG2–â7V6‚v¢À¢¶fVÇG3¢ã'Òv—FVB÷WBÂ¶ÆFS¢ã'ÒF†Bf÷VæBF†RFG&W72ÖVBv–ã²f–Ww2Æ—fRæ÷r·Ò"À¢7&FS£§vF6ƒ£¥d”Uu5ôÄ•dRæÆöB„÷&FW&–æs£¥&VÆ†VB¢“°¢Ð¢òòF†RÆ–W"w2ÆÆö6F÷"Ö¶W2æò7V6‚6†ævW3¢—G2÷vâÆ–æRà¢7&FS£§vW#£¦Æ–æR†g&ÖW2“°¢7&FS£¦Ö—3£¦Æ–æR†g&ÖW2“°¢7&FS£§6Æ÷Fg&VS£¦Æ–æR†g&ÖW2“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§6†÷w3£¦Æ–æR‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§F&ÆW6Æ÷G3£¦Æ–æR†g&ÖW2“°¢Ð¢òò76W2÷fW"F†R†Vw2'VffW"f–Ww2f÷"6†FW'2F†B–6²F†VÒ'’–æFW‚à¢ÆWB–6¶VBÒ7&FS£¦G&s£¤„Tô%TddU%õ54U2ç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW3°¢ÆWB–6¶VEö×2Ð¢7&FS£¦G&s£¤„Tô%TddU%ôÔ”5$õ2ç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòS2òg&ÖW3°¢ÆWB·–6¶VE÷f–Ww2Â–6¶VEö6÷–W5ÒÐ¢³ÂÒæÖ‡Æ—Â7&FS£¦G&s£¤„Tõ55õd”Uu5¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW2“°¢òò6÷–W2&WGvVVâFWF‚FW‡GW&W2æBF†V—"6öÆ÷W"Gv–ç2ÂV6‚v’à¢ÆWB·Gv–å÷FõöFWF‚ÂGv–å÷Fõö6öÆ÷W%ÒÐ¢³"Â5ÒæÖ‡Æ—Â7&FS£§&W6÷W&6S£¥Et”å5¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW2“°¢òòFWF‚ÆæW2G&vâg&öÒF†V—"Gv–ç2à¢ÆWBÆæW2Ò7&FS£§&W6÷W&6S£¥ÄäU5³Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòg&ÖW3°¢òò6÷–W2–âF†R6&Bw2ÖVÖ÷'’†7&FS£§6†F÷s£¦6&G6’à¢ÆWB6&BÒ7&FS£§6†F÷s£¦6&E÷7FG2‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB6Æ÷rÒ7&FS£§vF6ƒ£§6Æ÷uö6·2‚“°¢òò÷fW"F†R6ÖRg&ÖW22F†R6÷VçG2&÷fRà¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWBG&÷2Ò7&FS£§—VÆ–æS£§F¶UöG&÷2‚“°¢–bæ÷rç6GW&F–æuöGW&F–öå÷6–æ6R‡6VÆbæÆövvVB’ãÒ7FC£§F–ÖS£¤GW&F–öã£¦g&öÕ÷6V72ƒR’°¢6VÆbæÆövvVBÒæ÷s°¢òò6÷VçG2F¶VâöæÇ’†W&R7âF†Rg&ÖW26–æ6RF†RÆ7BÆövvV@¢òòÆ–æRÂæ÷BF†RÆ7B6V6öæBw2g&ÖW6à¢ÆWBÆ–æUög&ÖW2Ò7FC£¦ÖVÓ£§F¶R‚f×WB6VÆbæÆ–æUög&ÖW2’2ccC°¢6VÆbæ–çFW'fÇ5öÆ–æR‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£¦FW67&—F÷#£¦Ö¶–æw5öÆ–æR‚“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢G&6–æs£¦FV'Vr€¢'w&—FR×vF6‚6¶–æw2öbÖ–ÆÆ—6V6öæB÷"Ö÷&S¢³¢ãÒg&ÖRÂ³¢ãÒ×2g&ÖS²F†RÆöævW7B6¶–ær³¢ãÒ×2"À¢6Æ÷u³Ò2ccBòg&ÖW2À¢6Æ÷u³Ò2ccBòS2òg&ÖW2À¢6Æ÷u³%Ò2ccBòS0¢“°¢°¢W6R7&FS£§6†F÷s£¥4ÔÄÃ°¢ÆWBF¶Vã¢¶ccC²%ÒÒ7FC£¦'&“£¦g&öÕöfâ‡Æ—Â°¢4ÔÄÅ³²•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòÆ–æUög&ÖW0¢Ò“°¢ÆWBÖW&vS¢¶ccC²EÒÒ7FC£¦'&“£¦g&öÕöfâ‡Æ—Â°¢7&FS£§6†F÷s£¤ÔU$tUõ4UEDÄU5¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòÆ–æUög&ÖW0¢Ò“°¢G&6–æs£¦FV'Vr€¢'6ÖÆÂF—FÆR'VffW'2r6÷–W2‡VæFW"F†RÆV7B6—¦Röb6÷’–âF†R6&Bw2ÖVÖ÷'’’Æ—fS¢·Ò–âF†RÀ¢2w2ÖVÖ÷'“²W"g&ÖS¢³¢ãÒ6¶VBf÷"–âF†R6&Bw2ÖVÖ÷'’Â³¢ãÒ–âF†R2w2ÖVÖ÷'’öæÇ“²À¢6WGFÆW26¶VB'’F†RÖW&vRöbF—FÆR'—FW2VæFW"fÆ–v‡G2rw&—FW2ÂW"g&ÖRÂ'’v‡“¢æ÷BÀ¢w&—FR×vF6†VB³¢ã'ÒÂF†R¦÷W&æÂ6÷VÆBæ÷B6’³¢ã'ÒÂæò6æ6†÷B³¢ã'ÒÂFöòÖç’6†ævVB'Vç2f÷"À¢6÷–W2–âF†R6&Bw2ÖVÖ÷'’³¢ã'Ò"À¢4ÔÄÅ³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢F¶Vå³ÒÀ¢F¶Vå³ÒÀ¢ÖW&vU³ÒÀ¢ÖW&vU³ÒÀ¢ÖW&vU³%ÒÀ¢ÖW&vU³5ÒÀ¢“°¢Ð¢°¢ÆWBW%ög&ÖRÒÆ“¢W6—¦WÂ6&E¶•Ò2ccBòg&ÖW3°¢G&6–æs£¦FV'Vr€¢&†÷7B6÷–W2–âF†R6&Bw2ÖVÖ÷'“¢·Ò6÷–W2·ÒÔ"ÂF†V—"'—FW2g&öÒ&Vf÷&R·ÒÔ#²W"g&ÖS¢À¢³¢ãÒÔ"6VçBW–â³¢ãÒ&ævW2Â³¢ãÒ–V6W26ö×&VBöâF†R6&BÂ³¢ãÒöbF†VÒfWF6†VBÀ¢‡³¢ãÒÔ"’v—F‚³¢ãÒÖ÷&Rv—G2f÷"F†R6&B‡³¢ãÒ×2’"À¢6&E³uÒÀ¢6&E³…Òãâ#À¢6&E³•Òãâ#À¢W%ög&ÖRƒ’òSbÀ¢W%ög&ÖRƒ’À¢W%ög&ÖRƒ"’À¢W%ög&ÖRƒ2’À¢W%ög&ÖRƒB’òSbÀ¢W%ög&ÖRƒR’À¢W%ög&ÖRƒb’òS0¢“°¢Ð¢7&FS£¦ÖFS£¦Æör†Æ–æUög&ÖW2“°¢7&FS£¦ÆÆö6F÷'3£¦Æör†Æ–æUög&ÖW2“°¢°¢ÆWBv‡’Ò³ÂÂ"Â2ÂEÒæÖ‡Æ—Â°¢7&FS£¦G&s£¤„Tõ55õt…•¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2ccBòÆ–æUög&ÖW0¢Ò“°¢ÆWBg&VVBÒ³ÂÒæÖ‡Æ—Â°¢7&FS£¦FW67&—F÷#£¦†÷7C£¤e$TTEõ4ÄõE5¶•Òç7vƒÂ÷&FW&–æs£¥&VÆ†VB’2cc@¢òÆ–æUög&ÖW0¢Ò“°¢òòF†R7vVW—2F–væ÷7F–72'V–ÆBw2†7&FS£¦G&vw272’à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB7vVWÒ°¢ÆWBf÷VæBÒ³ÂÂ"Â2ÂEÒæÖ‡Æ—Â7&FS£¦G&s£¤„Tõ5tTUôdõTäE¶•ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’“°¢f÷&ÖB€¢'³¢ãÒ2F†R7vVWw26†&S²6Æ÷G2F†R7vVWf÷VæB6†ævVBF†BæöæRöbF†÷6R†BæÖVBÂ6òf#¢·ÒÀ¢v†÷6Rf–Wr†BVæFVBÂ·Òv†÷6RÖVÖ÷'’†2æò6÷’ç’Ö÷&RÂ·Òv—F‚6÷’v†W&RF†W&Rv2æöæRÂ·ÒÀ¢v—F‚æ÷F†W"6÷’Â·Ò&VF–æræ÷F†W"&ævRöbF†R6ÖR6÷’"À¢v‡•³EÒÂf÷VæE³ÒÂf÷VæE³ÒÂf÷VæE³%ÒÂf÷VæE³5ÒÂf÷VæE³EÒÀ¢¢Ó°¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢ÆWB7vVWÒ&æò7vVW–âF†—2'V–ÆB#°¢G&6–æs£¦FV'Vr€¢&'VffW"f–Ww2–6¶VB'’–æFW‚ÂÆöö¶VBBW"g&ÖR'’v†BæÖVBF†VÓ¢³¢ãÒw&—GFVâÂ³¢ãÒv†÷6RÀ¢f–Wr&VÆV6RVæFVBÂ³¢ãÒv†÷6RÖVÖ÷'’w2†÷7B6÷–W26†ævVBÂ³¢ãÒ–â72÷fW"ÆÂöbF†VÒÂÀ¢·7vVWÓ²f–Wr6Æ÷G2F†RF—FÆRg&VVBW"g&ÖS¢³¢ãÒÂ³¢ãÒöbF†VÒ†öÆF–ær'VffW"f–Wr†æÖVB2À¢w&—GFVâ’"À¢v‡•³ÒÀ¢v‡•³ÒÀ¢v‡•³%ÒÀ¢v‡•³5ÒÀ¢g&VVE³ÒÀ¢g&VVE³ÒÀ¢“°¢Ð¢G&6–æs£¦FV'Vr€¢&†V'VffW"f–Ww2–6¶VB'’–æFW‚W"g&ÖS¢·–6¶VC¢ãÒ76W2Â·–6¶VEö×3¢ãÒ×2Â·–6¶VE÷f–Ww3¢ãÒÀ¢'VffW"f–Ww2Æöö¶VBBÂ·–6¶VEö6÷–W3¢ãÒ†÷7B6÷–W2&Vg&W6†VC²FW‡GW&R6Æ÷G2w&—GFVâ6òf#¢·Æ6VGÒÀ¢Æ6VBÂ¶ö&¦V7G7Òöbö&¦V7G3²'VffW"f–Ww2ÆVgBçVÆÂ2F†R†÷7Bv÷VÆB&VgW6RF†VÒÂ6òf#¢·&VgW6VGÒ"À¢Æ6VBÒ7&FS£¦FW67&—F÷#£¦†÷7C£¥Ä4TEõDU…EU$Uõ4ÄõE2æÆöB„÷&FW&–æs£¥&VÆ†VB’À¢ö&¦V7G2Ò7&FS£¦FW67&—F÷#£¦†÷7C£¤ô$¤T5EõDU…EU$Uõ4ÄõE2æÆöB„÷&FW&–æs£¥&VÆ†VB’À¢&VgW6VBÒ7&FS£¦FW67&—F÷#£¦†÷7C£¥$TeU4TEõd”Uu2æÆöB„÷&FW&–æs£¥&VÆ†VB’À¢“°¢G&6–æs£¦FV'Vr€¢&FWF‚FW‡GW&W2v—F‚Væ÷&FW&VB66W72Â6òf#¢¶GSÒÖFRÂ&÷VæB2FWF‚¶GSÒF–ÖW2Â6ÆV&VB2FWF‚À¢¶GS'ÒF–ÖW2ÂVæ÷&FW&VBf–Ww2&VgW6VB¶GS7ÒF–ÖW3²FWF‚Gv–ç3¢·ÒÆ—fRÂ·ÒFWF‚FW‡GW&W2ÆVgBv—F†÷WBÀ¢öæS²W"g&ÖS¢Gv–â6÷–W2·Gv–å÷FõöFWFƒ¢ãÒ–çFòFWF‚FW‡GW&W2æB·Gv–å÷Fõö6öÆ÷W#¢ãÒ–çFòGv–ç2ÂÀ¢FWF‚ÆæW2G&vâg&öÒF†V—"Gv–ç2·ÆæW3¢ãÓ²FWF‚ÆæW2æ÷Bv—fVâ&6²FòGv–âÂ6òf#¢·Ò"À¢7&FS£§&W6÷W&6S£¥Et”å5³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢7&FS£§&W6÷W&6S£¥Et”å5³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢7&FS£§&W6÷W&6S£¥ÄäU5³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢GSÒ7&FS£§&W6÷W&6S£¤DUD…õTäõ$DU$TE³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢GSÒ7&FS£§&W6÷W&6S£¤DUD…õTäõ$DU$TE³ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢GS"Ò7&FS£§&W6÷W&6S£¤DUD…õTäõ$DU$TE³%ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢GS2Ò7&FS£§&W6÷W&6S£¤DUD…õTäõ$DU$TE³5ÒæÆöB„÷&FW&–æs£¥&VÆ†VB’À¢“°¢òòöbWfW'’6V6öæB6–æ6RF†RÆ7BÆ–æRÂæ÷BF†RÆ7BöæRÆöæRà¢ÆWB†g2Â×2Â¶7RÂwRÂ6÷•ö×2Â6÷•öÖ"Â&6µö×2Â&6µöÖ"ÂG&w2ÂG&÷VBÂ–æF—&V7EÒÂ'W7’’Ð¢7FC£¦ÖVÓ£§F¶R‚f×WB6VÆbæ†VFÆ–æR’æf–wW&W2‚“°¢G&6–æs£¦–æfò€¢'¶g3¢ãÒg2Â¶×3¢ãÒ×2ög&ÖR‡¶7S¢ãÒ×2&W&–æs¢6÷–W2¶6÷•ö×3¢ãÒ×2¶6÷•öÖ#¢ãÒÔ#²¶wS¢ãÒ×2À¢öâF†RuS²¶&6µö×3¢ãÒ×26÷––ær&6²¶&6µöÖ#¢ãÒÔ"’Â¶G&w3¢ãÒG&w2ög&ÖS²G&÷VBW"g&ÖS¢À¢¶G&÷VC¢ãÒv—F†÷WB†÷7B—VÆ–æR‡¶Ö¶–æwÒ&V–ærÖFR’Â¶–æF—&V7C¢ãÒ–æF—&V7BW†V7WF–öç3²¶'W7—Ò"À¢Ö¶–ærÒ7&FS£§—VÆ–æS£¦Ö¶–ær‚’À¢'W7’Ò'W7•÷FW‡B†'W7’’À¢“°¢–bÆWB6öÖR†w&÷W2’Ò†÷7Eö–eö–æ—F–Æ—¦VB‚’ææE÷F†Vâ‡Æ‡Â‚çf–FVõöÖVÖ÷'•öw&÷W2‚’’°¢ÆWBÆ–æRÒ6&EöÖVÖ÷'•öÆ–æR†w&÷W2“°¢òò¶WBf÷"F†R7VÖÖ'’7&6†VB'VâVæG2v—F‚à¢Æ'ö6÷&S£§'Væ–æfó£§6WB‚&6&BÖVÖ÷'’"ÂÆ–æRçG&–Õ÷7F'B‚’“°¢G&6–æs£¦–æfò‚'¶Æ–æWÒ"“°¢Ð¢7&FS£§&VfÆWƒ£¦Æ–æR‚“°¢7&FS£¦6&G¦öæW3£§&W÷'B‚“°¢7&FS£§6†F÷s£¦ÖVÖ÷'•öÆ–æR‚“°¢7&FS£¦FW67&—F÷#£¦f–ÆÅöÆ–æR‚“°¢7&FS£¦ÖW6…öV×S£§&W÷'B†g&ÖW2“°¢–bÆWB6öÖR‡&W÷'B’ÒôåôUdU%•õ$Uõ%BævWB‚’°¢&W÷'B‚“°¢Ð¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢°¢7&FS£¦6÷—7FC£¦Æör†Æ–æUög&ÖW2“°¢ÆWB&W÷'G2Òôåõ$Uõ%BæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆöæR‚“°¢f÷"&W÷'B–â&W÷'G2°¢&W÷'B‚“°¢Ð¢6VÆbçÆ÷G2çF¶Vâ‚eD´Tåô%•ôÄ”äU2“°¢f÷"‡v‡’Ââ’–âG&÷2æ—FW"‚’çF¶RƒC’°¢G&6–æs£¦FV'Vr€¢&G&w2G&÷VBv—F†÷WB†÷7B—VÆ–æS¢³¢ãÒg&ÖRÂ·v‡—Ò"À¢¦â2ccBòg&ÖW0¢“°¢Ð¢Ð¢Ð¢–b6VÆbæ6F–öâæ—5öæöæR‚’°¢òòF†Rv–æF÷rw2÷vâFW‡BÂ&VBv—F†÷WBÖW76vRà¢ÆWB×WB'VffW"ÒfV2³Sc²S%Ó°¢òò4dUE“¢v–æF÷r†æFÆRæB'VffW"öbF†BÆVæwF‚à¢ÆWBâÒVç6fR²–çFW&æÄvWEv–æF÷uFW‡B†‡væBÂf×WB'VffW"’Ó°¢'VffW"çG'Væ6FR†âæÖ‚ƒ’2W6—¦R“°¢6VÆbæ6F–öâÒ6öÖR†'VffW"“°¢Ð¢ÆWB6öÖR†6F–öâ’Òg6VÆbæ6F–öâVÇ6R²&WGW&âÓ°¢ÆWBFW‡BÒf÷&ÖB‚"ÂÆ'6—G’·Ò¶g3¢ãÒg2¶×3¢ãÒ×2ög&ÖR¶G&w3¢ãÒG&w2ög&ÖR"Â'V–ÆEöæÖR‚’“°¢ÆWB×WBFW‡C¢fV3ÇScâÒ6F–öâæ—FW"‚’æ6÷–VB‚’æ6†–â‡FW‡BæVæ6öFU÷WFcb‚’’æ6öÆÆV7B‚“°¢FW‡BçW6‚ƒ“°¢òò6WGF–ærF†RFW‡Bv—G2f÷"F†Rv–æF÷rw2F‡&VB†F—FÆRF‡&VBÀ¢òòv†–6‚Ö’æ÷BV×f÷"v†–ÆR’Â6òF‡&VBöb÷W'2FöW2—Bæ@¢òò&W6VçF–æræWfW"v—G3²—BF¶W2F†RæWvW7BFW‡Bv†Vâg&VRà¢7FF–2TäD”äs¢×WFWƒÄ÷F–öãÂ‡W6—¦RÂfV3ÇScâ“ãâÒ×WFWƒ£¦æWr„æöæR“°¢7FF–24UEDU#¢7FC£§7–æ3£¤öæ6RÒ7FC£§7–æ3£¤öæ6S£¦æWr‚“°¢¥TäD”äræÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’Ò6öÖR‚†‡væBã2W6—¦RÂFW‡B’“°¢4UEDU"æ6ÆÅööæ6R‡ÇÂ°¢ÆWBòÒ7FC£§F‡&VC£¤'V–ÆFW#£¦æWr‚¢ææÖR‚&Æ'Ö6F–öâ"æ–çFò‚’¢ç7vâ‡ÇÂ°¢Æö÷°¢ÆWBæW‡BÒTäD”äræÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çF¶R‚“°¢ÖF6‚æW‡B°¢òò4dUE“¢v–æF÷r†æFÆRæBåTÂ×FW&Ö–æFVBFW‡Bà¢6öÖR‚†‡væBÂFW‡B’’ÓâVç6fR°¢ÆWBòÒ6WEv–æF÷uFW‡Er„…täB†‡væB2¦×WBò’Â5u5E"‡FW‡Bæ5÷G"‚’’“°¢ÒÀ¢æöæRÓâ7FC£§F‡&VC£§6ÆVW‡7FC£§F–ÖS£¤GW&F–öã£¦g&öÕöÖ–ÆÆ—2ƒ’’À¢Ð¢Ð¢Ò“°¢Ò“°¢Ð§Ð ¢òòòF†R&VÆV6RF†—2W†V7WF&ÆRv2'V–ÇB2Âf÷"F†Rv–æF÷rw26F–öâæBF†RÆös¢v†@¢òòòÄ%ô%T”ÄF6–Bv†Vâ—Bv26ö×–ÆVB†&VÆV6R'V–ÆB6WG2—BÂ2cã"ãBÖÖF’Â÷ ¢òòò&FWb"f÷"ç’÷F†W"'V–ÆBà§V"fâ'V–ÆEöæÖR‚’Óâbw7FF–27G"°¢ÖF6‚÷F–öåöVçb‚$Ä%ô%T”ÄB"’°¢6öÖR†æÖR’–bæÖRçG&–Ò‚’æ—5öV×G’‚’ÓâæÖRçG&–Ò‚’À¢òÓâ&FWb"À¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöB†VFÆ–æU÷FW7G2°¢W6R7WW#£¢£° ¢5·FW7EÐ¢fâF†Uö'V–ÆEöæÖUö—5öæWfW%öV×G’‚’°¢ÆWBæÖRÒ7WW#£¦'V–ÆEöæÖR‚“°¢76W'B‚æÖRæ—5öV×G’‚’“°¢76W'EöW†æÖRÂæÖRçG&–Ò‚’“°¢Ð ¢5·FW7EÐ¢fâF†UöÆövvVEöÆ–æUö—5ööeöWfW'•÷6V6öæE÷6–æ6U÷F†UöÆ7EöæEöæ÷E÷F†UöÆ7EöÆöæR‚’°¢òòf÷W"6V6öæG2–âF†Rv÷&ÆBBã3ãR×2æB‚ÃG&w2ÂF†VâöæP¢òò6V6öæBöbS’g&ÖW2æB"G&w2†ÆöB67&VVâ“¢F†RÆ–æRv0¢òò#S’ãBg2Â"G&w2ög&ÖR"v†Vâ—BFöö²F†RÆ7B6V6öæBÆöæRà¢ÆWB×WB‚Ò†VFÆ–æS£¦FVfVÇB‚“°¢f÷"ò–ââãB°¢‚æFBƒãÂ3"ãÂ³RãÂãÂãÂã"ÂãÂãÂƒãÂãÂãÒÂ6öÖRƒ“‚ã’“°¢Ð¢‚æFBƒãÂS’ãÂ³2ãÂãÂãÂãÂãÂãÂ"ãÂãÂãÒÂ6öÖRƒã’“°¢ÆWB†g2Â×2Âf–wW&W2Â'W7’’Ò‚æf–wW&W2‚“°¢76W'B‚†g2ÒƒrãòRã’æ'2‚’ÂRÓ’“°¢76W'B‚†×2ÒSãòƒrã’æ'2‚’ÂRÓ’“°¢òòG&w2g&ÖRvV–v‡FVB'’g&ÖW3¢ƒB¢3"¢ƒ²S’¢"’òƒrà¢76W'B‚†f–wW&W5³eÒÒƒBã¢3"ã¢ƒã²S’ã¢"ã’òƒrã’æ'2‚’ÂRÓ’“°¢76W'B‚†f–wW&W5³ÒÒƒBã¢3"ã¢Rã²S’ã¢2ã’òƒrã’æ'2‚’ÂRÓ’“°¢òò'W7’vV–v‡FVB'’F†R6V6öæG2—Bv26÷VçFVBà¢76W'B‚†'W7’çVçw&‚’ÒƒBã¢“‚ã²ã’òRã’æ'2‚’ÂRÓ’“°¢Ð ¢5·FW7EÐ¢fâ6V6öæG5÷v—F†÷WE÷F†Uö6&G5ö6÷VçEöÆVfUö'W7•÷Vç6–EöæEöæ÷F†–æuöF—f–FW5ö'•÷¦W&ò‚’°¢ÆWB×WB‚Ò†VFÆ–æS£¦FVfVÇB‚“°¢76W'EöW†‚æf–wW&W2‚’ãÂã“°¢‚æFBƒãÂcãÂ³ã²„TDÄ”äUôd”uU$U5ÒÂæöæR“°¢76W'EöW†‚æf–wW&W2‚’ã2ÂæöæR“°¢76W'B‚†‚æf–wW&W2‚’ãÒcã’æ'2‚’ÂRÓ’“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöBÖWFW%÷FW7G2°¢W6R7FC£§7–æ3£¤&3°¢W6R7FC£§F–ÖS£¤GW&F–öã° ¢W6RG&6–æs£§7ã£§´GG&–'WFW2Â–BÂ&V6÷&GÓ° ¢W6R7WW#£¢£° ¢òòòÆ–æRÆövvVC¢—G2ÆWfVÂæB—G2FW‡Bà¢5¶FW&—fR„6ÆöæRÂFV'VrÂ'F–ÄWÂW•Ð¢7G'V7BÆövvVB°¢ÆWfVÃ¢G&6–æs£¤ÆWfVÂÀ¢FW‡C¢7G&–ærÀ¢Ð ¢òòòF†RFW‡G2öbÆövvVFÂ–â÷&FW"à¢fâFW‡G2†ÆövvVC¢e´ÆövvVEÒ’ÓâfV3Å7G&–æsâ°¢ÆövvVBæ—FW"‚’æÖ‡ÆÇÂÂçFW‡Bæ6ÆöæR‚’’æ6öÆÆV7B‚¢Ð ¢òòòF†RFW‡G2öbF†RÆ–æW2öbÆövvVFF†B&RBÆWfVÆW†7FÇ“¢v†@¢òòòFW7BöbÆ–æRw2ÆWfVÂæBÆ6R&VG2âF‡&VBÆöw2öâ—G2÷và¢òòò7V'67&–&W"Â'WBæ÷BöæÇ’v†BF†RFW7BG&—fW3¢F†Rf—'7B6ÆÂö`¢òòò†÷7B‚–öâF†RF‡&VBÆöw2BW'&÷"–bF†W&R—2æòFWf–6RÂ&WGvVVà¢òòòF†RÆ–æW2öbF†R&W÷'Bà¢fâFW‡G5öB†ÆövvVC¢e´ÆövvVEÒÂÆWfVÃ¢G&6–æs£¤ÆWfVÂ’ÓâfV3Å7G&–æsâ°¢ÆövvV@¢æ—FW"‚¢æf–ÇFW"‡ÆÇÂÂæÆWfVÂÓÒÆWfVÂ¢æÖ‡ÆÇÂÂçFW‡Bæ6ÆöæR‚’¢æ6öÆÆV7B‚¢Ð ¢òòò¶VW2WfW'’Æ–æRÆövvVBBF†RÆWfVÂ÷"&÷fR†–æfó¢v†B&VÆV6P¢òòò'V–ÆB6†÷w2’Â2—Bv2ÆövvVBà¢7G'V7BÆ–æW2„&3Ä×WFWƒÅfV3ÄÆövvVCããâÂG&6–æs£¤ÆWfVÂ“° ¢–×ÂG&6–æs£¥7V'67&–&W"f÷"Æ–æW2°¢fâVæ&ÆVB‚g6VÆbÂÖWFFF¢gG&6–æs£¤ÖWFFFÂuóâ’Óâ&ööÂ°¢¦ÖWFFFæÆWfVÂ‚’ÃÒ6VÆbã¢Ð ¢fâæWu÷7â‚g6VÆbÂó¢dGG&–'WFW3Âuóâ’Óâ–B°¢–C£¦g&öÕ÷ScBƒ¢Ð ¢fâ&V6÷&B‚g6VÆbÂó¢d–BÂó¢e&V6÷&CÂuóâ’·Ð ¢fâ&V6÷&EöföÆÆ÷w5ög&öÒ‚g6VÆbÂó¢d–BÂó¢d–B’·Ð ¢fâWfVçB‚g6VÆbÂWfVçC¢gG&6–æs£¤WfVçCÂuóâ’°¢7G'V7BFW‡B…7G&–ær“°¢–×ÂG&6–æs£¦f–VÆC£¥f—6—Bf÷"FW‡B°¢fâ&V6÷&EöFV'Vr€¢f×WB6VÆbÀ¢f–VÆC¢gG&6–æs£¦f–VÆC£¤f–VÆBÀ¢fÇVS¢fG–â7FC£¦f×C£¤FV'VrÀ¢’°¢–bf–VÆBææÖR‚’ÓÒ&ÖW76vR"°¢6VÆbãÒf÷&ÖB‚'·fÇVS£÷Ò"“°¢Ð¢Ð¢Ð¢ÆWB×WBFW‡BÒFW‡B…7G&–æs£¦æWr‚’“°¢WfVçBç&V6÷&B‚f×WBFW‡B“°¢6VÆbã ¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚„ÆövvVB°¢ÆWfVÃ¢¦WfVçBæÖWFFF‚’æÆWfVÂ‚’À¢FW‡C¢FW‡BãÀ¢Ò“°¢Ð ¢fâVçFW"‚g6VÆbÂó¢d–B’·Ð ¢fâW†—B‚g6VÆbÂó¢d–B’·Ð¢Ð ¢5·FW7EÐ¢fâö6GW&Uö†5ö—G5÷F‡&VG5öÆ–æW5öæE÷FW‡G5öE÷&VG5ööæUöÆWfVÂ‚’°¢ÆWBÆ–æW2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢G&6–æs£§7V'67&–&W#£§v—F…öFVfVÇB„Æ–æW2†Æ–æW2æ6ÆöæR‚’ÂG&6–æs£¤ÆWfVÃ£¤”ädò’ÂÇÂ°¢G&6–æs£¦–æfò‚&f—'7B"“°¢òòæ÷F†W"F‡&VBÆöw2öâ—G2÷vâ7V'67&–&W"Âæ÷BF†—2öæRà¢7FC£§F‡&VC£§7vâ‡ÇÂG&6–æs£¦–æfò‚&æ÷F†W"F‡&VBw2"’¢æ¦ö–â‚¢æW‡V7B‚&F‡&VBF†BÆövvVB"“°¢òòF†—2F‡&VBw2÷vâÆ–æW2öb÷F†W"ÆWfVÇ2&R¶WB2ÆövvVBà¢G&6–æs£¦W'&÷"‚&âW'&÷"öâF†—2F‡&VB"“°¢G&6–æs£¦–æfò‚'6V6öæB"“°¢Ò“°¢ÆWBÆövvVBÒÆ–æW2æÆö6²‚’çVçw&‚“°¢76W'EöW€¢FW‡G2‚fÆövvVB’À¢²&f—'7B"Â&âW'&÷"öâF†—2F‡&VB"Â'6V6öæB%Ð¢“°¢76W'EöW‡FW‡G5öB‚fÆövvVBÂG&6–æs£¤ÆWfVÃ£¤”ädò’Â²&f—'7B"Â'6V6öæB%Ò“°¢76W'EöW€¢FW‡G5öB‚fÆövvVBÂG&6–æs£¤ÆWfVÃ£¤U%$õ"’À¢²&âW'&÷"öâF†—2F‡&VB%Ð¢“°¢Ð ¢òòòÖW76vRÖöæÇ’v–æF÷röbF†R7—7FVÒw25DD”26Æ73¢F†RÖWFW"&VG0¢òòòæB6WG2—G26F–öâ2—BFöW2F†RF—FÆRw2v–æF÷rÂv—F‚æòF—7Æ’à¢fâv–æF÷r‚’Óâ…täB°¢W6Rv–æF÷w3£¥v–ã3#£¥T“£¥v–æF÷w4æDÖW76v–æs£§°¢7&VFUv–æF÷tW…rÂ…täEôÔU54tRÂt”äDõuôU…õ5E”ÄRÂt”äDõuõ5E”ÄRÀ¢Ó°¢òò4dUE“¢&VFVf–æVB6Æ72æBåTÂ×FW&Ö–æFVBæÖW3²F†P¢òòÖW76vRÖöæÇ’&VçBÂæòÖVçR÷"7&VF–öâFFà¢Vç6fR°¢7&VFUv–æF÷tW…r€¢t”äDõuôU…õ5E”ÄRƒ’À¢v–æF÷w3£¦6÷&S£§r‚%5DD”2"’À¢v–æF÷w3£¦6÷&S£§r‚&Æ'ÖWFW"FW7B"’À¢t”äDõuõ5E”ÄRƒ’À¢À¢À¢À¢À¢6öÖR„…täEôÔU54tR’À¢æöæRÀ¢æöæRÀ¢æöæRÀ¢¢Ð¢æW‡V7B‚&ÖW76vRÖöæÇ’v–æF÷r"¢Ð ¢òòò&W6VçG2g&ÖW6g&ÖW2Fò‡væF÷fW"W†7FÇ’öæR6–×VÆFVB6V6öæC°¢òòòF†RÆ7Bf–æG26–æ6UöÆövvVF6–æ6RF†RÆ7BÆövvVBÆ–æRâæòvÆÂÖ6Æö6°¢òòòF–ÖR7VçB'’F†RFW7B'VææW"6âÖ÷fRg&ÖR7&÷72â–çFW'fÂVFvRà¢fâ6V6öæB†ÖWFW#¢f×WBÖWFW"Â‡væC¢…täBÂg&ÖW3¢S3"Â6–æ6UöÆövvVC¢GW&F–öâ’°¢ÆWB7F'BÒÖWFW"ç6–æ6S°¢f÷"g&ÖR–ââæg&ÖW2°¢ÆWBVÆ6VBÐ¢GW&F–öã£¦g&öÕöææ÷2ƒóóó¢ScC£¦g&öÒ†g&ÖR’òScC£¦g&öÒ†g&ÖW2’“°¢ÖWFW"æg&ÖUöB†‡væBÂ7F'B²VÆ6VB“°¢Ð¢ÆWBæ÷rÒ7F'B²GW&F–öã£¦g&öÕ÷6V72ƒ“°¢ÖWFW"æÆövvVBÒæ÷p¢æ6†V6¶VE÷7V"‡6–æ6UöÆövvVB¢æW‡V7B‚&6Æö6²7BF†RF–ÖR&WGvVVâÆövvVBÆ–æW2"“°¢ÖWFW"æg&ÖUöB†‡væBÂæ÷r“°¢Ð ¢òòò6WBÂFòF†RFW7Bw2æÖRÂ–âF†R&ö6W72¶ÆöæVÒ7F'G2à¢6öç7BÄôäS¢g7G"Ò$Ä%ôÔUDU%õDU5EôÄôäR#° ¢òòò'Vç2&öG–2F†RöæÇ’FW7Böb&ö6W72öb—G2÷vã¢F†RFW7@¢òòò&–æ'’7F'FVBv–âf÷"F†RFW7BæÖVöbF†—2ÖöGVÆRÂ6òF†Bæð¢òòò÷F†W"FW7BÂöâFWf–6RÖ6†–æRöæW2F†BÖ¶R†÷7Bö&¦V7G2Â6Væ@¢òòòÆ—7G2æBF¶RF†R6&Bw26Æö6²Â'V×2F†R&ö6W72×v–FR6÷VçFW'2¢òòòÖWFW"&VG2v†–ÆR—B'Vç2âv†W&RF†R&ö6W72—2F†BöæRÂ'Vç2&öG–°¢òòò&ö6W72v—F‚F†Rf&–&ÆR6WBf÷"æ÷F†W"FW7B†÷"'’F†R6ÆÆW"¢òòòf–Ç2Â6òF†B—6öÆF–öâ—2æWfW"6¶—VBà¢fâÆöæR†æÖS¢g7G"Â&öG“¢–×Âfäöæ6R‚’’°¢ÖF6‚7FC£¦Vçc£§f"„ÄôäR’°¢ö²†öb’–böbÓÒæÖRÓâ&WGW&â&öG’‚’À¢ö²†öb’Óâæ–2‚'´ÄôäWÒ—2¶öc£÷Ò–âF†R&ö6W72öbFW7B¶æÖS£÷Ò"’À¢W'"…ò’Óâ7F'EöÆöæR†æÖR’À¢Ð¢Ð ¢òòò7F'G2F†RFW7B&–æ'’f÷"F†RFW7BæÖVÆöæRæB6†V6·2—B76VBà¢fâ7F'EöÆöæR†æÖS¢g7G"’°¢ÆWBF‚ÒÖöGVÆU÷F‚‚“°¢ÆWBF‚ÒF‚ç7Æ—Eööæ6R‚#£¢"’æÖö÷"‡F‚ÂÂ…òÂ&W7B—Â&W7B“°¢ÆWB÷WBÒ7FC£§&ö6W73£¤6öÖÖæC£¦æWr‡7FC£¦Vçc£¦7W'&VçEöW†R‚’æW‡V7B‚'F†—2FW7B&–æ'’"’¢æ&w2…²"ÒÖW†7B"Âff÷&ÖB‚'·F‡Ó£§¶æÖWÒ"’Â"Ò×FW7B×F‡&VG3Ó%Ò¢æVçb„ÄôäRÂæÖR¢æ÷WGWB‚¢æW‡V7B‚'F†RFW7B&–æ'’7F'FVBv–â"“°¢ÆWB6–BÒf÷&ÖB€¢'·×·Ò"À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FF÷WB’À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FFW'"¢“°¢òòöæRFW7B'Vã¢æÖRF†BÖF6†W2æöæR76W2v—F‚à¢76W'B†÷WBç7FGW2ç7V66W72‚’bb6–Bæ6öçF–ç2‚#76VC²"’Â'·6–GÒ"“°¢Ð ¢òòòF‡&VBF†B'V×26÷VçFW'2ÖWFW"&VG2Â2FWf–6RFW7G2öb÷F†W ¢òòòÖöGVÆW2FòÂVçF–ÂG&÷VBà¢7G'V7BæV–v†&÷W"€¢&3Ç7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃâÀ¢÷F–öãÇ7FC£§F‡&VC£¤¦ö–ä†æFÆSÂ‚“ãâÀ¢“° ¢–×ÂæV–v†&÷W"°¢fâæWr‚’Óâ6VÆb°¢ÆWB7F÷Ò&3£¦æWr‡7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB7F'FVBÒ&3£¦æWr‡7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBF‡&VBÒ7FC£§F‡&VC£§7vâ‡°¢ÆWB‡7F÷Â7F'FVB’Ò‡7F÷æ6ÆöæR‚’Â7F'FVBæ6ÆöæR‚’“°¢Ö÷fRÇÂ°¢v†–ÆR7F÷æÆöB„÷&FW&–æs£¥&VÆ†VB’°¢7&FS£¦ÆÆö6F÷'3£§6¶—VB‚“°¢7&FS£¦ÖFS£¦B‚&æV–v†&÷W""Â“°¢4$Eõ54U5³ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢4$Eô4Äô4µõU5³ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢7F'FVBç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢7FC£§F‡&VC£§6ÆVW„GW&F–öã£¦g&öÕöÖ–7&÷2ƒ’“°¢Ð¢Ð¢Ò“°¢v†–ÆR7F'FVBæÆöB„÷&FW&–æs£¥&VÆ†VB’°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢æV–v†&÷W"‡7F÷Â6öÖR‡F‡&VB’¢Ð¢Ð ¢–×ÂG&÷f÷"æV–v†&÷W"°¢fâG&÷‚f×WB6VÆb’°¢6VÆbãç7F÷&R‡G'VRÂ÷&FW&–æs£¥&VÆ†VB“°¢–bÆWB6öÖR‡F‡&VB’Ò6VÆbãçF¶R‚’°¢ÆWBòÒF‡&VBæ¦ö–â‚“°¢Ð¢Ð¢Ð ¢5·FW7EÐ¢fâöæV–v†&÷W%ö'V×–æu÷F†Uö6÷VçFW'5÷&V6†W5ööÖWFW%öG&—fVåö–å÷F†—5÷&ö6W72‚’°¢òòF†R6öçG&öÂöbF†RæW‡BFW7C¢F†R&öG’Â'Vâ–â&ö6W72öb—G0¢òò÷vâv—F‚F†RæV–v†&÷W"Â—2&V6†VB‡F†W&RÂ6òF†BF†RæV–v†&÷W ¢òò'V×2æò6÷VçFW"öbFW7B–âF†—2&ö6W72’à¢ÆöæR€¢&öæV–v†&÷W%ö'V×–æu÷F†Uö6÷VçFW'5÷&V6†W5ööÖWFW%öG&—fVåö–å÷F†—5÷&ö6W72"À¢ÇÂ°¢ÆWBöæV–v†&÷W"ÒæV–v†&÷W#£¦æWr‚“°¢ÆWB&V6†VBÒ7FC£§æ–3£¦6F6…÷Vçv–æB†6÷VçFW'5÷F¶Våö'•öÆövvVEöÆ–æW5ö&öG’“°¢76W'B€¢&V6†VBæ—5öW'"‚’À¢&æV–v†&÷W"w26÷VçG2vW&Ræ÷B–âF†RÆ–æW2 ¢“°¢ÒÀ¢“°¢Ð ¢5·FW7EÐ¢fâöæV–v†&÷W%ö'V×–æu÷F†Uö6÷VçFW'5öFöW5öæ÷E÷&V6…ööÖWFW%öG&—fVåöÆöæR‚’°¢òòVæFW"F†RÆö6³¢F†RæV–v†&÷W"'V×2F†—2&ö6W72w26÷VçFW'2À¢òòv†–6‚æòFW7BG&—f–ærÖWFW"†W&R&VG2ÖVçv†–ÆRà¢ÆWB÷6W&–ÂÒ6W&–Â‚“°¢ÆWBöæV–v†&÷W"ÒæV–v†&÷W#£¦æWr‚“°¢7F'EöÆöæR‚&6÷VçFW'5÷F¶Våö'•öÆövvVEöÆ–æW5ö&U÷W%ög&ÖU÷6–æ6U÷F†UöÆ7EöÆ–æR"“°¢Ð ¢òòòF†Rf—'7BÆ–æRF†B7F'G2v—F‚&Vf—†à¢fâÆ–æR†Æ–æW3¢eµ7G&–æuÒÂ&Vf—ƒ¢g7G"’Óâ7G&–ær°¢Æ–æW0¢æ—FW"‚¢æf–æB‡ÆÇÂÂç7F'G5÷v—F‚‡&Vf—‚’¢æ6ÆöæVB‚¢çVçw&ö÷%öVÇ6R‡ÇÂæ–2‚&æòÆ–æR·&Vf—ƒ£÷Ò–â¶Æ–æW3¢3÷Ò"’¢Ð ¢òòò†VÆB'’FW7Bf÷"2Æöær2—BG&—fW2ÖWFW"÷"6†ævW2v†BöæP¢òòò&VG3¢ÖWFW"F¶W2&ö6W72×v–FR6÷VçFW'2Â6òGvòG&—fVâBöæ6P¢òòòVæFW"F†R&ÆÆVÂ'VææW"F¶RV6‚÷F†W"w26÷VçG2âæòFW7B÷WG6–FP¢òòòF†—2ÖöGVÆRÖ’G&—fRöæR÷"'V×F†R6÷VçFW'2F†W6RFW7G2&VBà¢òòð¢òòòF†R†÷7B—2ÖFR&Vf÷&R—B&WGW&ç2††÷7B‚–Âöæ6RW"&ö6W72“¢¢òòòÖWFW"w2&W÷'B6·2f÷"—BÂæBF†Rf—'7B6²Æöw2öâF†R6¶–æp¢òòòF‡&VBÂ–ç6–FRv†–6†WfW"FW7Bw26GW&R—B—3¢BW'&÷"v—F‚æòC4C ¢òòòFWf–6R‚&æòC4C"FWf–6R"’ÂB–æfòv—F‚öæR‚'6VÆV7FV@¢òòò†–v‚×W&f÷&Öæ6RFFW""æB÷F†W'2’Âv†–6‚æòÆWfVÂf–ÇFW"G&÷2à¢òòð¢òòòF†RÆö6²FöW2æ÷B¶VW÷WBFW7G2öb÷F†W"ÖöGVÆW2Âv†–6‚'V×F†P¢òòò6ÖR6÷VçFW'2öâFWf–6RÖ6†–æS¢FW7BF†B&VG2W†7B6÷VçG0¢òòò'Vç2ÆöæR–â&ö6W72öb—G2÷vâ…¶ÆöæVÒ’à¢fâ6W&–Â‚’Óâ7FC£§7–æ3£¤×WFW„wV&CÂw7FF–2Â‚“â°¢7FF–24U$”Ã¢×WFWƒÂ‚“âÒ×WFWƒ£¦æWr‚‚’“°¢ÆWB†VÆBÒ4U$”ÂæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWBòÒ†÷7B‚“°¢†VÆ@¢Ð ¢òòòF†R6&Bw26Æö6²w2F‡&VBöbV6‚†÷7BVWVR2vF6†–ær—B÷"æ÷BÀ¢òòòVçF–ÂG&÷VBà¢7G'V7BvF6†VB…¶&ööÃ²%Ò“° ¢–×ÂvF6†VB°¢fâæWr‡VWVW3¢¶&ööÃ²%Ò’Óâ6VÆb°¢vF6†VB…³ÂÒæÖ‡ÇÂ4$Eô4Äô4µõtD4„TE·Òç7v‡VWVW5·ÒÂ÷&FW&–æs£¥&VÆ†VB’’¢Ð¢Ð ¢–×ÂG&÷f÷"vF6†VB°¢fâG&÷‚f×WB6VÆb’°¢f÷"‡Âv2’–â6VÆbãæ–çFõö—FW"‚’æVçVÖW&FR‚’°¢4$Eô4Äô4µõtD4„TE·Òç7F÷&R‡v2Â÷&FW&–æs£¥&VÆ†VB“°¢Ð¢Ð¢Ð ¢5·FW7EÐ¢fâF†Uög&ÖUöÆ–æU÷6—5ö†÷uö'W7•÷F†Uö6&E÷v2‚’°¢ÆöæR€¢'F†Uög&ÖUöÆ–æU÷6—5ö†÷uö'W7•÷F†Uö6&E÷v2"À¢F†Uög&ÖUöÆ–æUö&öG’À¢“°¢Ð ¢fâF†Uög&ÖUöÆ–æUö&öG’‚’°¢ÆWB÷6W&–ÂÒ6W&–Â‚“°¢ÆWBÆ–æW2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢G&6–æs£§7V'67&–&W#£§v—F…öFVfVÇB„Æ–æW2†Æ–æW2æ6ÆöæR‚’ÂG&6–æs£¤ÆWfVÃ£¤”ädò’ÂÇÂ°¢ÆWB‡væBÒv–æF÷r‚“°¢ÆWB×WBÖWFW"ÒÖWFW#£¦æWr‚“°¢òòæ÷F†–æröb÷W'2VWVVBf÷"#S×2öbV6‚6V6öæBw2 ¢òòg&ÖW2Â2f"2F†R6Æö6²w2F‡&VG26÷VçFVC¢æöæRvF6†W0¢òò†æò6VæB–âF†—2FW7BÂ6òæò6&Bw26Æö6²’ÂF†VâöæRöbF†P¢òòGvòÂF†Vâ&÷F‚à¢f÷"VWVW2–âµ¶fÇ6RÂfÇ6UÒÂ·G'VRÂfÇ6UÒÂ¶fÇ6RÂG'VUÒÂ·G'VRÂG'VUÕÒ°¢ÆWB÷vF6†VBÒvF6†VC£¦æWr‡VWVW2“°¢4$Eô4Äô4µõU5³ÒæfWF6…öFBƒ#SóÂ÷&FW&–æs£¥&VÆ†VB“°¢6V6öæB‚f×WBÖWFW"Â‡væBÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢Ð¢Ò“°¢ÆWBÆ–æW2ÒFW‡G2‚fÆ–æW2æÆö6²‚’çVçw&‚’“°¢ÆWBg&ÖW3¢fV3Âe7G&–æsâÒÆ–æW0¢æ—FW"‚¢æf–ÇFW"‡ÆÇÂÂç7F'G5÷v—F‚‚#ãg2Â"’¢æ6öÆÆV7B‚“°¢ÆWB·Væ¶æ÷vâââÂ6÷VçFVEÒÒfg&ÖW5²âåÒVÇ6R°¢æ–2‚&æòg&ÖRÆ–æW2–â¶Æ–æW3¢3÷Ò"¢Ó°¢76W'EöW‡Væ¶æ÷vâæÆVâ‚’Â2Â'¶Æ–æW3¢3÷Ò"“°¢òòv†BF†RÆ–æR6–B&Vf÷&R7F—22—Bv2Âf÷"—G2&VFW'2à¢f÷"g&ÖR–âfg&ÖW2°¢76W'B€¢g&ÖRæ6öçF–ç2‚"G&w2ög&ÖS²G&÷VBW"g&ÖS¢"’À¢'¶g&ÖWÒ ¢“°¢Ð¢ÆWBF–ÂÒ"–æF—&V7BW†V7WF–öç3²F†R6&Bw2'W7’6†&RVæ¶æ÷vâ†æò6&B6Æö6²’#°¢f÷"g&ÖR–âVæ¶æ÷vâ°¢76W'B†g&ÖRæVæG5÷v—F‚‡F–Â’Â'¶Æ–æW3¢3÷Ò"“°¢Ð¢ÆWBF–ÂÒ"–æF—&V7BW†V7WF–öç3²F†R6&B&÷WBsRR'W7’#°¢76W'B†6÷VçFVBæVæG5÷v—F‚‡F–Â’Â'¶6÷VçFVGÒ"“°¢Ð ¢5·FW7EÐ¢fâF†Uö'W7•÷6†&Uö—5÷6–E÷Væ¶æ÷vå÷v—F†÷WE÷F†Uö6&G5ö6Æö6²‚’°¢76W'EöW†'W7•÷FW‡B…6öÖRƒ“bãb’’Â'F†R6&B&÷WB“rR'W7’"“°¢76W'EöW€¢'W7•÷FW‡B„æöæR’À¢'F†R6&Bw2'W7’6†&RVæ¶æ÷vâ†æò6&B6Æö6²’ ¢“°¢Ð ¢òòò6WB–âF†R&ö6W72¶öFV'Vu÷6V6öæEöÆVfW5÷F†Uö†÷7E÷Væ7&VFVFÐ¢òòò7F'G2v–âf÷"—G6VÆbà¢6öç7BTä5$TDTEô4„”ÄC¢g7G"Ò$Ä%ôÔUDU%õDU5EõTä5$TDTEô4„”ÄB#° ¢òòòÆövvVB6V6öæBBFV'VrÆWfVÂÂv—F‚F†R6&Bw2F–ÖW26¶VBf÷"À¢òòò7&VFW2æò†÷7BFWf–6S¢—G2Æ–æW2&VBF†R6&Bw2f–wW&W2öæÇ’g&öÐ¢òòò†÷7B6öÖWF†–ærVÇ6RÖFR‚3C#B’âF†R†÷7B—2ÖFRöæ6RW ¢òòò&ö6W72Â6òF†R6V6öæB—26÷VçFVB–â&ö6W72öb—G2÷vâà¢5·FW7EÐ¢fâöFV'Vu÷6V6öæEöÆVfW5÷F†Uö†÷7E÷Væ7&VFVB‚’°¢–b7FC£¦Vçc£§f%ö÷2…Tä5$TDTEô4„”ÄB’æ—5÷6öÖR‚’°¢ÆWBÆ–æW2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢ÆWB6GW&RÒÆ–æW2†Æ–æW2æ6ÆöæR‚’ÂG&6–æs£¤ÆWfVÃ£¤DT%Tr“°¢ÆWB'VFvWBÒG&6–æs£§7V'67&–&W#£§v—F…öFVfVÇB†6GW&RÂÇÂ°¢ÆWB‡væBÒv–æF÷r‚“°¢ÆWB×WBÖWFW"ÒÖWFW#£¦æWr‚“°¢6V6öæB‚f×WBÖWFW"Â‡væBÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢òòF†R6&Bw2'VFvWB'BöbF†R†÷7BÖVÖ÷'’Æ–æRÂv†–6‚¢òò6V6öæBw&—FW2öæÇ’WfW'’36V6öæG2ÂæWfW"BF†Rf—'7Bà¢7&FS£¦6&FÖVÓ£¦Æ–æR‚f7&FS£¦†÷7FÖVÓ£¦æ÷r‚’Â¢Ò“°¢òòF†R6V6öæBv2ÆövvVBBFV'VrÆWfVÂÂv—F‚F†R6&Bw2F–ÖW2à¢ÆWBÆ–æW2ÒFW‡G2‚fÆ–æW2æÆö6²‚’çVçw&‚’“°¢Æ–æR‚fÆ–æW2Â&–æF—&V7BÖW6‚F—7F6†W3¢"“°¢Æ–æR‚fÆ–æW2Â'F†R6&Bw2F–ÖR'’v†B&â„Ä%ô4$EõD”ÔU2’Â"“°¢76W'B†'VFvWBç7F'G5÷v—F‚‚#²F†R6&Bw2'VFvWC¢"’Â'¶'VFvWGÒ"“°¢76W'B€¢„õ5BævWB‚’æ—5öæöæR‚’À¢'F†RÆövvVB6V6öæB7&VFVBF†R†÷7BFWf–6R ¢“°¢&WGW&ã°¢Ð¢ÆWB÷WBÒ7FC£§&ö6W73£¤6öÖÖæC£¦æWr‡7FC£¦Vçc£¦7W'&VçEöW†R‚’æW‡V7B‚'F†—2FW7B&–æ'’"’¢æ&w2…°¢"ÒÖW†7B"À¢&†÷7C£¦ÖWFW%÷FW7G3£¦öFV'Vu÷6V6öæEöÆVfW5÷F†Uö†÷7E÷Væ7&VFVB"À¢"Ò×FW7B×F‡&VG3Ó"À¢Ò¢æVçb…Tä5$TDTEô4„”ÄBÂ#"¢æVçb‚$Ä%ô4$EõD”ÔU2"Â#"¢æ÷WGWB‚¢æW‡V7B‚'F†RFW7B&–æ'’7F'FVBv–â"“°¢ÆWB6–BÒf÷&ÖB€¢'·×·Ò"À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FF÷WB’À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FFW'"¢“°¢òòöæRFW7B'Vã¢æÖRF†BÖF6†W2æöæR76W2v—F‚à¢76W'B†÷WBç7FGW2ç7V66W72‚’bb6–Bæ6öçF–ç2‚#76VC²"’Â'·6–GÒ"“°¢Ð ¢òòòF†RÆ–æW2ÆövvVBg&öÒF†Rg&ÖRÆ–æRöâà¢fâg&öÕ÷F†Uög&ÖUöÆ–æR†Æ–æW3¢eµ7G&–æuÒ’Óâeµ7G&–æuÒ°¢ÆWBBÒÆ–æW2æ—FW"‚’ç÷6—F–öâ‡ÆÇÂÂç7F'G5÷v—F‚‚#ãg2Â"’“°¢fÆ–æW5¶BçVçw&ö÷%öVÇ6R‡ÇÂæ–2‚&æòg&ÖRÆ–æR–â¶Æ–æW3¢3÷Ò"’’âåÐ¢Ð ¢5·FW7EÐ¢fâ&VfÆW…÷6ÆVW5öföÆÆ÷u÷F†Uög&ÖUöÆ–æUöEö–æfõ÷v†–ÆU÷F†W&Uö&Uöç’‚’°¢ÆöæR€¢'&VfÆW…÷6ÆVW5öföÆÆ÷u÷F†Uög&ÖUöÆ–æUöEö–æfõ÷v†–ÆU÷F†W&Uö&Uöç’"À¢&VfÆW…öföÆÆ÷uö&öG’À¢“°¢Ð ¢fâ&VfÆW…öföÆÆ÷uö&öG’‚’°¢ÆWB÷6W&–ÂÒ6W&–Â‚“°¢ÆWBÆ–æW2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢ÆWB&W÷'G2Ð¢G&6–æs£§7V'67&–&W#£§v—F…öFVfVÇB„Æ–æW2†Æ–æW2æ6ÆöæR‚’ÂG&6–æs£¤ÆWfVÃ£¤”ädò’ÂÇÂ°¢ÆWB‡væBÒv–æF÷r‚“°¢ÆWB×WBÖWFW"ÒÖWFW#£¦æWr‚“°¢ÆWBööâÒ7&FS£§&VfÆWƒ£§FW7F–æs£¤öã£¦æWr‚“°¢òòF‡&VR6ÆVW2&Vf÷&RF†Rf—'7B&W÷'BÂöæR&Vf÷&RF†R6V6öæ@¢òò†6÷VçFVB6–æ6RF†Rf—'7BöæÇ’’ÂæöæR&Vf÷&RF†RF†—&Bà¢²e³%óÂEóÂ•óÕ²âåÒÂe³óÒÂeµÕÒæÖ‡Ç6ÆVW7Â°¢f÷"gW2–â6ÆVW2°¢7&FS£§&VfÆWƒ£§FW7F–æs£§6ÆWB‡W2“°¢Ð¢6V6öæB‚f×WBÖWFW"Â‡væBÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢FW‡G5öB€¢g7FC£¦ÖVÓ£§F¶R‚f×WB¦Æ–æW2æÆö6²‚’çVçw&‚’’À¢G&6–æs£¤ÆWfVÃ£¤”ädòÀ¢¢Ò¢Ò“°¢òòöæÇ’F†R6&Bw2ÖVÖ÷'’Âv†W&RFWf–6R&W÷'G2—BÂ6öÖW2&WGvVVâà¢ÆWBgFW"ÒÇ&W÷'C¢eµ7G&–æu×ÂÓâ÷F–öãÅ7G&–æsâ°¢ÆWB×WBgFW"Òg&öÕ÷F†Uög&ÖUöÆ–æR‡&W÷'B•³âåÒæ—FW"‚“°¢gFW"æf–æB‡ÆÇÂÂç7F'G5÷v—F‚‚"6&BÖVÖ÷'’Â"’’æ6ÆöæVB‚¢Ó°¢ÆWB6–BÒ"&VfÆWƒ¢26ÆVW2&Vf÷&RvÖRF–6²6–æ6RF†RÆ7BÆ–æRÂRã×2öâfW&vRÂF†RÆöævW7B’ã×2#°¢76W'EöW†gFW"‚g&W÷'G5³Ò’æ5öFW&Vb‚’Â6öÖR‡6–B’Â'·&W÷'G3¢3÷Ò"“°¢ÆWB6–BÒ"&VfÆWƒ¢6ÆVW2&Vf÷&RvÖRF–6²6–æ6RF†RÆ7BÆ–æRÂã×2öâfW&vRÂF†RÆöævW7Bã×2#°¢76W'EöW†gFW"‚g&W÷'G5³Ò’æ5öFW&Vb‚’Â6öÖR‡6–B’Â'·&W÷'G3¢3÷Ò"“°¢g&öÕ÷F†Uög&ÖUöÆ–æR‚g&W÷'G5³%Ò“°¢76W'B€¢&W÷'G5³%Òæ—FW"‚’æç’‡ÆÇÂÂæ6öçF–ç2‚%&VfÆW‚"’’À¢'·&W÷'G3¢3÷Ò ¢“°¢Ð ¢5·FW7EÐ¢fâ&VfÆW…÷6ÆVW5ö&Uöæ÷E÷6–E÷v†–ÆU÷&VfÆW…ö—5ööfeöæ÷%öÆFW"‚’°¢ÆöæR€¢'&VfÆW…÷6ÆVW5ö&Uöæ÷E÷6–E÷v†–ÆU÷&VfÆW…ö—5ööfeöæ÷%öÆFW""À¢&VfÆW…ööfeö&öG’À¢“°¢Ð ¢fâ&VfÆW…ööfeö&öG’‚’°¢ÆWB÷6W&–ÂÒ6W&–Â‚“°¢ÆWBÆ–æW2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢G&6–æs£§7V'67&–&W#£§v—F…öFVfVÇB„Æ–æW2†Æ–æW2æ6ÆöæR‚’ÂG&6–æs£¤ÆWfVÃ£¤DT%Tr’ÂÇÂ°¢ÆWB‡væBÒv–æF÷r‚“°¢ÆWB×WBÖWFW"ÒÖWFW#£¦æWr‚“°¢°¢òòöâv—F‚æòvÖRF–6³¢6÷VçFVBf÷"F†RF–væ÷7F–72rÆ–æRöæÇ’à¢ÆWBööâÒ7&FS£§&VfÆWƒ£§FW7F–æs£¤öã£¦æWr‚“°¢6V6öæB‚f×WBÖWFW"Â‡væBÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢Ð¢ÆWBöâÒFW‡G2‚g7FC£¦ÖVÓ£§F¶R‚f×WB¦Æ–æW2æÆö6²‚’çVçw&‚’’“°¢ÆWB6÷VçFVBÒÆ–æR‚föâÂ%&VfÆW‚6–æ6RF†RÆ7BÆ–æS¢"“°¢ÆWBæöæRÒ#6ÆVW2&Vf÷&RvÖRF–6²Âã×2öâfW&vRÂF†RÆöævW7Bã×3²#°¢76W'B†6÷VçFVBæ6öçF–ç2†æöæR’Â'¶6÷VçFVGÒ"“°¢76W'B‚öâæ—FW"‚’æç’‡ÆÇÂÂç7F'G5÷v—F‚‚"&VfÆW‚"’’Â'¶öã¢3÷Ò"“°¢òòöfc¢6ÆVW26÷VçFVBÆÂF†R6ÖR&Ræ÷B6–BÀ¢7&FS£§&VfÆWƒ£§FW7F–æs£§6ÆWBƒ5ó“°¢6V6öæB‚f×WBÖWFW"Â‡væBÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢ÆWBöfbÒFW‡G2‚g7FC£¦ÖVÓ£§F¶R‚f×WB¦Æ–æW2æÆö6²‚’çVçw&‚’’“°¢g&öÕ÷F†Uög&ÖUöÆ–æR‚föfb“°¢76W'B‚öfbæ—FW"‚’æç’‡ÆÇÂÂæ6öçF–ç2‚%&VfÆW‚"’’Â'¶öfc¢3÷Ò"“°¢òòæ÷"öæ6R—B—2öâv–ã¢F†W’&Ræ÷BöbF†RF–ÖR6–æ6P¢òòF†RÆ7BÆ–æRà¢ÆWBööâÒ7&FS£§&VfÆWƒ£§FW7F–æs£¤öã£¦æWr‚“°¢6V6öæB‚f×WBÖWFW"Â‡væBÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢Ò“°¢ÆWBÆ–æW2ÒFW‡G2‚fÆ–æW2æÆö6²‚’çVçw&‚’“°¢ÆWB6÷VçFVBÒÆ–æR‚fÆ–æW2Â%&VfÆW‚6–æ6RF†RÆ7BÆ–æS¢"“°¢76W'B€¢6÷VçFVBæ6öçF–ç2‚#6ÆVW2&Vf÷&RvÖRF–6²Âã×2öâfW&vRÂF†RÆöævW7Bã×3²"’À¢'¶6÷VçFVGÒ ¢“°¢76W'B€¢Æ–æW2æ—FW"‚’æç’‡ÆÇÂÂç7F'G5÷v—F‚‚"&VfÆW‚"’’À¢'¶Æ–æW3¢3÷Ò ¢“°¢Ð ¢5·FW7EÐ¢fâF†Uö6&EöÖVÖ÷'•öÆ–æU÷6—5÷W6UöæEö'VFvWEö–åöÖVv'—FW2‚’°¢ÆWBÖ"ÒÆã¢ScGÂâÃÂ#°¢76W'EöW€¢6&EöÖVÖ÷'•öÆ–æR…µ¶Ö"ƒó3’ÂÖ"ƒ•ó"’ÂÂ%ÒÂ¶Ö"ƒUó’ÂÖ"ƒ3"’Â2ÂEÕÒ’À¢"6&BÖVÖ÷'’ÂF†R7—7FVÒw26÷VçC¢F†R6&Bw2÷vâ–âW6R“"Ô"öb'VFvWBöb3Ô"ÂF†R2w2À¢6†&VBv—F‚F†R6&B–âW6R3"Ô"öbSÔ" ¢“°¢Ð ¢5·FW7EÐ¢fâF†UöÖVÖ÷'•öÆ–æUöVæG5÷v—F…÷F†U÷&ö6W75ö6öÖÖ—E÷F†Vå÷F†U÷7—7FVÕö6öÖÖ—B‚’°¢ÆWBÖ"ÒÆã¢ScGÂâÃÂ#°¢76W'EöW€¢6öÖÖ—Eöf–VÆG2†Ö"ƒeóCB’Â6öÖR‚†Ö"ƒ#óS’ÂÖ"ƒ#eóc’’’’’À¢#²&ö6W726öÖÖ—BcCBÔ#²7—7FVÒ6öÖÖ—B#Söb#cc’Ô" ¢“°¢76W'EöW†6öÖÖ—Eöf–VÆG2†Ö"ƒeóCB’ÂæöæR’Â#²&ö6W726öÖÖ—BcCBÔ#²7—7FVÒ6öÖÖ—BVæ¶æ÷vâ"“°¢Ð ¢5·FW7EÐ¢fâF†U÷&ö6W75öæE÷7—7FVÕö6öÖÖ—Eö&U÷&VB‚’°¢76W'B‡&—fFUö'—FW2‚’â“°¢ÆWB‡W6VBÂÆ–Ö—B’Ò7—7FVÕö6öÖÖ—B‚’æW‡V7B‚'F†R7—7FVÒw26öÖÖ—B"“°¢76W'B‡W6VBâbbW6VBÃÒÆ–Ö—BÂ'·W6VGÒöb¶Æ–Ö—GÒ"“°¢Ð ¢5·FW7EÐ¢5¶–væ÷&RÒ'&WV—&W2C4C"FFW"%Ð¢fâF†Uö6&EöÖVÖ÷'•öÆ–æUöföÆÆ÷w5÷F†Uög&ÖUöÆ–æUöEö–æfò‚’°¢ÆWB÷6W&–ÂÒ6W&–Â‚“°¢†÷7B‚’æW‡V7B‚&C4C"FWf–6R"“°¢ÆWBÆ–æW2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢G&6–æs£§7V'67&–&W#£§v—F…öFVfVÇB„Æ–æW2†Æ–æW2æ6ÆöæR‚’ÂG&6–æs£¤ÆWfVÃ£¤”ädò’ÂÇÂ°¢ÆWB×WBÖWFW"ÒÖWFW#£¦æWr‚“°¢6V6öæB‚f×WBÖWFW"Âv–æF÷r‚’ÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢Ò“°¢ÆWBÆ–æW2ÒFW‡G5öB‚fÆ–æW2æÆö6²‚’çVçw&‚’ÂG&6–æs£¤ÆWfVÃ£¤”ädò“°¢ÆWBÖVÖ÷'’Òfg&öÕ÷F†Uög&ÖUöÆ–æR‚fÆ–æW2•³Ó°¢ÆWB7F'BÒ"6&BÖVÖ÷'’ÂF†R7—7FVÒw26÷VçC¢F†R6&Bw2÷vâ–âW6R#°¢76W'B€¢ÖVÖ÷'’ç7F'G5÷v—F‚‡7F'B’bbÖVÖ÷'’æ6öçF–ç2‚"Ô"öb'VFvWBöb"’À¢'¶Æ–æW3¢3÷Ò ¢“°¢Ð ¢5·FW7EÐ¢fâ6÷VçFW'5÷F¶Våö'•öÆövvVEöÆ–æW5ö&U÷W%ög&ÖU÷6–æ6U÷F†UöÆ7EöÆ–æR‚’°¢ÆöæR€¢&6÷VçFW'5÷F¶Våö'•öÆövvVEöÆ–æW5ö&U÷W%ög&ÖU÷6–æ6U÷F†UöÆ7EöÆ–æR"À¢6÷VçFW'5÷F¶Våö'•öÆövvVEöÆ–æW5ö&öG’À¢“°¢Ð ¢fâ6÷VçFW'5÷F¶Våö'•öÆövvVEöÆ–æW5ö&öG’‚’°¢ÆWB÷6W&–ÂÒ6W&–Â‚“°¢ÆWBÆ–æW2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢G&6–æs£§7V'67&–&W#£§v—F…öFVfVÇB„Æ–æW2†Æ–æW2æ6ÆöæR‚’ÂG&6–æs£¤ÆWfVÃ£¤DT%Tr’ÂÇÂ°¢ÆWB‡væBÒv–æF÷r‚“°¢ÆWB×WBÖWFW"ÒÖWFW#£¦æWr‚“°¢òòCöbV6‚÷fW"F†RCg&ÖW2öbGvò6V6öæG2ÂF†Rf—'7@¢òòöbv†–6‚Æöw2æòÆ–æRà¢f÷"ò–ââãC°¢7&FS£¦ÆÆö6F÷'3£§6¶—VB‚“°¢7&FS£¦ÖFS£¦B‚'&ö&R"Â“°¢Ð¢7&FS£§6†F÷s£¥4ÔÄÅ³ÒæfWF6…öFBƒCÂ÷&FW&–æs£¥&VÆ†VB“°¢7&FS£§6†F÷s£¥4ÔÄÅ³%ÒæfWF6…öFBƒƒÂ÷&FW&–æs£¥&VÆ†VB“°¢f÷"†’Ââ’–â³CÂƒÂ#ÂcÒæ–çFõö—FW"‚’æVçVÖW&FR‚’°¢7&FS£§6†F÷s£¤ÔU$tUõ4UEDÄU5¶•ÒæfWF6…öFB†âÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢f÷"†’Ââ’–â³CÂƒÂ#ÂcÂ#Òæ–çFõö—FW"‚’æVçVÖW&FR‚’°¢7&FS£¦G&s£¤„Tõ55õt…•¶•ÒæfWF6…öFB†âÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢f÷"†’Ââ’–â³CÂƒÒæ–çFõö—FW"‚’æVçVÖW&FR‚’°¢7&FS£¦FW67&—F÷#£¦†÷7C£¤e$TTEõ4ÄõE5¶•ÒæfWF6…öFB†âÂ÷&FW&–æs£¥&VÆ†VB“°¢Ð¢6V6öæB‚f×WBÖWFW"Â‡væBÂ3ÂGW&F–öã£¥¤U$ò“°¢Æ–æW2æÆö6²‚’çVçw&‚’æ6ÆV"‚“°¢òòF¶VâWfW'’6V6öæC¢#76W2÷fW"F†Rg&ÖW2öbF†RÆ7Bà¢4$Eõ54U5³ÒæfWF6…öFBƒ#Â÷&FW&–æs£¥&VÆ†VB“°¢6V6öæB‚f×WBÖWFW"Â‡væBÂÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢ÆWBf—'7BÒFW‡G2‚g7FC£¦ÖVÓ£§F¶R‚f×WB¦Æ–æW2æÆö6²‚’çVçw&‚’’“°¢f÷"‡&Vf—‚ÂvçB’–â°¢‚&6öÖÖæBÆÆö6F÷'2g&ÖS¢"Â&†VÆBæ÷F†–ærã"’À¢‚&†÷7Bö&¦V7G2ÖFRg&ÖS¢ã"Â'&ö&RB†÷7Bç'2"’À¢€¢'6ÖÆÂF—FÆR'VffW'2r6÷–W2"À¢'W"g&ÖS¢6¶VBf÷"–âF†R6&Bw2ÖVÖ÷'’Â#–âF†R2w2"À¢’À¢€¢'6ÖÆÂF—FÆR'VffW'2r6÷–W2"À¢&æ÷Bw&—FR×vF6†VBãÂF†R¦÷W&æÂ6÷VÆBæ÷B6’"ãÂæò6æ6†÷B2ã"À¢’À¢€¢'6ÖÆÂF—FÆR'VffW'2r6÷–W2"À¢&6÷–W2–âF†R6&Bw2ÖVÖ÷'’Bã"À¢’À¢€¢&'VffW"f–Ww2–6¶VB'’–æFW‚ÂÆöö¶VBB"À¢#¢w&—GFVâÂ#v†÷6R"À¢’À¢€¢&'VffW"f–Ww2–6¶VB'’–æFW‚ÂÆöö¶VBB"À¢#3v†÷6RÖVÖ÷'’w2†÷7B6÷–W26†ævVBÂC–â72"À¢’À¢€¢&'VffW"f–Ww2–6¶VB'’–æFW‚ÂÆöö¶VBB"À¢'F†RF—FÆRg&VVBW"g&ÖS¢Â#öbF†VÒ"À¢’À¢€¢&÷W"76W2÷fW"6÷–W2–âF†R6&Bw2ÖVÖ÷'’W"g&ÖS¢"À¢""†6‚76W2"À¢’À¢Ò°¢ÆWBÂÒÆ–æR‚ff—'7BÂ&Vf—‚“°¢76W'B†Âæ6öçF–ç2‡vçB’Â'·vçC£÷Òæ÷B–â¶ÇÒ"“°¢Ð¢òòF†RæW‡BÆ–æR6÷VçG2F†Rg&ÖW26–æ6RF†—2öæRÂæ÷BÆÂà¢f÷"ò–ââãS°¢7&FS£¦ÆÆö6F÷'3£§6¶—VB‚“°¢Ð¢6V6öæB‚f×WBÖWFW"Â‡væBÂRÂGW&F–öã£¦g&öÕ÷6V72ƒR’“°¢Ò“°¢ÆWBÆ–æW2ÒFW‡G2‚fÆ–æW2æÆö6²‚’çVçw&‚’“°¢ÆWBÆÆö6F÷'2ÒÆ–æR‚fÆ–æW2Â&6öÖÖæBÆÆö6F÷'2g&ÖS¢"“°¢76W'B†ÆÆö6F÷'2æ6öçF–ç2‚&†VÆBæ÷F†–ærã"’Â'¶ÆÆö6F÷'7Ò"“°¢Ð§Ð ¢òòò6ö×WFW2F†R7vÖ6†–â&6²'VffW"w2VæBÖöb×&W6VçBG&ç6—F–öç2&÷Væ@¢òòò÷fW&Æ“£§&V6÷&F¢‡Fõö÷fW&Æ’ÂFõ÷&W6VçB–Âv†W&RFõö÷fW&Æ–Ö÷fW0¢òòò&6¶–çFò4õ•ôDU5FöæÇ’v†Vâ÷fW&Æ•÷6†÷væ—2G'VRÂæ@¢òòòFõ÷&W6VçF&WGW&ç2&6¶Fò$U4TåFg&öÒ4õ•ôDU5F‡v†VâF†P¢òòò÷fW&Æ’&â’÷"F—&V7FÇ’g&öÒ7FFV†÷F†W'v—6R’à¦fâ&W6VçEö&6µöVæE÷G&ç6—F–öç2€¢7FFS¢C4C%õ$U4õU$4Uõ5DDU2À¢÷fW&Æ•÷6†÷vã¢&ööÂÀ¢’Óâ€¢÷F–öãÂ„C4C%õ$U4õU$4Uõ5DDU2ÂC4C%õ$U4õU$4Uõ5DDU2“âÀ¢÷F–öãÂ„C4C%õ$U4õU$4Uõ5DDU2ÂC4C%õ$U4õU$4Uõ5DDU2“âÀ¢’°¢–b÷fW&Æ•÷6†÷vâ°¢ÆWBFõö÷fW&Æ’Ð¢‡7FFRÒC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5B’çF†Vå÷6öÖR‚‡7FFRÂC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5B’“°¢òò÷fW&Æ“£§&V6÷&FW‡V7G2&6¶–â4õ•ôDU5FæBÆVfW2—BF†W&Rà¢ÆWBFõ÷&W6VçBÒ6öÖR‚„C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÂC4C%õ$U4õU$4Uõ5DDUõ$U4TåB’“°¢‡Fõö÷fW&Æ’ÂFõ÷&W6VçB¢ÒVÇ6R°¢ÆWBFõ÷&W6VçBÐ¢‡7FFRÒC4C%õ$U4õU$4Uõ5DDUõ$U4TåB’çF†Vå÷6öÖR‚‡7FFRÂC4C%õ$U4õU$4Uõ5DDUõ$U4TåB’“°¢„æöæRÂFõ÷&W6VçB¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöB&W6VçEö&6µ÷G&ç6—F–öç5÷FW7G2°¢W6R7WW#£¢£° ¢fâ÷7Eög&ÖUö&6µ÷7FFR‡v†öÆS¢&ööÂÂG&vã¢&ööÂÂ6GW&S¢&ööÂ’ÓâC4C%õ$U4õU$4Uõ5DDU2°¢ÆWB×WB7FFRÒC4C%õ$U4õU$4Uõ5DDUõ$U4TåC°¢–bv†öÆR°¢7FFRÒC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5C°¢Ð¢–bG&vâ°¢7FFRÒC4C%õ$U4õU$4Uõ5DDUõ$TäDU%õD$tUC°¢Ð¢–b6GW&RbbG&vâ°¢7FFRÒC4C%õ$U4õU$4Uõ5DDUô4õ•õ4õU$4S°¢Ð¢7FFP¢Ð ¢5·FW7EÐ¢fâ6¶—5ö6÷•öFW7Eö&÷Væ6U÷v†Våö÷fW&Æ•ö—5ö†–FFVâ‚’°¢f÷"v†öÆR–â¶fÇ6RÂG'VUÒ°¢f÷"G&vâ–â¶fÇ6RÂG'VUÒ°¢f÷"6GW&R–â¶fÇ6RÂG'VUÒ°¢ÆWB7FFRÒ÷7Eög&ÖUö&6µ÷7FFR‡v†öÆRÂG&vâÂ6GW&R“° ¢ÆWB†–FFVâÒ&W6VçEö&6µöVæE÷G&ç6—F–öç2‡7FFRÂfÇ6R“°¢76W'EöW††–FFVâãÂæöæRÂ'v†öÆS×·v†öÆWÒG&vã×¶G&vçÒ6GW&S×¶6GW&WÒ"“°¢ÖF6‚‡v†öÆRÂG&vâÂ6GW&R’°¢…òÂG'VRÂG'VR’Óâ°¢76W'EöW††–FFVâãÂ6öÖR‚„C4C%õ$U4õU$4Uõ5DDUô4õ•õ4õU$4RÂC4C%õ$U4õU$4Uõ5DDUõ$U4TåB’’“°¢Ð¢…òÂG'VRÂfÇ6R’Óâ°¢76W'EöW††–FFVâãÂ6öÖR‚„C4C%õ$U4õU$4Uõ5DDUõ$TäDU%õD$tUBÂC4C%õ$U4õU$4Uõ5DDUõ$U4TåB’’“°¢Ð¢‡G'VRÂfÇ6RÂò’Óâ°¢76W'EöW††–FFVâãÂ6öÖR‚„C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÂC4C%õ$U4õU$4Uõ5DDUõ$U4TåB’’“°¢Ð¢†fÇ6RÂfÇ6RÂò’Óâ°¢76W'EöW††–FFVâãÂæöæR“°¢Ð¢Ð ¢ÆWB6†÷vâÒ&W6VçEö&6µöVæE÷G&ç6—F–öç2‡7FFRÂG'VR“°¢ÖF6‚‡v†öÆRÂG&vâÂ6GW&R’°¢‡G'VRÂfÇ6RÂò’Óâ76W'EöW‡6†÷vâãÂæöæR’À¢òÓâ76W'EöW‡6†÷vâãÂ6öÖR‚‡7FFRÂC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5B’’’À¢Ð¢76W'EöW‡6†÷vâãÂ6öÖR‚„C4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5BÂC4C%õ$U4õU$4Uõ5DDUõ$U4TåB’’“°¢Ð¢Ð¢Ð¢Ð ¢5·FW7EÐ¢fâ&W6VçE÷F÷V6…ö÷&FW'5ö6ö×WFU÷w&—FW5÷Fõ÷&W6VçFVE÷FW‡GW&W2‚’°¢ÆWB×WB&W6VçBÒF÷V6‚²g&öÓ¢BÂâåF÷V6ƒ£¦FVfVÇB‚’Ó°¢&W6VçBçFW‡GW&W2æ–ç6W'BƒƒÂFW…W6R²w&—FS¢fÇ6RÂ'&6¶WC¢G'VRÒ“°¢&W6VçBçFW‡GW&W2æ–ç6W'Bƒƒ#ÂFW…W6R²w&—FS¢fÇ6RÂ'&6¶WC¢G'VRÒ“° ¢ÆWB×WB6ö×WFU÷w&—FW5÷6†÷vâÒF÷V6ƒ£¦FVfVÇB‚“°¢6ö×WFU÷w&—FW5÷6†÷vâçFW‡GW&W2æ–ç6W'BƒƒÂFW…W6R²w&—FS¢G'VRÂ'&6¶WC¢fÇ6RÒ“°¢ÆWB6†&VBÒÖVWB‚g&W6VçBÂf6ö×WFU÷w&—FW5÷6†÷vâ“°¢76W'B‡6†&VBæ÷&FW"“°¢76W'B‡6†&VBçFW‡GW&W2“° ¢ÆWB×WB6ö×WFU÷w&—FW5ö÷F†W"ÒF÷V6ƒ£¦FVfVÇB‚“°¢6ö×WFU÷w&—FW5ö÷F†W"çFW‡GW&W2æ–ç6W'Bƒƒ3ÂFW…W6R²w&—FS¢G'VRÂ'&6¶WC¢fÇ6RÒ“°¢ÆWBF—6¦ö–çBÒÖVWB‚g&W6VçBÂf6ö×WFU÷w&—FW5ö÷F†W"“°¢76W'B‚F—6¦ö–çBæ÷&FW"“°¢76W'B‚F—6¦ö–çBçFW‡GW&W2“°¢Ð§Ð ¦fâG'•öVçFW%÷7vVW†fÆs¢g7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÂ’Óâ÷F–öãÅ7vVWwV&CÂuóãâ°¢–bfÆrç7v‡G'VRÂ÷&FW&–æs£¤7V—&R’°¢æöæP¢ÒVÇ6R°¢6öÖR…7vVWwV&B†fÆr’¢Ð§Ð §7G'V7B7vVWwV&CÂvâ‚bv7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÂ“° ¦–×ÂG&÷f÷"7vVWwV&CÂuóâ°¢fâG&÷‚f×WB6VÆb’°¢6VÆbãç7F÷&R†fÇ6RÂ÷&FW&–æs£¥&VÆV6R“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöBW†V7WFUö÷vå÷&WF—&VÖVçE÷FW7G2°¢W6R7FC£¦6öÆÆV7F–öç3£¤%G&VU6WC°¢W6R7FC£§7–æ3£¦FöÖ–3£§´FöÖ–4&ööÂÂFöÖ–5W6—¦RÂ÷&FW&–æwÓ°¢W6R7FC£§7–æ3£§´&2Â&'&–W"Â×WFW‡Ó°¢W6R7FC£§F–ÖS£§´GW&F–öâÂ–ç7FçGÓ° ¢W6R7WW#£¢£° ¢7FF–2Äô4³¢×WFWƒÂ‚“âÒ×WFWƒ£¦æWr‚‚’“° ¢7G'V7B7FFTwV&B°¢öÆö6³¢7FC£§7–æ3£¤×WFW„wV&CÂw7FF–2Â‚“âÀ¢7F'FVC¢ScBÀ¢f–æ—6†VC¢ScBÀ¢&Vv—7FW&–æs¢ScBÀ¢&WF—&VEö6öçF–wV÷W3¢ScBÀ¢Ð ¢–×Â7FFTwV&B°¢fâ6ÆV%÷F‡&VEö†öö·2‚’°¢TåDU%õ5T$Ô•EôuT$Eô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢ÆWBòÒ6Æ÷BçF¶R‚“°¢Ò“°¢$UD•$UôTåE%•ô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢ÆWBòÒ6Æ÷BçF¶R‚“°¢Ò“°¢$UD•$UôeDU%õ¤U$õõ$Tuô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢ÆWBòÒ6Æ÷BçF¶R‚“°¢Ò“°¢Ð ¢fâVçFW"‡7F'FVC¢ScBÂf–æ—6†VC¢ScB’Óâ6VÆb°¢ÆWBÆö6²ÒÄô4²æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢6VÆc£¦6ÆV%÷F‡&VEö†öö·2‚“°¢ÆWB&We÷7F'FVBÒ5D%DTBç7v‡7F'FVBÂ÷&FW&–æs£¥6W77B“°¢ÆWB&Weöf–æ—6†VBÒd”ä•4„TBç7v†f–æ—6†VBÂ÷&FW&–æs£¥6W77B“°¢ÆWB&We÷&Vv—7FW&–ærÒ$Tt•5DU$”ärç7vƒÂ÷&FW&–æs£¥6W77B“°¢ÆWB&WF—&VEö6öçF–wV÷W2Ò°¢ÆWB×WBv–âÒ5T$Ô•Eõt”äDõræÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWB&WbÒv–âç&WF—&VEö6öçF–wV÷W3°¢v–âç&WF—&VEö6öçF–wV÷W2Ò°¢v–âç&WF—&VEö÷WEööeö÷&FW"æ6ÆV"‚“°¢v–âæ7F—fRæ6ÆV"‚“°¢v–âçVæF–æu÷&WF—&VBæ6ÆV"‚“°¢v–âçVæF–æu÷&VÆV6Ræ6ÆV"‚“°¢&W`¢Ó°¢°¢ÆWB×WB&WF—&VBÒ$UD•$TBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWB×WB&VÆV6RÒ$UD•$TEõ$TÄT4RæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢&WF—&VBæ6ÆV"‚“°¢&VÆV6Ræ6ÆV"‚“°¢$UD•$TEõTUTTBç7F÷&RƒÂ÷&FW&–æs£¥6W77B“°¢Ð¢6VÆb°¢öÆö6³¢Æö6²À¢7F'FVC¢&We÷7F'FVBÀ¢f–æ—6†VC¢&Weöf–æ—6†VBÀ¢&Vv—7FW&–æs¢&We÷&Vv—7FW&–ærÀ¢&WF—&VEö6öçF–wV÷W2À¢Ð¢Ð¢Ð ¢–×ÂG&÷f÷"7FFTwV&B°¢fâG&÷‚f×WB6VÆb’°¢6VÆc£¦6ÆV%÷F‡&VEö†öö·2‚“°¢°¢ÆWB×WB&WF—&VBÒ$UD•$TBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWB×WB&VÆV6RÒ$UD•$TEõ$TÄT4RæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢&WF—&VBæ6ÆV"‚“°¢&VÆV6Ræ6ÆV"‚“°¢$UD•$TEõTUTTBç7F÷&RƒÂ÷&FW&–æs£¥6W77B“°¢Ð¢°¢ÆWB×WBv–âÒ5T$Ô•Eõt”äDõræÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢v–âæ7F—fRæ6ÆV"‚“°¢v–âç&WF—&VEö÷WEööeö÷&FW"æ6ÆV"‚“°¢v–âçVæF–æu÷&WF—&VBæ6ÆV"‚“°¢v–âçVæF–æu÷&VÆV6Ræ6ÆV"‚“°¢v–âç&WF—&VEö6öçF–wV÷W2Ò6VÆbç&WF—&VEö6öçF–wV÷W3°¢Ð¢$Tt•5DU$”ärç7F÷&R‡6VÆbç&Vv—7FW&–ærÂ÷&FW&–æs£¥6W77B“°¢5D%DTBç7F÷&R‡6VÆbç7F'FVBÂ÷&FW&–æs£¥6W77B“°¢d”ä•4„TBç7F÷&R‡6VÆbæf–æ—6†VBÂ÷&FW&–æs£¥6W77B“°¢Ð¢Ð ¢7G'V7BfÆtöäG&÷„&3ÄFöÖ–4&ööÃâ“°¢–×ÂG&÷f÷"fÆtöäG&÷°¢fâG&÷‚f×WB6VÆb’°¢6VÆbãç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð¢Ð ¢fâv—Eöf÷%öfÆr†fÆs¢dFöÖ–4&ööÂ’Óâ&ööÂ°¢ÆWBFVFÆ–æRÒ–ç7FçC£¦æ÷r‚’²GW&F–öã£¦g&öÕ÷6V72ƒ"“°¢v†–ÆRfÆræÆöB„÷&FW&–æs£¥6W77B’°¢–b–ç7FçC£¦æ÷r‚’ãÒFVFÆ–æR°¢&WGW&âfÇ6S°¢Ð¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢G'VP¢Ð ¢5·FW7EÐ¢fâW†V7WFUö÷våö7F—fUöwV&EöFVfW'5÷&WF—&U÷VçF–Å÷7V&Ö—76–öåöf–æ—6†W2‚’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"ƒÂ“° ¢òò–FÆS¢–ÖÖVF–FRG&÷v†Vâæò7V&Ö—BöW†V7WFUö÷vâ—27F—fRæB5D%DTBÃÒd”ä•4„TBà¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢ÆWB–FÆRÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢&WF—&R„fÆtöäG&÷†–FÆRæ6ÆöæR‚’’“°¢76W'B†–FÆRæÆöB„÷&FW&–æs£¥6W77B’“° ¢òò6–×VÆFRW†V7WFUö÷væ7F—fR&Vf÷&R5D%DTFGfæ6W2†7F'FVBÓÒf–æ—6†VBÓÒ’à¢ÆWB&WF—&VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB&WF—&VE÷&VÆV6RÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“° ¢&WF—&R„fÆtöäG&÷‡&WF—&VBæ6ÆöæR‚’’“°¢&WF—&U÷&VÆV6RƒcBÂfÆtöäG&÷‡&WF—&VE÷&VÆV6Ræ6ÆöæR‚’’“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“° ¢òòGfæ6–ær5D%DTFFòG&–ç2VæF–ær—FV×2æB7F×2F†VÒà¢76W'EöW†wV&BæGfæ6U÷7F'FVB‚’Â“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“° ¢òò'W'’ƒ–×W7B¶VW—FV×27F×VBf÷"7V&Ö—76–öâ²'W'’ƒ–G&÷2F†VÒà¢'W'’ƒ“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“° ¢d”ä•4„TBç7F÷&RƒÂ÷&FW&–æs£¥6W77B“°¢'W'’ƒ“°¢76W'B‡&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‡v—Eöf÷%öfÆr‚g&WF—&VE÷&VÆV6R’“° ¢òòVçv–æB–ç6–FRwV&FVB66÷R&VÆV6W2VæF–ær—FV×2v—F†÷WB7G&æF–ærv†Vâ–FÆRà¢ÆWBVçv÷VæBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBæ–6¶VBÒ7FC£§æ–3£¦6F6…÷Vçv–æB‡7FC£§æ–3£¤76W'EVçv–æE6fR‡ÇÂ°¢ÆWBöwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢&WF—&R„fÆtöäG&÷‡Vçv÷VæBæ6ÆöæR‚’’“°¢æ–2‚'6–×VÆFVBVçv–æB&Vf÷&R5D%DTB"“°¢Ò’“°¢76W'B‡æ–6¶VBæ—5öW'"‚’“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢76W'B‡Vçv÷VæBæÆöB„÷&FW&–æs£¥6W77B’“°¢Ð ¢5·FW7EÐ¢fâW†V7WFUö÷våö7F—fUöwV&Eö6öæ7W'&VçE÷&WF—&Uö–å÷&U÷7F'FVE÷v–æF÷r‚’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"ƒ#Â#“°¢ÆWBVçFW&VE÷v–æF÷rÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&WF—&VE÷VWVVBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&WF—&VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB&WF—&VE÷&VÆV6RÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢ÆWB7V&Ö—GFW"Ò°¢ÆWBVçFW&VE÷v–æF÷rÒ&3£¦6ÆöæR‚fVçFW&VE÷v–æF÷r“°¢ÆWB&WF—&VE÷VWVVBÒ&3£¦6ÆöæR‚g&WF—&VE÷VWVVB“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢VçFW&VE÷v–æF÷rçv—B‚“°¢&WF—&VE÷VWVVBçv—B‚“°¢76W'EöW†wV&BæGfæ6U÷7F'FVB‚’Â#“°¢Ò¢Ó° ¢VçFW&VE÷v–æF÷rçv—B‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢&WF—&R„fÆtöäG&÷‡&WF—&VBæ6ÆöæR‚’’“°¢&WF—&U÷&VÆV6Rƒ#‚ÂfÆtöäG&÷‡&WF—&VE÷&VÆV6Ræ6ÆöæR‚’’“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“°¢&WF—&VE÷VWVVBçv—B‚“°¢7V&Ö—GFW"æ¦ö–â‚’çVçw&‚“° ¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢76W'EöW…5D%DTBæÆöB„÷&FW&–æs£¥6W77B’Â#“° ¢'W'’ƒ#“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“° ¢d”ä•4„TBç7F÷&Rƒ#Â÷&FW&–æs£¥6W77B“°¢'W'’ƒ#“°¢76W'B‡&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‡v—Eöf÷%öfÆr‚g&WF—&VE÷&VÆV6R’“°¢Ð ¢5·FW7EÐ¢fâW†V7WFUö÷våö7F—fUöwV&Eö6÷fW'5ö×VÇF—ÆUö6öæ7W'&VçE÷7V&Ö—GFW'5öæEö&&v–ær‚’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"ƒ3Â3“°¢ÆWB&÷F…öVçFW&VBÒ&3£¦æWr„&'&–W#£¦æWrƒ2’“°¢ÆWB&VÆV6U÷CÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&VÆV6U÷C"Ò&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&WF—&VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB&WF—&VE÷&VÆV6RÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢ÆWBCÒ°¢ÆWB&÷F…öVçFW&VBÒ&3£¦6ÆöæR‚f&÷F…öVçFW&VB“°¢ÆWB&VÆV6U÷CÒ&3£¦6ÆöæR‚g&VÆV6U÷C“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBsÒVçFW%÷7V&Ö—EöwV&B‚“°¢&÷F…öVçFW&VBçv—B‚“°¢&VÆV6U÷Cçv—B‚“°¢76W'EöW†sæGfæ6U÷7F'FVB‚’Â3"“°¢Ò¢Ó°¢ÆWBC"Ò°¢ÆWB&÷F…öVçFW&VBÒ&3£¦6ÆöæR‚f&÷F…öVçFW&VB“°¢ÆWB&VÆV6U÷C"Ò&3£¦6ÆöæR‚g&VÆV6U÷C"“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBs"ÒVçFW%÷7V&Ö—EöwV&B‚“°¢&÷F…öVçFW&VBçv—B‚“°¢&VÆV6U÷C"çv—B‚“°¢76W'EöW†s"æGfæ6U÷7F'FVB‚’Â32“°¢Ò¢Ó° ¢&÷F…öVçFW&VBçv—B‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â"“°¢&WF—&R„fÆtöäG&÷‡&WF—&VBæ6ÆöæR‚’’“°¢&WF—&U÷&VÆV6Rƒ#‚ÂfÆtöäG&÷‡&WF—&VE÷&VÆV6Ræ6ÆöæR‚’’“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“° ¢òòF†—&B7V&Ö—GFW"VçFW'2eDU"&WF—&RæB&&vW2†VBFò6Æ–Ò7V&Ö—76–öâ3f—'7Bà¢ÆWB&&vW"ÒVçFW%÷7V&Ö—EöwV&B‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â2“°¢76W'EöW†&&vW"æGfæ6U÷7F'FVB‚’Â3“°¢d”ä•4„TBç7F÷&Rƒ3Â÷&FW&–æs£¥6W77B“°¢'W'’ƒ3“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“° ¢òòCGfæ6W2Fò3"v†–ÆRC"—27F–ÆÂ&RÕ5D%DTC²ö&¦V7G2&VÖ–â&÷FV7FVBF‡&÷Vv‚3"à¢&VÆV6U÷Cçv—B‚“°¢Cæ¦ö–â‚’çVçw&‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢d”ä•4„TBç7F÷&Rƒ3"Â÷&FW&–æs£¥6W77B“°¢'W'’ƒ3"“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“° ¢òòC"f–æÆÇ’6Æ–×233²VæF–ær—FV×27F×B32æB7W'f—fRVçF–Â326ö×ÆWFW2à¢&VÆV6U÷C"çv—B‚“°¢C"æ¦ö–â‚’çVçw&‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢76W'EöW…5D%DTBæÆöB„÷&FW&–æs£¥6W77B’Â32“°¢'W'’ƒ3"“°¢76W'B‚&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‚&WF—&VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“° ¢d”ä•4„TBç7F÷&Rƒ32Â÷&FW&–æs£¥6W77B“°¢'W'’ƒ32“°¢76W'B‡&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‡v—Eöf÷%öfÆr‚g&WF—&VE÷&VÆV6R’“°¢Ð ¢5·FW7EÐ¢fâW†V7WFUö÷vå÷&WF—&U÷7–æ6‡&öæ—¦W5÷v—F…öÖ–E÷&Vv—7G&F–öåöwV&EöVçG'’‚’°¢fâ6†V6µöÖ–E÷&Vv—7G&F–öå÷v–æF÷r€¢&6S¢ScBÀ¢7FvS¢wV&D†ööµ7FvRÀ¢Fõ÷&WF—&S¢–×Âfäöæ6R„fÆtöäG&÷’À¢’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"†&6RÂ&6R“°¢ÆWBwV&E÷W6VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&WF—&UöVçFW&VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWBwV&E÷&VG’Ò&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&Vf÷&UöGfæ6RÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWBG&÷VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢ÆWB7V&Ö—GFW"Ò°¢ÆWBwV&E÷W6VBÒ&3£¦6ÆöæR‚fwV&E÷W6VB“°¢ÆWB&WF—&UöVçFW&VBÒ&3£¦6ÆöæR‚g&WF—&UöVçFW&VB“°¢ÆWBwV&E÷&VG’Ò&3£¦6ÆöæR‚fwV&E÷&VG’“°¢ÆWB&Vf÷&UöGfæ6RÒ&3£¦6ÆöæR‚f&Vf÷&UöGfæ6R“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢TåDU%õ5T$Ô•EôuT$Eô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢6Æ÷Bç6WB…6öÖR‚€¢7FvRÀ¢&÷ƒ£¦æWr†Ö÷fRÇÂ°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢–b7FvRÓÒwV&D†ööµ7FvS£¤&Vf÷&TÆö6²°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢Ð¢wV&E÷W6VBçv—B‚“°¢&WF—&UöVçFW&VBçv—B‚“°¢f÷"ò–ââãcB°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢Ò’À¢’’“°¢Ò“°¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢wV&E÷&VG’çv—B‚“°¢&Vf÷&UöGfæ6Rçv—B‚“°¢76W'EöW†wV&BæGfæ6U÷7F'FVB‚’Â&6R²“°¢Ò¢Ó° ¢wV&E÷W6VBçv—B‚“°¢76W'B‡G'•öVçFW%ö–FÆU÷&WF—&UövFR‚’æ—5öæöæR‚’“°¢$UD•$UôTåE%•ô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢6Æ÷Bç6WB…6öÖR„&÷ƒ£¦æWr†Ö÷fRÇÂ°¢76W'B‡G'•öVçFW%ö–FÆU÷&WF—&UövFR‚’æ—5öæöæR‚’“°¢&WF—&UöVçFW&VBçv—B‚“°¢Ò’’“°¢Ò“° ¢Fõ÷&WF—&R„fÆtöäG&÷„&3£¦6ÆöæR‚fG&÷VB’’“°¢76W'B‚G&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢wV&E÷&VG’çv—B‚“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“° ¢&Vf÷&UöGfæ6Rçv—B‚“°¢7V&Ö—GFW"æ¦ö–â‚’çVçw&‚“° ¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢76W'EöW…5D%DTBæÆöB„÷&FW&–æs£¥6W77B’Â&6R²“°¢'W'’†&6R“°¢76W'B‚G&÷VBæÆöB„÷&FW&–æs£¥6W77B’“° ¢d”ä•4„TBç7F÷&R†&6R²Â÷&FW&–æs£¥6W77B“°¢'W'’†&6R²“°¢76W'B‡v—Eöf÷%öfÆr‚fG&÷VB’“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð ¢f÷"†’Â7FvR’–â°¢wV&D†ööµ7FvS£¤&Vf÷&TÆö6²À¢wV&D†ööµ7FvS£¤gFW$Æö6²À¢wV&D†ööµ7FvS£¤gFW$7F—fUW6‚À¢Ð¢æ–çFõö—FW"‚¢æVçVÖW&FR‚¢°¢ÆWB&6RÒC²†’2ScB’¢#°¢6†V6µöÖ–E÷&Vv—7G&F–öå÷v–æF÷r†&6RÂ7FvRÂ&WF—&R“°¢6†V6µöÖ–E÷&Vv—7G&F–öå÷v–æF÷r†&6R²Â7FvRÂÆ—FV×Â&WF—&U÷&VÆV6Rƒ#‚Â—FVÒ’“°¢Ð¢Ð ¢5·FW7EÐ¢fâ–FÆUöf7E÷F…ö—5övVçV–æVÇ•öÆö6µög&VU÷v†Våö×WFW†W5ö&Uö†VÆB‚’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"ƒ#Â#“°¢°¢ÆWBvFRÒG'•öVçFW%ö–FÆU÷&WF—&UövFR‚“°¢76W'B†vFRæ—5÷6öÖR‚’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢Ð¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“° ¢ÆWBÆÅöÆö6¶VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&VÆV6UöÆÅöÆö6·2Ò&3£¦æWr„&'&–W#£¦æWrƒ"’“° ¢ÆWB†öÆFW"Ò°¢ÆWBÆÅöÆö6¶VBÒ&3£¦6ÆöæR‚fÆÅöÆö6¶VB“°¢ÆWB&VÆV6UöÆÅöÆö6·2Ò&3£¦6ÆöæR‚g&VÆV6UöÆÅöÆö6·2“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBv–âÒ5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚“°¢ÆWB&WF—&VBÒ$UD•$TBæÆö6²‚’çVçw&‚“°¢ÆWB&VÆV6RÒ$UD•$TEõ$TÄT4RæÆö6²‚’çVçw&‚“°¢ÆÅöÆö6¶VBçv—B‚“°¢&VÆV6UöÆÅöÆö6·2çv—B‚“°¢G&÷‚‡&VÆV6RÂ&WF—&VBÂv–â’“°¢Ò¢Ó° ¢ÆÅöÆö6¶VBçv—B‚“° ¢òò&WF—&VÂ&WF—&U÷&VÆV6VÂæB&WF—&VE÷v—F–æv×W7BÆÂ6ö×ÆWFP¢òòv—F†÷WBÆö6¶–ær5T$Ô•Eõt”äDõvÂ$UD•$TFÂ÷"$UD•$TEõ$TÄT4Vv†Và¢òòG'VÇ’–FÆR†ÆÂF‡&VR×WFW†W2&R7W'&VçFÇ’†VÆB'’†öÆFW&’à¢ÆWBG&÷VE÷&WF—&VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBG&÷VE÷&VÆV6RÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢&WF—&R„fÆtöäG&÷„&3£¦6ÆöæR‚fG&÷VE÷&WF—&VB’’“°¢&WF—&U÷&VÆV6RƒcBÂfÆtöäG&÷„&3£¦6ÆöæR‚fG&÷VE÷&VÆV6R’’“°¢76W'B†G&÷VE÷&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B†G&÷VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢°¢òò†öÆF–ærâ–FÆR&WF—&RvFR×W7Bæ÷B6W6R&WF—&VE÷v—F–ær‚–Fð¢òòfÆÂ&6²FòÆö6¶–ær5T$Ô•Eõt”äDõvò$UD•$TFò$UD•$TEõ$TÄT4Và¢ÆWBövFRÒG'•öVçFW%ö–FÆU÷&WF—&UövFR‚’æW‡V7B‚&–FÆRvFR6†÷VÆBVçFW""“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“° ¢&VÆV6UöÆÅöÆö6·2çv—B‚“°¢†öÆFW"æ¦ö–â‚’çVçw&‚“° ¢òòv†Vââ—FVÒ•2VWVVB–â$UD•$TF†æ÷BG'VÇ’–FÆR’v†–ÆRæò7V&Ö—GFW ¢òò—2&Vv—7FW&–ærÂ&WF—&VE÷v—F–æv×W7BäõBfÇ6VÇ’&WGW&âæB×W7@¢òò7F–ÆÂfö–BÆö6¶–ær5T$Ô•Eõt”äDõvà¢5D%DTBç7F÷&Rƒ#Â÷&FW&–æs£¥6W77B“°¢ÆWBVWVVBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢&WF—&R„fÆtöäG&÷„&3£¦6ÆöæR‚gVWVVB’’“°¢76W'B‚VWVVBæÆöB„÷&FW&–æs£¥6W77B’“° ¢ÆWBv–åöÆö6¶VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&VÆV6U÷v–âÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWBv–åö†öÆFW"Ò°¢ÆWBv–åöÆö6¶VBÒ&3£¦6ÆöæR‚gv–åöÆö6¶VB“°¢ÆWB&VÆV6U÷v–âÒ&3£¦6ÆöæR‚g&VÆV6U÷v–â“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWB÷v–âÒ5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚“°¢v–åöÆö6¶VBçv—B‚“°¢&VÆV6U÷v–âçv—B‚“°¢Ò¢Ó°¢v–åöÆö6¶VBçv—B‚“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢&VÆV6U÷v–âçv—B‚“°¢v–åö†öÆFW"æ¦ö–â‚’çVçw&‚“° ¢d”ä•4„TBç7F÷&Rƒ#Â÷&FW&–æs£¥6W77B“°¢'W'’ƒ#“°¢76W'B‡VWVVBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð ¢5·FW7EÐ¢fâ6öæ7W'&VçE÷7V&Ö—E÷&Vv—7G&F–öåöæE÷&WF—&U÷7G&W75öæWfW%öG&÷5öV&Ç’‚’°¢6öç7BÔ…õ$UD•$U3¢W6—¦RÒc° ¢7G'V7BG&÷6ÆV'4Æ—fR°¢–Gƒ¢W6—¦RÀ¢Æ—fS¢&3ÅfV3ÄFöÖ–4&ööÃãâÀ¢Ð¢–×ÂG&÷f÷"G&÷6ÆV'4Æ—fR°¢fâG&÷‚f×WB6VÆb’°¢6VÆbæÆ—fU·6VÆbæ–G…Òç7F÷&R†fÇ6RÂ÷&FW&–æs£¥6W77B“°¢Ð¢Ð ¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"ƒ#Â#“°¢ÆWB&VÖGW&RÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBÆ—fRÒ&3£¦æWr€¢ƒâãÔÔ…õ$UD•$U2¢æÖ‡Å÷ÂFöÖ–4&ööÃ£¦æWr‡G'VR’¢æ6öÆÆV7C££ÅfV3Åóãâ‚’À¢“°¢ÆWB7W'&VçE÷6Æ÷BÒ&3£¦æWr„FöÖ–5W6—¦S£¦æWrƒ’“°¢ÆWB7F'BÒ&3£¦æWr„&'&–W#£¦æWrƒB’“°¢ÆWBFöæRÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB6ö×ÆWF–öç2Ò&3£¦æWr„×WFWƒ£¦æWr‚ƒ#ScBÂ%G&VU6WC££ÇScCã£¦æWr‚’’’“° ¢ÆWB×WB†æFÆW2ÒfV3£¦æWr‚“°¢f÷"2–ââã'W6—¦R°¢ÆWB7F'BÒ&3£¦6ÆöæR‚g7F'B“°¢ÆWBÆ—fRÒ&3£¦6ÆöæR‚fÆ—fR“°¢ÆWB7W'&VçE÷6Æ÷BÒ&3£¦6ÆöæR‚f7W'&VçE÷6Æ÷B“°¢ÆWB&VÖGW&RÒ&3£¦6ÆöæR‚g&VÖGW&R“°¢ÆWB6ö×ÆWF–öç2Ò&3£¦6ÆöæR‚f6ö×ÆWF–öç2“°¢†æFÆW2çW6‚‡7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢7F'Bçv—B‚“°¢f÷"7FW–ââã#S3"°¢ÆWBV&Ç•öö'6W'fVBÒ&3£¦æWr„FöÖ–5W6—¦S£¦æWr„Ô…õ$UD•$U2’“°¢ÆWBÖöFRÒ‡7FW2W6—¦R²2’b3°¢–bÖöFRÓÒÇÂÖöFRÓÒ"°¢ÆWB7FvRÒ–bÖöFRÓÒ°¢wV&D†ööµ7FvS£¤&Vf÷&TÆö6°¢ÒVÇ6R°¢wV&D†ööµ7FvS£¤gFW$Æö6°¢Ó°¢ÆWB7W'&VçE÷6Æ÷BÒ&3£¦6ÆöæR‚f7W'&VçE÷6Æ÷B“°¢ÆWBV&Ç•öö'6W'fVBÒ&3£¦6ÆöæR‚fV&Ç•öö'6W'fVB“°¢TåDU%õ5T$Ô•EôuT$Eô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢6Æ÷Bç6WB…6öÖR‚€¢7FvRÀ¢&÷ƒ£¦æWr†Ö÷fRÇÂ°¢V&Ç•öö'6W'fV@¢ç7F÷&R†7W'&VçE÷6Æ÷BæÆöB„÷&FW&–æs£¥6W77B’Â÷&FW&–æs£¥6W77B“°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ò’À¢’’“°¢Ò“°¢Ð ¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢ÆWBV&Ç•ö–G‚ÒV&Ç•öö'6W'fVBæÆöB„÷&FW&–æs£¥6W77B“°¢ÆWB&U÷7F'FVEö–G‚Ò7W'&VçE÷6Æ÷BæÆöB„÷&FW&–æs£¥6W77B“°¢–bÆ—fU¶V&Ç•ö–G…ÒæÆöB„÷&FW&–æs£¥6W77B¢ÇÂÆ—fU·&U÷7F'FVEö–G…ÒæÆöB„÷&FW&–æs£¥6W77B¢°¢&VÖGW&Rç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð¢–b7FWbrÓÒ°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢–bÆ—fU¶V&Ç•ö–G…ÒæÆöB„÷&FW&–æs£¥6W77B¢ÇÂÆ—fU·&U÷7F'FVEö–G…ÒæÆöB„÷&FW&–æs£¥6W77B¢°¢&VÖGW&Rç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð ¢ÆWBçVÖ&W"ÒwV&BæGfæ6U÷7F'FVB‚“°¢–b7FWb2ÓÒ°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð ¢°¢ÆWB×WB6ö×Ò6ö×ÆWF–öç2æÆö6²‚’çVçw&‚“°¢òòçVÖ&W&†2æ÷B&VVâÖ&¶VB6ö×ÆWFVB–WBÂ6òd”ä•4„TBÂçVÖ&W& ¢òò†öÆG27G&–7FÇ’†W&S²æV—F†W"V&Ç•ö–G†æ÷"&U÷7F'FVEö–G† ¢òòÖ’†fR&VVâG&÷VB–WBà¢76W'B„d”ä•4„TBæÆöB„÷&FW&–æs£¥6W77B’ÂçVÖ&W"“°¢–bÆ—fU¶V&Ç•ö–G…ÒæÆöB„÷&FW&–æs£¥6W77B¢ÇÂÆ—fU·&U÷7F'FVEö–G…ÒæÆöB„÷&FW&–æs£¥6W77B¢°¢&VÖGW&Rç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð¢ÆWB‡6WGFÆVBÂVæF–æu÷6WB’Òf×WB¦6ö×°¢VæF–æu÷6WBæ–ç6W'B†çVÖ&W"“°¢Æö÷°¢ÆWBæW‡BÒ§6WGFÆVB²°¢–bVæF–æu÷6WBç&VÖ÷fR‚fæW‡B’°¢'&V³°¢Ð¢§6WGFÆVBÒæW‡C°¢d”ä•4„TBç7F÷&R†æW‡BÂ÷&FW&–æs£¥6W77B“°¢'W'’†æW‡B“°¢Ð¢Ð ¢òòW&–öF–6ÆÇ’W6R'&–VfÇ’v†Vâ6Vv‡BW6òG'•öVçFW%ö–FÆU÷&WF—&UövFV ¢òòæB&WF—&VE÷v—F–ævW†W&6—6RF†R–FÆRÆö6²Ög&VRF‚VæFW"6öçFVçF–öâà¢–b7FWbRÓÒ°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢Ð¢Ò’“°¢Ð ¢f÷""–ââã'W6—¦R°¢ÆWB7F'BÒ&3£¦6ÆöæR‚g7F'B“°¢ÆWBFöæRÒ&3£¦6ÆöæR‚fFöæR“°¢ÆWBÆ—fRÒ&3£¦6ÆöæR‚fÆ—fR“°¢ÆWB7W'&VçE÷6Æ÷BÒ&3£¦6ÆöæR‚f7W'&VçE÷6Æ÷B“°¢†æFÆW2çW6‚‡7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢7F'Bçv—B‚“°¢ÆWB×WB—FW"ÒScC°¢Æö÷°¢ÆWB6Æ–ÖVBÐ¢7W'&VçE÷6Æ÷BæfWF6…÷WFFR„÷&FW&–æs£¥6W77BÂ÷&FW&–æs£¥6W77BÂÆ7W'Â°¢–b7W"ÂÔ…õ$UD•$U2bb‚FöæRæÆöB„÷&FW&–æs£¥&VÆ†VB’ÇÂ7W"ÂC’°¢6öÖR†7W"²¢ÒVÇ6R°¢æöæP¢Ð¢Ò“°¢ÆWBö²†–G‚’Ò6Æ–ÖVBVÇ6R°¢–bFöæRæÆöB„÷&FW&–æs£¥&VÆ†VB’ÇÂ7W'&VçE÷6Æ÷BæÆöB„÷&FW&–æs£¥&VÆ†VB’ãÒÔ…õ$UD•$U2°¢'&V³°¢Ð¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢6öçF–çVS°¢Ó°¢ÆWB—FVÒÒG&÷6ÆV'4Æ—fR°¢–G‚À¢Æ—fS¢&3£¦6ÆöæR‚fÆ—fR’À¢Ó°¢–b†—FW"²"2ScB’bÓÒ°¢&WF—&R†—FVÒ“°¢ÒVÇ6R°¢&WF—&U÷&VÆV6Rƒ3"Â—FVÒ“°¢Ð¢–b—FW"bRÓÒ°¢ÆWBòÒ&WF—&VE÷v—F–ær‚“°¢Ð¢—FW"³Ò°¢Ð¢Ò’“°¢Ð ¢f÷"‚–â†æFÆW2æG&–â‚âã"’°¢‚æ¦ö–â‚’çVçw&‚“°¢Ð¢FöæRç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢f÷"‚–â†æFÆW2°¢‚æ¦ö–â‚’çVçw&‚“°¢Ð ¢ÆWBf–æÅ÷7F'FVBÒ5D%DTBæÆöB„÷&FW&–æs£¥6W77B“°¢d”ä•4„TBç7F÷&R†f–æÅ÷7F'FVBÂ÷&FW&–æs£¥6W77B“°¢'W'’†f–æÅ÷7F'FVB“° ¢ÆWB&WF—&VE÷F÷FÂÒ7W'&VçE÷6Æ÷BæÆöB„÷&FW&–æs£¥6W77B“°¢76W'B‡&WF—&VE÷F÷FÂãÒC“°¢f÷"fÆr–âÆ—fRæ—FW"‚’çF¶R‡&WF—&VE÷F÷FÂ’°¢76W'B‡v—Eöf÷%ö6ÆV&VB†fÆr’Â'&WF—&VBö&¦V7B&VÖ–æVB7G&æFVBgFW"f–æÂ'W'’"“°¢Ð¢76W'B†Æ—fU´Ô…õ$UD•$U5ÒæÆöB„÷&FW&–æs£¥6W77B’“° ¢76W'B€¢&VÖGW&RæÆöB„÷&FW&–æs£¥6W77B’À¢'&WF—&VBö&¦V7BG&÷VB&Vf÷&R6öæ7W'&VçB7V&Ö—76–öâf–æ—6†VB ¢“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð ¢5·FW7EÐ¢fâ&WF—&UöFVfW'5÷v†Vå÷7V&Ö—GFW%öVçFW'5ögFW%÷¦W&õ÷&Vv—7FW&–æuöö'6W'fF–öâ‚’°¢fâ6†V6µögFW%÷¦W&õ÷&Vu÷&6R€¢&6S¢ScBÀ¢Fõ÷&WF—&S¢–×Âfäöæ6R„fÆtöäG&÷’²6VæB²w7FF–2À¢’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"†&6RÂ&6R“°¢ÆWB¦W&õ÷&Vuöö'6W'fVBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB7V&Ö—GFW%÷&Vv—7FW&VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&Vf÷&UöGfæ6RÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWBG&÷VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢ÆWB&WF—&W"Ò°¢ÆWB¦W&õ÷&Vuöö'6W'fVBÒ&3£¦6ÆöæR‚g¦W&õ÷&Vuöö'6W'fVB“°¢ÆWB7V&Ö—GFW%÷&Vv—7FW&VBÒ&3£¦6ÆöæR‚g7V&Ö—GFW%÷&Vv—7FW&VB“°¢ÆWBG&÷VBÒ&3£¦6ÆöæR‚fG&÷VB“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢$UD•$UôeDU%õ¤U$õõ$Tuô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢6Æ÷Bç6WB…6öÖR„&÷ƒ£¦æWr†Ö÷fRÇÂ°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢¦W&õ÷&Vuöö'6W'fVBçv—B‚“°¢7V&Ö—GFW%÷&Vv—7FW&VBçv—B‚“°¢Ò’’“°¢Ò“°¢Fõ÷&WF—&R„fÆtöäG&÷†G&÷VB’“°¢Ò¢Ó° ¢òòW6R&WF—&–ærF‡&VB7G&–7FÇ’gFW"ö'6W'f–ær&Vuö6÷VçBÓÒæB&Vf÷&R—G242à¢¦W&õ÷&Vuöö'6W'fVBçv—B‚“° ¢ÆWB7V&Ö—GFW"Ò°¢ÆWB7V&Ö—GFW%÷&Vv—7FW&VBÒ&3£¦6ÆöæR‚g7V&Ö—GFW%÷&Vv—7FW&VB“°¢ÆWB&Vf÷&UöGfæ6RÒ&3£¦6ÆöæR‚f&Vf÷&UöGfæ6R“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢7V&Ö—GFW%÷&Vv—7FW&VBçv—B‚“°¢&Vf÷&UöGfæ6Rçv—B‚“°¢76W'EöW†wV&BæGfæ6U÷7F'FVB‚’Â&6R²“°¢Ò¢Ó° ¢òò&WF—&W"&W7VÖW2ÂÆ÷6W2—G2vFR42v–ç7BF†RæWr7V&Ö—GFW"ÂæBFVfW'2à¢&WF—&W"æ¦ö–â‚’çVçw&‚“°¢76W'B‚G&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW…5D%DTBæÆöB„÷&FW&–æs£¥6W77B’Â&6R“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“° ¢&Vf÷&UöGfæ6Rçv—B‚“°¢7V&Ö—GFW"æ¦ö–â‚’çVçw&‚“° ¢76W'EöW…5D%DTBæÆöB„÷&FW&–æs£¥6W77B’Â&6R²“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW…5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚’æ7F—fRæÆVâ‚’Â“° ¢'W'’†&6R“°¢76W'B‚G&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“° ¢d”ä•4„TBç7F÷&R†&6R²Â÷&FW&–æs£¥6W77B“°¢'W'’†&6R²“°¢76W'B‡v—Eöf÷%öfÆr‚fG&÷VB’“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð ¢6†V6µögFW%÷¦W&õ÷&Vu÷&6Rƒ3Â&WF—&R“°¢6†V6µögFW%÷¦W&õ÷&Vu÷&6Rƒ3ÂÆ—FV×Â&WF—&U÷&VÆV6Rƒ#‚Â—FVÒ’“° ¢òòÇ6ò6÷fW"F†R66Rv†W&RF†R&6–ær7V&Ö—GFW"6ö×ÆWFW2Gfæ6U÷7F'FVB‚– ¢òò†&Vuö6÷VçF&WGW&ç2Fòv†–ÆR5D%DTBâd”ä•4„TF’&Vf÷&RF†RW6V@¢òò&WF—&W"&WG&–W2—G2vFR43¢F†R÷7BÔ425D%DTBÃÒd”ä•4„TF6†V6²×W7@¢òò&öÆÂ&6²–FÆU&WF—&TvFTwV&FæBFVfW"VçF–Âd”ä•4„TF6F6†W2Wà¢fâ6†V6µögFW%÷¦W&õ÷&Vuö6ö×ÆWFVE÷7V&Ö—E÷&6R€¢&6S¢ScBÀ¢Fõ÷&WF—&S¢–×Âfäöæ6R„fÆtöäG&÷’²6VæB²w7FF–2À¢’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"†&6RÂ&6R“°¢ÆWB¦W&õ÷&Vuöö'6W'fVBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB7V&Ö—E÷7F'FVBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWBG&÷VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢ÆWB&WF—&W"Ò°¢ÆWB¦W&õ÷&Vuöö'6W'fVBÒ&3£¦6ÆöæR‚g¦W&õ÷&Vuöö'6W'fVB“°¢ÆWB7V&Ö—E÷7F'FVBÒ&3£¦6ÆöæR‚g7V&Ö—E÷7F'FVB“°¢ÆWBG&÷VBÒ&3£¦6ÆöæR‚fG&÷VB“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢$UD•$UôeDU%õ¤U$õõ$Tuô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢6Æ÷Bç6WB…6öÖR„&÷ƒ£¦æWr†Ö÷fRÇÂ°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢¦W&õ÷&Vuöö'6W'fVBçv—B‚“°¢7V&Ö—E÷7F'FVBçv—B‚“°¢Ò’’“°¢Ò“°¢Fõ÷&WF—&R„fÆtöäG&÷†G&÷VB’“°¢Ò¢Ó° ¢¦W&õ÷&Vuöö'6W'fVBçv—B‚“° ¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢76W'EöW†wV&BæGfæ6U÷7F'FVB‚’Â&6R²“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW„d”ä•4„TBæÆöB„÷&FW&–æs£¥6W77B’Â&6R“° ¢7V&Ö—E÷7F'FVBçv—B‚“°¢&WF—&W"æ¦ö–â‚’çVçw&‚“° ¢76W'B‚G&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“° ¢'W'’†&6R“°¢76W'B‚G&÷VBæÆöB„÷&FW&–æs£¥6W77B’“° ¢d”ä•4„TBç7F÷&R†&6R²Â÷&FW&–æs£¥6W77B“°¢'W'’†&6R²“°¢76W'B‡v—Eöf÷%öfÆr‚fG&÷VB’“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð ¢6†V6µögFW%÷¦W&õ÷&Vuö6ö×ÆWFVE÷7V&Ö—E÷&6Rƒ3"Â&WF—&R“°¢6†V6µögFW%÷¦W&õ÷&Vuö6ö×ÆWFVE÷7V&Ö—E÷&6Rƒ3bÂÆ—FV×Â&WF—&U÷&VÆV6Rƒ#‚Â—FVÒ’“°¢Ð ¢5·FW7EÐ¢fâ7V&Ö—GFW%ö†öæ÷'5÷&WF—&UövFU÷VçF–Åö–FÆUöG&÷ö6ö×ÆWFW2‚’°¢7G'V7BW6T–äG&÷°¢–åöG&÷¢&3Ä&'&–W#âÀ¢&VÆV6UöG&÷¢&3Ä&'&–W#âÀ¢G&÷öFöæS¢&3ÄFöÖ–4&ööÃâÀ¢Ð ¢–×ÂG&÷f÷"W6T–äG&÷°¢fâG&÷‚f×WB6VÆb’°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢6VÆbæ–åöG&÷çv—B‚“°¢6VÆbç&VÆV6UöG&÷çv—B‚“°¢6VÆbæG&÷öFöæRç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð¢Ð ¢fâ6†V6µövFUö&Æö6·5÷7V&Ö—GFW"€¢&6S¢ScBÀ¢Fõ÷&WF—&S¢–×Âfäöæ6R…W6T–äG&÷’²6VæB²w7FF–2À¢’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"†&6RÂ&6R“°¢ÆWB–åöG&÷Ò&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&VÆV6UöG&÷Ò&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&Æö6¶VEööåövFRÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBG&÷öFöæRÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB7V&Ö—EöVçFW&VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢ÆWB&WF—&W"Ò°¢ÆWB–åöG&÷Ò&3£¦6ÆöæR‚f–åöG&÷“°¢ÆWB&VÆV6UöG&÷Ò&3£¦6ÆöæR‚g&VÆV6UöG&÷“°¢ÆWBG&÷öFöæRÒ&3£¦6ÆöæR‚fG&÷öFöæR“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢Fõ÷&WF—&R…W6T–äG&÷°¢–åöG&÷À¢&VÆV6UöG&÷À¢G&÷öFöæRÀ¢Ò“°¢Ò¢Ó° ¢–åöG&÷çv—B‚“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'B‚G&÷öFöæRæÆöB„÷&FW&–æs£¥6W77B’“° ¢ÆWB7V&Ö—GFW"Ò°¢ÆWB&Æö6¶VEööåövFRÒ&3£¦6ÆöæR‚f&Æö6¶VEööåövFR“°¢ÆWBG&÷öFöæRÒ&3£¦6ÆöæR‚fG&÷öFöæR“°¢ÆWB7V&Ö—EöVçFW&VBÒ&3£¦6ÆöæR‚g7V&Ö—EöVçFW&VB“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢TåDU%õ5T$Ô•EôuT$Eô„ôô²çv—F‚‡Ç6Æ÷GÂ°¢6Æ÷Bç6WB…6öÖR‚€¢wV&D†ööµ7FvS£¤&Æö6¶VDöå&WF—&TvFRÀ¢&÷ƒ£¦æWr†Ö÷fRÇÂ°¢&Æö6¶VEööåövFRç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ò’À¢’’“°¢Ò“°¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢ÆWB6uöG&÷öFöæRÒG&÷öFöæRæÆöB„÷&FW&–æs£¥6W77B“°¢7V&Ö—EöVçFW&VBç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢76W'B€¢6uöG&÷öFöæRÀ¢&VçFW%÷7V&Ö—EöwV&B&WGW&æVB&Vf÷&R–FÆRG&÷6ö×ÆWFVB ¢“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW†wV&BæGfæ6U÷7F'FVB‚’Â&6R²“°¢Ò¢Ó° ¢ÆWBFVFÆ–æRÒ–ç7FçC£¦æ÷r‚’²GW&F–öã£¦g&öÕ÷6V72ƒ"“°¢v†–ÆR&Æö6¶VEööåövFRæÆöB„÷&FW&–æs£¥6W77B¢bb7V&Ö—EöVçFW&VBæÆöB„÷&FW&–æs£¥6W77B¢°¢76W'B€¢–ç7FçC£¦æ÷r‚’ÂFVFÆ–æRÀ¢'F–ÖVB÷WBv—F–ærf÷"7V&Ö—GFW"Fò&V6‚&WF—&RvFR ¢“°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢f÷"ò–ââã#‚°¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢ÆWB6uö&Æö6¶VBÒ&Æö6¶VEööåövFRæÆöB„÷&FW&–æs£¥6W77B“°¢ÆWBVçFW&VEöV&Ç’Ò7V&Ö—EöVçFW&VBæÆöB„÷&FW&–æs£¥6W77B“°¢ÆWBG&÷öf–æ—6†VEöV&Ç’ÒG&÷öFöæRæÆöB„÷&FW&–æs£¥6W77B“°¢ÆWBÖ–E÷&Vuö6÷VçBÒ&Vv—7FW&–æuö6÷VçB‚“°¢ÆWBÖ–EövFUöFWF‚Ò&WF—&UövFUöFWF‚‚“° ¢&VÆV6UöG&÷çv—B‚“°¢&WF—&W"æ¦ö–â‚’çVçw&‚“°¢7V&Ö—GFW"æ¦ö–â‚’çVçw&‚“° ¢76W'B‡6uö&Æö6¶VBÂ'7V&Ö—GFW"F–Bæ÷Bö'6W'fR7F—fR&WF—&RvFR"“°¢76W'B‚VçFW&VEöV&Ç’Â'7V&Ö—GFW"VçFW&VBv†–ÆR&WF—&RvFRv2†VÆB"“°¢76W'B‚G&÷öf–æ—6†VEöV&Ç’“°¢76W'EöW†Ö–E÷&Vuö6÷VçBÂ“°¢76W'EöW†Ö–EövFUöFWF‚Â“° ¢76W'B†G&÷öFöæRæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‡7V&Ö—EöVçFW&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW…5D%DTBæÆöB„÷&FW&–æs£¥6W77B’Â&6R²“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“° ¢d”ä•4„TBç7F÷&R†&6R²Â÷&FW&–æs£¥6W77B“°¢'W'’†&6R²“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð ¢6†V6µövFUö&Æö6·5÷7V&Ö—GFW"ƒ3#Â&WF—&R“°¢6†V6µövFUö&Æö6·5÷7V&Ö—GFW"ƒ33ÂÆ—FV×Â&WF—&U÷&VÆV6Rƒ#‚Â—FVÒ’“°¢Ð ¢5·FW7EÐ¢fâ&VVçG&çEö–FÆU÷&WF—&Uö–ç6–FUöG&÷öFöW5öæ÷EöFVFÆö6²‚’°¢7G'V7BÆVb°¢W‡V7FVEöFWFƒ¢W6—¦RÀ¢G&÷VC¢&3ÄFöÖ–4&ööÃâÀ¢Ð ¢–×ÂG&÷f÷"ÆVb°¢fâG&÷‚f×WB6VÆb’°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â6VÆbæW‡V7FVEöFWF‚“°¢6VÆbæG&÷VBç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð¢Ð ¢7G'V7B–ææW%&WF—&W4ÆVb°¢–ææW%öG&÷VC¢&3ÄFöÖ–4&ööÃâÀ¢ÆVeöG&÷VC¢&3ÄFöÖ–4&ööÃâÀ¢Ð ¢–×ÂG&÷f÷"–ææW%&WF—&W4ÆVb°¢fâG&÷‚f×WB6VÆb’°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â"“°¢&WF—&R„ÆVb°¢W‡V7FVEöFWFƒ¢2À¢G&÷VC¢&3£¦6ÆöæR‚g6VÆbæÆVeöG&÷VB’À¢Ò“°¢76W'B‡6VÆbæÆVeöG&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â"“°¢6VÆbæ–ææW%öG&÷VBç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð¢Ð ¢7G'V7B÷WFW%&WF—&W4–ææW"°¢÷WFW%öG&÷VC¢&3ÄFöÖ–4&ööÃâÀ¢–ææW%öG&÷VC¢&3ÄFöÖ–4&ööÃâÀ¢ÆVeöG&÷VC¢&3ÄFöÖ–4&ööÃâÀ¢&VÆV6UöÆVeöG&÷VC¢&3ÄFöÖ–4&ööÃâÀ¢Ð ¢–×ÂG&÷f÷"÷WFW%&WF—&W4–ææW"°¢fâG&÷‚f×WB6VÆb’°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢&WF—&R„–ææW%&WF—&W4ÆVb°¢–ææW%öG&÷VC¢&3£¦6ÆöæR‚g6VÆbæ–ææW%öG&÷VB’À¢ÆVeöG&÷VC¢&3£¦6ÆöæR‚g6VÆbæÆVeöG&÷VB’À¢Ò“°¢76W'B‡6VÆbæ–ææW%öG&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“° ¢&WF—&U÷&VÆV6R€¢cBÀ¢ÆVb°¢W‡V7FVEöFWFƒ¢"À¢G&÷VC¢&3£¦6ÆöæR‚g6VÆbç&VÆV6UöÆVeöG&÷VB’À¢ÒÀ¢“°¢76W'B‡6VÆbç&VÆV6UöÆVeöG&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢6VÆbæ÷WFW%öG&÷VBç7F÷&R‡G'VRÂ÷&FW&–æs£¥6W77B“°¢Ð¢Ð ¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"ƒ3CÂ3C“°¢ÆWBÆÅöÆö6¶VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB&VÆV6UöÆÅöÆö6·2Ò&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB†öÆFW"Ò°¢ÆWBÆÅöÆö6¶VBÒ&3£¦6ÆöæR‚fÆÅöÆö6¶VB“°¢ÆWB&VÆV6UöÆÅöÆö6·2Ò&3£¦6ÆöæR‚g&VÆV6UöÆÅöÆö6·2“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBv–âÒ5T$Ô•Eõt”äDõræÆö6²‚’çVçw&‚“°¢ÆWB&WF—&VBÒ$UD•$TBæÆö6²‚’çVçw&‚“°¢ÆWB&VÆV6RÒ$UD•$TEõ$TÄT4RæÆö6²‚’çVçw&‚“°¢ÆÅöÆö6¶VBçv—B‚“°¢&VÆV6UöÆÅöÆö6·2çv—B‚“°¢G&÷‚‡&VÆV6RÂ&WF—&VBÂv–â’“°¢Ò¢Ó°¢ÆÅöÆö6¶VBçv—B‚“° ¢ÆWB÷WFW%öG&÷VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB–ææW%öG&÷VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBÆVeöG&÷VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWB&VÆV6UöÆVeöG&÷VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢&WF—&R„÷WFW%&WF—&W4–ææW"°¢÷WFW%öG&÷VC¢&3£¦6ÆöæR‚f÷WFW%öG&÷VB’À¢–ææW%öG&÷VC¢&3£¦6ÆöæR‚f–ææW%öG&÷VB’À¢ÆVeöG&÷VC¢&3£¦6ÆöæR‚fÆVeöG&÷VB’À¢&VÆV6UöÆVeöG&÷VC¢&3£¦6ÆöæR‚g&VÆV6UöÆVeöG&÷VB’À¢Ò“° ¢76W'B†÷WFW%öG&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B†–ææW%öG&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B†ÆVeöG&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B‡&VÆV6UöÆVeöG&÷VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“° ¢&VÆV6UöÆÅöÆö6·2çv—B‚“°¢†öÆFW"æ¦ö–â‚’çVçw&‚“° ¢òòæ–2–ç6–FRâ–FÆRG&÷£¦G&÷×W7B7F–ÆÂVçv–æB–FÆU&WF—&TvFTwV&F ¢òò6ò&WF—&UövFUöFWF†&WGW&ç2FòæB7V'6WVVçB7V&Ö—GFW'2Fòæ÷B†ærà¢7G'V7Bæ–4–äG&÷°¢–×ÂG&÷f÷"æ–4–äG&÷°¢fâG&÷‚f×WB6VÆb’°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢æ–2‚'6–×VÆFVBæ–2–â–FÆRG&÷"“°¢Ð¢Ð¢ÆWBVçv÷VæBÒ7FC£§æ–3£¦6F6…÷Vçv–æB‡7FC£§æ–3£¤76W'EVçv–æE6fR‡ÇÂ°¢&WF—&R…æ–4–äG&÷“°¢Ò’“°¢76W'B‡Vçv÷VæBæ—5öW'"‚’“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“° ¢ÆWBwV&BÒVçFW%÷7V&Ö—EöwV&B‚“°¢76W'EöW†wV&BæGfæ6U÷7F'FVB‚’Â3C“°¢d”ä•4„TBç7F÷&Rƒ3CÂ÷&FW&–æs£¥6W77B“°¢'W'’ƒ3C“°¢76W'EöW‡&WF—&UövFUöFWF‚‚’Â“°¢76W'EöW‡&Vv—7FW&–æuö6÷VçB‚’Â“°¢Ð ¢fâv—Eöf÷%ö6ÆV&VB†fÆs¢dFöÖ–4&ööÂ’Óâ&ööÂ°¢ÆWBFVFÆ–æRÒ–ç7FçC£¦æ÷r‚’²GW&F–öã£¦g&öÕ÷6V72ƒ"“°¢v†–ÆRfÆræÆöB„÷&FW&–æs£¥6W77B’°¢–b–ç7FçC£¦æ÷r‚’ãÒFVFÆ–æR°¢&WGW&âfÇ6S°¢Ð¢7FC£§F‡&VC£§––VÆEöæ÷r‚“°¢Ð¢G'VP¢Ð ¢5·FW7EÐ¢fâW†V7WFUö÷vå÷FW‡GW&Uö6†–åöæE÷7vVWö6FVæ6R‚’°¢ÆWB6†÷våö¶W’ÒƒW6—¦S°¢ÆWBV×G•ö÷fW#¢·W6—¦S²ÒÒµÓ°¢ÆWB6–ævÆS¢fV3ÇW6—¦SâÒ7FC£¦—FW#£¦öæ6R‡6†÷våö¶W’¢æ6†–â†V×G•ö÷fW"æ—FW"‚’æ6÷–VB‚’¢æ6öÆÆV7B‚“°¢76W'EöW‡6–ævÆRÂfV2³ƒÒ“° ¢ÆWB×VÇF•ö÷fW"Ò³ƒ#W6—¦RÂƒ3W6—¦UÓ°¢ÆWB6†–æVC¢fV3ÇW6—¦SâÒ7FC£¦—FW#£¦öæ6R‡6†÷våö¶W’¢æ6†–â†×VÇF•ö÷fW"æ—FW"‚’æ6÷–VB‚’¢æ6öÆÆV7B‚“°¢76W'EöW†6†–æVBÂfV2³ƒÂƒ#Âƒ3Ò“° ¢òò&W6VçBÖöæÇ’÷"G&–æVBg&ÖW2†&V†–æBÓÒfÇ6V’Çv—27vVW°¢òòg&ÖW2&V†–æB7F—fRfÆ–v‡G27vVWöæÇ’gFW"5tTUõ4UEDÄUôÕ6à¢76W'B‡6†÷VÆE÷7vVWö&Vf÷&U÷7V&Ö—B†fÇ6RÂÂ’“°¢76W'B‚6†÷VÆE÷7vVWö&Vf÷&U÷7V&Ö—B‡G'VRÂ²5tTUõ4UEDÄUôÕ2Â’“°¢76W'B‡6†÷VÆE÷7vVWö&Vf÷&U÷7V&Ö—B‡G'VRÂ²5tTUõ4UEDÄUôÕ2²Â’“°¢Ð ¢5·FW7EÐ¢fâ7vVWöwV&E÷&V¦V7G5ö6öæ7W'&VçE÷&VVçG'•öæE÷Vçv–æG5ö6ÆVæÇ’‚’°¢ÆWBfÆrÒFöÖ–4&ööÃ£¦æWr†fÇ6R“°¢°¢ÆWBf—'7BÒG'•öVçFW%÷7vVW‚ffÆr“°¢76W'B†f—'7Bæ—5÷6öÖR‚’“°¢76W'B†fÆræÆöB„÷&FW&–æs£¤7V—&R’“°¢òò6öæ7W'&VçB6V6öæB7vVW6¶—2æöâÖ&Æö6¶–ær&F†W"F†â7FÆÆ–ærà¢76W'B‡G'•öVçFW%÷7vVW‚ffÆr’æ—5öæöæR‚’“°¢Ð¢76W'B‚fÆræÆöB„÷&FW&–æs£¤7V—&R’“° ¢ÆWBæ–6¶VBÒ7FC£§æ–3£¦6F6…÷Vçv–æB‡7FC£§æ–3£¤76W'EVçv–æE6fR‡ÇÂ°¢ÆWBöwV&BÒG'•öVçFW%÷7vVW‚ffÆr’æW‡V7B‚&fÆr6†÷VÆB&Rg&VR"“°¢æ–2‚'6–×VÆFVBæ–2–â7vVW"“°¢Ò’“°¢76W'B‡æ–6¶VBæ—5öW'"‚’“°¢76W'B‚fÆræÆöB„÷&FW&–æs£¤7V—&R’“°¢76W'B‡G'•öVçFW%÷7vVW‚ffÆr’æ—5÷6öÖR‚’“°¢Ð ¢5·FW7EÐ¢5¶–væ÷&RÒ&ÖçVÂ&VÆV6R&Væ6†Ö&²%Ð¢fâ&Væ6†Ö&µ÷7V&Ö—EöÆö6µöæ'&÷v–ær‚’°¢W6R7FC£¦†–çC£¦&Æ6µö&÷ƒ°¢W6R7FC£§7–æ3£§´&'&–W"Â×WFW‡Ó°¢W6R7FC£§F–ÖS£§´GW&F–öâÂ–ç7FçGÓ° ¢fâW&6VçF–ÆW5÷W2‡6×ÆW3¢f×WB·ScEÒ’Óâ†ccBÂccBÂccB’°¢6×ÆW2ç6÷'E÷Vç7F&ÆR‚“°¢ÆWB–6²ÒÇ7C¢W6—¦WÂÓâccB°¢ÆWB–G‚Ò‡6×ÆW2æÆVâ‚’Ò’¢7Bò°¢6×ÆW5¶–G…Ò2ccBòã ¢Ó°¢‡–6²ƒS’Â–6²ƒ“R’Â–6²ƒ“’’¢Ð ¢6öç7B$õTäE3¢W6—¦RÒ#°¢ÆWB×WBöÆE÷6×ÆW2ÒfV3£§v—F…ö66—G’…$õTäE2“°¢ÆWB×WBæWu÷6×ÆW2ÒfV3£§v—F…ö66—G’…$õTäE2“°¢ÆWB×WB6¶—VE÷&VVçG&–W2ÒW6—¦S° ¢òò&6VÆ–æS¢7vVW'Vç2v†–ÆR†öÆF–ær7V&Ö—GFVBæÆö6²‚–à¢f÷"ò–ââå$õTäE2°¢ÆWB7V&Ö—GFVBÒ&3£¦æWr„×WFWƒ£¦æWrƒW6—¦R’“°¢ÆWBVçFW&VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB7vVWW"Ò°¢ÆWB7V&Ö—GFVBÒ&3£¦6ÆöæR‚g7V&Ö—GFVB“°¢ÆWBVçFW&VBÒ&3£¦6ÆöæR‚fVçFW&VB“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBörÒ7V&Ö—GFVBæÆö6²‚’çVçw&‚“°¢VçFW&VBçv—B‚“°¢7FC£§F‡&VC£§6ÆVW„GW&F–öã£¦g&öÕöÖ–7&÷2ƒ#’“°¢Ò¢Ó°¢VçFW&VBçv—B‚“°¢ÆWBCÒ–ç7FçC£¦æ÷r‚“°¢ÆWB×WB2Ò7V&Ö—GFVBæÆö6²‚’çVçw&‚“°¢§2³Ò°¢&Æ6µö&÷‚‚§2“°¢G&÷‡2“°¢öÆE÷6×ÆW2çW6‚‡CæVÆ6VB‚’æ5öææ÷2‚’2ScB“°¢7vVWW"æ¦ö–â‚’çVçw&‚“°¢Ð ¢òòF6†VC¢7vVW'Vç2÷WG6–FR7V&Ö—GFVBæÆö6²‚–&V†–æBG'•öVçFW%÷7vVWà¢f÷"ò–ââå$õTäE2°¢ÆWB7V&Ö—GFVBÒ&3£¦æWr„×WFWƒ£¦æWrƒW6—¦R’“°¢ÆWB7vVW–ærÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBVçFW&VBÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWBFöæRÒ&3£¦æWr„&'&–W#£¦æWrƒ"’“°¢ÆWB7vVWW"Ò°¢ÆWB7vVW–ærÒ&3£¦6ÆöæR‚g7vVW–ær“°¢ÆWBVçFW&VBÒ&3£¦6ÆöæR‚fVçFW&VB“°¢ÆWBFöæRÒ&3£¦6ÆöæR‚fFöæR“°¢7FC£§F‡&VC£§7vâ†Ö÷fRÇÂ°¢ÆWBöwV&BÒG'•öVçFW%÷7vVW‚g7vVW–ær’æW‡V7B‚'7vVWfÆrg&VR"“°¢VçFW&VBçv—B‚“°¢7FC£§F‡&VC£§6ÆVW„GW&F–öã£¦g&öÕöÖ–7&÷2ƒ#’“°¢FöæRçv—B‚“°¢Ò¢Ó°¢VçFW&VBçv—B‚“°¢–bG'•öVçFW%÷7vVW‚g7vVW–ær’æ—5öæöæR‚’°¢6¶—VE÷&VVçG&–W2³Ò°¢Ð¢ÆWBCÒ–ç7FçC£¦æ÷r‚“°¢ÆWB×WB2Ò7V&Ö—GFVBæÆö6²‚’çVçw&‚“°¢§2³Ò°¢&Æ6µö&÷‚‚§2“°¢G&÷‡2“°¢æWu÷6×ÆW2çW6‚‡CæVÆ6VB‚’æ5öææ÷2‚’2ScB“°¢FöæRçv—B‚“°¢7vVWW"æ¦ö–â‚’çVçw&‚“°¢Ð ¢ÆWB†÷SÂ÷“RÂ÷“’’ÒW&6VçF–ÆW5÷W2‚f×WBöÆE÷6×ÆW2“°¢ÆWB†çSÂç“RÂç“’’ÒW&6VçF–ÆW5÷W2‚f×WBæWu÷6×ÆW2“°¢&–çFÆâ€¢'7–çF†WF–5ö%÷7V&Ö—EöÆö6µöæ'&÷v–ær‡µ$õTäE7Ò&÷VæG2Â#W26–×VÆFVB7vVW“¢À¢öÆEö†öÆEöÆö6²S×¶÷S¢ã'×W2“S×¶÷“S¢ã'×W2““×¶÷““¢ã'×W2ÆÆö73Ó'—FW3ÓÂÀ¢æWuö÷WG6–FUöÆö6²S×¶çS¢ã'×W2“S×¶ç“S¢ã'×W2““×¶ç““¢ã'×W2ÆÆö73Ó'—FW3Ó6¶—VE÷&VVçG&–W3×·6¶—VE÷&VVçG&–W7Ò ¢“°¢Ð ¢5·FW7EÐ¢fâ7F×÷&VG•÷&WF—&VÖVçG5öG&÷5ö–ÖÖVF–FVÇ•÷v†Våöf–æ—6†VEöÇ&VG•ö6Vv‡E÷W‚’°¢ÆWB÷7FFRÒ7FFTwV&C£¦VçFW"ƒƒÂƒ“°¢ÆWBG&÷VE÷&WF—&VBÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“°¢ÆWBG&÷VE÷&VÆV6RÒ&3£¦æWr„FöÖ–4&ööÃ£¦æWr†fÇ6R’“° ¢òò6–×VÆFRd”ä•4„TF†f–ærÇ&VG’6Vv‡BWFò†æB'W&–VB’7F× ¢òò&Vf÷&R&VV×FVBF‡&VB&V6†W27F×÷&VG•÷&WF—&VÖVçG6à¢7F×÷&VG•÷&WF—&VÖVçG2€¢ƒÀ¢fV2µ&WF—&VB„&÷ƒ£¦æWr„fÆtöäG&÷„&3£¦6ÆöæR‚fG&÷VE÷&WF—&VB’’’•ÒÀ¢fV2²ƒÂcBÂ&÷ƒ£¦æWr„fÆtöäG&÷„&3£¦6ÆöæR‚fG&÷VE÷&VÆV6R’’’•ÒÀ¢“° ¢76W'B†G&÷VE÷&WF—&VBæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'B†G&÷VE÷&VÆV6RæÆöB„÷&FW&–æs£¥6W77B’“°¢76W'EöW‡&WF—&VE÷v—F–ær‚’Â“°¢Ð§Ð ¦–×Â†÷7B°¢òòò6†÷w26†÷væÂF—FÆRFW‡GW&Rw2†÷7B6÷’Â2g&ÖRg&ÖV‡6fV@¢òòò–b6GW&W2&Röâ’Âv—F‚F†RÆæW2÷fW&Æ–B÷fW"—B–âF†V— ¢òòò÷&FW"†7&FS£§ÆæW6’ÂBF†R6VÆV7FVB÷WGWB6—¦R÷"Âv—F†÷WBà¢òòò÷fW'&–FRÂF†R6—¦RöbF†RÆ&vW7BÆæRâF†RF—FÆR†2†æFVBF†VÒFòF†RF—7Æ’Âv†–6€¢òòòöâF†R†÷7B—2F†R6öÖÖöâÆ–÷WB†7&FS£¦&'&–W'6“¢F†R6÷’æ@¢òòòF†RG&w2&VBF†VÒF†W&RÂ'&6¶WFVBÆ–¶Rç’öbF†RÆ–W"w2÷vâ@¢òòò7V&Ö—76–öâ–bF†W’&Ræ÷BâæöæV–bæ÷F†–ærv26†÷vã²VÇ6RÂ–à¢òòòF–væ÷7F–72'V–ÆG2Âv†WF†W"F†Rg&ÖRv2&Æ6²à¢V"†7&FR’fâ&W6VçB€¢g6VÆbÀ¢6†÷vã¢f7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&RÀ¢÷fW#¢e·7FC£§7–æ3£¤&3Æ7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&SåÒÀ¢g&ÖS¢ScBÀ¢’Óâ÷F–öãÆ&ööÃâ°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæR‚'&W6VçC¢6÷’æB&W6VçB"“°¢ÆWBFW‡GW&RÒg6†÷vâçFW‡GW&S°¢òò4dUE“¢Æ—fR&W6÷W&6Rà¢ÆWBFW62ÒVç6fR²FW‡GW&RävWDFW62‚’Ó°¢ÆWB6öÖR†f÷&ÖB’Ò7vöf÷&ÖB†FW62äf÷&ÖB’VÇ6R°¢G&6–æs£§v&â†f÷&ÖBÒFW62äf÷&ÖBãÂ'&W6VçC¢–7GW&RöbF†—2f÷&ÖB6ææ÷B&R&W6VçFVB"“°¢&WGW&âæöæS°¢Ó°¢òòF†RÆæW2Æ–B÷fW"F†Rf—'7BÂV6‚v—F‚F†Rf÷&ÖB—B—2&V@¢òò–ã¢—G2÷vâ2F†Rv–æF÷r†2—Bà¢ÆWB÷fW#¢fV3Â‚f7&FS£§&W6÷W&6S£¤†÷7EFW‡GW&RÂE„t•ôdõ$ÔBÂS3"ÂS3"“âÒ÷fW ¢æ—FW"‚¢æf–ÇFW%öÖ‡ÇÆæWÂ°¢òò4dUE“¢Æ—fR&W6÷W&6Rà¢ÆWBöbÒVç6fR²ÆæRçFW‡GW&RävWDFW62‚’Ó°¢ÆWB6öÖR‡f–WvVB’Ò7vöf÷&ÖB†öbäf÷&ÖB’VÇ6R°¢7FF–2ôä4S¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÂÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R“°¢–bôä4Rç7v‡G'VRÂ÷&FW&–æs£¥&VÆ†VB’°¢G&6–æs£§v&â†f÷&ÖBÒöbäf÷&ÖBãÂ'&W6VçC¢ÆæRöbF†—2f÷&ÖB—2æ÷B6†÷vâ‡6–Böæ6R’"“°¢Ð¢&WGW&âæöæS°¢Ó°¢6öÖR‚‚b¢§ÆæRÂf–WvVBÂöbåv–GF‚2S3"Âöbä†V–v‡B’¢Ò¢æ6öÆÆV7B‚“°¢ÆWB÷vâÒ†FW62åv–GF‚2S3"ÂFW62ä†V–v‡B“°¢ÆWB‡v–GF‚Â†V–v‡B’Ò7&FS£¦÷WGWEöÖöFS£¦f÷%÷ÆæW2†÷vâÂ÷fW"æ—FW"‚’æÖ‡ÇÂ‡ã"Âã2’’“°¢–bÆ'ö6÷&S£¤äD•dUôõUEUBævWB‚’ÓÒ6öÖR‚f÷vâ’°¢7FF–2d•%5C¢7FC£§7–æ3£¤öæ6RÒ7FC£§7–æ3£¤öæ6S£¦æWr‚“°¢d•%5Bæ6ÆÅööæ6R‡ÇÂ&–çFÆâ‚'&W6öÇWF–öâF—FÆR&W6VçFVB·×‡·Ò&–Ö'’ÆæR"Â÷vâãÂ÷vâã’“°¢Ð¢òòF†Rf—'7BÆæR—26÷–VBv†W&R—B†2F†R–7GW&Rw26—¦RæBæð¢òòW‡÷7W&RF§W7FÖVçB—27F—fS²÷F†W'v—6R—B—2G&vâF‡&÷Vv‚ÆæW6à¢ÆWBv†öÆRÒ÷vâÓÒ‡v–GF‚Â†V–v‡B¢bb7&FS£§ÆæW3£¦W‡÷7W&Uö7F—fR‚¢bb7&FS£§ÆæW3£¦7V7E÷f–Ww÷'B…·v–GF‚Â†V–v‡EÒ’æ—5öæöæR‚“°¢–b÷fW"æ—5öV×G’‚’°¢7FF–2ôä4S¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÂÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R“°¢–bôä4Rç7v‡G'VRÂ÷&FW&–æs£¥&VÆ†VB’°¢G&6–æs£¦FV'Vr€¢f—'7BÒö÷vâÀ¢÷fW"Òö÷fW"æ—FW"‚’æÖ‡ÇÆæWÂ‡ÆæRã"ÂÆæRã2’’æ6öÆÆV7C££ÅfV3Åóãâ‚’À¢–7GW&RÒò‡v–GF‚Â†V–v‡B’À¢g&ÖRÀ¢'&W6VçC¢F†RF—FÆR&W6VçG2Ö÷&RF†âöæRÆæS²F†RÆFW"öæW2&R&ÆVæFVB÷fW"F†Rf—'7B ¢“°¢Ð¢Ð¢ÆWB×WB&W6VçFW"Ò6VÆbç&W6VçFW"æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢òòF†Rv–æF÷rF†R7v6†–âv2ÖFRf÷"6â&RFW7G&÷–VBgFW"—@¢òò‚33#S¢F†RF—FÆRw2f—'7Bv–æF÷rvVçBBg&ÖR2æBæ÷F†W"Föö°¢òò—G2Æ6R’â&W6VçG2FòFVBv–æF÷r6†÷ræ÷F†–ærÂ6òF†Rf—6–&ÆP¢òòöæR7F–VBv†—FS¢Ö¶RF†R7v6†–âv–âf÷"F†R7W'&VçBv–æF÷rà¢–bÆWB6öÖR‡’Ò&W6VçFW"æ5÷&Vb‚¢bbv–æF÷uöÆ—fR‡æ‡væB¢°¢G&6–æs£§v&â€¢‡væBÒf÷&ÖEö&w2‚'³§Ò"Âæ‡væBã’À¢g&ÖRÀ¢'7v6†–ã¢—G2v–æF÷rv2FW7G&÷–VC²Ö¶–ær—Bv–âf÷"F†RF—FÆRw27W'&VçBv–æF÷r ¢“°¢òò2&Vf÷&R&W6—¦S¢æ÷F†–æröb÷W'27F–ÆÂ†öÆG2&6²'VffW"à¢6WGFÆUöæ÷r…t…•õ5”ä2“°¢7&FS£¦FÇ76fs£¦&Vf÷&U÷&W6—¦R‚“°¢7&FS£§6Æfs£§&W6—¦–ær‚“°¢òòæ÷BF†Rv–æF÷r6†÷vâ–âç’Ö÷&S¢VçF–Â7v6†–â—2ÖFP¢òòf÷"æ÷F†W"ÂF†R†VÇW'2F†B&VB—Bf–æBæöæRà¢4„õtåô”âç7F÷&RƒÂ÷&FW&–æs£¥&VÆV6R“°¢§&W6VçFW"ÒæöæS°¢Ð¢–b&W6VçFW"æ—5öæöæR‚’°¢§&W6VçFW"ÒÖF6‚6VÆbç&W6VçFW"‡v–GF‚Â†V–v‡BÂf÷&ÖB’°¢ö²‡’Óâ6öÖR‡’À¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂ'7v6†–ã¢æ÷BÖFR"“°¢&WGW&âæöæS°¢Ð¢Ó°¢Ð¢ÆWBÒ&W6VçFW"æ5ö×WB‚“ó°¢–b‡çv–GF‚Âæ†V–v‡BÂæf÷&ÖB’Ò‡v–GF‚Â†V–v‡BÂf÷&ÖB’°¢òò&W6VçG26VçB†VB†öÆB&6²'VffW'2VçF–ÂF†W’†fR'Vâà¢6WGFÆUöæ÷r…t…•õ5”ä2“°¢7&FS£¦FÇ76fs£¦&Vf÷&U÷&W6—¦R‚“°¢7&FS£§6Æfs£§&W6—¦–ær‚“°¢òò4dUE“¢æò&6²'VffW"—2†VÆC²WfW'’7V&Ö—76–öâv2v—FVBf÷"à¢ÆWB&W6—¦VBÒVç6fR°¢ç7vö6†–à¢å&W6—¦T'VffW'2†'VffW'2‚’Âv–GF‚Â†V–v‡BÂf÷&ÖBÂ7vö6†–åöfÆw2‚’¢Ó°¢ÖF6‚&W6—¦VB°¢ö²‚‚’’Óâ°¢‡çv–GF‚Âæ†V–v‡BÂæf÷&ÖB’Ò‡v–GF‚Â†V–v‡BÂf÷&ÖB“°¢õUEUEõ4•¤Rç7F÷&R€¢ScC£¦g&öÒ‡v–GF‚’ÃÂ3"ÂScC£¦g&öÒ††V–v‡B’À¢÷&FW&–æs£¥&VÆ†VBÀ¢“°¢7&FS£¦†G#£¦Ç•÷7vö6†–â‚gç7vö6†–âÂf÷&ÖB“°¢G&6–æs£¦–æfò€¢v–GF‚À¢†V–v‡BÀ¢f÷&ÖBÒf÷&ÖBãÀ¢g&ÖRÀ¢'7v6†–ã¢'VffW'2ÖFRv–âf÷"æ÷F†W"6—¦R÷"f÷&ÖB ¢“°¢6VÆbæÆöu÷f–FVõöÖVÖ÷'’‚'&–v‡BgFW"F†R7v6†–âw2'VffW'2vW&RÖFRv–â"“°¢Ð¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂv–GF‚Â†V–v‡BÂ'7v6†–ã¢æ÷B&W6—¦VB"“°¢&WGW&âæöæS°¢Ð¢Ð¢Ð¢òòg&ÖRvVæW&F–öâ6†÷w2F†Rg&ÖR—G6VÆbÂ&V†–æBF†Rg&ÖW2—@¢òòvVæW&FW2&Vf÷&R—BÂVæÆW72F†Rg&ÖR—2&VB&6²Böæ6Rà¢ÆWB&VEöæ÷rÒ7&FS£¦6GW&S£§vçFVB†g&ÖR’ÇÂ7&FS£¦6GW&S£¦Æ—7FVB†g&ÖR“°¢ÆWBÆ–C¢fV3Æ7&FS£¦FÇ76fs£¤÷fW#âÒ÷fW"æ—FW"‚’æÖ‡ÇÆæWÂ‡ÆæRãÂÆæRã’’æ6öÆÆV7B‚“°¢òò7G&VÖÆ–æRw2g&ÖRvVæW&F–öâ†7&FS£§6Æfv“¢F†R7v6†–â—0¢òò—G2÷vâæBvVæW&FW2B÷W"&W6VçC²Æ'w2÷vâ7F—2÷WBà¢ÆWB7G&VÖÆ–æRÒ7&FS£§6Æfs£¦Æ—fR‚“°¢–b7G&VÖÆ–æP¢bb7&FS£¦FÇ76fs£§&W6VçB‡6VÆbÂgç7vö6†–âÂ6†÷vâÂfÆ–BÂ¶÷vâãÂ÷vâãÒÂ·v–GF‚Â†V–v‡EÒÂf÷&ÖBÂ&VEöæ÷r¢°¢æÖWFW"æg&ÖR‡æ‡væB“°¢&WGW&â6öÖR†fÇ6R“°¢Ð¢òò4dUE“¢÷W"7v6†–âÂÆ—7BæBÆ—fR6÷W&6RFW‡GW&Rà¢Vç6fR°¢ÆWB–æFW‚Òç7vö6†–âävWD7W'&VçD&6´'VffW$–æFW‚‚“°¢ÆWBö²†&6²’Òç7vö6†–âävWD'VffW#££Ä”C4C%&W6÷W&6Sâ†–æFW‚’VÇ6R°¢&WGW&âæöæS°¢Ó°¢òò6VçB†VB…¶ÆFVÒ’VæÆW72F†Rg&ÖR—2Fò&P¢òò&VB&6²Böæ6R†6fVB÷"Æ—7FVBg&ÖR“¢F†VâÆ—7Bö`¢òò—G2÷vâÂöæRv†÷6RÆ7BfÆ–v‡B†2f–æ—6†VB÷"æWröæRà¢ÆWB×WB—"Ò°¢ÆWB6Æ÷BÒ–bÆFR‚’bb&VEöæ÷r°¢ÆWBf–æ—6†VBÒd”ä•4„TBæÆöB„÷&FW&–æs£¤7V—&R“°¢—"Òæ†VBæ—FW"‚’æf–ÇFW"‡Â…òÂfÆ÷vâ—Â¦fÆ÷vââf–æ—6†VB’æ6÷VçB‚’2ScC°¢æ†VBæ—FW"‚’ç÷6—F–öâ‡Â…òÂfÆ÷vâ—Â¦fÆ÷vâÃÒf–æ—6†VB’æ÷%öVÇ6R‡ÇÂ°¢ÆWBÆ—7BÒ6VÆbææWuöÆ—7B‚’æö²‚“ó°¢Æ—7Bæ6Æ÷6R‚“°¢æ†VBçW6‚‚†Æ—7BÂ’“°¢6öÖR‡æ†VBæÆVâ‚’Ò¢Ò¢ÒVÇ6R°¢æöæP¢Ó°¢ÆWB6÷’ÒÖF6‚6Æ÷B°¢6öÖR†’’Óâgæ†VE¶•ÒãÀ¢æöæRÓâgæ6÷’À¢Ó°¢6÷’ç&W6WB‚“°¢ÆWBÆ—7BÒf6÷’æÆ—7C°¢òò—G26&BF–ÖRVæFW"—G2÷vâæÖS²—BvöW2v—F‚F†P¢òò7V&Ö—76–öâÖFRöb—B&VÆ÷r†7&FS£¦6&G¦öæW3£¦Æ–W&’à¢7&FS£¦6&G¦öæW3£¦Æ–W"†Æ—7BÂfÇ6RÂ&Æ–W#¢F†R&W6VçBw26÷’"“°¢ÆWB&VG2Ò–bv†öÆR²7&FS£¦&'&–W'3£¤44U55ô4õ•õ4õU$4RÒVÇ6R²7&FS£¦&'&–W'3£¤44U55õ4„DU%õ$U4õU$4RÓ°¢ÆWB†×WB&VBÂ×WBVç&VB’Ò7&FS£¦&'&–W'3£¦'&6¶WB‡6†÷vâÂ&VG2“°¢f÷"ÆæR–âf÷fW"°¢ÆWB‡F†W&RÂg&öÒ’Ò7&FS£¦&'&–W'3£¦'&6¶WB‡ÆæRãÂ7&FS£¦&'&–W'3£¤44U55õ4„DU%õ$U4õU$4R“°¢&VBæW‡FVæB‡F†W&R“°¢Vç&VBæW‡FVæB†g&öÒ“°¢Ð¢7&FS£¦&'&–W'3£§&V6÷&E÷FW‡GW&W2†Æ—7BÂg&VB“°¢òòF†R–7GW&S¢F†Rf—'7BÆæRÂF†VâF†R÷F†W'2÷fW"—Bâv—F€¢òòÆæW2G&vâÂ6fVBg&ÖR—2&VBg&öÒF†R–7GW&Rà¢ÆWBG&vâÒv†öÆRÇÂ÷fW"æ—5öV×G’‚“°¢ÆWB×WB7FFRÒC4C%õ$U4õU$4Uõ5DDUõ$U4TåC°¢ÆWBFòÒÇ7FFS¢f×WBC4C%õ$U4õU$4Uõ5DDU2ÂæW‡C¢C4C%õ$U4õU$4Uõ5DDU7Â°¢Æ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ‚f&6²Â§7FFRÂæW‡B•Ò“°¢§7FFRÒæW‡C°¢Ó°¢–bv†öÆR°¢Fò‚f×WB7FFRÂC4C%õ$U4õU$4Uõ5DDUô4õ•ôDU5B“°¢Æ—7Bä6÷•&W6÷W&6R‚f&6²ÂFW‡GW&R“°¢Ð¢–bG&vâ°¢Fò‚f×WB7FFRÂC4C%õ$U4õU$4Uõ5DDUõ$TäDU%õD$tUB“°¢–bv†öÆR°¢7&FS£§ÆæW3£§&V6÷&B‡6VÆbÂÆ—7BÂf&6²Â·v–GF‚Â†V–v‡EÒÂf÷&ÖBÂFW‡GW&RÂf÷&ÖBÂfÇ6R“°¢Ð¢f÷"ÆæR–âf÷fW"°¢7&FS£§ÆæW3£§&V6÷&B‡6VÆbÂÆ—7BÂf&6²Â·v–GF‚Â†V–v‡EÒÂf÷&ÖBÂgÆæRãçFW‡GW&RÂÆæRãÂG'VR“°¢Ð¢Ð¢ÆWB6GW&RÒ7&FS£¦6GW&S£§vçFVB†g&ÖR¢çF†Vâ‡ÇÂ°¢–bG&vâ°¢Fò‚f×WB7FFRÂC4C%õ$U4õU$4Uõ5DDUô4õ•õ4õU$4R“°¢7&FS£¦6GW&S£§&VEö&6²‚g6VÆbæFWf–6RÂÆ—7BÂf&6²¢ÒVÇ6R°¢7&FS£¦6GW&S£§&VEö&6²‚g6VÆbæFWf–6RÂÆ—7BÂFW‡GW&R¢Ð¢Ò¢æfÆGFVâ‚“°¢ÆWB÷fW&Æ•÷6†÷vâÒ7&FS£¦÷fW&Æ“£§6†÷vâ‚“°¢ÆWB‡Fõö÷fW&Æ’ÂFõ÷&W6VçB’Ò&W6VçEö&6µöVæE÷G&ç6—F–öç2‡7FFRÂ÷fW&Æ•÷6†÷vâ“°¢–bÆWB6öÖR‚†&Vf÷&RÂgFW"’’ÒFõö÷fW&Æ’°¢FV'Vuö76W'EöW†&Vf÷&RÂ7FFR“°¢Æ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ‚f&6²Â&Vf÷&RÂgFW"•Ò“°¢Ð¢òòF†RÆ–W"w2æVÂ÷fW"F†Rg&ÖRÂ–böæR6†÷w2à¢ÆWB÷fW&Æ’Ð¢–b÷fW&Æ•÷6†÷vâ²7&FS£¦÷fW&Æ“£§&V6÷&B‡6VÆbÂÆ—7BÂf&6²Âf÷&ÖBÂv–GF‚Â†V–v‡B’ÒVÇ6R²æöæRÓ°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB&ö&RÒ–b6Æ÷Bæ—5÷6öÖR‚’²æöæRÒVÇ6R²7&FS£¦6GW&S£§&ö&R‚g6VÆbæFWf–6RÂÆ—7BÂFW‡GW&R’Ó°¢òòF–væ÷7F–73¢&÷w2f÷"F†R72&V6÷&FW"w2fÆ6‚FWFV7F÷"à¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢ÆWB&÷w2Ò7&FS£§77&V3£§&÷w2†Æ—7BÂFW‡GW&RÂg&ÖR“°¢7&FS£¦&'&–W'3£§&V6÷&E÷FW‡GW&W2†Æ—7BÂgVç&VB“°¢–bÆWB6öÖR‚†&Vf÷&RÂgFW"’’ÒFõ÷&W6VçB°¢Æ—7Bå&W6÷W&6T&'&–W"‚e·G&ç6—F–öâ‚f&6²Â&Vf÷&RÂgFW"•Ò“°¢Ð¢7&FS£¦6&G¦öæW3£¦Æ–W%ö6Æ÷6R†Æ—7B“°¢6÷’æ6Æ÷6R‚“°¢ÆWBfÆ÷vâÒÖF6‚6Æ÷B°¢6öÖR†’’Óâ°¢ÆWBFW‡GW&W2Ò7FC£¦—FW#£¦öæ6R‡7FC£§G#£¦g&öÕ÷&Vb‡6†÷vâ’2W6—¦R¢æ6†–â†÷fW"æ—FW"‚’æÖ‡ÇÆæWÂ7FC£§G#£¦g&öÕ÷&Vb‡ÆæRã’2W6—¦R’“°¢ÆWBfÆ÷vâÒ6VÆbæW†V7WFUö÷vâ†6÷’ÂFW‡GW&W2“°¢æ†VE¶•ÒãÒfÆ÷vã°¢fÆ÷và¢Ð¢æöæRÓâ°¢6VÆbæW†V7WFR‚e¶6÷•Ò“°¢ ¢Ð¢Ó°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7&FS£§77&V3£§&÷w5÷6VçB‡&÷w2ÂfÆ÷vâ“°¢–bÆWB6öÖR‡æVÂ’Ò÷fW&Æ’°¢òòVçF–ÂF†RÆ—7BF†B6÷–W2g&öÒ—B†2'Vâà¢&WF—&R‡æVÂ“°¢Ð¢–bÆWB6öÖR‚†'VffW"Âfö÷G&–çB’’Ò6GW&R°¢7&FS£¦6GW&S£§6fU÷&VEö&6²†g&ÖRÂf'VffW"Âffö÷G&–çB“°¢Ð¢°¢ÆWB÷¦öæRÒÆ'÷G&7“£§¦öæR‚'7v6†–â&W6VçB"“°¢ÆWB6ÆÆVBÒ7FC£§F–ÖS£¤–ç7FçC£¦æ÷r‚“°¢–b7G&VÖÆ–æR°¢7&FS£§6Æfs£¦&Vf÷&U÷&W6VçB†7&FS£§&VfÆWƒ£§&W6VçF–ær‚’Â·v–GF‚Â†V–v‡EÒ“°¢Ð¢&W6VçFVB‡ç7vö6†–âå&W6VçBƒÂ&W6VçEöfÆw2‚’’“°¢–b7G&VÖÆ–æR°¢7&FS£§6Æfs£¦gFW%÷&W6VçB‚“°¢Ð¢–bfÆ÷vâÒ°¢&W6VçEö†VB†fÆ÷vâÂ—"Â6ÆÆVBæVÆ6VB‚’“°¢Ð¢Ð¢æÖWFW"æg&ÖR‡æ‡væB“°¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢&WGW&â6öÖR‡&ö&Ræ—5÷6öÖUöæB‡Æ'Â7&FS£¦6GW&S£¦&Æ6²‚f"’’“°¢5¶6fr†æ÷B†fVGW&RÒ&F–væ÷7F–72"’•Ð¢6öÖR†fÇ6R¢Ð¢Ð ¢fâ&W6VçFW"€¢g6VÆbÀ¢v–GFƒ¢S3"À¢†V–v‡C¢S3"À¢f÷&ÖC¢E„t•ôdõ$ÔBÀ¢’Óâv–æF÷w3£¦6÷&S£¥&W7VÇCÅ&W6VçFW#â°¢ÆWB‡væBÒÖF6‚F—FÆU÷v–æF÷r‚’°¢6öÖR†‡væB’Óâ‡væBÀ¢æöæRÓâv–æF÷r‡v–GF‚Â†V–v‡B“òÀ¢Ó°¢6VÆbæÆöu÷f–FVõöÖVÖ÷'’‚'&–v‡B&Vf÷&RF†R7v6†–â—2ÖFR"“°¢òò4dUE“¢Æ–âö&¦V7B7&VF–öâf÷"÷W"v–æF÷rà¢Vç6fR°¢ÆWBf7F÷'“¢”E„t”f7F÷'“"Ò7&VFTE„t”f7F÷'“"„E„t•ô5$TDUôd5Dõ%•ôdÄu2ƒ’“ó°¢òò&W6VçG2F†BF†R67&VVâw2&Vg&W6‚FöW2æ÷B†öÆBÂv†W&RF†P¢òò7—7FVÒ†2F†VÒ…¶DT$”ävÒ’à¢ÆWB×WBFV&–ærÒv–æF÷w3£¦6÷&S£¤$ôôÂƒ“°¢ÆWB6¶VBÒf7F÷'’æ67C££Ä”E„t”f7F÷'“Sâ‚’ææE÷F†Vâ‡ÆgÂ°¢bä6†V6´fVGW&U7W÷'B€¢E„t•ôdTEU$Uõ$U4TåEôÄÄõuõDT$”ärÀ¢7FC£§G#£¦g&öÕö×WB‚f×WBFV&–ær’æ67B‚’À¢7FC£¦ÖVÓ£§6—¦Uööc££Çv–æF÷w3£¦6÷&S£¤$ôôÃâ‚’2S3"À¢¢Ò“°¢ÆWBæõ÷FV&–ærÒ7FC£¦Vçc£§f"‚$Ä%ôäõõDT$”är"¢æö²‚¢æ—5÷6öÖUöæB‡ÇgÂÖF6†W2‡bçG&–Ò‚’çFõö66–•öÆ÷vW&66R‚’æ5÷7G"‚’Â#"Â&öâ"Â'G'VR"’“°¢òòÇ6òF—6&ÆRÄÄõuõDT$”ärWFöÖF–6ÆÇ’–b7v6†–âW†6VVG2Ööæ—F÷"&W6öÇWF–öà¢òò†RærâÂ3ƒCƒ#cöâ#ScƒCC#C‡¢E42F—7Æ’’Fò&WfVçBæò6–væÂöâÇB´VçFW"à¢ÆWB÷fW'6—¦VBÒ°¢W6Rv–æF÷w3£¥v–ã3#£¤w&†–73£¤vF“£§´vWDÖöæ—F÷$–æfõrÂÔôä•Dõ%ôDTdTÅEDôäT$U5BÂÔôä•Dõ$”ädòÂÖöæ—F÷$g&öÕv–æF÷wÓ°¢5¶Æ–æ²†æÖRÒ'W6W#3""•Ð¢Vç6fRW‡FW&â'7—7FVÒ"°¢fâ6WEF‡&VDG”v&VæW746öçFW‡B†6öçFW‡C¢—6—¦R’Óâ—6—¦S°¢Ð¢òòòE•ôt$TäU55ô4ôåDU…EõU%ôÔôä•Dõ%ôt$Uõc&à¢6öç7BU%ôÔôä•Dõ#¢—6—¦RÒÓC°¢òòF†RÖöæ—F÷"–â—G2÷vâ—†VÇ2Â2F†R7v6†–âw2&RÂv†FWfW ¢òòF†R&ö6W72FV6Æ&VBöb—G6VÆb†öæRF†BFV6Æ&VBæ÷F†–ær—2FöÆ@¢òòÖöæ—F÷"66ÆVB'’—G2E’’à¢ÆWB×WBÖ’ÒÔôä•Dõ$”ädò²6%6—¦S¢6—¦Uööc££ÄÔôä•Dõ$”ädóâ‚’2S3"ÂâäFVfVÇC£¦FVfVÇB‚’Ó°¢ÆWBv2Ò6WEF‡&VDG”v&VæW746öçFW‡B…U%ôÔôä•Dõ"“°¢ÆWB¶æ÷vâÒvWDÖöæ—F÷$–æfõr„Ööæ—F÷$g&öÕv–æF÷r†‡væBÂÔôä•Dõ%ôDTdTÅEDôäT$U5B’Âf×WBÖ’’æ5ö&ööÂ‚“°¢–bv2Ò°¢6WEF‡&VDG”v&VæW746öçFW‡B‡v2“°¢Ð¢–b¶æ÷vâ°¢ÆWB×rÒ†Ö’ç&4Ööæ—F÷"ç&–v‡BÒÖ’ç&4Ööæ—F÷"æÆVgB’æÖ‚ƒ’2S3#°¢ÆWBÖ‚Ò†Ö’ç&4Ööæ—F÷"æ&÷GFöÒÒÖ’ç&4Ööæ—F÷"çF÷’æÖ‚ƒ’2S3#°¢G&6–æs£¦–æfò€¢'7v6†–â·v–GF‡×‡¶†V–v‡GÒöâ¶×w×‡¶Ö‡ÒÖöæ—F÷'·Ò"À¢–bv–GF‚â×rÇÂ†V–v‡BâÖ‚°¢"†Æ&vW"F†âF†RÖöæ—F÷#¢66ÆVBF÷vâFò6†÷r’ ¢ÒVÇ6R°¢" ¢Ð¢“°¢v–GF‚â×rÇÂ†V–v‡BâÖ€¢ÒVÇ6R°¢fÇ6P¢Ð¢Ó°¢õdU%4•¤TEõ5t4„”âç7F÷&R†÷fW'6—¦VBÂ÷&FW&–æs£¥&VÆ†VB“°¢$U4TåEõt”äDõrç7F÷&R†‡væBã2—6—¦RÂ÷&FW&–æs£¥&VÆ†VB“°¢õUEUEõ4•¤Rç7F÷&R€¢ScC£¦g&öÒ‡v–GF‚’ÃÂ3"ÂScC£¦g&öÒ††V–v‡B’À¢÷&FW&–æs£¥&VÆ†VBÀ¢“°¢DT$”ärç7F÷&R€¢æõ÷FV&–ærbb÷fW'6—¦VBbb6¶VBæ—5öö²‚’bbFV&–æræ5ö&ööÂ‚’À¢÷&FW&–æs£¥&VÆ†VBÀ¢“°¢ÆWBFW62ÒE„t•õ5tô4„”åôDU43°¢v–GFƒ¢v–GF‚À¢†V–v‡C¢†V–v‡BÀ¢f÷&ÖC¢f÷&ÖBÀ¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42°¢6÷VçC¢À¢VÆ—G“¢À¢ÒÀ¢'VffW%W6vS¢E„t•õU4tUõ$TäDU%õD$tUEôõUEUBÀ¢'VffW$6÷VçC¢'VffW'2‚’À¢7vVffV7C¢E„t•õ5tôTddT5EôdÄ•ôD•44$BÀ¢fÆw3¢7vö6†–åöfÆw2‚’ã2S3"À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢òòv—F‚7G&VÖÆ–æRw2g&ÖRvVæW&F–öã¢F‡&÷Vv‚—G2f7F÷'’&÷‡¢òòæBöâ—G2VWVR&÷‡’Â6òF†R7v6†–â—2—G2&÷‡’à¢ÆWB&÷†–VBÒ7&FS£§6Æfs£§7vö6†–åöf7F÷'’‚ff7F÷'’’æÖ‡Â‡&÷‡’ÂVWVR—Â°¢&÷‡’ä7&VFU7v6†–äf÷$‡væB‚gVWVRÂ‡væBÂfFW62ÂæöæRÂæöæR’ææE÷F†Vâ‡Ç7Â2æ67C££Ä”E„t•7v6†–ã3â‚’¢Ò“°¢ÆWB7vö6†–âÒÖF6‚&÷†–VB°¢6öÖR„ö²‡7vö6†–â’’Óâ°¢7&FS£§6Æfs£§7vö6†–åöÖFR‡G'VRÂæöæR“°¢7vö6†–à¢Ð¢6öÖR„W'"†R’’Óâ°¢7&FS£§6Æfs£§7vö6†–åöÖFR†fÇ6RÂ6öÖR‚fR’“°¢f7F÷'¢ä7&VFU7v6†–äf÷$‡væB‚g6VÆbçVWVW5¶7&FS£§VWVW3£¤u$„”55ÒÂ‡væBÂfFW62ÂæöæRÂæöæR“ð¢æ67C££Ä”E„t•7v6†–ã3â‚“ð¢Ð¢æöæRÓâf7F÷'¢ä7&VFU7v6†–äf÷$‡væB‚g6VÆbçVWVW5¶7&FS£§VWVW3£¤u$„”55ÒÂ‡væBÂfFW62ÂæöæRÂæöæR“ð¢æ67C££Ä”E„t•7v6†–ã3â‚“òÀ¢Ó°¢7&FS£¦†G#£¦Ç•÷7vö6†–â‚g7vö6†–âÂf÷&ÖB“°¢òòE„t’w2÷vâÇB´VçFW"WG2F†R7v6†–â–çFò—G2gVÆÂ×67&VVà¢òò7FFRÂv†W&RfÆ—ÖÖöFVÂ7v6†–â&W6VçG2æ÷F†–ærVçF–À¢òò—G2'VffW'2&RÖFRv–âf÷"F†R67&VVã²÷W'2föÆÆ÷rF†P¢òòF—FÆRw2–7GW&RâF†RÆ–W"F¶W2F†R¶W’—G6VÆ`¢òò…¶ÇEöVçFW&Ò’âöâF†Rf7F÷'’F†R7v6†–âæÖW22—G0¢òò&VçBÂv†–6‚—2F†RöæRv†÷6R76ö6–F–öâ6÷VçG2à¢ÆWB76ö6–FVBÒ7vö6†–à¢ävWE&VçC££Ä”E„t”f7F÷'“â‚¢ææE÷F†Vâ‡Ç&VçGÂ&VçBäÖ¶Uv–æF÷t76ö6–F–öâ†‡væBÂE„t•ôÕtôäõôÅEôTåDU"’“°¢–bÆWBW'"†R’Ò76ö6–FVB°¢G&6–æs£§v&â†W'&÷"ÒVRÂ'v–æF÷s¢E„t’7F–ÆÂ†æFÆW2ÇB´VçFW"†—G2gVÆÂ×67&VVâ7FFR6†÷w2æ÷F†–ær’"“°¢Ð¢4„õtåô”âç7F÷&R†‡væBã2W6—¦RÂ÷&FW&–æs£¥&VÆV6R“°¢òòÇ’7F'GWF—7Æ’ÖöFR†Ä%ôD•5Ä•ôÔôDSÖ&÷&FW&ÆW77ÆgVÆÇ67&VVçÇv–æF÷vVF¢òò7–æ6‡&öæ÷W6Ç’f–÷7DÖW76vUrFòF†Rv–æF÷rF‡&VB6òvRæWfW"FVFÆö6²F†P¢òòv–ã3"ÖW76vRÆö÷g&öÒF†R&VæFW"F‡&VB„—77VR33bv–æR"3#2’à¢ÆWBF—7Æ•öÖöFRÒ7FC£¦Vçc£§f"‚$Ä%ôD•5Ä•ôÔôDR"¢æ÷%öVÇ6R‡Å÷Â7FC£¦Vçc£§f"‚$D$äU%ôD•5Ä•ôÔôDR"’¢çVçw&ö÷%öFVfVÇB‚¢çG&–Ò‚¢çFõö66–•öÆ÷vW&66R‚“°¢ÖF6‚F—7Æ•öÖöFRæ5÷7G"‚’°¢&&÷&FW&ÆW72"Â&&÷&FW&ÆW72ÖgVÆÇ67&VVâ"Â&&÷&FW&ÆW75ögVÆÇ67&VVâ"Â&gVÆÇ67&VVâ"Â&W†6ÇW6—fR"Óâ°¢ÆWBòÒv–æF÷w3£¥v–ã3#£¥T“£¥v–æF÷w4æDÖW76v–æs£¥÷7DÖW76vUr€¢6öÖR†‡væB’À¢tÕôô$õ$DU$ÄU52À¢v–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¥u$Òƒ’À¢v–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¤Å$Òƒ’À¢“°¢G&6–æs£¦–æfò€¢ÖöFRÒVF—7Æ•öÖöFRÀ¢&F—7Æ’ÖöFS¢&÷&FW&ÆW72gVÆÇ67&VVâVWVVBöâv–æF÷rF‡&VB ¢“°¢Ð¢òÓâ·Ð¢Ð¢ÆWB6÷’Ò6VÆbææWuöÆ—7B‚“ó°¢6÷’æ6Æ÷6R‚“°¢G&6–æs£¦–æfò€¢v–GF‚À¢†V–v‡BÀ¢f÷&ÖBÒf÷&ÖBãÀ¢FV&–ærÒDT$”äræÆöB„÷&FW&–æs£¥&VÆ†VB’À¢'7v6†–ã¢&W6VçF–ærFòv–æF÷r ¢“°¢6VÆbæÆöu÷f–FVõöÖVÖ÷'’‚'&–v‡BgFW"F†R7v6†–â—2ÖFR"“°¢ö²…&W6VçFW"°¢7vö6†–âÀ¢v–GF‚À¢†V–v‡BÀ¢f÷&ÖBÀ¢6÷’À¢†VC¢fV3£¦æWr‚’À¢‡væBÀ¢ÖWFW#¢ÖWFW#£¦æWr‚’À¢Ò¢Ð¢Ð§Ð ¢òòòf—6–&ÆRF÷ÖÆWfVÂv–æF÷röbF†—2&ö6W73¢F†RöæRF†RF—FÆRÖFRÂ–`¢òòò—BÖFRöæRà¢òòòv†WF†W"‡væF7F–ÆÂæÖW2v–æF÷r†—5v–æF÷v’à¦fâv–æF÷uöÆ—fR†‡væC¢…täB’Óâ&ööÂ°¢òò4dUE“¢—5v–æF÷vF¶W2ç’†æFÆRæBöæÇ’6·2v†WF†W"—B—2v–æF÷rà¢Vç6fR²—5v–æF÷r…6öÖR†‡væB’’Òæ5ö&ööÂ‚§Ð ¦fâF—FÆU÷v–æF÷r‚’Óâ÷F–öãÄ…täCâ°¢W‡FW&â'7—7FVÒ"fâf—6—B†‡væC¢…täBÂf÷VæC¢Å$Ò’Óâv–æF÷w3£¦6÷&S£¤$ôôÂ°¢ÆWB×WB&ö6W72Ò°¢òò4dUE“¢v–æF÷r†æFÆRg&öÒF†RVçVÖW&F–öã²f÷VæF—2÷W'2à¢Vç6fR°¢vWEv–æF÷uF‡&VE&ö6W74–B†‡væBÂ6öÖR‚f×WB&ö6W72’“°¢–b&ö6W72ÓÒv–æF÷w3£¥v–ã3#£¥7—7FVÓ£¥F‡&VF–æs£¤vWD7W'&VçE&ö6W74–B‚¢bb—5v–æF÷uf—6–&ÆR†‡væB’æ5ö&ööÂ‚¢°¢¢†f÷VæBã2¦×WB÷F–öãÄ…täCâ’Ò6öÖR†‡væB“°¢&WGW&âfÇ6Ræ–çFò‚“°¢Ð¢Ð¢G'VRæ–çFò‚¢Ð¢ÆWB×WBf÷VæC¢÷F–öãÄ…täCâÒæöæS°¢òò4dUE“¢F†R6ÆÆ&6²öæÇ’w&—FW2f÷VæFÂv†–6‚÷WFÆ—fW2F†R6ÆÂà¢ÆWBòÒVç6fR²VçVÕv–æF÷w2…6öÖR‡f—6—B’ÂÅ$Ò‚g&r×WBf÷VæB2—6—¦R’’Ó°¢f÷Væ@§Ð ¢òòòF†Rv–æF÷rF†R7v6†–â6†÷w2F†R–7GW&R–ã²&Vf÷&RF†W&R—2öæRà§7FF–24„õtåô”ã¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5W6—¦RÒ7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5W6—¦S£¦æWrƒ“° ¢òòò6Æ–VçBÖ&VF–ÖVç6–öç2†·v–GF‚Â†V–v‡EÖ’öbF†Rv–æF÷rF†R7v6†–â&W6VçG2–çFòà§V"†7&FR’fâ6†÷våö6Æ–VçE÷6—¦R‚’Óâ÷F–öãÅ·S3#²%Óâ°¢ÆWB‡væBÒ…täB…4„õtåô”âæÆöB„÷&FW&–æs£¤7V—&R’2¦×WBò“°¢–b‡væBãæ—5öçVÆÂ‚’°¢&WGW&âæöæS°¢Ð¢ÆWB×WB&2Ò$T5C£¦FVfVÇB‚“°¢òò4dUE“¢Æ–â6Æ–VçB×&V7BVW'’öâF†R&W6VçFF–öâv–æF÷rà¢–bVç6fR²vWD6Æ–VçE&V7B†‡væBÂf×WB&2’Òæ—5öW'"‚’°¢&WGW&âæöæS°¢Ð¢ÆWBrÒ‡&2ç&–v‡BÒ&2æÆVgB’æÖ‚ƒ’2S3#°¢ÆWB‚Ò‡&2æ&÷GFöÒÒ&2çF÷’æÖ‚ƒ’2S3#°¢‡râbb‚â’çF†Vå÷6öÖR…·rÂ…Ò§Ð ¢òòòF†RE’öbF†RÖöæ—F÷"F†R–7GW&Rw2v–æF÷r—2öâÂæBF†R†V–v‡BöbF†P¢òòòv–æF÷rw26Æ–VçB&V–âF†BÖöæ—F÷"w2—†VÇ3¢f÷"F†R6—¦Röbv†BF†P¢òòòÆ–W"G&w2÷fW"F†R–7GW&R†7&FS£¦÷fW&Æ–’â6¶VB2F‡&VBF†@¢òòò¶æ÷w2V6‚Ööæ—F÷"w2E’Âv†FWfW"F†R&ö6W72FV6Æ&VBöb—G6VÆb†öæP¢òòòF†BFV6Æ&VBæ÷F†–ær—2FöÆB“bæB6Æ–VçB&V66ÆVBFòÖF6‚’à§V"†7&FR’fâ6†÷våöG’‚’Óâ÷F–öãÂ‡S3"ÂS3"“â°¢W6Rv–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¥$T5C°¢W6Rv–æF÷w3£¥v–ã3#£¤w&†–73£¤vF“£§´Ôôä•Dõ%ôDTdTÅEDôäT$U5BÂÖöæ—F÷$g&öÕv–æF÷wÓ°¢W6Rv–æF÷w3£¥v–ã3#£¥T“£¥v–æF÷w4æDÖW76v–æs£¤vWD6Æ–VçE&V7C°¢5¶Æ–æ²†æÖRÒ'W6W#3""•Ð¢Vç6fRW‡FW&â'7—7FVÒ"°¢fâ6WEF‡&VDG”v&VæW746öçFW‡B†6öçFW‡C¢—6—¦R’Óâ—6—¦S°¢Ð¢5¶Æ–æ²†æÖRÒ'6†6÷&R"•Ð¢Vç6fRW‡FW&â'7—7FVÒ"°¢fâvWDG”f÷$Ööæ—F÷"†Ööæ—F÷#¢¦×WB7FC£¦ff“£¦5÷fö–BÂ¶–æC¢S3"Âƒ¢¦×WBS3"Â“¢¦×WBS3"’Óâ“3#°¢Ð¢òòòE•ôt$TäU55ô4ôåDU…EõU%ôÔôä•Dõ%ôt$Uõc&à¢6öç7BU%ôÔôä•Dõ#¢—6—¦RÒÓC°¢òòòÔEEôTddT5D•dUôE–à¢6öç7BTddT5D•dS¢S3"Ò°¢ÆWB‡væBÒ…täB…4„õtåô”âæÆöB„÷&FW&–æs£¤7V—&R’2¦×WBò“°¢–b‡væBãæ—5öçVÆÂ‚’°¢&WGW&âæöæS°¢Ð¢òò4dUE“¢Æ–âVW&–W2öbv–æF÷röbF†—2&ö6W73²F†RF‡&VBw0¢òò6öçFW‡B—2WB&6²2—Bv2à¢Vç6fR°¢ÆWBv2Ò6WEF‡&VDG”v&VæW746öçFW‡B…U%ôÔôä•Dõ"“°¢ÆWB†×WB‚Â×WB’’ÒƒS3"ÂS3"“°¢ÆWB6¶VBÒvWDG”f÷$Ööæ—F÷"„Ööæ—F÷$g&öÕv–æF÷r†‡væBÂÔôä•Dõ%ôDTdTÅEDôäT$U5B’ãÂTddT5D•dRÂf×WB‚Âf×WB’“°¢ÆWB×WB6Æ–VçBÒ$T5C£¦FVfVÇB‚“°¢ÆWB6—¦VBÒvWD6Æ–VçE&V7B†‡væBÂf×WB6Æ–VçB“°¢–bv2Ò°¢6WEF‡&VDG”v&VæW746öçFW‡B‡v2“°¢Ð¢†6¶VBãÒbb’âbb6—¦VBæ—5öö²‚’bb6Æ–VçBæ&÷GFöÒâ6Æ–VçBçF÷’çF†Vâ‡ÇÂ‡’Â†6Æ–VçBæ&÷GFöÒÒ6Æ–VçBçF÷’2S3"’¢Ð§Ð ¢òòòF†R&W7VÇBöb7v6†–âw2&W6VçC¢öæR÷F†W"F†âÆ–â7V66W72—0¢òòò6–Böæ6Rf÷"V6‚&W7VÇBÂ6–æ6R7v6†–âF†B6†÷w2æ÷F†–ær6—0¢òòòv‡’öæÇ’F†W&Rà§V"†7&FR’fâ&W6VçFVB‡&W7VÇC¢v–æF÷w3£¦6÷&S£¤…$U5TÅB’°¢7&FS£¦÷fW&Æ“£§W&c£§&W6VçFVB‚“°¢–b&W7VÇBãÓÒ°¢&WGW&ã°¢Ð¢7FF–24”C¢×WFWƒÅfV3Æ“3#ãâÒ×WFWƒ£¦æWr…fV3£¦æWr‚’“°¢ÆWB×WB6–BÒ4”BæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢–b6–Bæ6öçF–ç2‚g&W7VÇBã’°¢6–BçW6‚‡&W7VÇBã“°¢G&6–æs£§v&â€¢&W7VÇBÒf÷&ÖEö&w2‚'³¢3‡Ò"Â&W7VÇBã2S3"’À¢ÖW76vRÒW&W7VÇBæÖW76vR‚’À¢'7v6†–ã¢&W6VçBF–Bæ÷BÆ–æÇ’7V66VVB‡6–Böæ6RW"&W7VÇB’ ¢“°¢Ð§Ð ¢òòòv†BÆ—7Bæ÷FW22—G2Æ7BW6RöbFW‡GW&Rf÷"WfW'’W6RF†@¢òòò&VG2—B…¶W6Uö6Æ76Ò“¢'’6†FW'2F‡&÷Vv‚f–Wr†&÷F‚6†FW"&V@¢òòò7FFW2’Â'’FWF‚f–WrF†Bw&—FW2æòÆæR‡F†RFWF‚&VB7FFR’À¢òòò26÷’w2÷"&W6öÇfRw26÷W&6RâöæRf÷"WfW'’&VC¢FWF‚FW‡GW&P¢òòòöæRG&rFW7G2æBæ÷F†W"w26†FW'2&VB—2W6VBF†R6ÖRv’'¢òòò&÷F‚à§V"†7&FR’6öç7BDU…EU$Uõ$TC¢S3"Òƒ#ÂƒCÂƒƒ° ¢òòòW6RF†BæVVG2ÆVv7’7FFR7FFV2Æ—7Bæ÷FW2—@¢òòò††÷7DÆ—7C£§W6W6“¢F†R7FFRf÷"öæRF†Bw&—FW2F†RFW‡GW&RÀ¢òòò¶DU…EU$Uõ$TFÒf÷"öæRF†B&VG2—Bà§V"†7&FR’fâW6Uö6Æ72‡7FFS¢S3"’ÓâS3"°¢–b7FFRbu$•DUõ5DDU2Ò²7FFRÒVÇ6R²DU…EU$Uõ$TBÐ§Ð ¢òòò7FFVv—F†÷WBF†R&—G2†÷7BFW‡GW&Rw2fÆw2fÆw6f÷&&–C¢F†P¢òòò6öç6öÆRÆWG2F†RF—FÆRæÖR7FFW2—G2÷vâ&W6÷W&6W2ÆÆ÷r‡Væ÷&FW&V@¢òòò66W72öâFWF‚F&vWBÂv†÷6R†÷7B6÷’6ææ÷B†fR&÷F‚’à§V"†7&FR’fâÆVvÅöf÷"†fÆw3¢S3"Â7FFS¢S3"’ÓâS3"°¢òò†fÆrÂ6WB÷"6ÆV"f÷&&–G2Â7FFR&—G2“¢&VæFW"F&vWBÂVæ÷&FW&V@¢òò66W72ÂFWF‚ÂFVæ–VB6†FW"&W6÷W&6Rà¢6öç7Bdõ$$”DDTã¢²‡S3"Â&ööÂÂS3"“²EÒÒ°¢ƒƒÂfÇ6RÂƒB’À¢ƒƒBÂfÇ6RÂƒ‚’À¢ƒƒ"ÂfÇ6RÂƒÂƒ#’À¢ƒƒ‚ÂG'VRÂƒCÂƒƒ’À¢Ó°¢dõ$$”DDTà¢æ—FW"‚¢æf–ÇFW"‡Âbb†fÆrÂFVç’Âò—Â†fÆw2bfÆrÒ’ÓÒFVç’¢æföÆB‡7FFRÂÇ2Âb…òÂòÂ&—G2—Â2b&—G2§Ð ¦–×Â†÷7B°¢òòòF†R6&Bw2ÖVÖ÷'’2F†R7—7FVÒ66÷VçG2—BFòF†—2&ö6W72Â–à¢òòò'—FW3¢F†R'VFvWBæBF†RW6RöbF†R6&Bw2÷vâÖVÖ÷'’ÂF†VâöbF†P¢òòò2w2ÖVÖ÷'’6†&VBv—F‚F†R6&B‡v†W&RF†R7—7FVÒÖ÷fW2v†BFöW0¢òòòæ÷Bf—BöâF†R6&B’à¢V"†7&FR’fâf–FVõöÖVÖ÷'’‚g6VÆb’Óâ÷F–öãÅ·ScC²EÓâ°¢ÆWBFFW"Ò6VÆbæFFW"æ5÷&Vb‚“ó°¢ÆWB×WB÷vâÒE„t•õTU%•õd”DTõôÔTÔõ%•ô”ädó£¦FVfVÇB‚“°¢ÆWB×WB6†&VBÒE„t•õTU%•õd”DTõôÔTÔõ%•ô”ädó£¦FVfVÇB‚“°¢òò4dUE“¢Æ–âVW&–W2F†Bf–ÆÂ÷W"7G'V7GW&W2à¢Vç6fR°¢FFW ¢åVW'•f–FVôÖVÖ÷'”–æfòƒÂE„t•ôÔTÔõ%•õ4TtÔTåEôu$õUôÄô4ÂÂf×WB÷vâ¢æö²‚“ó°¢FFW ¢åVW'•f–FVôÖVÖ÷'”–æfòƒÂE„t•ôÔTÔõ%•õ4TtÔTåEôu$õUôäôåôÄô4ÂÂf×WB6†&VB¢æö²‚“ó°¢Ð¢òòF†R6&Bw2'VFvWBÖ÷fVB'’#SbÔ"÷"Ö÷&R6–æ6RF†RÆ7BÆöö³ ¢òò6–BBöæ6RÂv—F‚v†Bv2–âW6RBF†RÆ7BÆöö²Â6òF†RÆöp¢òò†2F†RÖöÖVçBâ„—BfVÆÂg&öÒÃ#C"Ô"Fò6öÖRÃ3Ô"v—F€¢òòF†Rf—'7Bv÷&ÆBg&ÖR–â6WfVâ'Vç2ÂæBF†RÖVÖ÷'’Æ–æRÀ¢òò6V6öæG2ÆFW"Âv2F†Rf—'7BFò6†÷r—BâvR&W6W'fRæ÷F†–æp¢òòæBÖ¶RF†R7v6†–âöæ6RÂBF†R7F'Bâ¢7FF–2Ä5C¢·7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC²5ÒÒ¶6öç7B²7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ’Ó²5Ó°¢ÆWBæ÷rÒ¶÷vâä'VFvWBÂ÷vâä7W'&VçEW6vRÂ6†&VBä7W'&VçEW6vUÓ°¢ÆWBÆ7BÒ³ÂÂ%ÒæÖ‡Æ—ÂÄ5E¶•Òç7v†æ÷u¶•ÒÂ÷&FW&–æs£¥&VÆ†VB’“°¢–bÆ7E³ÒÒbbÆ7E³Òæ'5öF–fb†÷vâä'VFvWB’ãÒƒ#SgScBÃÂ#’°¢G&6–æs£¦FV'Vr€¢&6&BÖVÖ÷'“¢F†R7—7FVÒ6†ævVB—G2'VFvWBg&öÒ·ÒÔ"Fò·ÒÔ"†g&ÖR·Ò“²BF†RÆ7BÆöö²·ÒÔ"öbÀ¢F†R6&Bw2æB·ÒÔ"öbF†R2w26†&VBÖVÖ÷'’vW&R–âW6R"À¢Æ7E³Òãâ#À¢÷vâä'VFvWBãâ#À¢7&FS£¦g&ÖS£¦7W'&VçB‚’À¢Æ7E³Òãâ#À¢Æ7E³%Òãâ# ¢“°¢6VÆbæÆöu÷f–FVõöÖVÖ÷'’‚'&–v‡BgFW"F†B6†ævR"“°¢Ð¢6öÖR…¶÷vâä'VFvWBÂ÷vâä7W'&VçEW6vRÂ6†&VBä'VFvWBÂ6†&VBä7W'&VçEW6vUÒ¢Ð ¢òòòF†R†÷7BFFW"w2FVF–6FVBf–FVòÖVÖ÷'’–â'—FW2†—G2‡—6–6À¢òòò6—¦R’Â÷"v†W&R—B6ææ÷B&R6¶VBâVæÆ–¶R¶6VÆc£§f–FVõöÖVÖ÷'–Òw0¢òòò'VFvWBF†—2FöW2æ÷BÖ÷fRv—F‚÷F†W"&ö6W76W2÷"ÒÖ6&BÖ'VFvWFà¢V"†7&FR’fâFFW%öÖVÖ÷'’‚g6VÆb’ÓâScB°¢6VÆbæFFW ¢æ5÷&Vb‚¢ææE÷F†Vâ‡ÆÂVç6fR²ävWDFW63‚’Òæö²‚’¢æÖö÷"ƒÂÆGÂBäFVF–6FVEf–FVôÖVÖ÷'’2ScB¢Ð ¢òòòv†WF†W"F†R†÷7BuRFFW"—2âÔBuR†fVæF÷$–BÓÒƒ&’à¢V"†7&FR’fâ—5öÖB‚g6VÆb’Óâ&ööÂ°¢6VÆbæFFW ¢æ5÷&Vb‚¢ææE÷F†Vâ‡ÆÂVç6fR²ävWDFW63‚’Òæö²‚’¢æ—5÷6öÖUöæB‡ÆGÂBåfVæF÷$–BÓÒƒ"¢Ð ¢òòòv†WF†W"F†R†÷7BuRFFW"—2F—67&WFRåd”D”uR†fVæF÷$–BÓÒƒFV’à¢V"†7&FR’fâ—5öF—67&WFUöçf–F–‚g6VÆb’Óâ&ööÂ°¢6VÆbæFFW ¢æ5÷&Vb‚¢ææE÷F†Vâ‡ÆÂVç6fR²ävWDFW63‚’Òæö²‚’¢æ—5÷6öÖUöæB‡ÆGÂBåfVæF÷$–BÓÒƒFRbbBäFVF–6FVEf–FVôÖVÖ÷'’â¢Ð ¢òòòv†WF†W"F†R7F—fRFFW"—2æF—fRv–æF÷w2åd”D”&Æ6·vVÆÂuP¢òòò‡W6VBFò66÷R3#C–w2G†6ôôÒv÷&¶&÷VæBv’g&öÒFô×W&R3#’à¢V"†7&FR’fâ—5öçf–F–ö&Æ6·vVÆÂ‚g6VÆb’Óâ&ööÂ°¢7FF–2$Ä4µtTÄÃ¢öæ6TÆö6³Æ&ööÃâÒöæ6TÆö6³£¦æWr‚“°¢¤$Ä4µtTÄÂævWEö÷%ö–æ—B‡ÇÂ°¢–böå÷v–æR‚’°¢&WGW&âfÇ6S°¢Ð¢ÆWB6öÖR†FFW"’Ò6VÆbæFFW"æ5÷&Vb‚’VÇ6R°¢&WGW&âfÇ6S°¢Ó°¢òò4dUE“¢Æ–âE„t’FW67&—F÷"VW'’öâÆ—fRFFW"à¢ÆWBö²†FW62’Ò‡Vç6fR²FFW"ävWDFW63‚’Ò’VÇ6R°¢&WGW&âfÇ6S°¢Ó°¢–bFW62åfVæF÷$–BÒƒFR°¢&WGW&âfÇ6S°¢Ð¢ÆWBÆVâÒFW60¢äFW67&—F–öà¢æ—FW"‚¢ç÷6—F–öâ‡Âf7Â2ÓÒ¢çVçw&ö÷"†FW62äFW67&—F–öâæÆVâ‚’“°¢ÆWBæÖRÒ7G&–æs£¦g&öÕ÷WFceöÆ÷77’‚fFW62äFW67&—F–öå²âæÆVåÒ“°¢—5öçf–F–ö&Æ6·vVÆÅöFW67&—F–öâ‚fæÖR¢Ò¢Ð ¢òòò6öçfW'G2F†RTÔBfW'6–öâ&WGW&æVB'’E„t’Fòåd”D”w2V&Æ–2G&—fW"fW'6–öâà¢fâçf–F–öG&—fW%÷fW'6–öåög&öÕ÷VÖB‡VÖC¢ScB’ÓâS3"°¢ÆWB'V–ÆBÒ‚‡VÖBãâb’b†fffb’2S3#°¢ÆWB&Wf—6–öâÒ‡VÖBb†fffb’2S3#°¢†'V–ÆBR’¢ó²&Wf—6–öà¢Ð ¢òòòåd”D”F—7Æ’G&—fW"fW'6–öâ†RærâcccFf÷"cbãcF’öâæF—fP¢òòòv–æF÷w2†fVæF÷$–BÓÒƒFVæBöå÷v–æR‚–’Âf–”E„t”FFW#£¤6†V6´–çFW&f6U7W÷'Fà¢V"†7&FR’fâçf–F–öG&—fW%÷fW'6–öâ‚g6VÆb’Óâ÷F–öãÇS3#â°¢7FF–2dU%4”ôã¢öæ6TÆö6³Ä÷F–öãÇS3#ãâÒöæ6TÆö6³£¦æWr‚“°¢¥dU%4”ôâævWEö÷%ö–æ—B‡ÇÂ°¢–böå÷v–æR‚’°¢&WGW&âæöæS°¢Ð¢ÆWBFFW"Ò6VÆbæFFW"æ5÷&Vb‚“ó°¢òò4dUE“¢Æ–âE„t’FW67&—F÷"VW'’öâÆ—fRFFW"à¢ÆWBFW62ÒVç6fR²FFW"ävWDFW63‚’Òæö²‚“ó°¢–bFW62åfVæF÷$–BÒƒFR°¢&WGW&âæöæS°¢Ð¢òò4dUE“¢VW&–W2F†RTÔBfW'6–öâf÷"”E„t”FWf–6RöâF†—2FFW"à¢ÆWBVÖBÒVç6fR²FFW"ä6†V6´–çFW&f6U7W÷'B‚d”E„t”FWf–6S£¤””B’Òæö²‚“ò2ScC°¢6öÖR…6VÆc£¦çf–F–öG&—fW%÷fW'6–öåög&öÕ÷VÖB‡VÖB’¢Ò¢Ð ¢òòò&÷F‚öbF†R7—7FVÒw2ÖVÖ÷'’w&÷W2f÷"F†—2&ö6W72Â–â'—FW3¢f÷ ¢òòòF†R6&Bw2÷vâÖVÖ÷'’æBF†Vâf÷"F†R2w2ÖVÖ÷'’6†&VBv—F‚F†P¢òòò6&BÂF†R'VFvWBÂF†RW6RÂv†B6÷VÆB7F–ÆÂ&R&W6W'fVBæBv†@¢òòò—2&W6W'fVB‡F†RÆ–W"&W6W'fW2æöæR’à¢V"†7&FR’fâf–FVõöÖVÖ÷'•öw&÷W2‚g6VÆb’Óâ÷F–öãÅµ·ScC²EÓ²%Óâ°¢ÆWBFFW"Ò6VÆbæFFW"æ5÷&Vb‚“ó°¢ÆWB×WB÷vâÒE„t•õTU%•õd”DTõôÔTÔõ%•ô”ädó£¦FVfVÇB‚“°¢ÆWB×WB6†&VBÒE„t•õTU%•õd”DTõôÔTÔõ%•ô”ädó£¦FVfVÇB‚“°¢òò4dUE“¢Æ–âVW&–W2F†Bf–ÆÂ÷W"7G'V7GW&W2à¢Vç6fR°¢FFW ¢åVW'•f–FVôÖVÖ÷'”–æfòƒÂE„t•ôÔTÔõ%•õ4TtÔTåEôu$õUôÄô4ÂÂf×WB÷vâ¢æö²‚“ó°¢FFW ¢åVW'•f–FVôÖVÖ÷'”–æfòƒÂE„t•ôÔTÔõ%•õ4TtÔTåEôu$õUôäôåôÄô4ÂÂf×WB6†&VB¢æö²‚“ó°¢Ð¢ÆWBÆÂÒÆÓ¢dE„t•õTU%•õd”DTõôÔTÔõ%•ô”äd÷Â°¢¶Òä'VFvWBÂÒä7W'&VçEW6vRÂÒäf–Æ&ÆTf÷%&W6W'fF–öâÂÒä7W'&VçE&W6W'fF–öåÐ¢Ó°¢6öÖR…¶ÆÂ‚f÷vâ’ÂÆÂ‚g6†&VB•Ò¢Ð ¢òòòÆöw2¶6VÆc£§f–FVõöÖVÖ÷'•öw&÷W6ÒÂv—F‚v†Væ—B—26–Bà¢V"†7&FR’fâÆöu÷f–FVõöÖVÖ÷'’‚g6VÆbÂv†Vã¢g7G"’°¢ÆWB6öÖR…¶÷vâÂ6†&VEÒ’Ò6VÆbçf–FVõöÖVÖ÷'•öw&÷W2‚’VÇ6R°¢&WGW&ã°¢Ó°¢G&6–æs£¦FV'Vr€¢'f–FVòÖVÖ÷'’2F†R7—7FVÒ6÷VçG2—BÂ·Ó¢F†R6&Bw2÷vã¢'VFvWB·ÒÔ"Â–âW6R·ÒÔ"Â·ÒÔ"6÷VÆB7F–ÆÂ&RÀ¢&W6W'fVBÂ·ÒÔ"&W6W'fVC²F†R2w26†&VBv—F‚F†R6&C¢'VFvWB·ÒÔ"Â–âW6R·ÒÔ"Â·ÒÔ"6÷VÆB7F–ÆÂ&RÀ¢&W6W'fVBÂ·ÒÔ"&W6W'fVB"À¢v†VâÀ¢÷vå³Òãâ#À¢÷vå³Òãâ#À¢÷vå³%Òãâ#À¢÷vå³5Òãâ#À¢6†&VE³Òãâ#À¢6†&VE³Òãâ#À¢6†&VE³%Òãâ#À¢6†&VE³5Òãâ# ¢“°¢Ð ¢òòò'VffW"–â7—7FVÒÖVÖ÷'’F†BF†R5RÖ2‡w&—FRÖ&6²Â6ò&VF–æp¢òòò—B—2f7BFöò’æB6†FW'2&VBæBw&—FS¢f÷"†÷7B6÷–W2öbF—FÆP¢òòòÖVÖ÷'’F†B6†FW'2w&—FRÂv†–6‚WÆöBÖVÖ÷'’6ææ÷B&Râ7F'G2–à¢òòòF†R6öÖÖöâ7FFR†'VffW'2Ö÷fR÷WBöb—B–×Æ–6—FÇ’’à¢òòò¶†÷7C£§6†&VEö'VffW&Òf÷"F¶W"F†Bw&—FW2WfW'’'—FR—BÆFW ¢òòò&VG3¢–V6Röb†Vöb÷W'2†7&FS£¦†V6’Âæ÷B¦W&öVC²¢òòò6öÖÖ—GFVBöæRv†W&RæöæR6â&RÆ6VBà¢5·G&6µö6ÆÆW%Ð¢V"†7&FR’fâ6†&VE÷67&F6‚‚g6VÆbÂööÃ¢ööÂÂ6—¦S¢ScB’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂ¦×WBS‚“â°¢–bÆWB6öÖR†'VffW"’Ò7&FS£¦†V3£¦'VffW"€¢g6VÆbæFWf–6RÀ¢7&FS£¦†V3£¤¶–æC£¥6†&VBÀ¢ööÂÀ¢6—¦RÀ¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢C4C%õ$U4õU$4UôdÄuôÄÄõuõTäõ$DU$TEô44U52À¢’°¢ÆWB×WBFFÒ7FC£§G#£¦çVÆÅö×WB‚“°¢òò4dUE“¢Æ—fR'VffW"–âÖVÖ÷'’F†R5RÖ2ÂÖVBv†öÆRà¢–bVç6fR²'VffW"äÖƒÂæöæRÂ6öÖR‚f×WBFF’’Òæ—5öö²‚’°¢&WGW&â6öÖR‚†'VffW"ÂFFæ67B‚’’“°¢Ð¢Ð¢6VÆbç6†&VEö'VffW"‡ööÂÂ6—¦R¢Ð ¢òòò'VffW"–â7—7FVÒÖVÖ÷'’F†R5RÖ2æB6†FW'2&VBæBw&—FRÀ¢òòò6÷VçFVB–âööÆ†7&FS£¦†÷7FÖVÖ“²6öÖÖ—GFVBÂ6ò¦W&öVBà¢5·G&6µö6ÆÆW%Ð¢V"†7&FR’fâ6†&VEö'VffW"‚g6VÆbÂööÃ¢ööÂÂ6—¦S¢ScB’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂ¦×WBS‚“â°¢7&FS£¦ÖFS£¦B‚'6†&VB'VffW""Â6—¦R“°¢ÔDU³%ÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢ÔDU³5ÒæfWF6…öFB‡6—¦RÂ÷&FW&–æs£¥&VÆ†VB“°¢ÆWB†VÒC4C%ô„Tõ$õU%D”U2°¢G—S¢C4C%ô„TõE•Uô5U5DôÒÀ¢5UvU&÷W'G“¢C4C%ô5UõtUõ$õU%E•õu$•DUô$4²À¢ÖVÖ÷'•ööÅ&VfW&Væ6S¢C4C%ôÔTÔõ%•õôôÅôÃÀ¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU42°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢6—¦RæÖ‚ƒ’À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42°¢6÷VçC¢À¢VÆ—G“¢À¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢fÆw3¢C4C%õ$U4õU$4UôdÄuôÄÄõuõTäõ$DU$TEô44U52À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWB×WB'VffW#¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢ÆWB×WBFFÒ7FC£§G#£¦çVÆÅö×WB‚“°¢òò4dUE“¢Æ–â7&VF–öâæBÖ–æröb5R×f—6–&ÆR'VffW"à¢ÆWBÖFRÒVç6fR°¢6VÆbæFWf–6P¢ä7&VFT6öÖÖ—GFVE&W6÷W&6R€¢f†VÀ¢C4C%ô„TôdÄuôäôäRÀ¢fFW62À¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢æöæRÀ¢f×WB'VffW"À¢¢ææE÷F†Vâ‡Â‚—Â°¢ÆWB"Ò'VffW"æ5÷&Vb‚’æöµö÷%öVÇ6R‡v–æF÷w3£¦6÷&S£¤W'&÷#£¦V×G’“ó°¢"äÖƒÂæöæRÂ6öÖR‚f×WBFF’¢Ò¢Ó°¢ÖF6‚ÖFR°¢ö²‚‚’’Óâ6öÖR‚€¢'VffW"æ–ç7V7B‡Æ'Â°¢7&FS£¦†÷7FÖVÓ£¦6öÖÖ—GFVB‡ööÂÂf†VÂ"“°¢7&FS£§&W6–FVæ7“£§6WE÷&W6÷W&6R‚g6VÆbæFWf–6RÂ"Â7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤Æ÷r“°¢æ÷FUö'VffW"‚'6†&VB"Â"Â6—¦R“°¢Ò“òÀ¢FFæ67B‚’À¢’’À¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂ6—¦RÂ&†÷7B'VffW'3¢æò6†&VB'VffW""“°¢æöæP¢Ð¢Ð¢Ð ¢òòò'VffW"–âF†R6&Bw2ÖVÖ÷'’F†BF†R5RÖ2‡w&—FRÖ6öÖ&–æVBÂ÷fW ¢òòòF†R'W3¢F†R5R6†÷VÆBw&—FR—BæBæ÷B&VB—B’æB6†FW'2&VBÀ¢òòò–bF†R†÷7B†27V6‚†V2†uUWÆöD†V7W÷'FVF²Æ&vR$"’à¢òòò7F'G2–âF†R6öÖÖöâ7FFRâ6÷VçFVB–âööÆ†7&FS£¦†÷7FÖVÖ’à¢V"†7&FR’fâ6&EöÖVEö'VffW"‚g6VÆbÂööÃ¢ööÂÂ6—¦S¢ScB’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂ¦×WBS‚“â°¢6VÆbæ6&EöÖVEö'VffW%ö2‡ööÂÂ6—¦RÂfÇ6R¢Ð ¢òòò¶†÷7C£¦6&EöÖVEö'VffW&ÒÂv—F‚VföæR6†FW'2Ö’Ç6òw&—FP¢òòò‡Væ÷&FW&VB66W72’âW6W2C4C%ô„TõE•UôuUõUÄôFv†VâGfW'F—6VBÀ¢òòò÷"÷BÖ–âåd’5R×f—6–&ÆRe$Ò†çf•ö7gbÒöæòÄ%ô5ecÓ’öà¢òòòF—67&WFRåd”D”6&G2v†÷6R$#W†6VVG2#SbÖ”"†Rærâ%E‚#GW&–æp¢òòòv—F‚W‡æFVB$#÷"v–æF÷w2ò&RÓ#Dƒ"%E‚3óCóSv—F‚&T$"’à¢V"†7&FR’fâ6&EöÖVEö'VffW%ö2€¢g6VÆbÀ¢ööÃ¢ööÂÀ¢6—¦S¢ScBÀ¢Vc¢&ööÂÀ¢’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂ¦×WBS‚“â°¢5¶FW&—fR„6ÆöæRÂ6÷’•Ð¢VçVÒ¶–æB°¢wUWÆöBÀ¢7gbÀ¢Ð¢7FF–2´”äC¢öæ6TÆö6³Ä÷F–öãÄ¶–æCãâÒöæ6TÆö6³£¦æWr‚“°¢ÆWB¶–æBÒ‚¤´”äBævWEö÷%ö–æ—B‡ÇÂ°¢ÆWB×WB÷F–öç2ÒC4C%ôdTEU$UôDDôC4C%ôõD”ôå3c£¦FVfVÇB‚“°¢òò4dUE“¢Æ–âVW'’–çFò7G'V7Böb—G26—¦Rà¢ÆWB6¶VBÒVç6fR°¢6VÆbæFWf–6Rä6†V6´fVGW&U7W÷'B€¢C4C%ôdTEU$UôC4C%ôõD”ôå3bÀ¢‚g&r×WB÷F–öç2’æ67B‚’À¢6—¦Uööe÷fÂ‚f÷F–öç2’2S3"À¢¢Ó°¢–b6¶VBæ—5öö²‚’bb÷F–öç2äuUWÆöD†V7W÷'FVBæ5ö&ööÂ‚’°¢G&6–æs£¦–æfò‡7W÷'FVBÒG'VRÂv’Ò$uUõUÄôB"Â&6&BÖVÖ÷'’F†R5RÖ2"“°¢7&FS£¦çf“£¦æ÷FU÷7FGW2‚$C4C"uUõUÄôBÇ&VG’7F—fR„5ebæ÷BæVVFVB’"“°¢6öÖR„¶–æC£¤wUWÆöB¢ÒVÇ6R–b6VÆbæ—5öF—67&WFUöçf–F–‚¢bbÆWB6öÖR‡F÷FÂ’Ò7&FS£¦çf“£¦7U÷f—6–&ÆU÷f–FÖVÒ‚g6VÆbæFWf–6R¢°¢–b7&FS£¦çf“£¦†5öW‡æFVEö&"‡F÷FÂ’°¢ÆWBÖ–"ÒF÷FÂãâ#°¢G&6–æs£¦–æfò€¢7W÷'FVBÒG'VRÀ¢v’Ò$åd’5eb"À¢7geöÖ–"ÒÖ–"À¢&6&BÖVÖ÷'’F†R5RÖ2 ¢“°¢7&FS£¦çf“£¦æ÷FU÷7FGW2†f÷&ÖB‚&7F—fS¢åd’5eb‡¶Ö–'ÒÖ”"$#’"’“°¢6öÖR„¶–æC£¤7gb¢ÒVÇ6R°¢ÆWBÖ–"ÒF÷FÂãâ#°¢G&6–æs£¦–æfò€¢7W÷'FVBÒfÇ6RÀ¢7geöÖ–"ÒÖ–"À¢&6&BÖVÖ÷'’F†R5RÖ2„åd’5eb—2æ÷BÆ&vW"F†â#SbÖ”"’ ¢“°¢7&FS£¦çf“£¦æ÷FU÷7FGW2†f÷&ÖB‚&–æ7F—fS¢$#öæÇ’¶Ö–'ÒÖ”"†æVVG2â#SbÖ”"’"’“°¢æöæP¢Ð¢ÒVÇ6R°¢G&6–æs£¦–æfò‡7W÷'FVBÒfÇ6RÂ&6&BÖVÖ÷'’F†R5RÖ2"“°¢7&FS£¦çf“£¦æ÷FU÷7FGW2‚&öfb÷"Væf–Æ&ÆR"“°¢æöæP¢Ð¢Ò’“ó°¢ÆWB&W÷'FVEö†VÒC4C%ô„Tõ$õU%D”U2²G—S¢C4C%ô„TõE•UôuUõUÄôBÂâäFVfVÇC£¦FVfVÇB‚’Ó°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU42°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢6—¦RæÖ‚ƒ’À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42²6÷VçC¢ÂVÆ—G“¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢fÆw3¢–bVb²C4C%õ$U4õU$4UôdÄuôÄÄõuõTäõ$DU$TEô44U52ÒVÇ6R²C4C%õ$U4õU$4UôdÄuôäôäRÒÀ¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢òò¶VWÆ6VEö†VFV6Æ&VB&Vf÷&R'VffW&6òöâç’W'&÷"F‚'VffW&G&÷2f—'7Bà¢ÆWB×WBÆ6VEö†V¢÷F–öãÄ”C4C$†VâÒæöæS°¢ÆWB×WB'VffW#¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢ÆWB×WBFFÒ7FC£§G#£¦çVÆÅö×WB‚“°¢òò4dUE“¢Æ–â7&VF–öâæBÖ–æröb5R×f—6–&ÆR'VffW"à¢ÆWBÖFRÒVç6fR°¢ÆWB7&VFVBÒÖF6‚¶–æB°¢¶–æC£¤wUWÆöBÓâ6VÆbæFWf–6Rä7&VFT6öÖÖ—GFVE&W6÷W&6R€¢g&W÷'FVEö†VÀ¢C4C%ô„TôdÄuôäôäRÀ¢fFW62À¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢æöæRÀ¢f×WB'VffW"À¢’À¢¶–æC£¤7gbÓâ°¢ÆWB†VÒ7&FS£¦çf“£¦7&VFUö7U÷f—6–&ÆUö†V‚g6VÆbæFWf–6RÂ6—¦R“°¢ÖF6‚†V°¢ö²††V’Óâ°¢ÆWB"Ò6VÆbæFWf–6Rä7&VFUÆ6VE&W6÷W&6R€¢f†VÀ¢À¢fFW62À¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢æöæRÀ¢f×WB'VffW"À¢“°¢Æ6VEö†VÒ6öÖR††V“°¢ ¢Ð¢W'"†R’ÓâW'"†R’À¢Ð¢Ð¢Ó°¢7&VFVBææE÷F†Vâ‡Â‚—Â°¢ÆWB"Ò'VffW"æ5÷&Vb‚’æöµö÷%öVÇ6R‡v–æF÷w3£¦6÷&S£¤W'&÷#£¦V×G’“ó°¢–bÆWB6öÖR††V’ÒgÆ6VEö†V°¢òò¶VWF†Råd’5eb†VÆ—fRBÆV7B2Æöær2—G2Æ6VB'VffW"à¢6öç7B5eeô„Tô´U“¢v–æF÷w3£¦6÷&S£¤uT”BÐ¢v–æF÷w3£¦6÷&S£¤uT”C£¦g&öÕ÷S#‚ƒƒFcs…ó3ƒ5ó–#óFCc%ö6có#†S•óf3EóV“°¢"å6WE&—fFTFF–çFW&f6R‚d5eeô„Tô´U’Â†V“ó°¢Ð¢"äÖƒÂæöæRÂ6öÖR‚f×WBFF’¢Ò¢Ó°¢ÖF6‚ÖFR°¢ö²‚‚’’Óâ6öÖR‚€¢'VffW"æ–ç7V7B‡Æ'Â°¢7&FS£¦†÷7FÖVÓ£¦6öÖÖ—GFVB‡ööÂÂg&W÷'FVEö†VÂ"“°¢–bÆWB6öÖR††V’ÒgÆ6VEö†V°¢7&FS£§&W6–FVæ7“£§6WEö†V‚g6VÆbæFWf–6RÂ†VÂ7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤VÆWfFVB“°¢ÒVÇ6R°¢7&FS£§&W6–FVæ7“£§6WE÷&W6÷W&6R‚g6VÆbæFWf–6RÂ"Â7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤VÆWfFVB“°¢Ð¢æ÷FUö'VffW"‚&ÖVB–âF†R6&Bw2ÖVÖ÷'’"Â"Â6—¦R“°¢Ò“òÀ¢FFæ67B‚’À¢’’À¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂ6—¦RÂ&†÷7B'VffW'3¢æò'VffW"–âF†R6&Bw2ÖVÖ÷'’F†BF†R5RÖ2"“°¢æöæP¢Ð¢Ð¢Ð ¢òòòFWf–6RÖÆö6Â'VffW"6†FW'2Ö’w&—FR‡Væ÷&FW&VB66W72’æB–æF—&V7@¢òòòW†V7WF–öâÖ’&VBÂ7F'F–ær–âF†R6öÖÖöâ7FFRÂ6÷VçFVB–âööÆ ¢òòò†7&FS£¦†÷7FÖVÖ’à¢5·G&6µö6ÆÆW%Ð¢V"†7&FR’fâVeö'VffW"‚g6VÆbÂööÃ¢ööÂÂ6—¦S¢ScB’Óâ÷F–öãÄ”C4C%&W6÷W&6Sâ°¢7&FS£¦ÖFS£¦B‚&6&B'VffW""Â6—¦R“°¢ÔDU³EÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢ÔDU³UÒæfWF6…öFB‡6—¦RÂ÷&FW&–æs£¥&VÆ†VB“°¢ÆWB†VÒC4C%ô„Tõ$õU%D”U2°¢G—S¢C4C%ô„TõE•UôDTdTÅBÀ¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU42°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢6—¦RæÖ‚ƒ’À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42°¢6÷VçC¢À¢VÆ—G“¢À¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢fÆw3¢C4C%õ$U4õU$4UôdÄuôÄÄõuõTäõ$DU$TEô44U52À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWB×WB'VffW#¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢òò4dUE“¢Æ–â7&VF–öâöbFWf–6RÖÆö6Â'VffW"à¢ÆWBÖFRÒVç6fR°¢6VÆbæFWf–6Rä7&VFT6öÖÖ—GFVE&W6÷W&6R€¢f†VÀ¢C4C%ô„TôdÄuôäôäRÀ¢fFW62À¢C4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÀ¢æöæRÀ¢f×WB'VffW"À¢¢Ó°¢ÖF6‚ÖFR°¢ö²‚‚’’Óâ'VffW"æ–ç7V7B‡Æ'Â°¢7&FS£¦†÷7FÖVÓ£¦6öÖÖ—GFVB‡ööÂÂf†VÂ"“°¢7&FS£§&W6–FVæ7“£§6WE÷&W6÷W&6R‚g6VÆbæFWf–6RÂ"Â7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤VÆWfFVB“°¢æ÷FUö'VffW"‚'Væ÷&FW&VB66W72"Â"Â6—¦R“°¢Ò’À¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂ6—¦RÂ&†÷7B'VffW'3¢æòVæ÷&FW&VBÖ66W72'VffW""“°¢æöæP¢Ð¢Ð¢Ð ¢5·G&6µö6ÆÆW%Ð¢V"†7&FR’fâ'VffW%ö†V‚g6VÆbÂööÃ¢ööÂÂ'—FW3¢ScB’Óâ÷F–öãÄ”C4C$†Vâ°¢7&FS£¦ÖFS£¦B‚&6&B†V"Â'—FW2“°¢ÔDU³EÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢ÔDU³UÒæfWF6…öFB†'—FW2Â÷&FW&–æs£¥&VÆ†VB“°¢ÆWBFW62ÒC4C%ô„TôDU42°¢6—¦T–ä'—FW3¢'—FW2æÖ‚ƒ’À¢&÷W'F–W3¢C4C%ô„Tõ$õU%D”U2°¢G—S¢C4C%ô„TõE•UôDTdTÅBÀ¢âäFVfVÇC£¦FVfVÇB‚¢ÒÀ¢Æ–væÖVçC¢À¢fÆw3¢C4C%ô„TôdÄuôÄÄõuôôäÅ•ô%TddU%2À¢Ó°¢ÆWB×WB†V¢÷F–öãÄ”C4C$†VâÒæöæS°¢ÆWBÖFRÒVç6fR²6VÆbæFWf–6Rä7&VFT†V‚fFW62Âf×WB†V’Ó°¢ÖF6‚ÖFRæ5÷&Vb‚’æö²‚’ææB††V’°¢6öÖR††V’Óâ°¢7&FS£¦†÷7FÖVÓ£¦†V‡ööÂÂf†V“°¢7&FS£§&W6–FVæ7“£§6WEö†V‚g6VÆbæFWf–6RÂf†VÂ7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤VÆWfFVB“°¢6öÖR††V¢Ð¢æöæRÓâ°¢G&6–æs£§v&â†W'&÷"ÒöÖFRæW'"‚’Â'—FW2Â&†÷7B'VffW'3¢æò†V–âF†R6&Bw2ÖVÖ÷'’f÷"'VffW'2"“°¢æöæP¢Ð¢Ð¢Ð ¢òòòF—FÆRÖVÖ÷'’7–æ6‡&öæ—¦VBv—F‚Væ†æ6VB&'&–W'2â7&VF–ærF†R'VffW ¢òòòv—F‚â–æ—F–ÂÆ–÷WB¶VW26÷–W2æB6†FW"66W76W2–âF†R6ÖP¢òòò&'&–W"ÖöFVÂÂ–æ6ÇVF–ærv†Vâ6÷’FW7F–æF–öâ&V6öÖW26÷W&6R–à¢òòòöæRW†V7WFT6öÖÖæDÆ—7G266÷Rà¢V"†7&FR’fâ÷væVE÷F—FÆUö'VffW"€¢g6VÆbÀ¢6—¦S¢ScBÀ¢Æ6VÖVçC¢÷F–öãÂ‚d”C4C$†VÂScB“âÀ¢’Óâ÷F–öãÄ”C4C%&W6÷W&6Sâ°¢–b7&FS£¦&'&–W'3£¦ÆVv7“£¦Væ&ÆVB‚’°¢&WGW&âÖF6‚Æ6VÖVçB°¢6öÖR‚††VÂöfg6WB’’Óâ6VÆbçVeö'VffW%ög&öÒ††VÂöfg6WBÂ6—¦R’À¢æöæRÓâ6VÆbçVeö'VffW"…ööÃ£¤6÷–W2Â6—¦R’À¢Ó°¢Ð¢ÆWBFWf–6RÒ6VÆbæFWf–6Ræ67C££Ä”C4C$FWf–6Sâ‚’æö²‚“ó°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU43°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢6—¦RæÖ‚ƒ’À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42²6÷VçC¢ÂVÆ—G“¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢fÆw3¢C4C%õ$U4õU$4UôdÄuôÄÄõuõTäõ$DU$TEô44U52À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWB×WB'VffW#¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢òò4dUE“¢Æ–â'VffW"Âv—F‚Æ—fR†Vf÷"Æ6VBÆÆö6F–öâà¢ÆWBÖFRÒVç6fR°¢–bÆWB6öÖR‚††VÂöfg6WB’’ÒÆ6VÖVçB°¢FWf–6Rä7&VFUÆ6VE&W6÷W&6S"††VÂöfg6WBÂfFW62ÂC4C%ô$%$”U%ôÄ”õUEõTäDTd”äTBÂæöæRÂæöæRÂf×WB'VffW"¢ÒVÇ6R°¢7&FS£¦ÖFS£¦B‚&6&B'VffW""Â6—¦R“°¢ÔDU³EÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢ÔDU³UÒæfWF6…öFB‡6—¦RÂ÷&FW&–æs£¥&VÆ†VB“°¢ÆWB†VÒC4C%ô„Tõ$õU%D”U2²G—S¢C4C%ô„TõE•UôDTdTÅBÂâäFVfVÇC£¦FVfVÇB‚’Ó°¢FWf–6Rä7&VFT6öÖÖ—GFVE&W6÷W&6S2€¢f†VÀ¢C4C%ô„TôdÄuôäôäRÀ¢fFW62À¢C4C%ô$%$”U%ôÄ”õUEõTäDTd”äTBÀ¢æöæRÀ¢æöæRÀ¢æöæRÀ¢f×WB'VffW"À¢’æÖ‡Â‚—Â°¢–bÆWB6öÖR†'VffW"’Òf'VffW"°¢7&FS£¦†÷7FÖVÓ£¦6öÖÖ—GFVB…ööÃ£¤6÷–W2Âf†VÂ'VffW"“°¢7&FS£§&W6–FVæ7“£§6WE÷&W6÷W&6R‚g6VÆbæFWf–6RÂ'VffW"Â7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤VÆWfFVB“°¢æ÷FUö'VffW"‚'Væ÷&FW&VB66W72"Â'VffW"Â6—¦R“°¢Ð¢Ò¢Ð¢Ó°¢ÖF6‚ÖFR°¢ö²‚‚’’Óâ'VffW"À¢W'"†W'&÷"’Óâ°¢G&6–æs£§v&â‚VW'&÷"Â6—¦RÂÆ6VBÒÆ6VÖVçBæ—5÷6öÖR‚’Â&†÷7B'VffW'3¢æòuRÖ÷væVBF—FÆR'VffW""“°¢æöæP¢Ð¢Ð¢Ð ¢òòò'VffW"2¶†÷7C£§Veö'VffW&Òw2öb6—¦V'—FW2†×VÇF—ÆRö`¢òòòcB¶”"’Æ6VBB'—FRÆVF†×VÇF—ÆRöbcB¶”"’öb†Vöb—G0¢òòò÷vâ–âF†R6&Bw2ÖVÖ÷'’ÂÆVB²6—¦V'—FW2Â'Vææ–ærFò—G2VæBÀ¢òòòv—F‚F†R†V¢F†R'VffW"w2'—FW2&RF†R†Vw2Â6ògW'F†W"'VffW ¢òòòÆ6VB–âF†R†V6†÷w2F†R6ÖR'—FW2g&öÒæ÷F†W"f—'7B'—FP¢òòò…¶†÷7C£§Veö'VffW%ög&öÖÒ’ÂÇ6òöæRg&öÒ&VÆ÷rF†R'VffW"w2à¢òòò¦W&öVBÂ26öÖÖ—GFVB'VffW"—3¢F†R†V—2æWræBÖFR¦W&öVBà¢òòòF†R†V—26÷VçFVB–âööÆ†7&FS£¦†÷7FÖVÖ’à¢5·G&6µö6ÆÆW%Ð¢V"†7&FR’fâVeö'VffW%ö–åö†V‚g6VÆbÂööÃ¢ööÂÂ6—¦S¢ScBÂÆVC¢ScB’Óâ÷F–öãÂ„”C4C%&W6÷W&6RÂ”C4C$†V“â°¢7&FS£¦ÖFS£¦B‚&6&B'VffW""Â6—¦R“°¢ÔDU³EÒæfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢ÔDU³UÒæfWF6…öFB‡6—¦RÂ÷&FW&–æs£¥&VÆ†VB“°¢ÆWBFW62ÒC4C%ô„TôDU42°¢6—¦T–ä'—FW3¢ÆVBç6GW&F–æuöFB‡6—¦R’æÖ‚ƒ’À¢&÷W'F–W3¢C4C%ô„Tõ$õU%D”U2°¢G—S¢C4C%ô„TõE•UôDTdTÅBÀ¢âäFVfVÇC£¦FVfVÇB‚¢ÒÀ¢Æ–væÖVçC¢À¢fÆw3¢C4C%ô„TôdÄuôÄÄõuôôäÅ•ô%TddU%2À¢Ó°¢ÆWB×WB†V¢÷F–öãÄ”C4C$†VâÒæöæS°¢òò4dUE“¢Æ–â7&VF–öâà¢ÆWBÖFRÒVç6fR²6VÆbæFWf–6Rä7&VFT†V‚fFW62Âf×WB†V’Ó°¢ÆWB†VÒÖF6‚ÖFRæö²‚’ææB††V’°¢6öÖR††V’Óâ†VÀ¢æöæRÓâ°¢G&6–æs£§v&â‡6—¦RÂ&†÷7B'VffW'3¢æò†V–âF†R6&Bw2ÖVÖ÷'’f÷"âVæ÷&FW&VBÖ66W72'VffW""“°¢&WGW&âæöæS°¢Ð¢Ó°¢7&FS£¦†÷7FÖVÓ£¦†V‡ööÂÂf†V“°¢7&FS£§&W6–FVæ7“£§6WEö†V‚g6VÆbæFWf–6RÂf†VÂ7&FS£§&W6–FVæ7“£¥&–÷&—G“£¤VÆWfFVB“°¢ÆWB'VffW"Ò6VÆbçVeö'VffW%ög&öÒ‚f†VÂÆVBÂ6—¦R“ó°¢æ÷FUö'VffW"‚'Væ÷&FW&VB66W72Â÷fW"†Vöb—G2÷vâ"Âf'VffW"Â6—¦R“°¢6öÖR‚†'VffW"Â†V’¢Ð ¢òòò'VffW"2¶†÷7C£§Veö'VffW&Òw2öb6—¦V'—FW2Æ6VBB'—FP¢òòòg&öÖ†×VÇF—ÆRöbcB¶”"’öb†VÂ†Vö`¢òòò¶†÷7C£§Veö'VffW%ö–åö†VÒw3¢—BF¶W2æòÖVÖ÷'’öb—G2÷vâæ@¢òòò6†÷w2F†R†Vw2'—FW2g&öÒg&öÖöâà¢V"†7&FR’fâVeö'VffW%ög&öÒ‚g6VÆbÂ†V¢d”C4C$†VÂg&öÓ¢ScBÂ6—¦S¢ScB’Óâ÷F–öãÄ”C4C%&W6÷W&6Sâ°¢ÆWBFW62ÒC4C%õ$U4õU$4UôDU42°¢F–ÖVç6–öã¢C4C%õ$U4õU$4UôD”ÔTå4”ôåô%TddU"À¢v–GFƒ¢6—¦RæÖ‚ƒ’À¢†V–v‡C¢À¢FWF„÷$'&•6—¦S¢À¢Ö—ÆWfVÇ3¢À¢6×ÆTFW63¢E„t•õ4ÕÄUôDU42°¢6÷VçC¢À¢VÆ—G“¢À¢ÒÀ¢Æ–÷WC¢C4C%õDU…EU$UôÄ”õUEõ$õuôÔ¤õ"À¢fÆw3¢C4C%õ$U4õU$4UôdÄuôÄÄõuõTäõ$DU$TEô44U52À¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢ÆWB×WB'VffW#¢÷F–öãÄ”C4C%&W6÷W&6SâÒæöæS°¢òò4dUE“¢Æ–â7&VF–öâ–âÆ—fR†Và¢ÆWBÖFRÐ¢Vç6fR²6VÆbæFWf–6Rä7&VFUÆ6VE&W6÷W&6R††VÂg&öÒÂfFW62ÂC4C%õ$U4õU$4Uõ5DDUô4ôÔÔôâÂæöæRÂf×WB'VffW"’Ó°¢ÖF6‚ÖFR°¢ö²‚‚’’Óâ'VffW"À¢W'"†R’Óâ°¢G&6–æs£§v&â†W'&÷"ÒVRÂg&öÒÂ6—¦RÂ&†÷7B'VffW'3¢æòVæ÷&FW&VBÖ66W72'VffW"Æ6VB–â—G2†V"“°¢æöæP¢Ð¢Ð¢Ð§Ð ¢òòòf÷"FFW'2v—F†÷WBFWf–6R×&VÖ÷fVBFF‡F†R6ögGv&RöæR“¢F†RÆ7@¢òòò6öÖÖæG2V6‚Æ—7BöbF†Rf–ÆVB7V&Ö—76–öâæ÷FVB‡v—F€¢òòòÄ%ôC4C%ôE$TF’à¦fâÆ7Eöæ÷FW2‡'Vç3¢e²d†÷7DÆ—7EÒ’Óâ7G&–ær°¢ÆWB×WBFW‡BÒ7G&–æs£¦æWr‚“°¢f÷"†’Â"’–â'Vç2æ—FW"‚’æVçVÖW&FR‚’°¢ÆWBæ÷FW2Ò"ææ÷FW2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢f÷"†âÂò’–âæ÷FW2æ—FW"‚’ç&Wb‚’çF¶Rƒb’ç&Wb‚’°¢FW‡BçW6…÷7G"‚ff÷&ÖB‚#²Æ—7B¶—Òöb·ÒÂöb—G2·Ó¢¶çÒ"Â'Vç2æÆVâ‚’Âæ÷FW2æÆVâ‚’’“°¢Ð¢Ð¢FW‡@§Ð ¢òòòF†RFG&W72FWf–6R×&VÖ÷fVBvRfVÇB&VÆÇ’v2BÂv†VâF†P¢òòò'VçF–ÖR&W÷'G2—B7WBFòC‚&—G3¢&—BCr6WBæBæ÷F†–ær&÷fR—Bà¢òòò–çFVÂw2'VçF–ÖRv—fW2†#ƒ#Cf÷"âÆÆö6F–öâ—BÆ—7G2@¢òòò†ffff#ƒ#C‚3##Cb’âæò†÷7B†æG2÷WBuRFG&W76W27@¢òòò#‚F”"v—F†÷WBF†R6–vâÖW‡FVæFVBF÷&—G2Â6ò7V6‚fÇVR—2Çv—2F†P¢òòò7WBf÷&Ó²ç—F†–ærVÇ6R—2F†RFG&W722—B—2†æöæV’à¦fâ6–våöW‡FVæFVEöfVÇB‡f¢ScB’Óâ÷F–öãÇScCâ°¢‡fãâCrÓÒ’çF†Vå÷6öÖR‡fÂ†fffeóóó§Ð ¢òòòv†W&RF†RfVÇF–ærFG&W72fÆ–W2v–ç7B&ævR‡7F'BÂ'—FW2–¢òòò6öÖÖæB&VG2à¦fâ—%öG&VEöÖ&¶W'2€¢†—7F÷'“¢e´C4C%ôUDõô%$TD5%TÔ%ôõÒÂæ÷FW3¢e´æ÷FUÒÂfVÇE÷f¢÷F–öãÇScCâÀ¢’Óâ&W7VÇCÅfV3Â‡S3"Â7G&–ær“âÂW6—¦Sâ°¢ÆWB6÷VçBÒ†—7F÷'’æ—FW"‚’æf–ÇFW"‡Âbf÷Â÷ÓÒC4C%ôUDõô%$TD5%TÔ%ôõõ4UDÔ$´U"’æ6÷VçB‚“°¢–b6÷VçBÒæ÷FW2æÆVâ‚’°¢&WGW&âW'"†6÷VçB“°¢Ð¢ö²††—7F÷'’æ—FW"‚’æVçVÖW&FR‚¢æf–ÇFW"‡Â…òÂ÷—Â¢¦÷ÓÒC4C%ôUDõô%$TD5%TÔ%ôõõ4UDÔ$´U"¢ç¦—†æ÷FW2æ—FW"‚’¢æÖ‡Â‚†BÂò’Â†æ÷FRÂ&ævR’—Â°¢ÆWBÆ6RÒfVÇE÷fç¦—‚§&ævR’æÖ‡Â‡fÂ"—ÂfVÇEö–â‡fÂ"’“°¢†B2S3"Âf÷&ÖB‚'¶æ÷FW×·Ò"ÂÆ6RçVçw&ö÷%öFVfVÇB‚’’¢Ò’æ6öÆÆV7B‚’§Ð ¢5·FW7EÐ¦fâG&VEöÖ&¶W'5öæWfW%öGG&–'WFUö÷G'Væ6FVEö†—7F÷'•÷Fõöæ÷F†W%÷6†FW"‚’°¢ÆWB†—7F÷'’Ò°¢C4C%ôUDõô%$TD5%TÔ%ôõõ4UDÔ$´U"À¢C4C%ôUDõô%$TD5%TÔ%ôõôU„T5UDT”äD•$T5BÀ¢C4C%ôUDõô%$TD5%TÔ%ôõõ4UDÔ$´U"À¢C4C%ôUDõô%$TD5%TÔ%ôõôD•5D4‚À¢Ó°¢ÆWBæ÷FW2Ò²‚&–æF—&V7B"æ–çFò‚’ÂæöæR’Â‚&F—7F6‚""æ–çFò‚’ÂæöæR•Ó°¢76W'EöW‡—%öG&VEöÖ&¶W'2‚f†—7F÷'’Âfæ÷FW2ÂæöæR’çVçw&‚’À¢fV2²ƒÂ&–æF—&V7B"æ–çFò‚’’Âƒ"Â&F—7F6‚""æ–çFò‚’•Ò“°¢76W'EöW‡—%öG&VEöÖ&¶W'2‚f†—7F÷'’Âfæ÷FW5²âãÒÂæöæR’ÂW'"ƒ"’“°¢76W'B†–åöfÆ–v‡B‚f†—7F÷'’Âg—%öG&VEöÖ&¶W'2‚f†—7F÷'’Âfæ÷FW2ÂæöæR’çVçw&‚’Â¢æ6öçF–ç2‚&–æF—&V7B"’“°§Ð ¦fâfVÇEö–â‡f¢ScBÂ‡7F'BÂ'—FW2“¢‡ScBÂScB’’Óâ7G&–ær°¢ÆWBVæBÒ7F'B²'—FW3°¢–bfÂ7F'B°¢f÷&ÖB‚"†fVÇB³¢7‡Ò&VÆ÷r—G26÷W&6R’"Â7F'BÒf¢ÒVÇ6R–bfÂVæB°¢f÷&ÖB‚"†fVÇBB6÷W&6R·³¢7‡Ò’"ÂfÒ7F'B¢ÒVÇ6R°¢f÷&ÖB‚"†fVÇB³¢7‡Ò7B—G26÷W&6Rw2VæB’"ÂfÒVæB¢Ð§Ð ¢òòòF†R6öÖÖæG2F†BÖ’†fR&VVâ'Vææ–ærv†W&RÆ—7B7F÷VB@¢òòò6öÖÖæBFöæV¢F†÷6R&WGvVVâF†R&'&–W'2&÷VæB—B‡v÷&²&WGvVVà¢òòò&'&–W'2÷fW&Æ2öâF†RuR’Â'’¶–æBÂæBv†BF†RÖ&¶W'2§W7@¢òòò&Vf÷&RF†VÒ6’††÷7DÆ—7C£¦æ÷FUö÷Â†÷7DÆ—7C£¦æ÷FU÷&öw&Ö¢v—F€¢òòòFWf–6R×&VÖ÷fVBFFöâ’à¦fâ–åöfÆ–v‡B††—7F÷'“¢e´C4C%ôUDõô%$TD5%TÔ%ôõÒÂÖ&¶W'3¢e²‡S3"Â7G&–ær•ÒÂFöæS¢W6—¦R’Óâ7G&–ær°¢ÆWB&'&–W"ÒÆ÷¢dC4C%ôUDõô%$TD5%TÔ%ôõÂ¦÷ÓÒC4C%ôUDõô%$TD5%TÔ%ôõõ$U4õU$4T$%$”U#°¢ÆWBg&öÒÒ†—7F÷'•²âæFöæUÒæ—FW"‚’ç'÷6—F–öâ†&'&–W"’æÖö÷"ƒÂÆ'Â"²“°¢ÆWBFòÒ†—7F÷'•¶FöæRâåÐ¢æ—FW"‚¢ç÷6—F–öâ†&'&–W"¢æÖö÷"††—7F÷'’æÆVâ‚’ÂÆ'Â†FöæR²"’æÖ‚†FöæR²’“°¢ÆWB×WBFW‡BÒf÷&ÖB‚"Â6öÖÖæG2¶g&ö×Òâç·F÷Ò&WGvVVâ—G2&'&–W'3¢"“°¢ÆWB×WB6†÷vâÒ°¢òòg&öÒ§W7B&Vf÷&RF†R6öÖÖæBF†RuR†Bæ÷Bf–æ—6†VC¢F†Rf—'7@¢òòGvVÇfRgFW"F†R&'&–W"æÖVBG&w2ÆöærFöæRv†VâÆ—7Böbs¢òòÖW6‚G&w27F÷VBB—G2CWF‚à¢f÷"’–âg&öÒæÖ‚†FöæRç6GW&F–æu÷7V"ƒB’’âçFò°¢ÆWB÷Ò†—7F÷'•¶•Ó°¢–b÷ÓÒC4C%ôUDõô%$TD5%TÔ%ôõõ4UDÔ$´U"ÇÂ6†÷vâÓÒ"°¢6öçF–çVS°¢Ð¢6†÷vâ³Ò°¢ÆWBÖ&¶W"Ò¢æ6†V6¶VE÷7V"ƒ¢æf–ÇFW"‡Âf×Â†—7F÷'•¶ÕÒÓÒC4C%ôUDõô%$TD5%TÔ%ôõõ4UDÔ$´U"¢ææE÷F†Vâ‡Æ×ÂÖ&¶W'2æ—FW"‚’æf–æB‡Â†BÂò—Â¦B2W6—¦RÓÒÒ’¢æÖö÷"‚&æòÖ&¶W""ÂÂ…òÂ2—Â2æ5÷7G"‚’“°¢FW‡BçW6…÷7G"‚ff÷&ÖB‚#²6öÖÖæB¶—Ò†÷·Ò“¢¶Ö&¶W'Ò"Â÷ã’“°¢Ð¢FW‡@§Ð §V"†7&FR’fâG&ç6—F–öâ€¢&W6÷W&6S¢d”C4C%&W6÷W&6RÀ¢&Vf÷&S¢C4C%õ$U4õU$4Uõ5DDU2À¢gFW#¢C4C%õ$U4õU$4Uõ5DDU2À¢’ÓâC4C%õ$U4õU$4Uô$%$”U"°¢C4C%õ$U4õU$4Uô$%$”U"°¢G—S¢C4C%õ$U4õU$4Uô$%$”U%õE•UõE$å4•D”ôâÀ¢fÆw3¢C4C%õ$U4õU$4Uô$%$”U%ôdÄuôäôäRÀ¢æöç–Ö÷W3¢C4C%õ$U4õU$4Uô$%$”U%ó°¢G&ç6—F–öã¢7FC£¦ÖVÓ£¤ÖçVÆÇ”G&÷£¦æWr„C4C%õ$U4õU$4UõE$å4•D”ôåô$%$”U"°¢òò4dUE“¢&÷'&÷vVBö–çFW#²F†R&'&–W"æWfW"&VÆV6W2—Bà¢&W6÷W&6S¢Vç6fR²7FC£¦ÖVÓ£§G&ç6×WFUö6÷’‡&W6÷W&6R’ÒÀ¢7V'&W6÷W&6S¢C4C%õ$U4õU$4Uô$%$”U%ôÄÅõ5T%$U4õU$4U2À¢7FFT&Vf÷&S¢&Vf÷&RÀ¢7FFTgFW#¢gFW"À¢Ò’À¢ÒÀ¢Ð§Ð ¢òòòv–æF÷röbF†Rv—fVâ6Æ–VçB6—¦RÂ÷væVB'’—G2÷vâÖW76vRF‡&VBà¦fâv–æF÷r‡v–GFƒ¢S3"Â†V–v‡C¢S3"’Óâv–æF÷w3£¦6÷&S£¥&W7VÇCÄ…täCâ°¢ÆWB‡6VæFW"Â&V6V—fW"’Ò7FC£§7–æ3£¦×63£¦6†ææVÂ‚“°¢7FC£§F‡&VC£¤'V–ÆFW#£¦æWr‚¢ææÖR‚&Æ'×v–æF÷r"æ–çFò‚’¢ç7vâ†Ö÷fRÇÂ°¢ÆWBÖFRÒÖ¶U÷v–æF÷r‡v–GF‚Â†V–v‡B“°¢ÆWBö²ÒÖFRæ—5öö²‚“°¢ÆWBòÒ6VæFW"ç6VæB†ÖFRæÖ‡Æ‡Â‚ã2W6—¦R’“°¢–bö²°¢V×‚“°¢Ð¢Ò¢æÖöW'"‡Å÷Âv–æF÷w3£¦6÷&S£¤W'&÷#£¦V×G’‚’“ó°¢ÆWB‡væBÒ&V6V—fW ¢ç&V7b‚¢æÖöW'"‡Å÷Âv–æF÷w3£¦6÷&S£¤W'&÷#£¦V×G’‚’“óó°¢ö²„…täB†‡væB2¦×WBò’§Ð ¢òòò6ÆÆ&6²–ç7FÆÆVB'’F†R'VçF–ÖR†Æ'Ö†ÆV’Fòö'6W'fRæB÷F–öæÆÇ¢òòò6öç7VÖRv–ã3"ÖW76vW2FVÆ—fW&VBFòF†R†÷7B&W6VçFW"v–æF÷rà§V"G—Rv–æF÷tÖW76vT†æFÆW"Òfâ‚¦×WB7FC£¦ff“£¦5÷fö–BÂS3"ÂW6—¦RÂ—6—¦R’Óâ&ööÃ° §7FF–2ôåõ$U4TåDU%ôÔU54tS¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5G#Â‚“âÐ¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5G#£¦æWr‡7FC£§G#£¦çVÆÅö×WB‚’“° ¢5¶–æÆ–æUÐ¦fâFV6öFU÷&W6VçFW%öÖW76vUö†æFÆW"‡&s¢¦×WB‚’’Óâ÷F–öãÅv–æF÷tÖW76vT†æFÆW#â°¢–b&ræ—5öçVÆÂ‚’°¢æöæP¢ÒVÇ6R°¢òò4dUE“¢ôåõ$U4TåDU%ôÔU54tVöæÇ’7F÷&W2çVÆÂ÷"fÆ–@¢òòv–æF÷tÖW76vT†æFÆW&gVæ7F–öâö–çFW"67BFò¦×WB‚–à¢6öÖR‡Vç6fR²7FC£¦ÖVÓ£§G&ç6×WFS££Â¦×WB‚’Âv–æF÷tÖW76vT†æFÆW#â‡&r’Ò¢Ð§Ð ¢òòòFöÖ–6ÆÇ’–ç7FÆÇ2†÷"6ÆV'2’F†R&W6VçFW"v–æF÷rÖW76vR†æFÆW"À¢òòò&WGW&æ–ærç’&Wf–÷W6Ç’–ç7FÆÆVB†æFÆW"à§V"fâöå÷&W6VçFW%öÖW76vR€¢†æFÆW#¢÷F–öãÅv–æF÷tÖW76vT†æFÆW#âÀ¢’Óâ÷F–öãÅv–æF÷tÖW76vT†æFÆW#â°¢ÆWBæW‡BÒ†æFÆW"æÖö÷"‡7FC£§G#£¦çVÆÅö×WB‚’ÂÆgÂb2¦×WB‚’“°¢FV6öFU÷&W6VçFW%öÖW76vUö†æFÆW"„ôåõ$U4TåDU%ôÔU54tRç7v†æW‡BÂ÷&FW&–æs£¤7&VÂ’§Ð ¢òòòF—7F6†W2&W6VçFW"v–æF÷rÖW76vRFòF†R&Vv—7FW&VB¶v–æF÷tÖW76vT†æFÆW&ÒÀ¢òòò&WGW&æ–ærG'VVv†VâF†R†æFÆW"6öç7VÖVBF†RÖW76vRà§V"fâF—7F6…÷&W6VçFW%öÖW76vR€¢‡væC¢¦×WB7FC£¦ff“£¦5÷fö–BÀ¢ÖW76vS¢S3"À¢w&Ó¢W6—¦RÀ¢Ç&Ó¢—6—¦RÀ¢’Óâ&ööÂ°¢FV6öFU÷&W6VçFW%öÖW76vUö†æFÆW"„ôåõ$U4TåDU%ôÔU54tRæÆöB„÷&FW&–æs£¤7V—&R’¢æ—5÷6öÖUöæB‡Æ†æFÆW'Â†æFÆW"†‡væBÂÖW76vRÂw&ÒÂÇ&Ò’§Ð ¦fâ†æFÆU÷&W6VçFW%÷v–æF÷u÷&ö2€¢‡væC¢¦×WB7FC£¦ff“£¦5÷fö–BÀ¢ÖW76vS¢S3"À¢w&Ó¢W6—¦RÀ¢Ç&Ó¢—6—¦RÀ¢’Óâ&ööÂ°¢òò7W&W72¶W–&ö&BÖVçR7F—fF–öâ„ÇBòc’6òv–æF÷w2æWfW"7FÆÇ0¢òòF†R&W6VçFW"v–æF÷rF‡&VB–âÖöFÂÖVçRÆö÷†Ö—'&÷&–ærÆ–fV7–6ÆRç'6’à¢–bÖW76vRÓÒtÕõ5•44ôÔÔäBbb‡w&Òb„ddc’ÓÒ45ô´U”ÔTåR2W6—¦R°¢&WGW&âG'VS°¢Ð¢–bÇEöVçFW"†‡væBÂÖW76vRÂw&ÒÂÇ&Ò’°¢&WGW&âG'VS°¢Ð¢F—7F6…÷&W6VçFW%öÖW76vR†‡væBÂÖW76vRÂw&ÒÂÇ&Ò§Ð ¦W‡FW&â'7—7FVÒ"fâv–æF÷u÷&ö2€¢‡væC¢…täBÀ¢ÖW76vS¢S3"À¢w&Ó¢u$ÒÀ¢Ç&Ó¢Å$ÒÀ¢’ÓâÅ$U5TÅB°¢–b†æFÆU÷&W6VçFW%÷v–æF÷u÷&ö2†‡væBãÂÖW76vRÂw&ÒãÂÇ&Òã’°¢&WGW&âÅ$U5TÅBƒ“°¢Ð¢òò4dUE“¢F†RFVfVÇB†æFÆ–ærf÷"÷W"v–æF÷rà¢Vç6fR²FVev–æF÷u&ö5r†‡væBÂÖW76vRÂw&ÒÂÇ&Ò’Ð§Ð ¢òòòf÷"F†R&ö6VGW&Röbv–æF÷r‡F†RF—FÆRw2ÂF‡&÷Vv‚Æ'Ö†ÆVÂ÷ ¢òòò÷W'2’Â&Vf÷&Rç—F†–ærVÇ6R6VW2ÖW76vV¢G'VR–b—B—2ÇB´VçFW"–à¢òòòF†Rv–æF÷rF†R–7GW&R—26†÷vâ–âÂv†–6‚F†VâvöW2æògW'F†W"âF†R¶W¢òòò7v—F6†W2F†Bv–æF÷r&WGvVVâ†÷r—Bv2æB&÷&FW&ÆW72v–æF÷r÷fW ¢òòò—G2Ööæ—F÷"…¶7v—F6…ö&÷&FW&ÆW76Ò’âF†R7v6†–â—2æ÷BF÷V6†VC¢—G0¢òòò'VffW'2¶VWF†RF—FÆRw26—¦RæB7G&WF6‚FòF†Rv–æF÷rÂ2F†W’FòFð¢òòòv–æF÷röbç’6—¦RÂ6òæV—F†W"F†R6÷’–çFòF†VÒæ÷"g&ÖP¢òòòvVæW&F–öâ†ÖFRf÷"F†R–7GW&Rw26—¦R’—2FöÆBç—F†–ærà¢òòò&—fFRÖW76vR÷7FVBg&öÒF†R&VæFW"F‡&VBFò7v—F6‚‡væFFð¢òòò&÷&FW&ÆW72gVÆÇ67&VVâ6fVÇ’öâ—G2÷vâv–ã3"ÖW76vRÖÆö÷F‡&VBà¦6öç7BtÕôô$õ$DU$ÄU53¢S3"Òƒƒ²ƒD3° ¢òòòv†BF†RÆ–W"FöW2gFW"ÇB´VçFW"7v—F6†VBF†R6†÷vâv–æF÷rÂv—fVà¢òòòv†WF†W"—B—2æ÷r&÷&FW&ÆW72†Æ'Ö†ÆVw26WGF–æw2¶VWF†RÖöFRÂ6òF†P¢òòòÖVçRw2&÷r6†÷w2—BæBF†RæW‡B7F'B÷Vç2–â—B’âöæÇ’F†R¶W’6ÆÇ0¢òòò—C¢F†RÖVçRw2÷vâ7v—F6‚…¶6WEö&÷&FW&ÆW76Ò’æBF†R7F'Bw2Fòæ÷Bà§7FF–2ôåôÅEôTåDU#¢öæ6TÆö6³Æfâ†&ööÂ“âÒöæ6TÆö6³£¦æWr‚“° ¢òòò6WG2v†BÇB´VçFW"w27v—F6‚—2föÆÆ÷vVB'’à§V"fâöåöÇEöVçFW"‡7v—F6†VC¢fâ†&ööÂ’’°¢ÆWBòÒôåôÅEôTåDU"ç6WB‡7v—F6†VB“°§Ð¢òòòF†Rv–æF÷r&6²2—Bv2Â–b—B—2&÷&FW&ÆW72…¶6WEö&÷&FW&ÆW76Ò’à¦6öç7BtÕôõt”äDõtTC¢S3"Òƒƒ²ƒDC° ¢òòòÖ¶W2F†R6†÷vâv–æF÷r&÷&FW&ÆW72÷fW"—G2Ööæ—F÷"†öæ’÷"WG2—@¢òòò&6²2—Bv2Â2ÇB´VçFW"FöW2ÂöâF†Rv–æF÷rw2÷vâF‡&VBâfÇ6R–`¢òòòæòv–æF÷r—26†÷vâ–WBà§V"fâ6WEö&÷&FW&ÆW72†öã¢&ööÂ’Óâ&ööÂ°¢ÆWB‡væBÒ4„õtåô”âæÆöB„÷&FW&–æs£¤7V—&R“°¢–b‡væBÓÒ°¢&WGW&âfÇ6S°¢Ð¢ÆWBÖW76vRÒ–böâ²tÕôô$õ$DU$ÄU52ÒVÇ6R²tÕôõt”äDõtTBÓ°¢òò4dUE“¢Æ–â÷7BFòF†Rv–æF÷rF†R7v6†–âv2ÖFRf÷"à¢Vç6fR°¢v–æF÷w3£¥v–ã3#£¥T“£¥v–æF÷w4æDÖW76v–æs£¥÷7DÖW76vUr€¢6öÖR„…täB†‡væB2¦×WB7FC£¦ff“£¦5÷fö–B’’À¢ÖW76vRÀ¢v–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¥u$Òƒ’À¢v–æF÷w3£¥v–ã3#£¤f÷VæFF–öã£¤Å$Òƒ’À¢¢æ—5öö²‚¢Ð§Ð §V"fâÇEöVçFW"†‡væC¢¦×WB7FC£¦ff“£¦5÷fö–BÂÖW76vS¢S3"Âw&Ó¢W6—¦RÂÇ&Ó¢—6—¦R’Óâ&ööÂ°¢–bÖW76vRÓÒtÕôô$õ$DU$ÄU52°¢–bt”äDõtTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5öæöæR‚’°¢7v—F6…ö&÷&FW&ÆW72„…täB†‡væB’“°¢Ð¢&WGW&âG'VS°¢Ð¢–bÖW76vRÓÒtÕôõt”äDõtTB°¢–bt”äDõtTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5÷6öÖR‚’°¢7v—F6…ö&÷&FW&ÆW72„…täB†‡væB’“°¢Ð¢&WGW&âG'VS°¢Ð¢–bÖW76vRÓÒtÕô5D•dDRbb‡væB2W6—¦RÓÒ4„õtåô”âæÆöB„÷&FW&–æs£¤7V—&R’°¢ÆWBF÷Ö÷7BÒt”äDõtT@¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢æ5÷&Vb‚¢æ—5÷6öÖUöæB‡ÇwÂræ‡væBÓÒ‡væB2W6—¦RbbrçF÷Ö÷7B“°¢–bF÷Ö÷7B°¢ÆWB7F—fRÒ‡w&Òb„dddb’Òtô”ä5D•dR2W6—¦S°¢ÆWB¥ögFW"Ò–b7F—fR²…täEõDõÔõ5BÒVÇ6R²…täEôäõDõÔõ5BÓ°¢òò4dUE“¢F†R6†÷vâv–æF÷röâ—G2÷vâF‡&VC²¢Ö÷&FW"WFFRöæÇ’à¢Vç6fR°¢ÆWBòÒ6WEv–æF÷u÷2€¢…täB†‡væB’À¢6öÖR‡¥ögFW"’À¢À¢À¢À¢À¢5uôäôÔõdRÂ5uôäõ4•¤RÂ5uôäô5D•dDRÂ5uôäôõtäU%¤õ$DU"À¢“°¢Ð¢Ð¢&WGW&âfÇ6S°¢Ð¢òòÇB†VÆC¢&—B#’öbF†R¶W’w2fÆw2à¢6öç7BÅC¢—6—¦RÒÃÂ#“°¢òòF†R¶W’v2Ç&VG’F÷vã¢&WVBà¢6öç7B$UTC¢—6—¦RÒÃÂ3°¢6öç7Bdµõ$UEU$ã¢W6—¦RÒƒC°¢ÆWBVçFW"ÒÖF6‚ÖW76vR°¢tÕõ5•4´U”DõtâÓâw&ÒÓÒdµõ$UEU$âÀ¢òòF†R6†&7FW"F†R¶W’Ö¶W2Âv†–6‚F†RFVfVÇB&ö6VGW&Rv÷VÆ@¢òòGW&â–çFòF†Rv–æF÷rÖVçRw2¶W’à¢tÕõ5•44„"Óâw&ÒÓÒW6—¦S£¦g&öÒ†"uÇ"r’À¢òÓâfÇ6RÀ¢Ó°¢–bVçFW"ÇÂÇ&ÒbÅBÓÒÇÂ‡væB2W6—¦RÒ4„õtåô”âæÆöB„÷&FW&–æs£¤7V—&R’°¢&WGW&âfÇ6S°¢Ð¢–bÖW76vRÓÒtÕõ5•4´U”DõtâbbÇ&Òb$UTBÓÒ°¢òòöâF†Rv–æF÷rw2÷vâF‡&VBæB7–æ6‡&öæ÷W3¢F†R7G–ÆRæBÆ6P¢òò&R6†ævVBæBt”äDõtTFWFFVB&Vf÷&R—B&WGW&ç2†öæÇ’F†P¢òòÖVçRw2æBF†R7F'Bw27v—F6†W2&R÷7FVBÂ2tÕôò¦’à¢7v—F6…ö&÷&FW&ÆW72„…täB†‡væB’“°¢&W÷'Eö¶W•÷7v—F6‚„ôåôÅEôTåDU"ævWB‚’“°¢Ð¢G'VP§Ð ¢òòòv—fW27v—F6†VFv†BF†Rv–æF÷r—2gFW"F†R¶W’w27v—F6ƒ¢&÷&FW&ÆW70¢òòòv†–ÆR¶t”äDõtTFÒ¶VW2†÷r—Bv2&Vf÷&Râ7v—F6‚F†B6÷VÆBæ÷B&P¢òòòÖFRÆVfW2t”äDõtTF2—Bv2Â6òF†RÖöFR&W÷'FVB—2F†RVæ6†ævV@¢òòòöæRæBæ÷F†–æræWr—2¶WBà¦fâ&W÷'Eö¶W•÷7v—F6‚‡7v—F6†VC¢÷F–öãÂffâ†&ööÂ“â’°¢ÆWB&÷&FW&ÆW72Òt”äDõtTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5÷6öÖR‚“°¢–bÆWB6öÖR‡7v—F6†VB’Ò7v—F6†VB°¢7v—F6†VB†&÷&FW&ÆW72“°¢Ð§Ð ¢òòò†÷rv–æF÷rv2&Vf÷&R¶7v—F6…ö&÷&FW&ÆW76ÒÖFR—B6÷fW"—G2Ööæ—F÷"à§7G'V7Bv–æF÷vVB°¢‡væC¢W6—¦RÀ¢7G–ÆS¢—6—¦RÀ¢W…÷7G–ÆS¢—6—¦RÀ¢Æ6VÖVçC¢t”äDõuÄ4TÔTåBÀ¢F÷Ö÷7C¢&ööÂÀ§Ð ¢òò4dUE“¢v–æF÷rw2†æFÆR2çVÖ&W"æBÆ–âfÇVW2à§Vç6fR–×Â6VæBf÷"v–æF÷vVB·Ð §7FF–2t”äDõtTC¢×WFWƒÄ÷F–öãÅv–æF÷vVCãâÒ×WFWƒ£¦æWr„æöæR“° ¢òòòv†BFV6–FW2v†WF†W"&÷&FW&ÆW72v–æF÷r7F—2—†VÂ6†÷'Böb—G0¢òòòÖöæ—F÷"…¶&÷&FW&ÆW73£§7F—5÷6†÷'FÒ’à¢5¶FW&—fR„6ÆöæRÂ6÷’•Ð§7G'V7B&÷&FW&ÆW72°¢òòòÄ%ô$õ$DU$ÄU55ôU„5F¢Çv—26÷fW"F†Rv†öÆRÖöæ—F÷"à¢W†7C¢&ööÂÀ¢òòò7v6†–â&–vvW"F†âF†RÖöæ—F÷"Â÷"Ä%ôäõõDT$”ävð¢òòòÄ%ô$õ$DU$ÄU55ô4ôÕõ4TFà¢6ö×÷6VC¢&ööÂÀ¢òòò'Vææ–ærVæFW"v–æR…¶öå÷v–æVÒ’à¢v–æS¢&ööÂÀ§Ð ¦–×Â&÷&FW&ÆW72°¢òòòv†WF†W"F†Rv–æF÷r7F—2—†VÂ6†÷'Böb—G2Ööæ—F÷"†æBF÷Ö÷7B¢òòò6òF†BEtÒ¶VW2—B–â6ö×÷6VBfÆ—âæWfW"VæFW"v–æS¢F†W&R—2æð¢òòòEtÒÂæBv–æWƒÖ&·2v–æF÷rgVÆÂ×67&VVà¢òòò†ôäUEõtÕõ5DDUôeTÄÅ45$TTæ’öæÇ’–b—B6÷fW'2—G2v†öÆRÖöæ—F÷#²¢òòòv–æF÷r—†VÂ6†÷'Böb—B—2æ÷BÂæBv—F†÷WBg&ÖR—B—2Ç6ð¢òòòf—†VB–â6—¦RÂv†–6‚v–æF÷rÖævW'2fÆöBà¢fâ7F—5÷6†÷'B‡6VÆb’Óâ&ööÂ°¢6VÆbæW†7Bbb6VÆbçv–æRbb6VÆbæ6ö×÷6V@¢Ð§Ð ¢òòòÖ¶W2‡væF&÷&FW&ÆW72v–æF÷r÷fW"F†RÖöæ—F÷"—B—2öâÂ÷"Â–b—@¢òòò—2öæRÂWG2&6²—G2g&ÖRÂÆ6RæB6—¦RâöâF†Rv–æF÷rw2F‡&VBà¦fâ7v—F6…ö&÷&FW&ÆW72†‡væC¢…täB’°¢W6Rv–æF÷w3£¥v–ã3#£¤w&†–73£¤vF“£§´vWDÖöæ—F÷$–æfõrÂÔôä•Dõ%ôDTdTÅEDôäT$U5BÂÔôä•Dõ$”ädòÂÖöæ—F÷$g&öÕv–æF÷wÓ°¢òòæ÷B†VÆBv†–ÆRF†Rv–æF÷r—2Ö÷fVC¢F†B6VæG2—BÖW76vW2à¢ÆWBv2Òt”äDõtTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’çF¶R‚“°¢òò4dUE“¢÷W"6ÆÆW"w2v–æF÷rÂöâ—G2÷vâF‡&VC²Æ–â6ÆÇ2öâ—Bà¢Vç6fR°¢–bÆWB6öÖR‡v2’Òv2æf–ÇFW"‡ÇwÂræ‡væBÓÒ‡væBã2W6—¦R’°¢6WEv–æF÷tÆöæuG%r†‡væBÂutÅõ5E”ÄRÂv2ç7G–ÆR“°¢6WEv–æF÷tÆöæuG%r†‡væBÂutÅôU…5E”ÄRÂv2æW…÷7G–ÆR“°¢ÆWBòÒ6WEv–æF÷uÆ6VÖVçB†‡væBÂgv2çÆ6VÖVçB“°¢òòF†Rg&ÖRWB&6²—2G&vã²Ç6òG&÷…täEõDõÔõ5B–b6ö×÷6VB&÷&FW&ÆW726WB—Bà¢ÆWB†gFW"ÂfÆw2’Ò–bv2çF÷Ö÷7B°¢…6öÖR„…täEôäõDõÔõ5B’Â5uôäôÔõdRÂ5uôäõ4•¤RÂ5uôäôõtäU%¤õ$DU"Â5uôe$ÔT4„ätTB¢ÒVÇ6R°¢„æöæRÂ5uôäôÔõdRÂ5uôäõ4•¤RÂ5uôäõ¤õ$DU"Â5uôäôõtäU%¤õ$DU"Â5uôe$ÔT4„ätTB¢Ó°¢ÆWBòÒ6WEv–æF÷u÷2†‡væBÂgFW"ÂÂÂÂÂfÆw2“°¢G&6–æs£¦FV'Vr‚$ÇB´VçFW#¢F†Rv–æF÷r—2&6²2—Bv2"“°¢&WGW&ã°¢Ð¢ÆWB×WBÆ6VÖVçBÒt”äDõuÄ4TÔTåB²ÆVæwFƒ¢6—¦Uööc££Åt”äDõuÄ4TÔTåCâ‚’2S3"ÂâäFVfVÇC£¦FVfVÇB‚’Ó°¢ÆWB×WBÖöæ—F÷"ÒÔôä•Dõ$”ädò²6%6—¦S¢6—¦Uööc££ÄÔôä•Dõ$”ädóâ‚’2S3"ÂâäFVfVÇC£¦FVfVÇB‚’Ó°¢–bvWEv–æF÷uÆ6VÖVçB†‡væBÂf×WBÆ6VÖVçB’æ—5öW'"‚¢ÇÂvWDÖöæ—F÷$–æfõr„Ööæ—F÷$g&öÕv–æF÷r†‡væBÂÔôä•Dõ%ôDTdTÅEDôäT$U5B’Âf×WBÖöæ—F÷"’æ5ö&ööÂ‚¢°¢G&6–æs£§v&â‚$ÇB´VçFW#¢F†Rv–æF÷rw2Æ6R÷"—G2Ööæ—F÷"—2æ÷B¶æ÷vã²F†Rv–æF÷r7F—22—B—2"“°¢&WGW&ã°¢Ð¢ÆWB7G–ÆRÒvWEv–æF÷tÆöæuG%r†‡væBÂutÅõ5E”ÄR“°¢ÆWBW…÷7G–ÆRÒvWEv–æF÷tÆöæuG%r†‡væBÂutÅôU…5E”ÄR“°¢ÆWBg&ÖRÒu5ôõdU$ÄTEt”äDõrã2—6—¦S°¢ÆWBVFvW2Ò…u5ôU…ôDÄtÔôDÄe$ÔRÂu5ôU…õt”äDõtTDtRÂu5ôU…ô4Ä”TåDTDtRÂu5ôU…õ5DD”4TDtR’ã2—6—¦S°¢6WEv–æF÷tÆöæuG%r†‡væBÂutÅõ5E”ÄRÂ7G–ÆRbg&ÖR“°¢6WEv–æF÷tÆöæuG%r†‡væBÂutÅôU…5E”ÄRÂW…÷7G–ÆRbVFvW2“°¢ÆWBÒÒÖöæ—F÷"ç&4Ööæ—F÷#°¢òòöæÇ’G&–Ò‚öfb&÷&FW&ÆW72†V–v‡Bv†VâF†R7v6†–âW†6VVG2F†RÖöæ—F÷"w0¢òòF–ÖVç6–öç2†÷"÷FVB–âf–Ä%ôäõõDT$”äsÓòÄ%ô$õ$DU$ÄU55ô4ôÕõ4TCÓ’À¢òò¶VW–ærgVÆÂÖöæ—F÷"†V–v‡Bf÷"æ÷&ÖÂæF—fR×&W6öÇWF–öâòrÕ5”ä26WGW0¢òò†fö–G2v–æF÷w2F6¶&"WFòÖ†–FR&Vw&W76–öç2’â÷B÷WBv—F‚Ä%ô$õ$DU$ÄU55ôU„5CÓà¢òòæWfW"VæFW"v–æRÂv†W&RF†RG&–Ò7F÷2F†Rv–æF÷r6÷VçF–ær2gVÆÂ×67&VVà¢òò…¶&÷&FW&ÆW73£§7F—5÷6†÷'FÒ“²F†RF‡&VR7v—F6†W2&RF†Vâ–væ÷&VBà¢ÆWBVçeööâÒÆæÖS¢g7G'Â°¢7FC£¦Vçc£§f"†æÖR¢æö²‚¢æ—5÷6öÖUöæB‡ÇgÂÖF6†W2‡bçG&–Ò‚’çFõö66–•öÆ÷vW&66R‚’æ5÷7G"‚’Â#"Â&öâ"Â'G'VR"’¢Ó°¢ÆWB6ö×÷6VBÒõdU%4•¤TEõ5t4„”âæÆöB„÷&FW&–æs£¥&VÆ†VB¢ÇÂVçeööâ‚$Ä%ôäõõDT$”är"¢ÇÂVçeööâ‚$Ä%ô$õ$DU$ÄU55ô4ôÕõ4TB"“°¢ÆWB6†÷'BÒ&÷&FW&ÆW72°¢W†7C¢Vçeööâ‚$Ä%ô$õ$DU$ÄU55ôU„5B"’À¢6ö×÷6VBÀ¢v–æS¢öå÷v–æR‚’À¢Ð¢ç7F—5÷6†÷'B‚“°¢ÆWB&÷&FW&ÆW75ö‚Ò–b6†÷'B°¢†Òæ&÷GFöÒÒÒçF÷’ç6GW&F–æu÷7V"ƒ¢ÒVÇ6R°¢Òæ&÷GFöÒÒÒçF÷ ¢Ó°¢òòv†Vâ&÷&FW&ÆW75ö†—2‚6†÷'FW"F†âF†RÖöæ—F÷"Fò7F’–âEtÒ6ö×÷6VBfÆ—À¢òòv–æF÷w26†VÆÂFöW2æ÷BG&VBF†Rv–æF÷r2gVÆÇ67&VVâæBÆVfW2F†RF6¶&"öâF÷à¢òò&öÖ÷FRFò…täEõDõÔõ5Bv†–ÆR7F—fR†6ÆV&VBöâtÕô5D•dDRtô”ä5D•dRf÷"ÇBµF"’à¢ÆWB¥ögFW"Ò–b6†÷'B²…täEõDõÔõ5BÒVÇ6R²…täEõDõÓ°¢ÆWBòÒ6WEv–æF÷u÷2€¢‡væBÀ¢6öÖR‡¥ögFW"’À¢ÒæÆVgBÀ¢ÒçF÷À¢Òç&–v‡BÒÒæÆVgBÀ¢&÷&FW&ÆW75ö‚À¢5uôäôõtäU%¤õ$DU"Â5uôe$ÔT4„ätTBÀ¢“°¢¥t”äDõtTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’Ò6öÖR…v–æF÷vVB°¢‡væC¢‡væBã2W6—¦RÀ¢7G–ÆRÀ¢W…÷7G–ÆRÀ¢Æ6VÖVçBÀ¢F÷Ö÷7C¢6†÷'BÀ¢Ò“°¢G&6–æs£¦FV'Vr€¢ÆVgBÒÒæÆVgBÀ¢F÷ÒÒçF÷À¢v–GF‚ÒÒç&–v‡BÒÒæÆVgBÀ¢†V–v‡BÒÒæ&÷GFöÒÒÒçF÷À¢$ÇB´VçFW#¢F†Rv–æF÷r6÷fW'2—G2Ööæ—F÷"Âv—F†÷WBg&ÖR ¢“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöBÇEöVçFW%÷FW7G2°¢W6R7FC£§7–æ3£¦FöÖ–3£§´FöÖ–5S‚Â÷&FW&–æwÓ° ¢W6R7WW#£§µt”äDõtTBÂt”äDõuÄ4TÔTåBÂv–æF÷vVBÂ&W÷'Eö¶W•÷7v—F6‡Ó° ¢òòòv†BF†R6ÆÆ&6²v2Æ7Bv—fVã¢æ÷F†–ærÂv–æF÷vVBÂ"&÷&FW&ÆW72à¢7FF–2t•dTã¢FöÖ–5S‚ÒFöÖ–5Sƒ£¦æWrƒ“° ¢fâ&V6÷&B†&÷&FW&ÆW73¢&ööÂ’°¢t•dTâç7F÷&R†–b&÷&FW&ÆW72²"ÒVÇ6R²ÒÂ÷&FW&–æs£¥6W77B“°¢Ð ¢fâ6WE÷v–æF÷vVB‡v3¢÷F–öãÅv–æF÷vVCâ’°¢¥t”äDõtTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’Òv3°¢Ð ¢fâ÷v–æF÷uö&Vf÷&R‚’Óâv–æF÷vVB°¢v–æF÷vVB²‡væC¢Â7G–ÆS¢ÂW…÷7G–ÆS¢ÂÆ6VÖVçC¢t”äDõuÄ4TÔTåC£¦FVfVÇB‚’ÂF÷Ö÷7C¢fÇ6RÐ¢Ð ¢òòòF†R6ÆÆ&6²vWG2F†RÖöFRF†Rv–æF÷rVæFVB–ã¢&÷&FW&ÆW72gFW"¢òòò7v—F6‚Fò—BÂv–æF÷vVBgFW"F†Rv’&6²ÂF†RVæ6†ævVBÖöFRgFW"¢òòò7v—F6‚F†B6÷VÆBæ÷B&RÖFRÂæBæ÷F†–ær—26ÆÆVBv—F†÷WBöæRà¢5·FW7EÐ¢fâF†Uö¶W•÷7v—F6…÷&W÷'G5÷F†U÷&W7VÇF–æuöÖöFR‚’°¢ÆWB7v—F6†VC¢fâ†&ööÂ’Ò&V6÷&C°¢òòv–æF÷vVBÓâ&÷&FW&ÆW727V66VVFVC¢t”äDõtTF¶VW2†÷r—Bv2à¢6WE÷v–æF÷vVB…6öÖR†÷v–æF÷uö&Vf÷&R‚’’“°¢&W÷'Eö¶W•÷7v—F6‚…6öÖR‚g7v—F6†VB’“°¢ÆWBFõö&÷&FW&ÆW72Òt•dTâæÆöB„÷&FW&–æs£¥6W77B“°¢òò&÷&FW&ÆW72Óâv–æF÷vVB7V66VVFVC¢t”äDõtTF—2V×G’v–âà¢6WE÷v–æF÷vVB„æöæR“°¢&W÷'Eö¶W•÷7v—F6‚…6öÖR‚g7v—F6†VB’“°¢ÆWBFõ÷v–æF÷vVBÒt•dTâæÆöB„÷&FW&–æs£¥6W77B“°¢òòv–æF÷vVBÓâ&÷&FW&ÆW72f–ÆVB‡Æ6R÷"Ööæ—F÷"Væ¶æ÷vâ“¢7F–ÆÂV×G’à¢t•dTâç7F÷&RƒÂ÷&FW&–æs£¥6W77B“°¢&W÷'Eö¶W•÷7v—F6‚…6öÖR‚g7v—F6†VB’“°¢ÆWBgFW%öf–ÇW&RÒt•dTâæÆöB„÷&FW&–æs£¥6W77B“°¢òòæò6ÆÆ&6²&Vv—7FW&VC¢æ÷F†–ærFò6ÆÂà¢t•dTâç7F÷&RƒÂ÷&FW&–æs£¥6W77B“°¢&W÷'Eö¶W•÷7v—F6‚„æöæR“°¢ÆWBVç&Vv—7FW&VBÒt•dTâæÆöB„÷&FW&–æs£¥6W77B“°¢6WE÷v–æF÷vVB„æöæR“°¢76W'EöW‡Fõö&÷&FW&ÆW72Â"“°¢76W'EöW‡Fõ÷v–æF÷vVBÂ“°¢76W'EöW†gFW%öf–ÇW&RÂÂ&f–ÆVB7v—F6‚&W÷'G2F†RVæ6†ævVB‡v–æF÷vVB’ÖöFR"“°¢76W'EöW‡Vç&Vv—7FW&VBÂ“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöB&W6VçFW%÷v–æF÷u÷&ö5÷FW7G2°¢W6R7FC£¦ff“£¦5÷fö–C°¢W6R7FC£§7–æ3£¤×WFWƒ°¢W6R7FC£§7–æ3£¦FöÖ–3£¤÷&FW&–æs° ¢W6R7WW#£§°¢…täBÂÅ$ÒÂÅ$U5TÅBÂ45ô´U”ÔTåRÂ45õ$U5Dõ$RÂ4„õtåô”âÂtÕôÄ%UEDôäDõtâÂtÕôÔõU4TÔõdRÀ¢tÕõ5•44„"ÂtÕõ5•44ôÔÔäBÂtÕõ5•4´U”DõtâÂu$ÒÂv–æF÷tÖW76vT†æFÆW"À¢F—7F6…÷&W6VçFW%öÖW76vRÂ†æFÆU÷&W6VçFW%÷v–æF÷u÷&ö2Âöå÷&W6VçFW%öÖW76vRÀ¢v–æF÷u÷&ö2À¢Ó° ¢7FF–2$U4TåDU%õDU5EôÄô4³¢×WFWƒÂ‚“âÒ×WFWƒ£¦æWr‚‚’“°¢7FF–2$T4õ$DTC¢×WFWƒÅfV3Â‡W6—¦RÂS3"ÂW6—¦RÂ—6—¦R“ãâÒ×WFWƒ£¦æWr…fV3£¦æWr‚’“° ¢fâFW7Eö†æFÆW"†‡væC¢¦×WB5÷fö–BÂÖW76vS¢S3"Âw&Ó¢W6—¦RÂÇ&Ó¢—6—¦R’Óâ&ööÂ°¢$T4õ$DT@¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚‚†‡væB2W6—¦RÂÖW76vRÂw&ÒÂÇ&Ò’“°¢ÖW76vRÓÒtÕôÄ%UEDôäDõtà¢Ð ¢7G'V7B&W7F÷&TwV&B°¢&Weö†æFÆW#¢÷F–öãÅv–æF÷tÖW76vT†æFÆW#âÀ¢&We÷6†÷våö–ã¢W6—¦RÀ¢Ð ¢–×ÂG&÷f÷"&W7F÷&TwV&B°¢fâG&÷‚f×WB6VÆb’°¢ÆWBòÒöå÷&W6VçFW%öÖW76vR‡6VÆbç&Weö†æFÆW"“°¢4„õtåô”âç7F÷&R‡6VÆbç&We÷6†÷våö–âÂ÷&FW&–æs£¥&VÆV6R“°¢$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢Ð¢Ð ¢5·FW7EÐ¢fâ&W6VçFW%÷v–æF÷u÷&ö5÷&÷WFW5öÖW76vW5÷Fõ÷&Vv—7FW&VEö†æFÆW"‚’°¢ÆWBöÆö6²Ò$U4TåDU%õDU5EôÄô4²æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢ÆWB&We÷6†÷våö–âÒ4„õtåô”âæÆöB„÷&FW&–æs£¤7V—&R“°¢ÆWB&Weö†æFÆW"Òöå÷&W6VçFW%öÖW76vR„æöæR“°¢ÆWB÷&W7F÷&RÒ&W7F÷&TwV&B°¢&Weö†æFÆW"À¢&We÷6†÷våö–âÀ¢Ó°¢$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“° ¢ÆWBf¶Uö‡væBÒƒSSW6—¦R2¦×WB5÷fö–C° ¢òòv—F‚æò†æFÆW"–ç7FÆÆVBÂÖW76vW272F‡&÷Vv‚Væ6öç7VÖVBà¢76W'B‚F—7F6…÷&W6VçFW%öÖW76vR†f¶Uö‡væBÂtÕôÄ%UEDôäDõtâÂÂ"’“°¢76W'B‚†æFÆU÷&W6VçFW%÷v–æF÷u÷&ö2†f¶Uö‡væBÂtÕôÄ%UEDôäDõtâÂÂ"’“° ¢òò–ç7FÆÂ†æFÆW"æBfW&–g’&Wf–÷W2v2æöæRà¢76W'B†öå÷&W6VçFW%öÖW76vR…6öÖR‡FW7Eö†æFÆW"’’æ—5öæöæR‚’“° ¢òò6öç7VÖVBÖW76vR&WGW&ç2G'VRòÅ$U5TÅBƒ’v—F†÷WBF÷V6†–ærFVev–æF÷u&ö5rà¢76W'B†F—7F6…÷&W6VçFW%öÖW76vR†f¶Uö‡væBÂtÕôÄ%UEDôäDõtâÂƒÂƒ#"’“°¢76W'EöW€¢v–æF÷u÷&ö2„…täB†f¶Uö‡væB’ÂtÕôÄ%UEDôäDõtâÂu$Òƒƒ32’ÂÅ$ÒƒƒCB’’À¢Å$U5TÅBƒ¢“° ¢òòVæ6öç7VÖVBÖW76vR76W2F‡&÷Vv‚‡&WGW&ç2fÇ6R’à¢76W'B‚†æFÆU÷&W6VçFW%÷v–æF÷u÷&ö2†f¶Uö‡væBÂtÕôÔõU4TÔõdRÂƒSRÂƒcb’“° ¢76W'EöW€¢¥$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’À¢fV2°¢ƒƒSSÂtÕôÄ%UEDôäDõtâÂƒÂƒ#"’À¢ƒƒSSÂtÕôÄ%UEDôäDõtâÂƒ32ÂƒCB’À¢ƒƒSSÂtÕôÔõU4TÔõdRÂƒSRÂƒcb’À¢Ð¢“°¢$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“° ¢òò45ô´U”ÔTåR†–æ6ÇVF–ærÆ÷rÖæ–&&ÆRÖöF–f–W'2’—27W&W76VB&Vf÷&R&V6†–ærF†R†æFÆW"À¢òòv†–ÆR÷F†W"tÕõ5•44ôÔÔäB6öFW27F–ÆÂ&V6‚F†R†æFÆW"à¢76W'EöW€¢v–æF÷u÷&ö2€¢…täB†f¶Uö‡væB’À¢tÕõ5•44ôÔÔäBÀ¢u$Ò…45ô´U”ÔTåR2W6—¦RÂƒ2’À¢Å$Òƒ’À¢’À¢Å$U5TÅBƒ¢“°¢76W'B…$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5öV×G’‚’“°¢76W'B‚†æFÆU÷&W6VçFW%÷v–æF÷u÷&ö2€¢f¶Uö‡væBÀ¢tÕõ5•44ôÔÔäBÀ¢45õ$U5Dõ$R2W6—¦RÀ¢À¢’“°¢76W'EöW€¢¥$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’À¢fV2²ƒƒSSÂtÕõ5•44ôÔÔäBÂ45õ$U5Dõ$R2W6—¦RÂ•Ð¢“°¢$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“° ¢òòÇB´VçFW"öâ4„õtåô”âF¶W2&V6VFVæ6R÷fW"F†R&W6VçFW"†æFÆW"À¢òòv†–ÆRc…tÕõ5•4´U”Dõtâdµôc’fÆÇ2F‡&÷Vv‚FòF†R&W6VçFW"†æFÆW"à¢4„õtåô”âç7F÷&R†f¶Uö‡væB2W6—¦RÂ÷&FW&–æs£¥&VÆV6R“°¢76W'EöW€¢v–æF÷u÷&ö2€¢…täB†f¶Uö‡væB’À¢tÕõ5•44„"À¢u$Ò‡W6—¦S£¦g&öÒ†"uÇ"r’’À¢Å$ÒƒÃÂ#’’À¢’À¢Å$U5TÅBƒ¢“°¢76W'B…$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5öV×G’‚’“° ¢76W'B‚†æFÆU÷&W6VçFW%÷v–æF÷u÷&ö2€¢f¶Uö‡væBÀ¢tÕõ5•4´U”DõtâÀ¢ƒs’À¢ÃÂ#’À¢’“°¢76W'EöW€¢¥$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’À¢fV2²ƒƒSSÂtÕõ5•4´U”DõtâÂƒs’ÂÃÂ#’•Ð¢“° ¢òò7v–ær&6²FòæöæR&WGW&ç2F†R–ç7FÆÆVB†æFÆW"æB7F÷2F—7F6‚à¢ÆWB&VÖ÷fVBÒöå÷&W6VçFW%öÖW76vR„æöæR“°¢76W'B€¢&VÖ÷fVBæ—5÷6öÖUöæB‡ÆgÂ7FC£§G#£¦fåöFG%öW†bÂFW7Eö†æFÆW"2v–æF÷tÖW76vT†æFÆW"’¢“°¢$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ6ÆV"‚“°¢76W'B‚F—7F6…÷&W6VçFW%öÖW76vR†f¶Uö‡væBÂtÕôÄ%UEDôäDõtâÂÂ"’“°¢76W'B…$T4õ$DTBæÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’’æ—5öV×G’‚’“°¢Ð§Ð ¦fâÖ¶U÷v–æF÷r‡v–GFƒ¢S3"Â†V–v‡C¢S3"’Óâv–æF÷w3£¦6÷&S£¥&W7VÇCÄ…täCâ°¢6öç7B4Ä53¢5u5E"Òr‚&Æ'"“°¢òò4dUE“¢&Vv—7FW'2÷W"6Æ72öæ6RæB7&VFW2v–æF÷röb—Bà¢Vç6fR°¢ÆWB–ç7Fæ6RÒvWDÖöGVÆT†æFÆUr„æöæR“ó°¢ÆWB6Æ72ÒtäD4Ä54U…r°¢6%6—¦S¢6—¦Uööc££ÅtäD4Ä54U…sâ‚’2S3"À¢ÇfåvæE&ö3¢6öÖR‡v–æF÷u÷&ö2’À¢„–ç7Fæ6S¢–ç7Fæ6Ræ–çFò‚’À¢Ç7¤6Æ74æÖS¢4Ä52À¢„7W'6÷#¢ÆöD7W'6÷%r„æöæRÂ”D5ô%$õr“òÀ¢âäFVfVÇC£¦FVfVÇB‚¢Ó°¢&Vv—7FW$6Æ74W…r‚f6Æ72“°¢ÆWB×WB&V7BÒ$T5B°¢ÆVgC¢À¢F÷¢À¢&–v‡C¢v–GF‚2“3"À¢&÷GFöÓ¢†V–v‡B2“3"À¢Ó°¢F§W7Ev–æF÷u&V7B‚f×WB&V7BÂu5ôõdU$ÄTEt”äDõrÂfÇ6R“ó°¢7&VFUv–æF÷tW…r€¢t”äDõuôU…õ5E”ÄRƒ’À¢4Ä52À¢r‚&Æ'"’À¢u5ôõdU$ÄTEt”äDõrÂu5õd•4”$ÄRÀ¢5uõU4TDTdTÅBÀ¢5uõU4TDTdTÅBÀ¢&V7Bç&–v‡BÒ&V7BæÆVgBÀ¢&V7Bæ&÷GFöÒÒ&V7BçF÷À¢æöæRÀ¢æöæRÀ¢6öÖR†–ç7Fæ6Ræ–çFò‚’’À¢æöæRÀ¢¢Ð§Ð ¦fâV×‚’°¢ÆWB×WBÖW76vRÒÕ4s£¦FVfVÇB‚“°¢òò4dUE“¢F†R7FæF&BÖW76vRÆö÷öbF†—2F‡&VBw2v–æF÷rà¢Vç6fR°¢v†–ÆRvWDÖW76vUr‚f×WBÖW76vRÂæöæRÂÂ’æ5ö&ööÂ‚’°¢ÆWBòÒG&ç6ÆFTÖW76vR‚fÖW76vR“°¢F—7F6„ÖW76vUr‚fÖW76vR“°¢Ð¢Ð§Ð §V"†7&FR’fâ—5öçf–F–ö&Æ6·vVÆÅöFW67&—F–öâ†FW67&—F–öã¢g7G"’Óâ&ööÂ°¢ÆWBWW"ÒFW67&—F–öâçFõö66–•÷WW&66R‚“°¢–bWW"æ6öçF–ç2‚$$Ä4µtTÄÂ"’°¢&WGW&âG'VS°¢Ð¢–bWW"æ6öçF–ç2‚%TE$ò"¢ÇÂWW"æ6öçF–ç2‚%%E‚S"¢ÇÂWW ¢ç7Æ—B‡Æ3¢6†'Â2æ—5ö66–•öÇ†çVÖW&–2‚’¢æç’‡ÇwÂrÓÒ$D"¢°¢&WGW&âfÇ6S°¢Ð¢WW"æ6öçF–ç2‚%%E‚S"§Ð ¢5¶6fr‡FW7B•Ð¦ÖöB&÷&FW&ÆW75÷FW7G2°¢W6R7WW#£¤&÷&FW&ÆW73° ¢fâ6†÷'B†W†7C¢&ööÂÂ6ö×÷6VC¢&ööÂÂv–æS¢&ööÂ’Óâ&ööÂ°¢&÷&FW&ÆW72°¢W†7BÀ¢6ö×÷6VBÀ¢v–æRÀ¢Ð¢ç7F—5÷6†÷'B‚¢Ð ¢5·FW7EÐ¢fâv–æF÷w5ö¶VW5ö÷—†VÅööfeööæÇ•öf÷%ö6ö×÷6VEöfÆ—‚’°¢76W'B‡6†÷'B†fÇ6RÂG'VRÂfÇ6R’“°¢76W'B‚6†÷'B†fÇ6RÂfÇ6RÂfÇ6R’“°¢76W'B‚6†÷'B‡G'VRÂG'VRÂfÇ6R’“°¢Ð ¢5·FW7EÐ¢fâv–æUö6÷fW'5ö—G5öÖöæ—F÷%öW†7FÇ’‚’°¢òòv–æWƒ6WG2ôäUEõtÕõ5DDUôeTÄÅ45$TTâöæÇ’f÷"v–æF÷rF†@¢òò6÷fW'2—G2v†öÆRÖöæ—F÷"à¢76W'B‚6†÷'B†fÇ6RÂG'VRÂG'VR’“°¢76W'B‚6†÷'B†fÇ6RÂfÇ6RÂG'VR’“°¢76W'B‚6†÷'B‡G'VRÂG'VRÂG'VR’“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöBÆ§•÷F÷V6…öæE÷7V&Ö—E÷FW7G2°¢W6R7WW#£¢£°¢W6R7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5W6—¦S° ¢5·FW7EÐ¢fâ7'6U÷F–ÆUöÖ–æw5÷v—EööæÇ•ö&Vf÷&U÷VæÖ2‚’°¢ÆWB÷W&F–öç2ÒÇVæÖ7Â°¢ÆWB6ÆÇ2Ò7FC£¦6VÆÃ£¥&Vd6VÆÃ£¦æWr…fV3£¦æWr‚’“°¢ÆWB&V6÷&BÒÆæÖWÂ6ÆÇ2æ&÷'&÷uö×WB‚’çW6‚†æÖR“°¢†÷7C£§6VæE÷F–ÆUöÖ–æw2€¢VæÖ2À¢ÇÂ&V6÷&B‚'v—Bf÷"6÷–W2"’À¢ÇÂ&V6÷&B‚&÷&FW"w&†–72gFW"6ö×WFR"’À¢ÇÂ&V6÷&B‚&Ö&²w&†–726VæB"’À¢ÇÂ&V6÷&B‚'WFFRF–ÆRÖ–æw2"’À¢“°¢6ÆÇ2æ–çFõö–ææW"‚¢Ó°¢76W'EöW€¢÷W&F–öç2‡G'VR’À¢²'v—Bf÷"6÷–W2"Â&÷&FW"w&†–72gFW"6ö×WFR"Â'WFFRF–ÆRÖ–æw2%Ð¢“°¢76W'EöW€¢÷W&F–öç2†fÇ6R’À¢²'v—Bf÷"6÷–W2"Â&÷&FW"w&†–72gFW"6ö×WFR"Â'WFFRF–ÆRÖ–æw2%Ð¢“°¢Ð ¢fâÆ–æV%÷W6…öFV6Æ&VB†÷WC¢f×WBfV3Â‡W6—¦RÂfV3Â‡W6—¦RÂW6—¦R“â“âÂ¶W“¢W6—¦RÂ&ævS¢‡W6—¦RÂW6—¦R’’°¢ÖF6‚÷WBæ—FW%ö×WB‚’æf–æB‡Â†²Âò—Â¦²ÓÒ¶W’’°¢6öÖR‚…òÂ&ævW2’’Óâ°¢–b&ævW2æ6öçF–ç2‚g&ævR’°¢&ævW2çW6‚‡&ævR“°¢Ð¢Ð¢æöæRÓâ÷WBçW6‚‚†¶W’ÂfV2·&ævUÒ’’À¢Ð¢Ð ¢5·FW7EÐ¢fâFV6Æ&VE÷w&—FW5öFVGWöÖF6†W5öÆ–æV%÷&VfW&Væ6R‚’°¢ÆWBf—†VBÒ°¢ƒƒW6—¦RÂƒW6—¦RÂcGW6—¦R’’À¢ƒƒ#Âƒ#‚Â#Sb’’À¢ƒƒÂƒÂcB’’À¢ƒƒÂƒÂ#‚’’À¢ƒƒ3ÂƒcBÂ“b’’À¢ƒƒ#Âƒ#‚Â#Sb’’À¢ƒƒ#ÂƒS"ÂcC’’À¢ƒƒÂƒ#SbÂS"’’À¢Ó°¢ÆWB×WBf7C¢fV3Â‡W6—¦RÂfV3Â‡W6—¦RÂW6—¦R“â“âÒfV3£¦æWr‚“°¢ÆWB×WB'•ö¶W“¢f7DÖÇW6—¦RÂW6—¦SâÒf7DÖ£¦FVfVÇB‚“°¢ÆWB×WBÆ–æV#¢fV3Â‡W6—¦RÂfV3Â‡W6—¦RÂW6—¦R“â“âÒfV3£¦æWr‚“°¢f÷"b†¶W’Â&ævR’–âff—†VB°¢W6…öFV6Æ&VE÷&ævR‚f×WBf7BÂf×WB'•ö¶W’Â¶W’ÂÇÂ¶W’Â&ævR“°¢Æ–æV%÷W6…öFV6Æ&VB‚f×WBÆ–æV"Â¶W’Â&ævR“°¢Ð¢76W'EöW†f7BÂÆ–æV"“° ¢òòFWFW&Ö–æ—7F–2gW§¢÷fW"–çFW&ÆVfVB¶W—2æB'F–ÆÇ’&WVFVB&ævW2à¢ÆWB×WB6VVC¢ScBÒƒTTTEô4dUô$$Uó#3C°¢ÆWB×WBæW‡BÒÇÂÓâW6—¦R°¢6VVBãÒ6VVBÃÂ3°¢6VVBãÒ6VVBãâs°¢6VVBãÒ6VVBÃÂs°¢6VVB2W6—¦P¢Ó°¢ÆWB×WBf7EögW§£¢fV3Â‡W6—¦RÂfV3Â‡W6—¦RÂW6—¦R“â“âÒfV3£¦æWr‚“°¢ÆWB×WB'•ö¶W•ögW§£¢f7DÖÇW6—¦RÂW6—¦SâÒf7DÖ£¦FVfVÇB‚“°¢ÆWB×WBÆ–æV%ögW§£¢fV3Â‡W6—¦RÂfV3Â‡W6—¦RÂW6—¦R“â“âÒfV3£¦æWr‚“°¢f÷"ò–ââã3°¢ÆWB¶W’Òƒ²†æW‡B‚’Rr’¢ƒ°¢ÆWBFG"Ò†æW‡B‚’R"’¢cC°¢ÆWBÆVâÒ‚†æW‡B‚’RB’²’¢cC°¢ÆWB&ævRÒ†FG"ÂFG"²ÆVâ“°¢W6…öFV6Æ&VE÷&ævR‚f×WBf7EögW§¢Âf×WB'•ö¶W•ögW§¢Â¶W’ÂÇÂ¶W’Â&ævR“°¢Æ–æV%÷W6…öFV6Æ&VB‚f×WBÆ–æV%ögW§¢Â¶W’Â&ævR“°¢Ð¢76W'EöW†f7EögW§¢ÂÆ–æV%ögW§¢“°¢Ð ¢5·FW7EÐ¢fâfÆ–v‡E÷F÷V6…÷VæF–æuöÖFW&–Æ—¦W5öÆ¦–Ç•öæEö66†W2‚’°¢ÆWBF÷V6‚ÒfÆ–v‡EF÷V6ƒ£¥VæF–ær°¢æ÷FVC¢&VÇVFTæ÷FW2²Ö÷fW3¢fV2³Â#%ÒÂ&VC¢fV2³32ÂCEÒÒÀ¢g&öÓ¢C"À¢'V–ÇC¢7FC£§7–æ3£¤öæ6TÆö6³£¦æWr‚’À¢Ó°¢ÖF6‚gF÷V6‚°¢fÆ–v‡EF÷V6ƒ£¥VæF–ær²'V–ÇBÂââÒÓâ76W'B†'V–ÇBævWB‚’æ—5öæöæR‚’’À¢fÆ–v‡EF÷V6ƒ£¥&VG’…ò’Óâæ–2‚&W‡V7FVBVæF–ær"’À¢Ð¢ÆWB6ÆÇ2ÒFöÖ–5W6—¦S£¦æWrƒ“°¢ÆWBf—'7BÒF÷V6‚ævWEö÷%ö'V–ÆB‡Ææ÷FVBÂg&ö×Â°¢6ÆÇ2æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢F÷V6ƒ£¦öb‚eµÒÂæöæRÂæ÷FVBÂg&öÒ¢Ò“°¢76W'EöW†6ÆÇ2æÆöB„÷&FW&–æs£¥&VÆ†VB’Â“°¢76W'EöW†f—'7Bæg&öÒÂC"“°¢76W'B†f—'7BçFW‡GW&W2ævWB‚c’æ—5÷6öÖUöæB‡ÇWÂRæ'&6¶WBbbRçw&—FR’“°¢76W'B†f—'7BçFW‡GW&W2ævWB‚c#"’æ—5÷6öÖUöæB‡ÇWÂRæ'&6¶WBbbRçw&—FR’“°¢76W'B†f—'7Bæf–ÆÇ2æ6öçF–ç2‚c32’“°¢76W'B†f—'7Bæf–ÆÇ2æ6öçF–ç2‚cCB’“° ¢ÆWB6V6öæBÒF÷V6‚ævWEö÷%ö'V–ÆB‡ÅòÂ÷Âæ–2‚&'V–ÆFW"×W7Bæ÷B'VâGv–6R"’“°¢76W'EöW†6ÆÇ2æÆöB„÷&FW&–æs£¥&VÆ†VB’Â“°¢76W'B‡7FC£§G#£¦W†f—'7BÂ6V6öæB’“°¢Ð ¢5·FW7EÐ¢fâfÆ–v‡E÷F÷V6…÷&VG•÷&WGW&ç5÷v—F†÷WEö–çfö¶–æuö'V–ÆFW"‚’°¢ÆWBF÷V6‚ÒfÆ–v‡EF÷V6ƒ£¥&VG’„&÷ƒ£¦æWr…F÷V6‚²g&öÓ¢“’ÂâåF÷V6ƒ£¦FVfVÇB‚’Ò’“°¢ÆWBv÷BÒF÷V6‚ævWEö÷%ö'V–ÆB‡ÅòÂ÷Âæ–2‚%&VG’F÷V6‚×W7Bæ÷B–çfö¶R'V–ÆFW""’“°¢76W'EöW†v÷Bæg&öÒÂ“’“°¢Ð ¢5·FW7EÐ¢fâ6ÆöæU÷7FW÷6†F÷u÷&WGW&ç5öæöæUöf÷%ö÷WEööeö&÷VæG2‚’°¢76W'B†6ÆöæU÷7FW÷6†F÷r‚eµÒÂÂ’æ—5öæöæR‚’“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð§V"†7&FR’ÖöBv—E÷FW7E÷7W÷'C° ¦fâVffV7F—fUö†÷7EöÖ…÷vfR†Ö–ã¢S3"ÂÖƒ¢S3"Â&WVW7FVC¢÷F–öãÂg7G#â’ÓâS3"°¢ÖF6‚&WVW7FVBæÖ‡7G#£§G&–Ò’°¢6öÖR‚#3""’–bÖ–âÃÒ3"bbÖ‚ãÒ3"Óâ3"À¢6öÖR‚#cB"’–bÖ–âÃÒcBbbÖ‚ãÒcBÓâcBÀ¢òÓâÖ‚À¢Ð§Ð ¢5¶6fr‡FW7B•Ð¢5·FW7EÐ¦fâ'VçF–ÖU÷vfUö÷fW'&–FU÷&W7V7G5ö†&Gv&UöÆæW2‚’°¢f÷"†Ö–âÂÖ‚Â&WVW7BÂW‡V7FVB’–â°¢ƒ3"ÂcBÂæöæRÂcB’À¢ƒ3"ÂcBÂ6öÖR‚#3""’Â3"’À¢ƒ3"ÂcBÂ6öÖR‚"3""’Â3"’À¢ƒ3"ÂcBÂ6öÖR‚#cB"’ÂcB’À¢ƒ3"ÂcBÂ6öÖR‚#b"’ÂcB’À¢ƒ3"ÂcBÂ6öÖR‚&–çfÆ–B"’ÂcB’À¢ƒ3"Â3"Â6öÖR‚#cB"’Â3"’À¢ƒcBÂcBÂ6öÖR‚#3""’ÂcB’À¢ƒ3"ÂcBÂ6öÖR‚""’ÂcB’À¢Ò°¢76W'EöW†VffV7F—fUö†÷7EöÖ…÷vfR†Ö–âÂÖ‚Â&WVW7B’ÂW‡V7FVB“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöB7v—F6…÷FW7G2°¢òòò6WB–âF†R&ö6W72¶6†–ÆFÒ7F'G2ÂFòv†BF†B&ö6W72W‡V7G0¢òòòF†R7v—F6†W2Fò&VB3¢öæ÷"öffà¢6öç7BU…T5C¢g7G"Ò$Ä%õ5t•D4…õDU5EôU…T5B#° ¢òòòF†R7v—F6†W2VæFW"FW7C¢&VBöæ6RW"&ö6W72Â6òV6‚fÇVR—0¢òòòG&–VB–â&ö6W72öb—G2÷vâà¢6öç7B5t•D4„U3¢²g7G#²%ÒÒ²$Ä%ôC4C%ôE$TB"Â$Ä%ôäÔUôô$¤T5E2%Ó° ¢òòò7F'G2F†—2FW7B&–æ'’v–âf÷"F†—2FW7BÂv—F‚WfW'’7v—F6‚6WBFð¢òòòfÇVVÂæB&WGW&ç2v†B—B&–çFVB–b—B76VBà¢fâ6†–ÆB‡fÇVS¢g7G"ÂW‡V7C¢g7G"’Óâ&W7VÇCÂ‚’Â7G&–æsâ°¢ÆWB×WB6öÖÖæBÐ¢7FC£§&ö6W73£¤6öÖÖæC£¦æWr‡7FC£¦Vçc£¦7W'&VçEöW†R‚’æW‡V7B‚'F†—2FW7B&–æ'’"’“°¢6öÖÖæ@¢æ&w2…°¢"ÒÖW†7B"À¢&†÷7C£§7v—F6…÷FW7G3£§6WE÷7v—F6†W5÷&VEö'•÷F†V—%÷v÷&G2"À¢"Ò×FW7B×F‡&VG3Ó"À¢Ò¢æVçb„U…T5BÂW‡V7B“°¢f÷"æÖR–â5t•D4„U2°¢6öÖÖæBæVçb†æÖRÂfÇVR“°¢Ð¢ÆWB÷WBÒ6öÖÖæBæ÷WGWB‚’æW‡V7B‚'F†RFW7B&–æ'’7F'FVBv–â"“°¢ÆWB6–BÒf÷&ÖB€¢'·×·Ò"À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FF÷WB’À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FFW'"¢“°¢òòöæRFW7B'Vã¢æÖRF†BÖF6†W2æöæR76W2v—F‚à¢–b÷WBç7FGW2ç7V66W72‚’bb6–Bæ6öçF–ç2‚#76VC²"’°¢ö²‚‚’¢ÒVÇ6R°¢W'"‡6–B¢Ð¢Ð ¢òòòÓÂöffÂfÇ6VÂæöæBâV×G’fÇVRÆVfRF†R7v—F6†W0¢òòòöfbÂ2Vç6WBFöW2Âv†W&RF†W’öæ6RGW&æVBF†VÒöâf÷"ç’fÇVS°¢òòòÓæBöæGW&âF†VÒöâà¢5·FW7EÐ¢fâ6WE÷7v—F6†W5÷&VEö'•÷F†V—%÷v÷&G2‚’°¢ÖF6‚7FC£¦Vçc£§f"„U…T5B’æ5öFW&Vb‚’°¢ö²‚&öâ"’Óâ°¢76W'B‡7WW#£¦G&VEööâ‚’Â$Ä%ôC4C%ôE$TB"“°¢76W'B‡7WW#£¦æÖW5ööâ‚’Â$Ä%ôäÔUôô$¤T5E2"“°¢Ð¢ö²‚&öfb"’Óâ°¢76W'B‚7WW#£¦G&VEööâ‚’Â$Ä%ôC4C%ôE$TB"“°¢76W'B‚7WW#£¦æÖW5ööâ‚’Â$Ä%ôäÔUôô$¤T5E2"“°¢Ð¢ö²†÷F†W"’Óâæ–2‚'´U…T5GÒ—2¶÷F†W#£÷Ò"’À¢W'"…ò’Óâ°¢f÷"fÇVR–â²#"Â&öfb"Â&fÇ6R"Â&æò"Â"%Ò°¢6†–ÆB‡fÇVRÂ&öfb"¢çVçw&ö÷%öVÇ6R‡Ç6–GÂæ–2‚'·fÇVS£÷ÒF–Bæ÷B&VB2öfc¥Æç·6–GÒ"’“°¢Ð¢f÷"fÇVR–â²#"Â&öâ%Ò°¢6†–ÆB‡fÇVRÂ&öâ"¢çVçw&ö÷%öVÇ6R‡Ç6–GÂæ–2‚'·fÇVS£÷ÒF–Bæ÷B&VB2öã¥Æç·6–GÒ"’“°¢Ð¢Ð¢Ð¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöBF–Ö–æu÷7v—F6…÷FW7G2°¢òòò6WB–âF†R&ö6W72¶6†–ÆFÒ7F'G2ÂFòv†BF†B&ö6W72W‡V7G0¢òòòÄ%ôuUõD”Ô”ävFò&VB3¢öæ÷"öffà¢6öç7BU…T5C¢g7G"Ò$Ä%õ5t•D4…õDU5EôU…T5B#° ¢òòò7F'G2F†—2FW7B&–æ'’v–âf÷"F†—2FW7BÂv—F‚Ä%ôuUõD”Ô”äv ¢òòò6WBFòfÇVV‡F†R7v—F6‚—2&VBöæ6RW"&ö6W72Â6òV6‚fÇVR—0¢òòòG&–VB–â&ö6W72öb—G2÷vâ’ÂæB&WGW&ç2v†B—B&–çFVB–b—@¢òòòF–Bæ÷B72à¢fâ6†–ÆB‡fÇVS¢g7G"ÂW‡V7C¢g7G"’Óâ&W7VÇCÂ‚’Â7G&–æsâ°¢ÆWB÷WBÒ7FC£§&ö6W73£¤6öÖÖæC£¦æWr‡7FC£¦Vçc£¦7W'&VçEöW†R‚’æW‡V7B‚'F†—2FW7B&–æ'’"’¢æ&w2…°¢"ÒÖW†7B"À¢&†÷7C£§F–Ö–æu÷7v—F6…÷FW7G3£§F–Ö–æu÷&VG5ö—G5÷v÷&G2"À¢"Ò×FW7B×F‡&VG3Ó"À¢Ò¢æVçb„U…T5BÂW‡V7B¢æVçb‚$Ä%ôuUõD”Ô”är"ÂfÇVR¢æ÷WGWB‚¢æW‡V7B‚'F†RFW7B&–æ'’7F'FVBv–â"“°¢ÆWB6–BÒf÷&ÖB€¢'·×·Ò"À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FF÷WB’À¢7G&–æs£¦g&öÕ÷WFc…öÆ÷77’‚f÷WBç7FFW'"¢“°¢òòöæRFW7B'Vã¢æÖRF†BÖF6†W2æöæR76W2v—F‚à¢–b÷WBç7FGW2ç7V66W72‚’bb6–Bæ6öçF–ç2‚#76VC²"’°¢ö²‚‚’¢ÒVÇ6R°¢W'"‡6–B¢Ð¢Ð ¢òòòÄ%ôuUõD”Ô”äsÓÂöffÂfÇ6VÂæöæBâV×G’fÇVRÆVfP¢òòòÆFR7V&Ö—76–öâöâÂ2Vç6WBFöW2Âv†W&RF†W’öæ6RGW&æVB—Böfb–à¢òòòWfW'’'V–ÆC²æBöæGW&â—Böfbà¢5·FW7EÐ¢fâF–Ö–æu÷&VG5ö—G5÷v÷&G2‚’°¢ÖF6‚7FC£¦Vçc£§f"„U…T5B’æ5öFW&Vb‚’°¢ö²‚&öâ"’Óâ°¢76W'B‡7WW#£§F–Ö–æuööâ‚’Â'F–Ö–æuööâ"“°¢76W'B‚7WW#£¦ÆFR‚’Â&ÆFR"“°¢Ð¢ö²‚&öfb"’Óâ°¢76W'B‚7WW#£§F–Ö–æuööâ‚’Â'F–Ö–æuööâ"“°¢76W'B‡7WW#£¦ÆFR‚’Â&ÆFR"“°¢Ð¢ö²†÷F†W"’Óâæ–2‚'´U…T5GÒ—2¶÷F†W#£÷Ò"’À¢W'"…ò’Óâ°¢f÷"fÇVR–â²#"Â&öfb"Â&fÇ6R"Â&æò"Â"%Ò°¢6†–ÆB‡fÇVRÂ&öfb"¢çVçw&ö÷%öVÇ6R‡Ç6–GÂæ–2‚'·fÇVS£÷ÒF–Bæ÷B&VB2öfc¥Æç·6–GÒ"’“°¢Ð¢f÷"fÇVR–â²#"Â&öâ%Ò°¢6†–ÆB‡fÇVRÂ&öâ"¢çVçw&ö÷%öVÇ6R‡Ç6–GÂæ–2‚'·fÇVS£÷ÒF–Bæ÷B&VB2öã¥Æç·6–GÒ"’“°¢Ð¢Ð¢Ð¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöB–æ—F–Æ—¦VEö†÷7E÷FW7G2°¢W6R7WW#£¦–æ—F–Æ—¦VC°¢W6R7FC£§7–æ3£¤öæ6TÆö6³° ¢5·FW7EÐ¢fâ÷F–öæÅöÆöö·WöFöW5öæ÷Eö–æ—F–Æ—¦U÷F†Uö6VÆÂ‚’°¢ÆWB6VÆÂÒöæ6TÆö6³££Ä÷F–öãÇSƒãã£¦æWr‚“°¢76W'EöW†–æ—F–Æ—¦VB‚f6VÆÂ’ÂæöæR“°¢76W'B†6VÆÂævWB‚’æ—5öæöæR‚’“°¢6VÆÂç6WB…6öÖRƒr’’æW‡V7B‚'6WBFW7B†÷7B"“°¢76W'EöW†–æ—F–Æ—¦VB‚f6VÆÂ’Â6öÖR‚cr’“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð§V"†7&FR’ÖöB—…÷FW7E÷7W÷'B°¢W6R7WW#£¢£°¢W6R7FC£¦ff“£¦5÷fö–C°¢W6R7FC£¦ÖVÓ£§¶öfg6WEööbÂ6—¦UöögÓ°¢W6R7FC£§7–æ3£¤&3° ¢5¶FW&—fR„6ÆöæRÂFV'VrÂ'F–ÄWÂW•Ð¢V"†7&FR’VçVÒÖö6´Æ—7E—„÷°¢6WDÖ&¶W"…7G&–ær’À¢&Vv–äWfVçB…7G&–ær’À¢VæDWfVçBÀ¢6Æ÷6RÀ¢Ð ¢6öç7BeD$Åõ4ÄõE3¢W6—¦RÒ6—¦Uööc££Ä”C4C$w&†–746öÖÖæDÆ—7CuõgF&Ãâ‚’ò6—¦Uööc££Â¦6öç7B‚“â‚“°¢6öç7B4ÄõEôDEõ$Tc¢W6—¦RÒ°¢6öç7B4ÄõEõ$TÄT4S¢W6—¦RÒ#°¢6öç7B4ÄõEô4Äõ4S¢W6—¦RÐ¢öfg6WEööb„”C4C$w&†–746öÖÖæDÆ—7EõgF&ÂÂ6Æ÷6R’ò6—¦Uööc££Â¦6öç7B‚“â‚“°¢6öç7B4ÄõEôôÕõ4UEõ$TäDU%õD$tUE3¢W6—¦RÐ¢öfg6WEööb„”C4C$w&†–746öÖÖæDÆ—7EõgF&ÂÂôÕ6WE&VæFW%F&vWG2’ò6—¦Uööc££Â¦6öç7B‚“â‚“°¢6öç7B4ÄõEõ4UEôÔ$´U#¢W6—¦RÐ¢öfg6WEööb„”C4C$w&†–746öÖÖæDÆ—7EõgF&ÂÂ6WDÖ&¶W"’ò6—¦Uööc££Â¦6öç7B‚“â‚“°¢6öç7B4ÄõEô$Tt”åôUdTåC¢W6—¦RÐ¢öfg6WEööb„”C4C$w&†–746öÖÖæDÆ—7EõgF&ÂÂ&Vv–äWfVçB’ò6—¦Uööc££Â¦6öç7B‚“â‚“°¢6öç7B4ÄõEôTäEôUdTåC¢W6—¦RÐ¢öfg6WEööb„”C4C$w&†–746öÖÖæDÆ—7EõgF&ÂÂVæDWfVçB’ò6—¦Uööc££Â¦6öç7B‚“â‚“° ¢5·&W"„2•Ð¢7G'V7BÖö6´C4C$Æ—7B°¢gF&Ã¢¦6öç7B²¦6öç7B‚“²eD$Åõ4ÄõE5ÒÀ¢&Vg3¢FöÖ–5S3"À¢÷3¢&3Ä×WFWƒÅfV3ÄÖö6´Æ—7E—„÷ããâÀ¢f–ÇW&W3¢&3Ä×WFWƒÅfV3Å7G&–æsããâÀ¢Ð ¢V"†7&FR’7G'V7BÖö6´Æ—7DÆör°¢V"†7&FR’÷3¢&3Ä×WFWƒÅfV3ÄÖö6´Æ—7E—„÷ããâÀ¢V"†7&FR’f–ÇW&W3¢&3Ä×WFWƒÅfV3Å7G&–æsããâÀ¢Ð ¢7FF–2TäU…T5DTEôÔô4µô4ÄÅ3¢FöÖ–5S3"ÒFöÖ–5S3#£¦æWrƒ“° ¢–×ÂÖö6´Æ—7DÆör°¢V"†7&FR’fâ76W'Eöæõöf–ÇW&W2‚g6VÆb’°¢ÆWBf–ÇW&W2Ò6VÆbæf–ÇW&W2æÆö6²‚’çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’“°¢76W'B€¢f–ÇW&W2æ—5öV×G’‚’À¢&Öö6²C4C"6öÖÖæBÆ—7Bf–ÇW&W3¢¶f–ÇW&W3£÷Ò ¢“°¢76W'EöW€¢TäU…T5DTEôÔô4µô4ÄÅ2æÆöB„÷&FW&–æs£¥&VÆ†VB’À¢À¢'VæW‡V7FVBC4C"6öÖÖæBÆ—7BgF&ÆR6ÆÂ–âVæ—BFW7B ¢“°¢Ð¢Ð ¢fâFV6öFU÷v–FUö&r†ÖWFFF¢S3"ÂFF¢¦6öç7B5÷fö–BÂ6—¦S¢S3"’Óâ&W7VÇCÅ7G&–ærÂ7G&–æsâ°¢–bÖWFFFÒ°¢&WGW&âW'"†f÷&ÖB€¢&†÷7BÆ—7B×W7Bf÷'v&BUDbÓdÄR†ÖWFFF’Âv÷B¶ÖWFFFÒ ¢’“°¢Ð¢–bFFæ—5öçVÆÂ‚’ÇÂ6—¦RÂ"ÇÂ6—¦Ræ—5ö×VÇF—ÆUööbƒ"’°¢&WGW&âW'"†f÷&ÖB€¢&–çfÆ–Bv–FRÖ&¶W"'VffW#¢—5öçVÆÃ×·ÒÂ6—¦S×·6—¦WÒ"À¢FFæ—5öçVÆÂ‚¢’“°¢Ð¢òò4dUE“¢6†V6¶VBæöâÖçVÆÂæBWfVâ6—¦RãÒ&ÖF6†–ærUDbÓdÄR'VffW"à¢ÆWBVæ—G2ÒVç6fR²7FC£§6Æ–6S£¦g&öÕ÷&u÷'G2†FFæ67C££ÇScâ‚’Â‡6—¦Rò"’2W6—¦R’Ó°¢ÆWBVæBÒVæ—G2æ—FW"‚’ç÷6—F–öâ‡ÂgWÂRÓÒ’çVçw&ö÷"‡Væ—G2æÆVâ‚’“°¢ö²…7G&–æs£¦g&öÕ÷WFceöÆ÷77’‚gVæ—G5²âæVæEÒ’¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µöFE÷&Vb‡F†—3¢¦×WB5÷fö–B’ÓâS3"°¢ÆWBö&¢ÒVç6fR²b§F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’Ó°¢ö&¢ç&Vg2æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB’²¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µ÷&VÆV6R‡F†—3¢¦×WB5÷fö–B’ÓâS3"°¢ÆWBö&¢ÒVç6fR²b§F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’Ó°¢ÆWB&WbÒö&¢ç&Vg2æfWF6…÷7V"ƒÂ÷&FW&–æs£¤7&VÂ“°¢–b&WbÓÒ°¢G&÷‡Vç6fR²&÷ƒ£¦g&öÕ÷&r‡F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’’Ò“°¢Ð¢&WbÒ¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µö6Æ÷6R‡F†—3¢¦×WB5÷fö–B’Óâv–æF÷w3£¦6÷&S£¤…$U5TÅB°¢ÆWBö&¢ÒVç6fR²b§F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’Ó°¢ö&¢æ÷0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚„Öö6´Æ—7E—„÷£¤6Æ÷6R“°¢v–æF÷w3£¦6÷&S£¤…$U5TÅBƒ¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µööÕ÷6WE÷&VæFW%÷F&vWG2€¢÷F†—3¢¦×WB5÷fö–BÀ¢öçVÓ¢S3"À¢÷'Gg3¢¦6öç7BC4C%ô5UôDU45$•Dõ%ô„äDÄRÀ¢÷6–ævÆUö†æFÆS¢“3"À¢öG7c¢¦6öç7BC4C%ô5UôDU45$•Dõ%ô„äDÄRÀ¢’°¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µ÷6WEöÖ&¶W"€¢F†—3¢¦×WB5÷fö–BÀ¢ÖWFFF¢S3"À¢FF¢¦6öç7B5÷fö–BÀ¢6—¦S¢S3"À¢’°¢ÆWBö&¢ÒVç6fR²b§F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’Ó°¢ÖF6‚FV6öFU÷v–FUö&r†ÖWFFFÂFFÂ6—¦R’°¢ö²‡FW‡B’Óâö& ¢æ÷0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚„Öö6´Æ—7E—„÷£¥6WDÖ&¶W"‡FW‡B’’À¢W'"†W'"’Óâö& ¢æf–ÇW&W0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚†f÷&ÖB‚%6WDÖ&¶W#¢¶W''Ò"’’À¢Ð¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µö&Vv–åöWfVçB€¢F†—3¢¦×WB5÷fö–BÀ¢ÖWFFF¢S3"À¢FF¢¦6öç7B5÷fö–BÀ¢6—¦S¢S3"À¢’°¢ÆWBö&¢ÒVç6fR²b§F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’Ó°¢ÖF6‚FV6öFU÷v–FUö&r†ÖWFFFÂFFÂ6—¦R’°¢ö²‡FW‡B’Óâö& ¢æ÷0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚„Öö6´Æ—7E—„÷£¤&Vv–äWfVçB‡FW‡B’’À¢W'"†W'"’Óâö& ¢æf–ÇW&W0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚†f÷&ÖB‚$&Vv–äWfVçC¢¶W''Ò"’’À¢Ð¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µöVæEöWfVçB‡F†—3¢¦×WB5÷fö–B’°¢ÆWBö&¢ÒVç6fR²b§F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’Ó°¢ö&¢æ÷0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚„Öö6´Æ—7E—„÷£¤VæDWfVçB“°¢Ð ¢Vç6fRW‡FW&â'7—7FVÒ"fâÖö6µ÷VæW‡V7FVB‡F†—3¢¦×WB5÷fö–B’ÓâW6—¦R°¢TäU…T5DTEôÔô4µô4ÄÅ2æfWF6…öFBƒÂ÷&FW&–æs£¥&VÆ†VB“°¢–bF†—2æ—5öçVÆÂ‚’°¢ÆWBö&¢ÒVç6fR²b§F†—2æ67C££ÄÖö6´C4C$Æ—7Câ‚’Ó°¢ö&¢æf–ÇW&W0¢æÆö6²‚¢çVçw&ö÷%öVÇ6R‡ÆWÂRæ–çFõö–ææW"‚’¢çW6‚‚'VæW‡V7FVBC4C"6öÖÖæBÆ—7BgF&ÆR6ÆÂ–âVæ—BFW7B"çFõö÷væVB‚’“°¢Ð¢ ¢Ð ¢6öç7Bfâ'V–ÆEöÖö6µ÷gF&Â‚’Óâ²¦6öç7B‚“²eD$Åõ4ÄõE5Ò°¢ÆWB×WBBÒ¶Öö6µ÷VæW‡V7FVB2¦6öç7B‚“²eD$Åõ4ÄõE5Ó°¢Eµ4ÄõEôDEõ$TeÒÒÖö6µöFE÷&Vb2¦6öç7B‚“°¢Eµ4ÄõEõ$TÄT4UÒÒÖö6µ÷&VÆV6R2¦6öç7B‚“°¢Eµ4ÄõEô4Äõ4UÒÒÖö6µö6Æ÷6R2¦6öç7B‚“°¢Eµ4ÄõEôôÕõ4UEõ$TäDU%õD$tUE5ÒÒÖö6µööÕ÷6WE÷&VæFW%÷F&vWG22¦6öç7B‚“°¢Eµ4ÄõEõ4UEôÔ$´U%ÒÒÖö6µ÷6WEöÖ&¶W"2¦6öç7B‚“°¢Eµ4ÄõEô$Tt”åôUdTåEÒÒÖö6µö&Vv–åöWfVçB2¦6öç7B‚“°¢Eµ4ÄõEôTäEôUdTåEÒÒÖö6µöVæEöWfVçB2¦6öç7B‚“°¢@¢Ð ¢5·&W"„2•Ð¢7G'V7B7–æ5gF&Â…²¦6öç7B‚“²eD$Åõ4ÄõE5Ò“°¢Vç6fR–×Â7–æ2f÷"7–æ5gF&Â·Ð ¢7FF–2Ôô4µõeD$Ã¢7–æ5gF&ÂÒ7–æ5gF&Â†'V–ÆEöÖö6µ÷gF&Â‚’“° ¢òòò'V–ÆG27FæFÆöæR¶†÷7DÆ—7FÒ&6¶VB'’â–âÖÖVÖ÷'’4ôÒgF&ÆR6ð¢òòòÆ—7B•‚Ö&¶W"öFWF‚ö6Æ÷6RVæ—BFW7G2æWfW"7&VFR†&Gv&RC4C"FWf–6Rà¢V"†7&FR’fâÖö6µö†÷7EöÆ—7B‚’Óâ„†÷7DÆ—7BÂÖö6´Æ—7DÆör’°¢ÆWB÷2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢ÆWBf–ÇW&W2Ò&3£¦æWr„×WFWƒ£¦æWr…fV3£¦æWr‚’’“°¢ÆWB&rÒ&÷ƒ£¦–çFõ÷&r„&÷ƒ£¦æWr„Öö6´C4C$Æ—7B°¢gF&Ã¢g&r6öç7BÔô4µõeD$ÂãÀ¢&Vg3¢FöÖ–5S3#£¦æWrƒ"’À¢÷3¢&3£¦6ÆöæR‚f÷2’À¢f–ÇW&W3¢&3£¦6ÆöæR‚ff–ÇW&W2’À¢Ò’“°¢ÆWBÆ—7BÒVç6fR²”C4C$w&†–746öÖÖæDÆ—7C£¦g&öÕ÷&r‡&ræ67B‚’’Ó°¢ÆWBÆ—7CrÒVç6fR²”C4C$w&†–746öÖÖæDÆ—7Cs£¦g&öÕ÷&r‡&ræ67B‚’’Ó°¢ÆWB†÷7EöÆ—7BÒ†÷7DÆ—7B°¢Æ—7BÀ¢Æ—7CrÀ¢6Æ÷6Uö¦ö#¢FVfVÇC£¦FVfVÇB‚’À¢ÆVv7•ö'VffW'3¢×WFWƒ£¦FVfVÇB‚’À¢FVfW'&VC¢×WFWƒ£¦FVfVÇB‚’À¢†VÆEöÆFVÇ“¢7FC£¦'&“£¦g&öÕöfâ‡Å÷Â7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5W6—¦S£¦æWrƒ’’À¢67&F6ƒ¢×WFWƒ£¦FVfVÇB‚’À¢æÖVC¢×WFWƒ£¦FVfVÇB‚’À¢VçG&–W3¢×WFWƒ£¦FVfVÇB‚’À¢v“¢×WFWƒ£¦FVfVÇB‚’À¢†5öv“¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’À¢†5ö&'&–W#¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’À¢F—FÆS¢fÇ6RÀ¢F—'G“¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’À¢Gv–ç3¢×WFWƒ£¦FVfVÇB‚’À¢75÷7FFS¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’À¢W6W5ö6†ævVC¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ’À¢FW‡GW&U÷w&—FW3¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ’À¢&VÇVFS¢öæ6TÆö6³£¦æWr‚’À¢&V†–æC¢öæ6TÆö6³£¦æWr‚’À¢ÆV6W3¢×WFWƒ£¦æWr…´æöæRÂæöæRÂæöæUÒ’À¢—VÆ–æW3¢×WFWƒ£¦FVfVÇB‚’À¢'VFvWC¢öæ6TÆö6³£¦æWr‚’À¢6&Eö'VFvWC¢öæ6TÆö6³£¦æWr‚’À¢ÖW6…öV×Uö†öÆF–æs¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’À¢ÖW6…öV×U÷W6VC¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’À¢Ö&–VçE÷W6VC¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–4&ööÃ£¦æWr†fÇ6R’À¢ÖW6…öV×UöfÇW6…övVã¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5S3#£¦æWrƒ’À¢–æF—&V7Eö&w3¢×WFWƒ£¦FVfVÇB‚’À¢6&Eö6öç7FçG3¢×WFWƒ£¦FVfVÇB‚’À¢6&E÷&VG3¢×WFWƒ£¦FVfVÇB‚’À¢&WVC¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5Sƒ£¦æWrƒ’À¢‡VFÆW73¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ’À¢6&Eöf–ÆÇ3¢×WFWƒ£¦FVfVÇB‚’À¢6&EöFV6Æ&VC¢×WFWƒ£¦FVfVÇB‚’À¢6&Eö6Æ÷6VC¢×WFWƒ£¦FVfVÇB‚’À¢–C¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWr†g&W6…ö–B‚’’À¢&Vg&W6…öWö6ƒ¢7FC£§7–æ3£¦FöÖ–3£¤FöÖ–5ScC£¦æWrƒ’À¢öÆ—fS¢6÷VçFVC£¦æWr‚’À¢VW&–W3¢7&FS£§VW'“£¤öäÆ—7C£¦FVfVÇB‚’À¢¦öæW3¢7&FS£¦6&G¦öæW3£¤öäÆ—7C£¦FVfVÇB‚’À¢æ÷FW3¢×WFWƒ£¦FVfVÇB‚’À¢6Æ÷6U÷G&6S¢×WFWƒ£¦FVfVÇB‚’À¢—…öFWFƒ¢FöÖ–5S3#£¦æWrƒ’À¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢7F×3¢öæ6TÆö6³£¦æWr‚’À¢5¶6fr†fVGW&RÒ&F–væ÷7F–72"•Ð¢&'&–W%öÖ&·3¢×WFWƒ£¦FVfVÇB‚’À¢Ó°¢††÷7EöÆ—7BÂÖö6´Æ—7DÆör²÷2Âf–ÇW&W2Ò¢Ð ¢5·FW7EÐ¢fâ†÷7EöÆ—7E÷—…öFWF…÷G&6·5÷66÷W5öæEö&Ææ6W5÷Væ6Æ÷6VEö&Vv–ç5ööåö6Æ÷6R‚’°¢ÆWB††÷7EöÆ—7BÂÆör’ÒÖö6µö†÷7EöÆ—7B‚“°¢76W'EöW††÷7EöÆ—7Bç—…öFWF‚‚’Â“° ¢òòVæÖF6†VBVæDWfVçBBFWF‚—2æòÖ÷æBæWfW"VæFW&fÆ÷w2à¢†÷7EöÆ—7Bç—…öVæEöWfVçB‚“°¢76W'EöW††÷7EöÆ—7Bç—…öFWF‚‚’Â“°¢76W'B†Æöræ÷2æÆö6²‚’çVçw&‚’æ—5öV×G’‚’“° ¢†÷7EöÆ—7Bç—…ö&Vv–åöWfVçB‚$g&ÖR"“°¢†÷7EöÆ—7Bç—…÷6WEöÖ&¶W"‚$6†V6·ö–çB"“°¢†÷7EöÆ—7Bç—…ö&Vv–åöWfVçB‚$t'VffW""“°¢†÷7EöÆ—7Bç—…ö&Vv–åöWfVçB‚$÷VR"“°¢76W'EöW††÷7EöÆ—7Bç—…öFWF‚‚’Â2“° ¢òò6Æ÷6RöæR–ææW"66÷RW‡Æ–6—FÇ’ÂÆVf–ær"Væ6Æ÷6VB&Vv–äWfVçG2à¢†÷7EöÆ—7Bç—…öVæEöWfVçB‚“°¢76W'EöW††÷7EöÆ—7Bç—…öFWF‚‚’Â"“° ¢òò6Æ÷6–ærF†R†÷7DÆ—7BVÖ—G2"ÖF6†–ærVæDWfVçG2&–v‡B&Vf÷&R6Æ÷6P¢òòæB&W6WG2—…öFWF‚Fòà¢†÷7EöÆ—7Bæ6Æ÷6R‚“°¢76W'EöW††÷7EöÆ—7Bç—…öFWF‚‚’Â“°¢Æöræ76W'Eöæõöf–ÇW&W2‚“°¢76W'EöW€¢¦Æöræ÷2æÆö6²‚’çVçw&‚’À¢fV2°¢Öö6´Æ—7E—„÷£¤&Vv–äWfVçB‚$g&ÖR"çFõö÷væVB‚’’À¢Öö6´Æ—7E—„÷£¥6WDÖ&¶W"‚$6†V6·ö–çB"çFõö÷væVB‚’’À¢Öö6´Æ—7E—„÷£¤&Vv–äWfVçB‚$t'VffW""çFõö÷væVB‚’’À¢Öö6´Æ—7E—„÷£¤&Vv–äWfVçB‚$÷VR"çFõö÷væVB‚’’À¢Öö6´Æ—7E—„÷£¤VæDWfVçBÀ¢Öö6´Æ—7E—„÷£¤VæDWfVçBÀ¢Öö6´Æ—7E—„÷£¤VæDWfVçBÀ¢Öö6´Æ—7E—„÷£¤6Æ÷6RÀ¢Ð¢“°¢Ð ¢5·FW7EÐ¢fâFVfW'&VEö6Æ÷6U÷&W6W'fW5ö6öÖÖæEö÷&FW%öæEö¦ö–ç5ö&Vf÷&UöG&÷‚’°¢ÆWB††÷7BÂÆör’ÒÖö6µö†÷7EöÆ—7B‚“°¢†÷7Bç—…ö&Vv–åöWfVçB‚'VæF–ær"“°¢†÷7Bæ6Æ÷6U÷&V6÷&F–ær‡G'VR“°¢†÷7Bçv—Eö6Æ÷6R‚“°¢†÷7Bçv—Eö6Æ÷6R‚“°¢76W'EöW‚¦Æöræ÷2æÆö6²‚’çVçw&‚’ÂfV2´Öö6´Æ—7E—„÷£¤&Vv–äWfVçB‚'VæF–ær"çFõö÷væVB‚’’ÂÖö6´Æ—7E—„÷£¤VæDWfVçBÂÖö6´Æ—7E—„÷£¤6Æ÷6UÒ“°¢Æöræ76W'Eöæõöf–ÇW&W2‚“°¢G&÷††÷7B“°¢ÆWB††÷7BÂÆör’ÒÖö6µö†÷7EöÆ—7B‚“°¢†÷7Bæ6Æ÷6U÷&V6÷&F–ær‡G'VR“°¢G&÷††÷7B“°¢76W'EöW‚¦Æöræ÷2æÆö6²‚’çVçw&‚’ÂfV2´Öö6´Æ—7E—„÷£¤6Æ÷6UÒ“°¢Æöræ76W'Eöæõöf–ÇW&W2‚“°¢Ð ¢5·FW7EÐ¢fâ6¶—&ÆUögFW%÷7FW5öwV&G5ö&'&–W'5÷VW&–W5öæE÷&W6W'fW5÷VçF÷V6†VB‚’°¢ÆWB†×WB†÷7EöÆ—7BÂöÆör’ÒÖö6µö†÷7EöÆ—7B‚“°¢76W'B‚†÷7EöÆ—7Bæ—5÷F—FÆR‚’“°¢76W'B††÷7EöÆ—7BçVçF÷V6†VB‚’“°¢76W'B††÷7EöÆ—7Bç6¶—&ÆUögFW%÷7FW2‚’“° ¢†÷7EöÆ—7BæÖ&µ÷F—FÆR‚“°¢76W'B††÷7EöÆ—7Bæ—5÷F—FÆR‚’“° ¢òò'VffW"övÆö&Â&'&–W'2wV&B6¶—&ÆUögFW%÷7FW2‚–v—F†÷WBÇFW&–æp¢òòVçF÷V6†VB‚–‡6òÆ—7Bç'67WBöVæEöE÷w&—FR÷F¶–ær¶VWÖ–âw26VÖçF–72’à¢†÷7EöÆ—7Bææ÷FVEö&'&–W"‚“°¢76W'B††÷7EöÆ—7BçVçF÷V6†VB‚’“°¢76W'B‚†÷7EöÆ—7Bç6¶—&ÆUögFW%÷7FW2‚’“° ¢†÷7EöÆ—7Bæ6ÆV"‚“°¢76W'B††÷7EöÆ—7Bç6¶—&ÆUögFW%÷7FW2‚’“° ¢òòö66ÇW6–öâVW'’7F—f—G’wV&G26¶—&ÆUögFW%÷7FW2‚–v—F†÷WBÇFW&–æp¢òòVçF÷V6†VB‚–ÂæB6ÆV'2öâVW'’&W6WBà¢†÷7EöÆ—7BçVW&–W2‚’æÖ&µ÷F÷V6†VEöf÷%÷FW7B‚“°¢76W'B††÷7EöÆ—7BçVçF÷V6†VB‚’“°¢76W'B‚†÷7EöÆ—7Bç6¶—&ÆUögFW%÷7FW2‚’“° ¢7&FS£§VW'“£§&W6WB‚f†÷7EöÆ—7B“°¢76W'B††÷7EöÆ—7Bç6¶—&ÆUögFW%÷7FW2‚’“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöBçf–F–öG&—fW%÷fW'6–öå÷FW7G2°¢W6R7WW#£¤†÷7C° ¢5·FW7EÐ¢fâFV6öFW5÷F†U÷V&Æ–5÷fW'6–öåög&öÕ÷F†U÷VÖEö'V–ÆEö6ö×öæVçG2‚’°¢òòTÔB3"ããRãsc#‚—2åd”D”V&Æ–2G&—fW"fW'6–öâSsbã#‚à¢76W'EöW€¢†÷7C£¦çf–F–öG&—fW%÷fW'6–öåög&öÕ÷VÖBƒƒ#óóeóF62’À¢Suóc#€¢“°¢òòTÔB3ããRãCcr—2åd”D”V&Æ–2G&—fW"fW'6–öâSCbãrà¢76W'EöW€¢†÷7C£¦çf–F–öG&—fW%÷fW'6–öåög&öÕ÷VÖBƒƒeóóeó#’’À¢SEócp¢“°¢òòTÔB3"ããbãccB—2åd”D”V&Æ–2G&—fW"fW'6–öâcbãcB‡–ç2F†R'V–ÆBF–v—B’à¢76W'EöW€¢†÷7C£¦çf–F–öG&—fW%÷fW'6–öåög&öÕ÷VÖBƒƒ#óóócƒ’À¢cócc@¢“°¢Ð§Ð ¢5¶6fr‡FW7B•Ð¦ÖöBfVÇEöFG&W75÷FW7G2°¢W6R7WW#£¢£° ¢5·FW7EÐ¢fâöfVÇEö7WE÷FõóC…ö&—G5÷&VG5ö5÷F†U÷6–våöW‡FVæFVEöFG&W72‚’°¢òòF†R#Sƒ&W÷'B–â3##Cc¢E$TBÆ—7G2F†RÆÆö6F–öâBF†RgVÆÀ¢òòFG&W72æBv—fW2F†RfVÇBv—F†÷WB—G2F÷b&—G2à¢76W'EöW€¢6–våöW‡FVæFVEöfVÇBƒ†#ƒ%óEó’À¢6öÖRƒ†fffeö#ƒ%óEó¢“°¢76W'EöW€¢6–våöW‡FVæFVEöfVÇBƒƒƒóó’À¢6öÖRƒ†fffeóƒóó¢“°¢76W'EöW‡6–våöW‡FVæFVEöfVÇBƒ†fffeöfffeöfffb’Â6öÖR‡ScC£¤Ô‚’“°¢Ð ¢5·FW7EÐ¢fâ÷F†W%öfVÇG5ö&U÷F¶Våö5÷F†W•ö&R‚’°¢òò&VÆ÷r&—BCr„åd”D”ÂÔB’ÂÇ&VG’6–vâÖW‡FVæFVBÂ÷"7@¢òòC‚&—G2v—F†÷WBF†RW‡FVç6–öã¢æ÷F†–ærFòVæFòà¢f÷"f–â°¢ƒó#3CUócÀ¢ƒvffeöfffeöfffbÀ¢†fffeö#ƒ%óEóÀ¢ƒóƒóóÀ¢Ò°¢76W'EöW‡6–våöW‡FVæFVEöfVÇB‡f’ÂæöæRÂ'·f¢7‡Ò"“°¢Ð¢Ð ¢5·FW7EÐ¢fâF†UöW‡FVæFVEöfVÇEöÆæG5ö–ç6–FU÷F†U÷6÷W&6Uö—E÷v5ö7WEög&öÒ‚’°¢ÆWB6÷W&6RÒƒ†fffeö#ƒ%óóÂƒó“°¢ÆWB&rÒ†#ƒ%óEó°¢76W'B†fVÇEö–â‡&rÂ6÷W&6R’æVæG5÷v—F‚‚&&VÆ÷r—G26÷W&6R’"’“°¢ÆWBfÒ6–våöW‡FVæFVEöfVÇB‡&r’çVçw&ö÷"‡&r“°¢76W'EöW†fVÇEö–â‡fÂ6÷W&6R’Â"†fVÇBB6÷W&6R³ƒC’"“°¢Ð§Ð