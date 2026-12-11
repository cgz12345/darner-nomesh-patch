Warning: truncated output (original token count: 229901)
Total output lines: 20545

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
/// 147 MB of RAM resident — commit charge is not the resource that ran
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
/// shadow Arcs) whose `Drop` performs only COM `Release()` / memory free —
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
            if fence.GetCompletedValue() < value && fence.SetEventOnCompletion(value, event).is_ok() {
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
        if unsafe { clock.host[other].GetCompletedValue() } >= value {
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
            } else if sub[1] == 0 {
                list.CopyTextureRegion(&subresource(to, sub[0]), 0, 0, 0, &subresource(from, sub[0]), None);
            } else {
                for slice in sub[2]..(sub[2] + sub[3]).min(slices) {
                    for mip in sub[0]..(sub[0] + sub[1]).min(mips) {
                        let index = mip + slice * mips;
                        list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &subresource(from, index), None);
                    }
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
    s…129901 tokens truncated…fg(feature = "diagnostics")]
            crate::shows::line();
            #[cfg(feature = "diagnostics")]
            crate::tableslots::line(frames);
        }
        // Passes over the heap's buffer views for shaders that pick them by index.
        let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
        let picked_ms =
            crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
        let [picked_views, picked_copies] =
            [0, 1].map(|i| crate::draw::HEAP_PASS_VIEWS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Copies between depth textures and their colour twins, each way.
        let [twin_to_depth, twin_to_colour] =
            [2, 3].map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Depth planes drawn from their twins.
        let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        // Copies in the card's memory (`crate::shadow::cards`).
        let card = crate::shadow::card_stats();
        #[cfg(feature = "diagnostics")]
        let slow = crate::watch::slow_asks();
        // Over the same frames as the counts above.
        #[cfg(feature = "diagnostics")]
        let drops = crate::pipeline::take_drops();
        if now.saturating_duration_since(self.logged) >= std::time::Duration::from_secs(5) {
            self.logged = now;
            // Counts taken only here span the frames since the last logged
            // line, not the last second's `frames`.
            let line_frames = std::mem::take(&mut self.line_frames) as f64;
            self.intervals_line();
            #[cfg(feature = "diagnostics")]
            crate::descriptor::makings_line();
            #[cfg(feature = "diagnostics")]
            tracing::debug!(
                "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
                slow[0] as f64 / frames,
                slow[1] as f64 / 1e3 / frames,
                slow[2] as f64 / 1e3
            );
            {
                use crate::shadow::SMALL;
                let taken: [f64; 2] = std::array::from_fn(|i| {
                    SMALL[1 + i].swap(0, Ordering::Relaxed) as f64 / line_frames
                });
                let merge: [f64; 4] = std::array::from_fn(|i| {
                    crate::shadow::MERGE_SETTLES[i].swap(0, Ordering::Relaxed) as f64 / line_frames
                });
                tracing::debug!(
                    "small title buffers' copies (under the least size of a copy in the card's memory) alive: {} in the \
                     PC's memory; per frame: {:.0} asked for in the card's memory, {:.0} in the PC's memory only; \
                     settles asked by the merge of title bytes under flights' writes, per frame, by why: not \
                     write-watched {:.2}, the journal could not say {:.2}, no snapshot {:.2}, too many changed runs for \
                     copies in the card's memory {:.2}",
                    SMALL[0].load(Ordering::Relaxed),
                    taken[0],
                    taken[1],
                    merge[0],
                    merge[1],
                    merge[2],
                    merge[3],
                );
            }
            {
                let per_frame = |i: usize| card[i] as f64 / frames;
                tracing::debug!(
                    "host copies in the card's memory: {} copies {} MB, their bytes from before {} MB; per frame: \
                     {:.1} MB sent up in {:.0} ranges, {:.0} pieces compared on the card, {:.0} of them fetched \
                     ({:.1} MB) with {:.1} more waits for the card ({:.1} ms)",
                    card[7],
                    card[8] >> 20,
                    card[9] >> 20,
                    per_frame(0) / 1e6,
                    per_frame(1),
                    per_frame(2),
                    per_frame(3),
                    per_frame(4) / 1e6,
                    per_frame(5),
                    per_frame(6) / 1e3
                );
            }
            crate::made::log(line_frames);
            crate::allocators::log(line_frames);
            {
                let why = [0, 1, 2, 3, 4].map(|i| {
                    crate::draw::HEAP_PASS_WHY[i].swap(0, Ordering::Relaxed) as f64 / line_frames
                });
                let freed = [0, 1].map(|i| {
                    crate::descriptor::host::FREED_SLOTS[i].swap(0, Ordering::Relaxed) as f64
                        / line_frames
                });
                // The sweep is a diagnostics build's (`crate::draw`'s pass).
                #[cfg(feature = "diagnostics")]
                let sweep = {
                    let found = [0, 1, 2, 3, 4].map(|i| crate::draw::HEAP_SWEEP_FOUND[i].load(Ordering::Relaxed));
                    format!(
                        "{:.0} as the sweep's share; slots the sweep found changed that none of those had named, so far: {} \
                         whose view had ended, {} whose memory has no copy any more, {} with a copy where there was none, {} \
                         with another copy, {} reading another range of the same copy",
                        why[4], found[0], found[1], found[2], found[3], found[4],
                    )
                };
                #[cfg(not(feature = "diagnostics"))]
                let sweep = "no sweep in this build";
                tracing::debug!(
                    "buffer views picked by index, looked at per frame by what named them: {:.0} written, {:.0} whose \
                     view a release ended, {:.0} whose memory's host copies changed, {:.0} in a pass over all of them, \
                     {sweep}; view slots the title freed per frame: {:.0}, {:.0} of them holding a buffer view (named as \
                     written)",
                    why[0],
                    why[1],
                    why[2],
                    why[3],
                    freed[0],
                    freed[1],
                );
            }
            tracing::debug!(
                "heap buffer views picked by index per frame: {picked:.1} passes, {picked_ms:.1} ms, {picked_views:.0} \
                 buffer views looked at, {picked_copies:.0} host copies refreshed; texture slots written so far: {placed} \
                 placed, {objects} of objects; buffer views left null as the host would refuse them, so far: {refused}",
                placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
                objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed),
                refused = crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
            );
            tracing::debug!(
                "depth textures with unordered access, so far: {du0} made, bound as depth {du1} times, cleared as depth \
                 {du2} times, unordered views refused {du3} times; depth twins: {} alive, {} depth textures left without \
                 one; per frame: twin copies {twin_to_depth:.1} into depth textures and {twin_to_colour:.1} into twins, \
                 depth planes drawn from their twins {planes:.1}; depth planes not given back to a twin, so far: {}",
                crate::resource::TWINS[0].load(Ordering::Relaxed),
                crate::resource::TWINS[1].load(Ordering::Relaxed),
                crate::resource::PLANES[1].load(Ordering::Relaxed),
                du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
                du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
                du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
                du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
            );
            // Of every second since the last line, not the last one alone.
            let (fps, ms, [cpu, gpu, copy_ms, copy_mb, back_ms, back_mb, draws, dropped, indirect], busy) =
                std::mem::take(&mut self.headline).figures();
            tracing::info!(
                "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} ms preparing: copies {copy_ms:.1} ms {copy_mb:.1} MB; {gpu:.1} ms \
                 on the GPU; {back_ms:.1} ms copying back {back_mb:.1} MB), {draws:.0} draws/frame; dropped per frame: \
                 {dropped:.0} without a host pipeline ({making} being made), {indirect:.0} indirect executions; {busy}",
                making = crate::pipeline::making(),
                busy = busy_text(busy),
            );
            if let Some(groups) = host_if_initialized().and_then(|h| h.video_memory_groups()) {
                let line = card_memory_line(groups);
                // Kept for the summary a crashed run ends with.
                larp_core::runinfo::set("card memory", line.trim_start());
                tracing::info!("{line}");
            }
            crate::reflex::line();
            crate::cardzones::report();
            crate::shadow::memory_line();
            crate::descriptor::fill_line();
            crate::mesh_emu::report(frames);
            if let Some(report) = ON_EVERY_REPORT.get() {
                report();
            }
            #[cfg(feature = "diagnostics")]
            {
                crate::copystat::log(line_frames);
                let reports = ON_REPORT.lock().unwrap_or_else(|e| e.into_inner()).clone();
                for report in reports {
                    report();
                }
                self.plots.taken(&TAKEN_BY_LINES);
                for (why, n) in drops.iter().take(40) {
                    tracing::debug!(
                        "draws dropped without a host pipeline: {:.1} a frame, {why}",
                        *n as f64 / frames
                    );
                }
            }
        }
        if self.caption.is_none() {
            // The window's own text, read without a message.
            let mut buffer = vec![0u16; 512];
            // SAFETY: a window handle and a buffer of that length.
            let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
            buffer.truncate(n.max(0) as usize);
            self.caption = Some(buffer);
        }
        let Some(caption) = &self.caption else { return };
        let text = format!(" | LarpCity {} {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame", build_name());
        let mut text: Vec<u16> = caption.iter().copied().chain(text.encode_utf16()).collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("larp-caption".into())
                .spawn(|| {
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}

/// The release this executable was built as, for the window's caption and the log: what
/// `LARP_BUILD` said when it was compiled (a release build sets it, as `v1.2.4-amd`), or
/// "dev" for any other build.
pub fn build_name() -> &'static str {
    match option_env!("LARP_BUILD") {
        Some(name) if !name.trim().is_empty() => name.trim(),
        _ => "dev",
    }
}

#[cfg(test)]
mod headline_tests {
    use super::*;

    #[test]
    fn the_build_name_is_never_empty() {
        let name = super::build_name();
        assert!(!name.is_empty());
        assert_eq!(name, name.trim());
    }

    #[test]
    fn the_logged_line_is_of_every_second_since_the_last_and_not_the_last_alone() {
        // Four seconds in the world at ~31.5 ms and 8,000 draws, then one
        // second of 59 frames and 2 draws (a load screen): the line was
        // "59.4 fps, 2 draws/frame" when it took the last second alone.
        let mut h = Headline::default();
        for _ in 0..4 {
            h.add(1.0, 32.0, [5.0, 0.0, 0.0, 0.2, 0.0, 0.0, 8000.0, 0.0, 0.0], Some(98.0));
        }
        h.add(1.0, 59.0, [3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0], Some(10.0));
        let (fps, ms, figures, busy) = h.figures();
        assert!((fps - 187.0 / 5.0).abs() < 1e-9);
        assert!((ms - 5000.0 / 187.0).abs() < 1e-9);
        // Draws a frame weighted by frames: (4 * 32 * 8000 + 59 * 2) / 187.
        assert!((figures[6] - (4.0 * 32.0 * 8000.0 + 59.0 * 2.0) / 187.0).abs() < 1e-9);
        assert!((figures[0] - (4.0 * 32.0 * 5.0 + 59.0 * 3.0) / 187.0).abs() < 1e-9);
        // Busy weighted by the seconds it was counted.
        assert!((busy.unwrap() - (4.0 * 98.0 + 10.0) / 5.0).abs() < 1e-9);
    }

    #[test]
    fn seconds_without_the_cards_count_leave_busy_unsaid_and_nothing_divides_by_zero() {
        let mut h = Headline::default();
        assert_eq!(h.figures().0, 0.0);
        h.add(1.0, 60.0, [0.0; HEADLINE_FIGURES], None);
        assert_eq!(h.figures().3, None);
        assert!((h.figures().0 - 60.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod meter_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tracing::span::{Attributes, Id, Record};

    use super::*;

    /// A line logged: its level and its text.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Logged {
        level: tracing::Level,
        text: String,
    }

    /// The texts of `logged`, in order.
    fn texts(logged: &[Logged]) -> Vec<String> {
        logged.iter().map(|l| l.text.clone()).collect()
    }

    /// The texts of the lines of `logged` that are at `level` exactly: what
    /// a test of a line's level and place reads. A thread logs on its own
    /// subscriber, but not only what the test drives: the first call of
    /// `host()` on the thread logs at error if there is no device, between
    /// the lines of the report.
    fn texts_at(logged: &[Logged], level: tracing::Level) -> Vec<String> {
        logged
            .iter()
            .filter(|l| l.level == level)
            .map(|l| l.text.clone())
            .collect()
    }

    /// Keeps every line logged at the level or above (info: what a release
    /// build shows), as it was logged.
    struct Lines(Arc<Mutex<Vec<Logged>>>, tracing::Level);

    impl tracing::Subscriber for Lines {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= self.1
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}

        fn record_follows_from(&self, _: &Id, _: &Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Text(String);
            impl tracing::field::Visit for Text {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            let mut text = Text(String::new());
            event.record(&mut text);
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(Logged {
                    level: *event.metadata().level(),
                    text: text.0,
                });
        }

        fn enter(&self, _: &Id) {}

        fn exit(&self, _: &Id) {}
    }

    #[test]
    fn a_capture_has_its_threads_lines_and_texts_at_reads_one_level() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(Lines(lines.clone(), tracing::Level::INFO), || {
            tracing::info!("first");
            // Another thread logs on its own subscriber, not this one.
            std::thread::spawn(|| tracing::info!("another thread's"))
                .join()
                .expect("a thread that logged");
            // This thread's own lines of other levels are kept as logged.
            tracing::error!("an error on this thread");
            tracing::info!("second");
        });
        let logged = lines.lock().unwrap();
        assert_eq!(
            texts(&logged),
            ["first", "an error on this thread", "second"]
        );
        assert_eq!(texts_at(&logged, tracing::Level::INFO), ["first", "second"]);
        assert_eq!(
            texts_at(&logged, tracing::Level::ERROR),
            ["an error on this thread"]
        );
    }

    /// A message-only window of the system's STATIC class: the meter reads
    /// and sets its caption as it does the title's window, with no display.
    fn window() -> HWND {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
        };
        // SAFETY: a predefined class and NUL-terminated names; the
        // message-only parent, no menu or creation data.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                windows::core::w!("larp meter test"),
                WINDOW_STYLE(0),
                0,
                0,
                1,
                1,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("a message-only window")
    }

    /// Presents `frames` frames to `hwnd` over exactly one simulated second;
    /// the last finds `since_logged` since the last logged line. No wall-clock
    /// time spent by the test runner can move a frame across an interval edge.
    fn second(meter: &mut Meter, hwnd: HWND, frames: u32, since_logged: Duration) {
        let start = meter.since;
        for frame in 1..frames {
            let elapsed =
                Duration::from_nanos(1_000_000_000 * u64::from(frame) / u64::from(frames));
            meter.frame_at(hwnd, start + elapsed);
        }
        let now = start + Duration::from_secs(1);
        meter.logged = now
            .checked_sub(since_logged)
            .expect("a clock past the time between logged lines");
        meter.frame_at(hwnd, now);
    }

    /// Set, to the test's name, in the process [`alone`] starts.
    const ALONE: &str = "LARP_METER_TEST_ALONE";

    /// Runs `body` as the only test of a process of its own: the test
    /// binary started again for the test `name` of this module, so that no
    /// other test, on a device machine ones that make host objects, send
    /// lists and take the card's clock, bumps the process-wide counters a
    /// Meter reads while it runs. Where the process is that one, runs `body`;
    /// a process with the variable set for another test (or by the caller)
    /// fails, so that isolation is never skipped.
    fn alone(name: &str, body: impl FnOnce()) {
        match std::env::var(ALONE) {
            Ok(of) if of == name => return body(),
            Ok(of) => panic!("{ALONE} is {of:?} in the process of test {name:?}"),
            Err(_) => start_alone(name),
        }
    }

    /// Starts the test binary for the test `name` alone and checks it passed.
    fn start_alone(name: &str) {
        let path = module_path!();
        let path = path.split_once("::").map_or(path, |(_, rest)| rest);
        let out = std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args(["--exact", &format!("{path}::{name}"), "--test-threads=1"])
            .env(ALONE, name)
            .output()
            .expect("the test binary started again");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // One test run: a name that matches none passes with 0.
        assert!(out.status.success() && said.contains("1 passed;"), "{said}");
    }

    /// A thread that bumps counters a Meter reads, as device tests of other
    /// modules do, until dropped.
    struct Neighbour(
        Arc<std::sync::atomic::AtomicBool>,
        Option<std::thread::JoinHandle<()>>,
    );

    impl Neighbour {
        fn new() -> Self {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread = std::thread::spawn({
                let (stop, started) = (stop.clone(), started.clone());
                move || {
                    while !stop.load(Ordering::Relaxed) {
                        crate::allocators::skipped();
                        crate::made::at("neighbour", 0);
                        CARD_PASSES[0].fetch_add(1, Ordering::Relaxed);
                        CARD_CLOCK_US[0].fetch_add(1, Ordering::Relaxed);
                        started.store(true, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_micros(100));
                    }
                }
            });
            while !started.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            Neighbour(stop, Some(thread))
        }
    }

    impl Drop for Neighbour {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            if let Some(thread) = self.1.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn a_neighbour_bumping_the_counters_reaches_a_meter_driven_in_this_process() {
        // The control of the next test: the body, run in a process of its
        // own with the neighbour, is reached (there, so that the neighbour
        // bumps no counter of a test in this process).
        alone(
            "a_neighbour_bumping_the_counters_reaches_a_meter_driven_in_this_process",
            || {
                let _neighbour = Neighbour::new();
                let reached = std::panic::catch_unwind(counters_taken_by_logged_lines_body);
                assert!(
                    reached.is_err(),
                    "a neighbour's counts were not in the lines"
                );
            },
        );
    }

    #[test]
    fn a_neighbour_bumping_the_counters_does_not_reach_a_meter_driven_alone() {
        // Under the lock: the neighbour bumps this process's counters,
        // which no test driving a Meter here reads meanwhile.
        let _serial = serial();
        let _neighbour = Neighbour::new();
        start_alone("counters_taken_by_logged_lines_are_per_frame_since_the_last_line");
    }

    /// The first line that starts with `prefix`.
    fn line(lines: &[String], prefix: &str) -> String {
        lines
            .iter()
            .find(|l| l.starts_with(prefix))
            .cloned()
            .unwrap_or_else(|| panic!("no line {prefix:?} in {lines:#?}"))
    }

    /// Held by a test for as long as it drives a Meter or changes what one
    /// reads: a Meter takes process-wide counters, so two driven at once
    /// under the parallel runner take each other's counts. No test outside
    /// this module may drive one or bump the counters these tests read.
    ///
    /// The host is made before it returns (`host()`, once per process): a
    /// Meter's report asks for it, and the first ask logs on the asking
    /// thread, inside whichever test's capture it is: at error with no D3D12
    /// device ("no D3D12 device"), at info with one ("selected
    /// high-performance adapter" and others), which no level filter drops.
    ///
    /// The lock does not keep out tests of other modules, which bump the
    /// same counters on a device machine: a test that reads exact counts
    /// runs alone in a process of its own ([`alone`]).
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        let held = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _ = host();
        held
    }

    /// The card's clock's thread of each host queue as watching it or not,
    /// until dropped.
    struct Watched([bool; 2]);

    impl Watched {
        fn new(queues: [bool; 2]) -> Self {
            Watched([0, 1].map(|q| CARD_CLOCK_WATCHED[q].swap(queues[q], Ordering::Relaxed)))
        }
    }

    impl Drop for Watched {
        fn drop(&mut self) {
            for (q, was) in self.0.into_iter().enumerate() {
                CARD_CLOCK_WATCHED[q].store(was, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn the_frame_line_says_how_busy_the_card_was() {
        alone(
            "the_frame_line_says_how_busy_the_card_was",
            the_frame_line_body,
        );
    }

    fn the_frame_line_body() {
        let _serial = serial();
        let lines = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(Lines(lines.clone(), tracing::Level::INFO), || {
            let hwnd = window();
            let mut meter = Meter::new();
            // Nothing of ours queued for 250 ms of each second's 10
            // frames, as far as the clock's threads counted: none watches
            // (no send in this test, so no card's clock), then one of the
            // two, then both.
            for queues in [[false, false], [true, false], [false, true], [true, true]] {
                let _watched = Watched::new(queues);
                CARD_CLOCK_US[0].fetch_add(250_000, Ordering::Relaxed);
                second(&mut meter, hwnd, 10, Duration::from_secs(5));
            }
        });
        let lines = texts(&lines.lock().unwrap());
        let frames: Vec<&String> = lines
            .iter()
            .filter(|l| l.starts_with("10.0 fps, "))
            .collect();
        let [unknown @ .., counted] = &frames[..] else {
            panic!("no frame lines in {lines:#?}")
        };
        assert_eq!(unknown.len(), 3, "{lines:#?}");
        // What the line said before stays as it was, for its readers.
        for frame in &frames {
            assert!(
                frame.contains(" draws/frame; dropped per frame: "),
                "{frame}"
            );
        }
        let tail = " indirect executions; the card's busy share unknown (no card clock)";
        for frame in unknown {
            assert!(frame.ends_with(tail), "{lines:#?}");
        }
        let tail = " indirect executions; the card about 75% busy";
        assert!(counted.ends_with(tail), "{counted}");
    }

    #[test]
    fn the_busy_share_is_said_unknown_without_the_cards_clock() {
        assert_eq!(busy_text(Some(96.6)), "the card about 97% busy");
        assert_eq!(
            busy_text(None),
            "the card's busy share unknown (no card clock)"
        );
    }

    /// Set in the process [`a_debug_second_leaves_the_host_uncreated`]
    /// starts again for itself.
    const UNCREATED_CHILD: &str = "LARP_METER_TEST_UNCREATED_CHILD";

    /// A logged second at debug level, with the card's times asked for,
    /// creates no host device: its lines read the card's figures only from
    /// a host something else made (#1424). The host is made once per
    /// process, so the second is counted in a process of its own.
    #[test]
    fn a_debug_second_leaves_the_host_uncreated() {
        if std::env::var_os(UNCREATED_CHILD).is_some() {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let capture = Lines(lines.clone(), tracing::Level::DEBUG);
            let budget = tracing::subscriber::with_default(capture, || {
                let hwnd = window();
                let mut meter = Meter::new();
                second(&mut meter, hwnd, 10, Duration::from_secs(5));
                // The card's budget part of the host memory line, which a
                // second writes only every 30 seconds, never at the first.
                crate::cardmem::line(&crate::hostmem::now(), 0)
            });
            // The second was logged at debug level, with the card's times.
            let lines = texts(&lines.lock().unwrap());
            line(&lines, "indirect mesh dispatches: ");
            line(&lines, "the card's time by what ran (LARP_CARD_TIMES), ");
            assert!(budget.starts_with("; the card's budget: "), "{budget}");
            assert!(
                HOST.get().is_none(),
                "the logged second created the host device"
            );
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                "--exact",
                "host::meter_tests::a_debug_second_leaves_the_host_uncreated",
                "--test-threads=1",
            ])
            .env(UNCREATED_CHILD, "1")
            .env("LARP_CARD_TIMES", "1")
            .output()
            .expect("the test binary started again");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // One test run: a name that matches none passes with 0.
        assert!(out.status.success() && said.contains("1 passed;"), "{said}");
    }

    /// The lines logged from the frame line on.
    fn from_the_frame_line(lines: &[String]) -> &[String] {
        let at = lines.iter().position(|l| l.starts_with("10.0 fps, "));
        &lines[at.unwrap_or_else(|| panic!("no frame line in {lines:#?}"))..]
    }

    #[test]
    fn reflex_sleeps_follow_the_frame_line_at_info_while_there_are_any() {
        alone(
            "reflex_sleeps_follow_the_frame_line_at_info_while_there_are_any",
            reflex_follow_body,
        );
    }

    fn reflex_follow_body() {
        let _serial = serial();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let reports =
            tracing::subscriber::with_default(Lines(lines.clone(), tracing::Level::INFO), || {
                let hwnd = window();
                let mut meter = Meter::new();
                let _on = crate::reflex::testing::On::new();
                // Three sleeps before the first report, one before the second
                // (counted since the first only), none before the third.
                [&[2_000, 4_000, 9_000][..], &[1_000], &[]].map(|sleeps| {
                    for &us in sleeps {
                        crate::reflex::testing::slept(us);
                    }
                    second(&mut meter, hwnd, 10, Duration::from_secs(5));
                    texts_at(
                        &std::mem::take(&mut *lines.lock().unwrap()),
                        tracing::Level::INFO,
                    )
                })
            });
        // Only the card's memory, where a device reports it, comes between.
        let after = |report: &[String]| -> Option<String> {
            let mut after = from_the_frame_line(report)[1..].iter();
            after.find(|l| !l.starts_with("  card memory, ")).cloned()
        };
        let said = "  Reflex: 3 sleeps before a game tick since the last line, 5.0 ms on average, the longest 9.0 ms";
        assert_eq!(after(&reports[0]).as_deref(), Some(said), "{reports:#?}");
        let said = "  Reflex: 1 sleeps before a game tick since the last line, 1.0 ms on average, the longest 1.0 ms";
        assert_eq!(after(&reports[1]).as_deref(), Some(said), "{reports:#?}");
        from_the_frame_line(&reports[2]);
        assert!(
            !reports[2].iter().any(|l| l.contains("Reflex")),
            "{reports:#?}"
        );
    }

    #[test]
    fn reflex_sleeps_are_not_said_while_reflex_is_off_nor_later() {
        alone(
            "reflex_sleeps_are_not_said_while_reflex_is_off_nor_later",
            reflex_off_body,
        );
    }

    fn reflex_off_body() {
        let _serial = serial();
        let lines = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(Lines(lines.clone(), tracing::Level::DEBUG), || {
            let hwnd = window();
            let mut meter = Meter::new();
            {
                // On with no game tick: counted for the diagnostics' line only.
                let _on = crate::reflex::testing::On::new();
                second(&mut meter, hwnd, 10, Duration::from_secs(5));
            }
            let on = texts(&std::mem::take(&mut *lines.lock().unwrap()));
            let counted = line(&on, "Reflex since the last line: ");
            let none = "0 sleeps before a game tick, 0.0 ms on average, the longest 0.0 ms;";
            assert!(counted.contains(none), "{counted}");
            assert!(!on.iter().any(|l| l.starts_with("  Reflex")), "{on:#?}");
            // Off: sleeps counted all the same are not said,
            crate::reflex::testing::slept(3_000);
            second(&mut meter, hwnd, 10, Duration::from_secs(5));
            let off = texts(&std::mem::take(&mut *lines.lock().unwrap()));
            from_the_frame_line(&off);
            assert!(!off.iter().any(|l| l.contains("Reflex")), "{off:#?}");
            // nor once it is on again: they are not of the time since
            // the last line.
            let _on = crate::reflex::testing::On::new();
            second(&mut meter, hwnd, 10, Duration::from_secs(5));
        });
        let lines = texts(&lines.lock().unwrap());
        let counted = line(&lines, "Reflex since the last line: ");
        assert!(
            counted.contains("0 sleeps before a game tick, 0.0 ms on average, the longest 0.0 ms;"),
            "{counted}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("  Reflex")),
            "{lines:#?}"
        );
    }

    #[test]
    fn the_card_memory_line_says_use_and_budget_in_megabytes() {
        let mb = |n: u64| n << 20;
        assert_eq!(
            card_memory_line([[mb(10_300), mb(9_012), 1, 2], [mb(15_000), mb(312), 3, 4]]),
            "  card memory, the system's count: the card's own in use 9012 MB of a budget of 10300 MB, the PC's \
             shared with the card in use 312 MB of 15000 MB"
        );
    }

    #[test]
    fn the_memory_line_ends_with_the_process_commit_then_the_system_commit() {
        let mb = |n: u64| n << 20;
        assert_eq!(
            commit_fields(mb(6_144), Some((mb(21_500), mb(26_169)))),
            "; process commit 6144 MB; system commit 21500 of 26169 MB"
        );
        assert_eq!(commit_fields(mb(6_144), None), "; process commit 6144 MB; system commit unknown");
    }

    #[test]
    fn the_process_and_system_commit_are_read() {
        assert!(private_bytes() > 0);
        let (used, limit) = system_commit().expect("the system's commit");
        assert!(used > 0 && used <= limit, "{used} of {limit}");
    }

    #[test]
    #[ignore = "requires a D3D12 adapter"]
    fn the_card_memory_line_follows_the_frame_line_at_info() {
        let _serial = serial();
        host().expect("a D3D12 device");
        let lines = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(Lines(lines.clone(), tracing::Level::INFO), || {
            let mut meter = Meter::new();
            second(&mut meter, window(), 10, Duration::from_secs(5));
        });
        let lines = texts_at(&lines.lock().unwrap(), tracing::Level::INFO);
        let memory = &from_the_frame_line(&lines)[1];
        let start = "  card memory, the system's count: the card's own in use ";
        assert!(
            memory.starts_with(start) && memory.contains(" MB of a budget of "),
            "{lines:#?}"
        );
    }

    #[test]
    fn counters_taken_by_logged_lines_are_per_frame_since_the_last_line() {
        alone(
            "counters_taken_by_logged_lines_are_per_frame_since_the_last_line",
            counters_taken_by_logged_lines_body,
        );
    }

    fn counters_taken_by_logged_lines_body() {
        let _serial = serial();
        let lines = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(Lines(lines.clone(), tracing::Level::DEBUG), || {
            let hwnd = window();
            let mut meter = Meter::new();
            // 400 of each over the 40 frames of two seconds, the first
            // of which logs no line.
            for _ in 0..400 {
                crate::allocators::skipped();
                crate::made::at("probe", 0);
            }
            crate::shadow::SMALL[1].fetch_add(400, Ordering::Relaxed);
            crate::shadow::SMALL[2].fetch_add(800, Ordering::Relaxed);
            for (i, n) in [40, 80, 120, 160].into_iter().enumerate() {
                crate::shadow::MERGE_SETTLES[i].fetch_add(n, Ordering::Relaxed);
            }
            for (i, n) in [400, 800, 1200, 1600, 2000].into_iter().enumerate() {
                crate::draw::HEAP_PASS_WHY[i].fetch_add(n, Ordering::Relaxed);
            }
            for (i, n) in [400, 800].into_iter().enumerate() {
                crate::descriptor::host::FREED_SLOTS[i].fetch_add(n, Ordering::Relaxed);
            }
            second(&mut meter, hwnd, 30, Duration::ZERO);
            lines.lock().unwrap().clear();
            // Taken every second: 20 passes over the 10 frames of the last.
            CARD_PASSES[0].fetch_add(20, Ordering::Relaxed);
            second(&mut meter, hwnd, 10, Duration::from_secs(5));
            let first = texts(&std::mem::take(&mut *lines.lock().unwrap()));
            for (prefix, want) in [
                ("command allocators a frame:", "held nothing 10.0"),
                ("host objects made a frame: 10.0", "probe at host.rs"),
                (
                    "small title buffers' copies",
                    "per frame: 10 asked for in the card's memory, 20 in the PC's",
                ),
                (
                    "small title buffers' copies",
                    "not write-watched 1.00, the journal could not say 2.00, no snapshot 3.00",
                ),
                (
                    "small title buffers' copies",
                    "copies in the card's memory 4.00",
                ),
                (
                    "buffer views picked by index, looked at",
                    ": 10 written, 20 whose",
                ),
                (
                    "buffer views picked by index, looked at",
                    "30 whose memory's host copies changed, 40 in a pass",
                ),
                (
                    "buffer views picked by index, looked at",
                    "the title freed per frame: 10, 20 of them",
                ),
                (
                    "our passes over copies in the card's memory per frame:",
                    " 2 hash passes",
                ),
            ] {
                let l = line(&first, prefix);
                assert!(l.contains(want), "{want:?} not in {l}");
            }
            // The next line counts the frames since this one, not all.
            for _ in 0..50 {
                crate::allocators::skipped();
            }
            second(&mut meter, hwnd, 5, Duration::from_secs(5));
        });
        let lines = texts(&lines.lock().unwrap());
        let allocators = line(&lines, "command allocators a frame:");
        assert!(allocators.contains("held nothing 10.0"), "{allocators}");
    }
}

/// Computes the swap-chain back buffer's end-of-present transitions around
/// `overlay::record`: `(to_overlay, to_present)`, where `to_overlay` moves
/// `back` into `COPY_DEST` only when `overlay_shown` is true, and
/// `to_present` returns `back` to `PRESENT` from `COPY_DEST` (when the
/// overlay ran) or directly from `state` (otherwise).
fn present_back_end_transitions(
    state: D3D12_RESOURCE_STATES,
    overlay_shown: bool,
) -> (
    Option<(D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES)>,
    Option<(D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES)>,
) {
    if overlay_shown {
        let to_overlay =
            (state != D3D12_RESOURCE_STATE_COPY_DEST).then_some((state, D3D12_RESOURCE_STATE_COPY_DEST));
        // `overlay::record` expects `back` in `COPY_DEST` and leaves it there.
        let to_present = Some((D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT));
        (to_overlay, to_present)
    } else {
        let to_present =
            (state != D3D12_RESOURCE_STATE_PRESENT).then_some((state, D3D12_RESOURCE_STATE_PRESENT));
        (None, to_present)
    }
}

#[cfg(test)]
mod present_back_transitions_tests {
    use super::*;

    fn post_frame_back_state(whole: bool, drawn: bool, capture: bool) -> D3D12_RESOURCE_STATES {
        let mut state = D3D12_RESOURCE_STATE_PRESENT;
        if whole {
            state = D3D12_RESOURCE_STATE_COPY_DEST;
        }
        if drawn {
            state = D3D12_RESOURCE_STATE_RENDER_TARGET;
        }
        if capture && drawn {
            state = D3D12_RESOURCE_STATE_COPY_SOURCE;
        }
        state
    }

    #[test]
    fn skips_copy_dest_bounce_when_overlay_is_hidden() {
        for whole in [false, true] {
            for drawn in [false, true] {
                for capture in [false, true] {
                    let state = post_frame_back_state(whole, drawn, capture);

                    let hidden = present_back_end_transitions(state, false);
                    assert_eq!(hidden.0, None, "whole={whole} drawn={drawn} capture={capture}");
                    match (whole, drawn, capture) {
                        (_, true, true) => {
                            assert_eq!(hidden.1, Some((D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT)));
                        }
                        (_, true, false) => {
                            assert_eq!(hidden.1, Some((D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)));
                        }
                        (true, false, _) => {
                            assert_eq!(hidden.1, Some((D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT)));
                        }
                        (false, false, _) => {
                            assert_eq!(hidden.1, None);
                        }
                    }

                    let shown = present_back_end_transitions(state, true);
                    match (whole, drawn, capture) {
                        (true, false, _) => assert_eq!(shown.0, None),
                        _ => assert_eq!(shown.0, Some((state, D3D12_RESOURCE_STATE_COPY_DEST))),
                    }
                    assert_eq!(shown.1, Some((D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT)));
                }
            }
        }
    }

    #[test]
    fn present_touch_orders_compute_writes_to_presented_textures() {
        let mut present = Touch { from: 4, ..Touch::default() };
        present.textures.insert(0x1000, TexUse { write: false, bracket: true });
        present.textures.insert(0x2000, TexUse { write: false, bracket: true });

        let mut compute_writes_shown = Touch::default();
        compute_writes_shown.textures.insert(0x1000, TexUse { write: true, bracket: false });
        let shared = meet(&present, &compute_writes_shown);
        assert!(shared.order);
        assert!(shared.textures);

        let mut compute_writes_other = Touch::default();
        compute_writes_other.textures.insert(0x3000, TexUse { write: true, bracket: false });
        let disjoint = meet(&present, &compute_writes_other);
        assert!(!disjoint.order);
        assert!(!disjoint.textures);
    }
}

fn try_enter_sweep(flag: &std::sync::atomic::AtomicBool) -> Option<SweepGuard<'_>> {
    if flag.swap(true, Ordering::Acquire) {
        None
    } else {
        Some(SweepGuard(flag))
    }
}

struct SweepGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for SweepGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod execute_own_retirement_tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};
    use std::time::{Duration, Instant};

    use super::*;

    static LOCK: Mutex<()> = Mutex::new(());

    struct StateGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        started: u64,
        finished: u64,
        registering: u64,
        retired_contiguous: u64,
    }

    impl StateGuard {
        fn clear_thread_hooks() {
            ENTER_SUBMIT_GUARD_HOOK.with(|slot| {
                let _ = slot.take();
            });
            RETIRE_ENTRY_HOOK.with(|slot| {
                let _ = slot.take();
            });
            RETIRE_AFTER_ZERO_REG_HOOK.with(|slot| {
                let _ = slot.take();
            });
        }

        fn enter(started: u64, finished: u64) -> Self {
            let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            Self::clear_thread_hooks();
            let prev_started = STARTED.swap(started, Ordering::SeqCst);
            let prev_finished = FINISHED.swap(finished, Ordering::SeqCst);
            let prev_registering = REGISTERING.swap(0, Ordering::SeqCst);
            let retired_contiguous = {
                let mut win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
                let prev = win.retired_contiguous;
                win.retired_contiguous = 0;
                win.retired_out_of_order.clear();
                win.active.clear();
                win.pending_retired.clear();
                win.pending_release.clear();
                prev
            };
            {
                let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
                let mut release = RETIRED_RELEASE.lock().unwrap_or_else(|e| e.into_inner());
                retired.clear();
                release.clear();
                RETIRED_QUEUED.store(0, Ordering::SeqCst);
            }
            Self {
                _lock: lock,
                started: prev_started,
                finished: prev_finished,
                registering: prev_registering,
                retired_contiguous,
            }
        }
    }

    impl Drop for StateGuard {
        fn drop(&mut self) {
            Self::clear_thread_hooks();
            {
                let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
                let mut release = RETIRED_RELEASE.lock().unwrap_or_else(|e| e.into_inner());
                retired.clear();
                release.clear();
                RETIRED_QUEUED.store(0, Ordering::SeqCst);
            }
            {
                let mut win = SUBMIT_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
                win.active.clear();
                win.retired_out_of_order.clear();
                win.pending_retired.clear();
                win.pending_release.clear();
                win.retired_contiguous = self.retired_contiguous;
            }
            REGISTERING.store(self.registering, Ordering::SeqCst);
            STARTED.store(self.started, Ordering::SeqCst);
            FINISHED.store(self.finished, Ordering::SeqCst);
        }
    }

    struct FlagOnDrop(Arc<AtomicBool>);
    impl Drop for FlagOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn wait_for_flag(flag: &AtomicBool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !flag.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    #[test]
    fn execute_own_active_guard_defers_retire_until_submission_finishes() {
        let _state = StateGuard::enter(10, 10);

        // Idle: immediate drop when no submit/execute_own is active and STARTED <= FINISHED.
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);
        let idle = Arc::new(AtomicBool::new(false));
        retire(FlagOnDrop(idle.clone()));
        assert!(idle.load(Ordering::SeqCst));

        // Simulate `execute_own` active before `STARTED` advances (`started == finished == 10`).
        let retired = Arc::new(AtomicBool::new(false));
        let retired_release = Arc::new(AtomicBool::new(false));
        let guard = enter_submit_guard();
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 1);

        retire(FlagOnDrop(retired.clone()));
        retire_release(64, FlagOnDrop(retired_release.clone()));
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));

        // Advancing `STARTED` to 11 drains pending items and stamps them 11.
        assert_eq!(guard.advance_started(), 11);
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);

        // `bury(10)` must keep items stamped for submission 11; `bury(11)` drops them.
        bury(10);
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));

        FINISHED.store(11, Ordering::SeqCst);
        bury(11);
        assert!(retired.load(Ordering::SeqCst));
        assert!(wait_for_flag(&retired_release));

        // Unwind inside guarded scope releases pending items without stranding when idle.
        let unwound = Arc::new(AtomicBool::new(false));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = enter_submit_guard();
            assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 1);
            retire(FlagOnDrop(unwound.clone()));
            panic!("simulated unwind before STARTED");
        }));
        assert!(panicked.is_err());
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);
        assert!(unwound.load(Ordering::SeqCst));
    }

    #[test]
    fn execute_own_active_guard_concurrent_retire_in_pre_started_window() {
        let _state = StateGuard::enter(20, 20);
        let entered_window = Arc::new(Barrier::new(2));
        let retired_queued = Arc::new(Barrier::new(2));
        let retired = Arc::new(AtomicBool::new(false));
        let retired_release = Arc::new(AtomicBool::new(false));

        let submitter = {
            let entered_window = Arc::clone(&entered_window);
            let retired_queued = Arc::clone(&retired_queued);
            std::thread::spawn(move || {
                let guard = enter_submit_guard();
                entered_window.wait();
                retired_queued.wait();
                assert_eq!(guard.advance_started(), 21);
            })
        };

        entered_window.wait();
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 1);
        retire(FlagOnDrop(retired.clone()));
        retire_release(128, FlagOnDrop(retired_release.clone()));
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));
        retired_queued.wait();
        submitter.join().unwrap();

        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);
        assert_eq!(STARTED.load(Ordering::SeqCst), 21);

        bury(20);
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));

        FINISHED.store(21, Ordering::SeqCst);
        bury(21);
        assert!(retired.load(Ordering::SeqCst));
        assert!(wait_for_flag(&retired_release));
    }

    #[test]
    fn execute_own_active_guard_covers_multiple_concurrent_submitters_and_barging() {
        let _state = StateGuard::enter(30, 30);
        let both_entered = Arc::new(Barrier::new(3));
        let release_t1 = Arc::new(Barrier::new(2));
        let release_t2 = Arc::new(Barrier::new(2));
        let retired = Arc::new(AtomicBool::new(false));
        let retired_release = Arc::new(AtomicBool::new(false));

        let t1 = {
            let both_entered = Arc::clone(&both_entered);
            let release_t1 = Arc::clone(&release_t1);
            std::thread::spawn(move || {
                let g1 = enter_submit_guard();
                both_entered.wait();
                release_t1.wait();
                assert_eq!(g1.advance_started(), 32);
            })
        };
        let t2 = {
            let both_entered = Arc::clone(&both_entered);
            let release_t2 = Arc::clone(&release_t2);
            std::thread::spawn(move || {
                let g2 = enter_submit_guard();
                both_entered.wait();
                release_t2.wait();
                assert_eq!(g2.advance_started(), 33);
            })
        };

        both_entered.wait();
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 2);
        retire(FlagOnDrop(retired.clone()));
        retire_release(128, FlagOnDrop(retired_release.clone()));
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));

        // Third submitter enters AFTER retire and barges ahead to claim submission 31 first.
        let barger = enter_submit_guard();
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 3);
        assert_eq!(barger.advance_started(), 31);
        FINISHED.store(31, Ordering::SeqCst);
        bury(31);
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));

        // T1 advances to 32 while T2 is still pre-STARTED; objects remain protected through 32.
        release_t1.wait();
        t1.join().unwrap();
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 1);
        FINISHED.store(32, Ordering::SeqCst);
        bury(32);
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));

        // T2 finally claims 33; pending items stamp at 33 and survive until 33 completes.
        release_t2.wait();
        t2.join().unwrap();
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);
        assert_eq!(STARTED.load(Ordering::SeqCst), 33);
        bury(32);
        assert!(!retired.load(Ordering::SeqCst));
        assert!(!retired_release.load(Ordering::SeqCst));

        FINISHED.store(33, Ordering::SeqCst);
        bury(33);
        assert!(retired.load(Ordering::SeqCst));
        assert!(wait_for_flag(&retired_release));
    }

    #[test]
    fn execute_own_retire_synchronizes_with_mid_registration_guard_entry() {
        fn check_mid_registration_window(
            base: u64,
            stage: GuardHookStage,
            do_retire: impl FnOnce(FlagOnDrop),
        ) {
            let _state = StateGuard::enter(base, base);
            let guard_paused = Arc::new(Barrier::new(2));
            let retire_entered = Arc::new(Barrier::new(2));
            let guard_ready = Arc::new(Barrier::new(2));
            let before_advance = Arc::new(Barrier::new(2));
            let dropped = Arc::new(AtomicBool::new(false));

            let submitter = {
                let guard_paused = Arc::clone(&guard_paused);
                let retire_entered = Arc::clone(&retire_entered);
                let guard_ready = Arc::clone(&guard_ready);
                let before_advance = Arc::clone(&before_advance);
                std::thread::spawn(move || {
                    ENTER_SUBMIT_GUARD_HOOK.with(|slot| {
                        slot.set(Some((
                            stage,
                            Box::new(move || {
                                assert_eq!(registering_count(), 1);
                                if stage == GuardHookStage::BeforeLock {
                                    assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);
                                }
                                guard_paused.wait();
                                retire_entered.wait();
                                for _ in 0..64 {
                                    std::thread::yield_now();
                                }
                            }),
                        )));
                    });
                    let guard = enter_submit_guard();
                    guard_ready.wait();
                    before_advance.wait();
                    assert_eq!(guard.advance_started(), base + 1);
                })
            };

            guard_paused.wait();
            assert!(try_enter_idle_retire_gate().is_none());
            RETIRE_ENTRY_HOOK.with(|slot| {
                slot.set(Some(Box::new(move || {
                    assert!(try_enter_idle_retire_gate().is_none());
                    retire_entered.wait();
                })));
            });

            do_retire(FlagOnDrop(Arc::clone(&dropped)));
            assert!(!dropped.load(Ordering::SeqCst));
            guard_ready.wait();
            assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 1);
            assert_eq!(retired_waiting(), 1);

            before_advance.wait();
            submitter.join().unwrap();

            assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);
            assert_eq!(STARTED.load(Ordering::SeqCst), base + 1);
            bury(base);
            assert!(!dropped.load(Ordering::SeqCst));

            FINISHED.store(base + 1, Ordering::SeqCst);
            bury(base + 1);
            assert!(wait_for_flag(&dropped));
            assert_eq!(retired_waiting(), 0);
        }

        for (i, stage) in [
            GuardHookStage::BeforeLock,
            GuardHookStage::AfterLock,
            GuardHookStage::AfterActivePush,
        ]
        .into_iter()
        .enumerate()
        {
            let base = 40 + (i as u64) * 20;
            check_mid_registration_window(base, stage, retire);
            check_mid_registration_window(base + 10, stage, |item| retire_release(128, item));
        }
    }

    #[test]
    fn idle_fast_path_is_genuinely_lock_free_when_mutexes_are_held() {
        let _state = StateGuard::enter(120, 120);
        {
            let gate = try_enter_idle_retire_gate();
            assert!(gate.is_some());
            assert_eq!(retire_gate_depth(), 1);
        }
        assert_eq!(retire_gate_depth(), 0);
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);

        let all_locked = Arc::new(Barrier::new(2));
        let release_all_locks = Arc::new(Barrier::new(2));

        let holder = {
            let all_locked = Arc::clone(&all_locked);
            let release_all_locks = Arc::clone(&release_all_locks);
            std::thread::spawn(move || {
                let win = SUBMIT_WINDOW.lock().unwrap();
                let retired = RETIRED.lock().unwrap();
                let release = RETIRED_RELEASE.lock().unwrap();
                all_locked.wait();
                release_all_locks.wait();
                drop((release, retired, win));
            })
        };

        all_locked.wait();

        // `retire`, `retire_release`, and `retired_waiting` must all complete
        // without locking `SUBMIT_WINDOW`, `RETIRED`, or `RETIRED_RELEASE` when
        // truly idle (all three mutexes are currently held by `holder`).
        let dropped_retired = Arc::new(AtomicBool::new(false));
        let dropped_release = Arc::new(AtomicBool::new(false));
        retire(FlagOnDrop(Arc::clone(&dropped_retired)));
        retire_release(64, FlagOnDrop(Arc::clone(&dropped_release)));
        assert!(dropped_retired.load(Ordering::SeqCst));
        assert!(dropped_release.load(Ordering::SeqCst));
        assert_eq!(retire_gate_depth(), 0);
        assert_eq!(retired_waiting(), 0);
        {
            // Holding an idle retire gate must not cause `retired_waiting()` to
            // fall back to locking `SUBMIT_WINDOW` / `RETIRED` / `RETIRED_RELEASE`.
            let _gate = try_enter_idle_retire_gate().expect("idle gate should enter");
            assert_eq!(retire_gate_depth(), 1);
            assert_eq!(retired_waiting(), 0);
        }
        assert_eq!(retire_gate_depth(), 0);

        release_all_locks.wait();
        holder.join().unwrap();

        // When an item IS queued in `RETIRED` (not truly idle) while no submitter
        // is registering, `retired_waiting` must NOT falsely return `0` and must
        // still avoid locking `SUBMIT_WINDOW`.
        STARTED.store(121, Ordering::SeqCst);
        let queued = Arc::new(AtomicBool::new(false));
        retire(FlagOnDrop(Arc::clone(&queued)));
        assert!(!queued.load(Ordering::SeqCst));

        let win_locked = Arc::new(Barrier::new(2));
        let release_win = Arc::new(Barrier::new(2));
        let win_holder = {
            let win_locked = Arc::clone(&win_locked);
            let release_win = Arc::clone(&release_win);
            std::thread::spawn(move || {
                let _win = SUBMIT_WINDOW.lock().unwrap();
                win_locked.wait();
                release_win.wait();
            })
        };
        win_locked.wait();
        assert_eq!(retired_waiting(), 1);
        release_win.wait();
        win_holder.join().unwrap();

        FINISHED.store(121, Ordering::SeqCst);
        bury(121);
        assert!(queued.load(Ordering::SeqCst));
        assert_eq!(retired_waiting(), 0);
    }

    #[test]
    fn concurrent_submit_registration_and_retire_stress_never_drops_early() {
        const MAX_RETIRES: usize = 6000;

        struct DropClearsAlive {
            idx: usize,
            alive: Arc<Vec<AtomicBool>>,
        }
        impl Drop for DropClearsAlive {
            fn drop(&mut self) {
                self.alive[self.idx].store(false, Ordering::SeqCst);
            }
        }

        let _state = StateGuard::enter(200, 200);
        let premature = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(
            (0..=MAX_RETIRES)
                .map(|_| AtomicBool::new(true))
                .collect::<Vec<_>>(),
        );
        let current_slot = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(4));
        let done = Arc::new(AtomicBool::new(false));
        let completions = Arc::new(Mutex::new((200u64, BTreeSet::<u64>::new())));

        let mut handles = Vec::new();
        for s in 0..2usize {
            let start = Arc::clone(&start);
            let alive = Arc::clone(&alive);
            let current_slot = Arc::clone(&current_slot);
            let premature = Arc::clone(&premature);
            let completions = Arc::clone(&completions);
            handles.push(std::thread::spawn(move || {
                start.wait();
                for step in 0..1200u32 {
                    let early_observed = Arc::new(AtomicUsize::new(MAX_RETIRES));
                    let mode = (step as usize + s) & 3;
                    if mode == 1 || mode == 2 {
                        let stage = if mode == 1 {
                            GuardHookStage::BeforeLock
                        } else {
                            GuardHookStage::AfterLock
                        };
                        let current_slot = Arc::clone(&current_slot);
                        let early_observed = Arc::clone(&early_observed);
                        ENTER_SUBMIT_GUARD_HOOK.with(|slot| {
                            slot.set(Some((
                                stage,
                                Box::new(move || {
                                    early_observed
                                        .store(current_slot.load(Ordering::SeqCst), Ordering::SeqCst);
                                    std::thread::yield_now();
                                }),
                            )));
                        });
                    }

                    let guard = enter_submit_guard();
                    let early_idx = early_observed.load(Ordering::SeqCst);
                    let pre_started_idx = current_slot.load(Ordering::SeqCst);
                    if !alive[early_idx].load(Ordering::SeqCst)
                        || !alive[pre_started_idx].load(Ordering::SeqCst)
                    {
                        premature.store(true, Ordering::SeqCst);
                    }
                    if step & 7 == 0 {
                        std::thread::yield_now();
                    }
                    if !alive[early_idx].load(Ordering::SeqCst)
                        || !alive[pre_started_idx].load(Ordering::SeqCst)
                    {
                        premature.store(true, Ordering::SeqCst);
                    }

                    let number = guard.advance_started();
                    if step & 3 == 0 {
                        std::thread::yield_now();
                    }

                    {
                        let mut comp = completions.lock().unwrap();
                        // `number` has not been marked completed yet, so `FINISHED < number`
                        // holds strictly here; neither `early_idx` nor `pre_started_idx`
                        // may have been dropped yet.
                        assert!(FINISHED.load(Ordering::SeqCst) < number);
                        if !alive[early_idx].load(Ordering::SeqCst)
                            || !alive[pre_started_idx].load(Ordering::SeqCst)
                        {
                            premature.store(true, Ordering::SeqCst);
                        }
                        let (settled, pending_set) = &mut *comp;
                        pending_set.insert(number);
                        loop {
                            let next = *settled + 1;
                            if !pending_set.remove(&next) {
                                break;
                            }
                            *settled = next;
                            FINISHED.store(next, Ordering::SeqCst);
                            bury(next);
                        }
                    }

                    // Periodically pause briefly when caught up so `try_enter_idle_retire_gate`
                    // and `retired_waiting` exercise the idle lock-free path under contention.
                    if step & 15 == 0 {
                        std::thread::yield_now();
                    }
                }
            }));
        }

        for r in 0..2usize {
            let start = Arc::clone(&start);
            let done = Arc::clone(&done);
            let alive = Arc::clone(&alive);
            let current_slot = Arc::clone(&current_slot);
            handles.push(std::thread::spawn(move || {
                start.wait();
                let mut iter = 0u64;
                loop {
                    let claimed =
                        current_slot.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                            if cur < MAX_RETIRES && (!done.load(Ordering::Relaxed) || cur < 400) {
                                Some(cur + 1)
                            } else {
                                None
                            }
                        });
                    let Ok(idx) = claimed else {
                        if done.load(Ordering::Relaxed) || current_slot.load(Ordering::Relaxed) >= MAX_RETIRES {
                            break;
                        }
                        std::thread::yield_now();
                        continue;
                    };
                    let item = DropClearsAlive {
                        idx,
                        alive: Arc::clone(&alive),
                    };
                    if (iter + r as u64) & 1 == 0 {
                        retire(item);
                    } else {
                        retire_release(32, item);
                    }
                    if iter & 15 == 0 {
                        let _ = retired_waiting();
                    }
                    iter += 1;
                }
            }));
        }

        for h in handles.drain(..2) {
            h.join().unwrap();
        }
        done.store(true, Ordering::SeqCst);
        for h in handles {
            h.join().unwrap();
        }

        let final_started = STARTED.load(Ordering::SeqCst);
        FINISHED.store(final_started, Ordering::SeqCst);
        bury(final_started);

        let retired_total = current_slot.load(Ordering::SeqCst);
        assert!(retired_total >= 400);
        for flag in alive.iter().take(retired_total) {
            assert!(wait_for_cleared(flag), "retired object remained stranded after final bury");
        }
        assert!(alive[MAX_RETIRES].load(Ordering::SeqCst));

        assert!(
            !premature.load(Ordering::SeqCst),
            "retired object dropped before concurrent submission finished"
        );
        assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);
        assert_eq!(registering_count(), 0);
        assert_eq!(retire_gate_depth(), 0);
        assert_eq!(retired_waiting(), 0);
    }

    #[test]
    fn retire_defers_when_submitter_enters_after_zero_registering_observation() {
        fn check_after_zero_reg_race(
            base: u64,
            do_retire: impl FnOnce(FlagOnDrop) + Send + 'static,
        ) {
            let _state = StateGuard::enter(base, base);
            let zero_reg_observed = Arc::new(Barrier::new(2));
            let submitter_registered = Arc::new(Barrier::new(2));
            let before_advance = Arc::new(Barrier::new(2));
            let dropped = Arc::new(AtomicBool::new(false));

            let retirer = {
                let zero_reg_observed = Arc::clone(&zero_reg_observed);
                let submitter_registered = Arc::clone(&submitter_registered);
                let dropped = Arc::clone(&dropped);
                std::thread::spawn(move || {
                    RETIRE_AFTER_ZERO_REG_HOOK.with(|slot| {
                        slot.set(Some(Box::new(move || {
                            assert_eq!(registering_count(), 0);
                            assert_eq!(retire_gate_depth(), 0);
                            zero_reg_observed.wait();
                            submitter_registered.wait();
                        })));
                    });
                    do_retire(FlagOnDrop(dropped));
                })
            };

            // Pause retiring thread strictly after observing `reg_count == 0` and before its CAS.
            zero_reg_observed.wait();

            let submitter = {
                let submitter_registered = Arc::clone(&submitter_registered);
                let before_advance = Arc::clone(&before_advance);
                std::thread::spawn(move || {
                    let guard = enter_submit_guard();
                    assert_eq!(registering_count(), 1);
                    assert_eq!(retire_gate_depth(), 0);
                    submitter_registered.wait();
                    before_advance.wait();
                    assert_eq!(guard.advance_started(), base + 1);
                })
            };

            // Retirer resumes, loses its gate CAS against the new submitter, and defers.
            retirer.join().unwrap();
            assert!(!dropped.load(Ordering::SeqCst));
            assert_eq!(retire_gate_depth(), 0);
            assert_eq!(registering_count(), 1);
            assert_eq!(STARTED.load(Ordering::SeqCst), base);
            assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 1);
            assert_eq!(retired_waiting(), 1);

            before_advance.wait();
            submitter.join().unwrap();

            assert_eq!(STARTED.load(Ordering::SeqCst), base + 1);
            assert_eq!(registering_count(), 0);
            assert_eq!(retire_gate_depth(), 0);
            assert_eq!(SUBMIT_WINDOW.lock().unwrap().active.len(), 0);

            bury(base);
            assert!(!dropped.load(Ordering::SeqCst));
            assert_eq!(retired_waiting(), 1);

            FINISHED.store(base + 1, Ordering::SeqCst);
            bury(base + 1);
            assert!(wait_for_flag(&dropped));
            assert_eq!(retired_waiting(), 0);
        }

        check_after_zero_reg_race(300, retire);
        check_after_zero_reg_race(310, |item| retire_release(128, item));

        // Also cover the case where the racing submitter completes `advance_started()`
        // (`reg_count` returns to 0 while `STARTED > FINISHED`) before the paused
        // retirer retries its gate CAS: the post-CAS `STARTED <= FINISHED` check must
        // roll back `IdleRetireGateGuard` and defer until `FINISHED` catches up.
        fn check_after_zero_reg_completed_submit_race(
            base: u64,
            do_retire: impl FnOnce(FlagOnDrop) + Send + 'static,
        ) {
            let _state = StateGuard::enter(base, base);
            let zero_reg_observed = Arc::new(Barrier::new(2));
            let submit_started = Arc::new(Barrier::new(2));
            let dropped = Arc::new(AtomicBool::new(false));

            let retirer = {
                let zero_reg_observed = Arc::clone(&zero_reg_observed);
                let submit_started = Arc::clone(&submit_started);
                let dropped = Arc::clone(&dropped);
                std::thread::spawn(move || {
                    RETIRE_AFTER_ZERO_REG_HOOK.with(|slot| {
                        slot.set(Some(Box::new(move || {
                            assert_eq!(registering_count(), 0);
                            assert_eq!(retire_gate_depth(), 0);
                            zero_reg_observed.wait();
                            submit_started.wait();
                        })));
                    });
                    do_retire(FlagOnDrop(dropped));
                })
            };

            zero_reg_observed.wait();

            let guard = enter_submit_guard();
            assert_eq!(guard.advance_started(), base + 1);
            assert_eq!(registering_count(), 0);
            assert_eq!(FINISHED.load(Ordering::SeqCst), base);

            submit_started.wait();
            retirer.join().unwrap();

            assert!(!dropped.load(Ordering::SeqCst));
            assert_eq!(retire_gate_depth(), 0);
            assert_eq!(registering_count(), 0);
            assert_eq!(retired_waiting(), 1);

            bury(base);
            assert!(!dropped.load(Ordering::SeqCst));

            FINISHED.store(base + 1, Ordering::SeqCst);
            bury(base + 1);
            assert!(wait_for_flag(&dropped));
            assert_eq!(retired_waiting(), 0);
        }

        check_after_zero_reg_completed_submit_race(312, retire);
        check_after_zero_reg_completed_submit_race(316, |item| retire_release(128, item));
    }

    #[test]
    fn submitter_honors_retire_gate_until_idle_drop_completes() {
        struct PauseInDrop {
            in_drop: Arc<Barrier>,
            release_drop: Arc<Barrier>,
            drop_done: Arc<AtomicBool>,
        }

        impl Drop for PauseInDrop {
            fn drop(&mut self) {
                assert_eq!(retire_gate_depth(), 1);
                self.in_drop.wait();
                self.release_drop.wait();
                self.drop_done.store(true, Ordering::SeqCst);
            }
        }

        fn check_gate_blocks_submitter(
            base: u64,
            do_retire: impl FnOnce(PauseInDrop) + Send + 'static,
        ) {
            let _state = StateGuard::enter(base, base);
            let in_drop = Arc::new(Barrier::new(2));
            let release_drop = Arc::new(Barrier::new(2));
            let blocked_on_gate = Arc::new(AtomicBool::new(false));
            let drop_done = Arc::new(AtomicBool::new(false));
            let submit_entered = Arc::new(AtomicBool::new(false));

            let retirer = {
                let in_drop = Arc::clone(&in_drop);
                let release_drop = Arc::clone(&release_drop);
                let drop_done = Arc::clone(&drop_done);
                std::thread::spawn(move || {
                    do_retire(PauseInDrop {
                        in_drop,
                        release_drop,
                        drop_done,
                    });
                })
            };

            in_drop.wait();
            assert_eq!(retire_gate_depth(), 1);
            assert!(!drop_done.load(Ordering::SeqCst));

            let submitter = {
                let blocked_on_gate = Arc::clone(&blocked_on_gate);
                let drop_done = Arc::clone(&drop_done);
                let submit_entered = Arc::clone(&submit_entered);
                std::thread::spawn(move || {
                    ENTER_SUBMIT_GUARD_HOOK.with(|slot| {
                        slot.set(Some((
                            GuardHookStage::BlockedOnRetireGate,
                            Box::new(move || {
                                blocked_on_gate.store(true, Ordering::SeqCst);
                            }),
                        )));
                    });
                    let guard = enter_submit_guard();
                    let saw_drop_done = drop_done.load(Ordering::SeqCst);
                    submit_entered.store(true, Ordering::SeqCst);
                    assert!(
                        saw_drop_done,
                        "enter_submit_guard returned before idle drop completed"
                    );
                    assert_eq!(retire_gate_depth(), 0);
                    assert_eq!(guard.advance_started(), base + 1);
                })
            };

            let deadline = Instant::now() + Duration::from_secs(2);
            while !blocked_on_gate.load(Ordering::SeqCst)
                && !submit_entered.load(Ordering::SeqCst)
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for submitter to reach retire gate"
                );
                std::thread::yield_now();
            }
            for _ in 0..128 {
                std::thread::yield_now();
            }
            let saw_blocked = blocked_on_gate.load(Ordering::SeqCst);
            let entered_early = submit_entered.load(Ordering::SeqCst);
            let drop_finished_early = drop_done.load(Ordering::SeqCst);
            let mid_reg_count = registering_count();
            let mid_gate_depth = retire_gate_depth();

            release_drop.wait();
            retirer.join().unwrap();
            submitter.join().unwrap();

            assert!(saw_blocked, "submitter did not observe active retire gate");
            assert!(!entered_early, "submitter entered while retire gate was held");
            assert!(!drop_finished_early);
            assert_eq!(mid_reg_count, 0);
            assert_eq!(mid_gate_depth, 1);

            assert!(drop_done.load(Ordering::SeqCst));
            assert!(submit_entered.load(Ordering::SeqCst));
            assert_eq!(STARTED.load(Ordering::SeqCst), base + 1);
            assert_eq!(registering_count(), 0);
            assert_eq!(retire_gate_depth(), 0);

            FINISHED.store(base + 1, Ordering::SeqCst);
            bury(base + 1);
            assert_eq!(retired_waiting(), 0);
        }

        check_gate_blocks_submitter(320, retire);
        check_gate_blocks_submitter(330, |item| retire_release(128, item));
    }

    #[test]
    fn reentrant_idle_retire_inside_drop_does_not_deadlock() {
        struct Leaf {
            expected_depth: usize,
            dropped: Arc<AtomicBool>,
        }

        impl Drop for Leaf {
            fn drop(&mut self) {
                assert_eq!(retire_gate_depth(), self.expected_depth);
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        struct InnerRetiresLeaf {
            inner_dropped: Arc<AtomicBool>,
            leaf_dropped: Arc<AtomicBool>,
        }

        impl Drop for InnerRetiresLeaf {
            fn drop(&mut self) {
                assert_eq!(retire_gate_depth(), 2);
                retire(Leaf {
                    expected_depth: 3,
                    dropped: Arc::clone(&self.leaf_dropped),
                });
                assert!(self.leaf_dropped.load(Ordering::SeqCst));
                assert_eq!(retire_gate_depth(), 2);
                self.inner_dropped.store(true, Ordering::SeqCst);
            }
        }

        struct OuterRetiresInner {
            outer_dropped: Arc<AtomicBool>,
            inner_dropped: Arc<AtomicBool>,
            leaf_dropped: Arc<AtomicBool>,
            release_leaf_dropped: Arc<AtomicBool>,
        }

        impl Drop for OuterRetiresInner {
            fn drop(&mut self) {
                assert_eq!(retire_gate_depth(), 1);
                retire(InnerRetiresLeaf {
                    inner_dropped: Arc::clone(&self.inner_dropped),
                    leaf_dropped: Arc::clone(&self.leaf_dropped),
                });
                assert!(self.inner_dropped.load(Ordering::SeqCst));
                assert_eq!(retire_gate_depth(), 1);

                retire_release(
                    64,
                    Leaf {
                        expected_depth: 2,
                        dropped: Arc::clone(&self.release_leaf_dropped),
                    },
                );
                assert!(self.release_leaf_dropped.load(Ordering::SeqCst));
                assert_eq!(retire_gate_depth(), 1);
                self.outer_dropped.store(true, Ordering::SeqCst);
            }
        }

        let _state = StateGuard::enter(340, 340);
        let all_locked = Arc::new(Barrier::new(2));
        let release_all_locks = Arc::new(Barrier::new(2));
        let holder = {
            let all_locked = Arc::clone(&all_locked);
            let release_all_locks = Arc::clone(&release_all_locks);
            std::thread::spawn(move || {
                let win = SUBMIT_WINDOW.lock().unwrap();
                let retired = RETIRED.lock().unwrap();
                let release = RETIRED_RELEASE.lock().unwrap();
                all_locked.wait();
                release_all_locks.wait();
                drop((release, retired, win));
            })
        };
        all_locked.wait();

        let outer_dropped = Arc::new(AtomicBool::new(false));
        let inner_dropped = Arc::new(AtomicBool::new(false));
        let leaf_dropped = Arc::new(AtomicBool::new(false));
        let release_leaf_dropped = Arc::new(AtomicBool::new(false));

        retire(OuterRetiresInner {
            outer_dropped: Arc::clone(&outer_dropped),
            inner_dropped: Arc::clone(&inner_dropped),
            leaf_dropped: Arc::clone(&leaf_dropped),
            release_leaf_dropped: Arc::clone(&release_leaf_dropped),
        });

        assert!(outer_dropped.load(Ordering::SeqCst));
        assert!(inner_dropped.load(Ordering::SeqCst));
        assert!(leaf_dropped.load(Ordering::SeqCst));
        assert!(release_leaf_dropped.load(Ordering::SeqCst));
        assert_eq!(retire_gate_depth(), 0);
        assert_eq!(registering_count(), 0);
        assert_eq!(retired_waiting(), 0);

        release_all_locks.wait();
        holder.join().unwrap();

        // Panic inside an idle `Drop::drop` must still unwind `IdleRetireGateGuard`
        // so `retire_gate_depth` returns to 0 and subsequent submitters do not hang.
        struct PanicInDrop;
        impl Drop for PanicInDrop {
            fn drop(&mut self) {
                assert_eq!(retire_gate_depth(), 1);
                panic!("simulated panic in idle drop");
            }
        }
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            retire(PanicInDrop);
        }));
        assert!(unwound.is_err());
        assert_eq!(retire_gate_depth(), 0);

        let guard = enter_submit_guard();
        assert_eq!(guard.advance_started(), 341);
        FINISHED.store(341, Ordering::SeqCst);
        bury(341);
        assert_eq!(retire_gate_depth(), 0);
        assert_eq!(registering_count(), 0);
    }

    fn wait_for_cleared(flag: &AtomicBool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while flag.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    #[test]
    fn execute_own_texture_chain_and_sweep_cadence() {
        let shown_key = 0x1000usize;
        let empty_over: [usize; 0] = [];
        let single: Vec<usize> = std::iter::once(shown_key)
            .chain(empty_over.iter().copied())
            .collect();
        assert_eq!(single, vec![0x1000]);

        let multi_over = [0x2000usize, 0x3000usize];
        let chained: Vec<usize> = std::iter::once(shown_key)
            .chain(multi_over.iter().copied())
            .collect();
        assert_eq!(chained, vec![0x1000, 0x2000, 0x3000]);

        // Present-only or drained frames (`behind == false`) always sweep;
        // frames behind active flights sweep only after `SWEEP_SETTLE_MS`.
        assert!(should_sweep_before_submit(false, 100, 100));
        assert!(!should_sweep_before_submit(true, 100 + SWEEP_SETTLE_MS, 100));
        assert!(should_sweep_before_submit(true, 100 + SWEEP_SETTLE_MS + 1, 100));
    }

    #[test]
    fn sweep_guard_rejects_concurrent_reentry_and_unwinds_cleanly() {
        let flag = AtomicBool::new(false);
        {
            let first = try_enter_sweep(&flag);
            assert!(first.is_some());
            assert!(flag.load(Ordering::Acquire));
            // Concurrent second sweep skips non-blocking rather than stalling.
            assert!(try_enter_sweep(&flag).is_none());
        }
        assert!(!flag.load(Ordering::Acquire));

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = try_enter_sweep(&flag).expect("flag should be free");
            panic!("simulated panic in sweep");
        }));
        assert!(panicked.is_err());
        assert!(!flag.load(Ordering::Acquire));
        assert!(try_enter_sweep(&flag).is_some());
    }

    #[test]
    #[ignore = "manual release benchmark"]
    fn benchmark_submit_lock_narrowing() {
        use std::hint::black_box;
        use std::sync::{Barrier, Mutex};
        use std::time::{Duration, Instant};

        fn percentiles_us(samples: &mut [u64]) -> (f64, f64, f64) {
            samples.sort_unstable();
            let pick = |pct: usize| -> f64 {
                let idx = (samples.len() - 1) * pct / 100;
                samples[idx] as f64 / 1000.0
            };
            (pick(50), pick(95), pick(99))
        }

        const ROUNDS: usize = 120;
        let mut old_samples = Vec::with_capacity(ROUNDS);
        let mut new_samples = Vec::with_capacity(ROUNDS);
        let mut skipped_reentries = 0usize;

        // Baseline: sweep runs while holding `submitted.lock()`.
        for _ in 0..ROUNDS {
            let submitted = Arc::new(Mutex::new(0usize));
            let entered = Arc::new(Barrier::new(2));
            let sweeper = {
                let submitted = Arc::clone(&submitted);
                let entered = Arc::clone(&entered);
                std::thread::spawn(move || {
                    let _g = submitted.lock().unwrap();
                    entered.wait();
                    std::thread::sleep(Duration::from_micros(200));
                })
            };
            entered.wait();
            let t0 = Instant::now();
            let mut s = submitted.lock().unwrap();
            *s += 1;
            black_box(*s);
            drop(s);
            old_samples.push(t0.elapsed().as_nanos() as u64);
            sweeper.join().unwrap();
        }

        // Patched: sweep runs outside `submitted.lock()` behind `try_enter_sweep`.
        for _ in 0..ROUNDS {
            let submitted = Arc::new(Mutex::new(0usize));
            let sweeping = Arc::new(AtomicBool::new(false));
            let entered = Arc::new(Barrier::new(2));
            let done = Arc::new(Barrier::new(2));
            let sweeper = {
                let sweeping = Arc::clone(&sweeping);
                let entered = Arc::clone(&entered);
                let done = Arc::clone(&done);
                std::thread::spawn(move || {
                    let _guard = try_enter_sweep(&sweeping).expect("sweep flag free");
                    entered.wait();
                    std::thread::sleep(Duration::from_micros(200));
                    done.wait();
                })
            };
            entered.wait();
            if try_enter_sweep(&sweeping).is_none() {
                skipped_reentries += 1;
            }
            let t0 = Instant::now();
            let mut s = submitted.lock().unwrap();
            *s += 1;
            black_box(*s);
            drop(s);
            new_samples.push(t0.elapsed().as_nanos() as u64);
            done.wait();
            sweeper.join().unwrap();
        }

        let (op50, op95, op99) = percentiles_us(&mut old_samples);
        let (np50, np95, np99) = percentiles_us(&mut new_samples);
        println!(
            "synthetic_ab_submit_lock_narrowing ({ROUNDS} rounds, 200us simulated sweep): \
             old_hold_lock p50={op50:.2}us p95={op95:.2}us p99={op99:.2}us allocs=0 bytes=0 | \
             new_outside_lock p50={np50:.2}us p95={np95:.2}us p99={np99:.2}us allocs=0 bytes=0 skipped_reentries={skipped_reentries}"
        );
    }

    #[test]
    fn stamp_ready_retirements_drops_immediately_when_finished_already_caught_up() {
        let _state = StateGuard::enter(80, 80);
        let dropped_retired = Arc::new(AtomicBool::new(false));
        let dropped_release = Arc::new(AtomicBool::new(false));

        // Simulate `FINISHED` having already caught up to (and buried) `stamp`
        // before a preempted thread reaches `stamp_ready_retirements`.
        stamp_ready_retirements(
            80,
            vec![Retired(Box::new(FlagOnDrop(Arc::clone(&dropped_retired))))],
            vec![(0, 64, Box::new(FlagOnDrop(Arc::clone(&dropped_release))))],
        );

        assert!(dropped_retired.load(Ordering::SeqCst));
        assert!(dropped_release.load(Ordering::SeqCst));
        assert_eq!(retired_waiting(), 0);
    }
}

impl Host {
    /// Shows `shown`, a title texture's host copy, as frame `frame` (saved
    /// if captures are on), with the planes `over` laid over it in their
    /// order (`crate::planes`), at the selected output size or, without an
    /// override, the size of the largest plane. The title has handed them to the display, which
    /// on the host is the common layout (`crate::barriers`): the copy and
    /// the draws read them there, bracketed like any of the layer's own at
    /// a submission if they are not. `None` if nothing was shown; else, in
    /// diagnostics builds, whether the frame was black.
    pub(crate) fn present(
        &self,
        shown: &crate::resource::HostTexture,
        over: &[std::sync::Arc<crate::resource::HostTexture>],
        frame: u64,
    ) -> Option<bool> {
        let _zone = larp_tracy::zone!("present: copy and Present");
        let texture = &shown.texture;
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let Some(format) = swap_format(desc.Format) else {
            tracing::warn!(format = desc.Format.0, "present: a picture of this format cannot be presented");
            return None;
        };
        // The planes laid over the first, each with the format it is read
        // in: its own as the window has it.
        let over: Vec<(&crate::resource::HostTexture, DXGI_FORMAT, u32, u32)> = over
            .iter()
            .filter_map(|plane| {
                // SAFETY: a live resource.
                let of = unsafe { plane.texture.GetDesc() };
                let Some(viewed) = swap_format(of.Format) else {
                    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !ONCE.swap(true, Ordering::Relaxed) {
                        tracing::warn!(format = of.Format.0, "present: a plane of this format is not shown (said once)");
                    }
                    return None;
                };
                Some((&**plane, viewed, of.Width as u32, of.Height))
            })
            .collect();
        let own = (desc.Width as u32, desc.Height);
        let (width, height) = crate::output_mode::for_planes(own, over.iter().map(|p| (p.2, p.3)));
        if larp_core::NATIVE_OUTPUT.get() == Some(&own) {
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| println!("resolution     title presented a {}x{} primary plane", own.0, own.1));
        }
        // The first plane is copied where it has the picture's size and no
        // exposure adjustment is active; otherwise it is drawn through `planes`.
        let whole = own == (width, height)
            && !crate::planes::exposure_active()
            && crate::planes::aspect_viewport([width, height]).is_none();
        if !over.is_empty() {
            static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                tracing::debug!(
                    first = ?own,
                    over = ?over.iter().map(|plane| (plane.2, plane.3)).collect::<Vec<_>>(),
                    picture = ?(width, height),
                    frame,
                    "present: the title presents more than one plane; the later ones are blended over the first"
                );
            }
        }
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        // The window the swap chain was made for can be destroyed after it
        // (#1325: the title's first window went at frame 3 and another took
        // its place). Presents to a dead window show nothing, so the visible
        // one stayed white: make the swap chain again for the current window.
        if let Some(p) = presenter.as_ref()
            && !window_alive(p.hwnd)
        {
            tracing::warn!(
                hwnd = format_args!("{:p}", p.hwnd.0),
                frame,
                "swap chain: its window was destroyed; making it again for the title's current window"
            );
            // As before a resize: nothing of ours still holds a back buffer.
            settle_now(WHY_SYNC);
            crate::dlssfg::before_resize();
            crate::slfg::resizing();
            // Not the window shown in any more: until a swap chain is made
            // for another, the helpers that read it find none.
            SHOWN_IN.store(0, Ordering::Release);
            *presenter = None;
        }
        if presenter.is_none() {
            *presenter = match self.presenter(width, height, format) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, "swap chain: not made");
                    return None;
                }
            };
        }
        let p = presenter.as_mut()?;
        if (p.width, p.height, p.format) != (width, height, format) {
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            crate::dlssfg::before_resize();
            crate::slfg::resizing();
            // SAFETY: no back buffer is held; every submission was waited for.
            let resized = unsafe {
                p.swap_chain
                    .ResizeBuffers(buffers(), width, height, format, swap_chain_flags())
            };
            match resized {
                Ok(()) => {
                    (p.width, p.height, p.format) = (width, height, format);
                    OUTPUT_SIZE.store(
                        u64::from(width) << 32 | u64::from(height),
                        Ordering::Relaxed,
                    );
                    crate::hdr::apply_swap_chain(&p.swap_chain, format);
                    tracing::info!(
                        width,
                        height,
                        format = format.0,
                        frame,
                        "swap chain: buffers made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, "swap chain: not resized");
                    return None;
                }
            }
        }
        // Frame generation shows the frame itself, behind the frames it
        // generates before it, unless the frame is read back at once.
        let read_now = crate::capture::wanted(frame) || crate::capture::listed(frame);
        let laid: Vec<crate::dlssfg::Over> = over.iter().map(|plane| (plane.0, plane.1)).collect();
        // Streamline's frame generation (`crate::slfg`): the swap chain is
        // its own and generates at our present; larp's own stays out.
        let streamline = crate::slfg::live();
        if !streamline
            && crate::dlssfg::present(self, &p.swap_chain, shown, &laid, [own.0, own.1], [width, height], format, read_now)
        {
            p.meter.frame(p.hwnd);
            return Some(false);
        }
        // SAFETY: our swap chain, list and a live source texture.
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            // Sent ahead ([`late`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            let mut air = 0;
            let slot = if late() && !read_now {
                let finished = FINISHED.load(Ordering::Acquire);
                air = p.ahead.iter().filter(|(_, flown)| *flown > finished).count() as u64;
                p.ahead.iter().position(|(_, flown)| *flown <= finished).or_else(|| {
                    let list = self.new_list().ok()?;
                    list.close();
                    p.ahead.push((list, 0));
                    Some(p.ahead.len() - 1)
                })
            } else {
                None
            };
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            let list = &copy.list;
            // Its card time under its own name; it goes with the
            // submission made of it below (`crate::cardzones::layer`).
            crate::cardzones::layer(list, false, "layer: the present's copy");
            let reads = if whole { crate::barriers::ACCESS_COPY_SOURCE } else { crate::barriers::ACCESS_SHADER_RESOURCE };
            let (mut read, mut unread) = crate::barriers::bracket(shown, reads);
            for plane in &over {
                let (there, from) = crate::barriers::bracket(plane.0, crate::barriers::ACCESS_SHADER_RESOURCE);
                read.extend(there);
                unread.extend(from);
            }
            crate::barriers::record_textures(list, &read);
            // The picture: the first plane, then the others over it. With
            // planes drawn, a saved frame is read from the picture.
            let drawn = !whole || !over.is_empty();
            let mut state = D3D12_RESOURCE_STATE_PRESENT;
            let to = |state: &mut D3D12_RESOURCE_STATES, next: D3D12_RESOURCE_STATES| {
                list.ResourceBarrier(&[transition(&back, *state, next)]);
                *state = next;
            };
            if whole {
                to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                list.CopyResource(&back, texture);
            }
            if drawn {
                to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                if !whole {
                    crate::planes::record(self, list, &back, [width, height], format, texture, format, false);
                }
                for plane in &over {
                    crate::planes::record(self, list, &back, [width, height], format, &plane.0.texture, plane.1, true);
                }
            }
            let capture = crate::capture::wanted(frame)
                .then(|| {
                    if drawn {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_SOURCE);
                        crate::capture::read_back(&self.device, list, &back)
                    } else {
                        crate::capture::read_back(&self.device, list, texture)
                    }
                })
                .flatten();
            let overlay_shown = crate::overlay::shown();
            let (to_overlay, to_present) = present_back_end_transitions(state, overlay_shown);
            if let Some((before, after)) = to_overlay {
                debug_assert_eq!(before, state);
                list.ResourceBarrier(&[transition(&back, before, after)]);
            }
            // The layer's panel over the frame, if one shows.
            let overlay =
                if overlay_shown { crate::overlay::record(self, list, &back, format, width, height) } else { None };
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() { None } else { crate::capture::probe(&self.device, list, texture) };
            // Diagnostics: rows for the pass recorder's flash detector.
            #[cfg(feature = "diagnostics")]
            let rows = crate::passrec::rows(list, texture, frame);
            crate::barriers::record_textures(list, &unread);
            if let Some((before, after)) = to_present {
                list.ResourceBarrier(&[transition(&back, before, after)]);
            }
            crate::cardzones::layer_close(list);
            copy.close();
            let flown = match slot {
                Some(i) => {
                    let textures = std::iter::once(std::ptr::from_ref(shown) as usize)
                        .chain(over.iter().map(|plane| std::ptr::from_ref(plane.0) as usize));
                    let flown = self.execute_own(copy, textures);
                    p.ahead[i].1 = flown;
                    flown
                }
                None => {
                    self.execute(&[copy]);
                    0
                }
            };
            #[cfg(feature = "diagnostics")]
            crate::passrec::rows_sent(rows, flown);
            if let Some(panel) = overlay {
                // Until the list that copies from it has run.
                retire(panel);
            }
            if let Some((buffer, footprint)) = capture {
                crate::capture::save_read_back(frame, &buffer, &footprint);
            }
            {
                let _zone = larp_tracy::zone!("swap chain Present");
                let called = std::time::Instant::now();
                if streamline {
                    crate::slfg::before_present(crate::reflex::presenting(), [width, height]);
                }
                presented(p.swap_chain.Present(0, present_flags()));
                if streamline {
                    crate::slfg::after_present();
                }
                if flown != 0 {
                    present_ahead(flown, air, called.elapsed());
                }
            }
            p.meter.frame(p.hwnd);
            #[cfg(feature = "diagnostics")]
            return Some(probe.is_some_and(|b| crate::capture::black(&b)));
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Presenter> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        self.log_video_memory("right before the swap chain is made");
        // SAFETY: plain object creation for our window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            // Presents that the screen's refresh does not hold, where the
            // system has them ([`TEARING`]).
            let mut tearing = windows::core::BOOL(0);
            let asked = factory.cast::<IDXGIFactory5>().and_then(|f| {
                f.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    std::ptr::from_mut(&mut tearing).cast(),
                    std::mem::size_of::<windows::core::BOOL>() as u32,
                )
            });
            let no_tearing = std::env::var("LARP_NO_TEARING")
                .ok()
                .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"));
            // Also disable ALLOW_TEARING automatically if swap chain exceeds monitor resolution
            // (e.g., 3840x2160 on a 2560x1440@240Hz DSC display) to prevent No Signal on Alt+Enter.
            let oversized = {
                use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
                #[link(name = "user32")]
                unsafe extern "system" {
                    fn SetThreadDpiAwarenessContext(context: isize) -> isize;
                }
                /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
                const PER_MONITOR: isize = -4;
                // The monitor in its own pixels, as the swap chain's are, whatever
                // the process declared of itself (one that declared nothing is told
                // a monitor scaled by its DPI).
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let was = SetThreadDpiAwarenessContext(PER_MONITOR);
                let known = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool();
                if was != 0 {
                    SetThreadDpiAwarenessContext(was);
                }
                if known {
                    let mw = (mi.rcMonitor.right - mi.rcMonitor.left).max(0) as u32;
                    let mh = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(0) as u32;
                    tracing::info!(
                        "swap chain {width}x{height} on a {mw}x{mh} monitor{}",
                        if width > mw || height > mh {
                            " (larger than the monitor: scaled down to show)"
                        } else {
                            ""
                        }
                    );
                    width > mw || height > mh
                } else {
                    false
                }
            };
            OVERSIZED_SWAPCHAIN.store(oversized, Ordering::Relaxed);
            PRESENT_WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
            OUTPUT_SIZE.store(
                u64::from(width) << 32 | u64::from(height),
                Ordering::Relaxed,
            );
            TEARING.store(
                !no_tearing && !oversized && asked.is_ok() && tearing.as_bool(),
                Ordering::Relaxed,
            );
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: buffers(),
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: swap_chain_flags().0 as u32,
                ..Default::default()
            };
            // With Streamline's frame generation: through its factory proxy
            // and on its queue proxy, so the swap chain is its proxy.
            let proxied = crate::slfg::swap_chain_factory(&factory).map(|(proxy, queue)| {
                proxy.CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None).and_then(|s| s.cast::<IDXGISwapChain3>())
            });
            let swap_chain = match proxied {
                Some(Ok(swap_chain)) => {
                    crate::slfg::swap_chain_made(true, None);
                    swap_chain
                }
                Some(Err(e)) => {
                    crate::slfg::swap_chain_made(false, Some(&e));
                    factory
                        .CreateSwapChainForHwnd(&self.queues[crate::queues::GRAPHICS], hwnd, &desc, None, None)?
                        .cast::<IDXGISwapChain3>()?
                }
                None => factory
                    .CreateSwapChainForHwnd(&self.queues[crate::queues::GRAPHICS], hwnd, &desc, None, None)?
                    .cast::<IDXGISwapChain3>()?,
            };
            crate::hdr::apply_swap_chain(&swap_chain, format);
            // DXGI's own Alt+Enter puts the swap chain into its full-screen
            // state, where a flip-model swap chain presents nothing until
            // its buffers are made again for the screen; ours follow the
            // title's picture. The layer takes the key itself
            // ([`alt_enter`]). On the factory the swap chain names as its
            // parent, which is the one whose association counts.
            let associated = swap_chain
                .GetParent::<IDXGIFactory1>()
                .and_then(|parent| parent.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER));
            if let Err(e) = associated {
                tracing::warn!(error = %e, "window: DXGI still handles Alt+Enter (its full-screen state shows nothing)");
            }
            SHOWN_IN.store(hwnd.0 as usize, Ordering::Release);
            // Apply startup display mode (`LARP_DISPLAY_MODE=borderless|fullscreen|windowed`)
            // asynchronously via PostMessageW to the window thread so we never deadlock the
            // Win32 message loop from the render thread (Issue #31 & Wine PR #23).
            let display_mode = std::env::var("LARP_DISPLAY_MODE")
                .or_else(|_| std::env::var("DARNER_DISPLAY_MODE"))
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            match display_mode.as_str() {
                "borderless" | "borderless-fullscreen" | "borderless_fullscreen" | "fullscreen" | "exclusive" => {
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(hwnd),
                        WM_APP_BORDERLESS,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                    tracing::info!(
                        mode = %display_mode,
                        "display mode: borderless fullscreen queued on window thread"
                    );
                }
                _ => {}
            }
            let copy = self.new_list()?;
            copy.close();
            tracing::info!(
                width,
                height,
                format = format.0,
                tearing = TEARING.load(Ordering::Relaxed),
                "swap chain: presenting to a window"
            );
            self.log_video_memory("right after the swap chain is made");
            Ok(Presenter {
                swap_chain,
                width,
                height,
                format,
                copy,
                ahead: Vec::new(),
                hwnd,
                meter: Meter::new(),
            })
        }
    }
}

/// A visible top-level window of this process: the one the title made, if
/// it made one.
/// Whether `hwnd` still names a window (`IsWindow`).
fn window_alive(hwnd: HWND) -> bool {
    // SAFETY: `IsWindow` takes any handle and only asks whether it is a window.
    unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                *(found.0 as *mut Option<HWND>) = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only writes `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// The window the swap chain shows the picture in; 0 before there is one.
static SHOWN_IN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Client-area dimensions (`[width, height]`) of the window the swap chain presents into.
pub(crate) fn shown_client_size() -> Option<[u32; 2]> {
    let hwnd = HWND(SHOWN_IN.load(Ordering::Acquire) as *mut _);
    if hwnd.0.is_null() {
        return None;
    }
    let mut rc = RECT::default();
    // SAFETY: plain client-rect query on the presentation window.
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() {
        return None;
    }
    let w = (rc.right - rc.left).max(0) as u32;
    let h = (rc.bottom - rc.top).max(0) as u32;
    (w > 0 && h > 0).then_some([w, h])
}

/// The DPI of the monitor the picture's window is on, and the height of the
/// window's client area in that monitor's pixels: for the size of what the
/// layer draws over the picture (`crate::overlay`). Asked as a thread that
/// knows each monitor's DPI, whatever the process declared of itself (one
/// that declared nothing is told 96 and a client area scaled to match).
pub(crate) fn shown_dpi() -> Option<(u32, u32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetThreadDpiAwarenessContext(context: isize) -> isize;
    }
    #[link(name = "shcore")]
    unsafe extern "system" {
        fn GetDpiForMonitor(monitor: *mut std::ffi::c_void, kind: u32, x: *mut u32, y: *mut u32) -> i32;
    }
    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
    const PER_MONITOR: isize = -4;
    /// `MDT_EFFECTIVE_DPI`.
    const EFFECTIVE: u32 = 0;
    let hwnd = HWND(SHOWN_IN.load(Ordering::Acquire) as *mut _);
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: plain queries of a window of this process; the thread's
    // context is put back as it was.
    unsafe {
        let was = SetThreadDpiAwarenessContext(PER_MONITOR);
        let (mut x, mut y) = (0u32, 0u32);
        let asked = GetDpiForMonitor(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0, EFFECTIVE, &mut x, &mut y);
        let mut client = RECT::default();
        let sized = GetClientRect(hwnd, &mut client);
        if was != 0 {
            SetThreadDpiAwarenessContext(was);
        }
        (asked >= 0 && y > 0 && sized.is_ok() && client.bottom > client.top).then(|| (y, (client.bottom - client.top) as u32))
    }
}

/// The result of a swap chain's Present: one other than plain success is
/// said once for each result, since a swap chain that shows nothing says
/// why only there.
pub(crate) fn presented(result: windows::core::HRESULT) {
    crate::overlay::perf::presented();
    if result.0 == 0 {
        return;
    }
    static SAID: Mutex<Vec<i32>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.contains(&result.0) {
        said.push(result.0);
        tracing::warn!(
            result = format_args!("{:#010x}", result.0 as u32),
            message = %result.message(),
            "swap chain: Present did not plainly succeed (said once per result)"
        );
    }
}

/// What a list notes as its last use of a texture for every use that
/// reads it ([`use_class`]): by shaders through a view (both shader read
/// states), by a depth view that writes no plane (the depth read state),
/// as a copy's or resolve's source. One for every read: a depth texture
/// one draw tests and another's shaders read is used the same way by
/// both.
pub(crate) const TEXTURE_READ: u32 = 0x20 | 0x40 | 0x80;

/// A use that needs legacy state `state` as a list notes it
/// (`HostList::uses`): the state for one that writes the texture,
/// [`TEXTURE_READ`] for one that reads it.
pub(crate) fn use_class(state: u32) -> u32 {
    if state & WRITE_STATES != 0 { state } else { TEXTURE_READ }
}

/// `state` without the bits a host texture's flags `flags` forbid: the
/// console lets the title name states its own resources allow (unordered
/// access on a depth target, whose host copy cannot have both).
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    // (flag, set or clear forbids, state bits): render target, unordered
    // access, depth, denied shader resource.
    const FORBIDDEN: [(u32, bool, u32); 4] = [
        (0x1, false, 0x4),
        (0x4, false, 0x8),
        (0x2, false, 0x10 | 0x20),
        (0x8, true, 0x40 | 0x80),
    ];
    FORBIDDEN
        .iter()
        .filter(|&&(flag, deny, _)| (flags & flag != 0) == deny)
        .fold(state, |s, &(_, _, bits)| s & !bits)
}

impl Host {
    /// The card's memory as the system accounts it to this process, in
    /// bytes: the budget and the use of the card's own memory, then of the
    /// PC's memory shared with the card (where the system moves what does
    /// not fit on the card).
    pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        // The card's budget moved by 256 MB or more since the last look:
        // said at once, with what was in use at the last look, so the log
        // has the moment. (It fell from 11,242 MB to some 10,300 MB with
        // the first world frame in seven runs, and the memory line,
        // seconds later, was the first to show it. We reserve nothing
        // and make the swap chain once, at the start.)
        static LAST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
        let now = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
        let last = [0, 1, 2].map(|i| LAST[i].swap(now[i], Ordering::Relaxed));
        if last[0] != 0 && last[0].abs_diff(own.Budget) >= (256u64 << 20) {
            tracing::debug!(
                "card memory: the system changed its budget from {} MB to {} MB (frame {}); at the last look {} MB of \
                 the card's and {} MB of the PC's shared memory were in use",
                last[0] >> 20,
                own.Budget >> 20,
                crate::frame::current(),
                last[1] >> 20,
                last[2] >> 20
            );
            self.log_video_memory("right after that change");
        }
        Some([own.Budget, own.CurrentUsage, shared.Budget, shared.CurrentUsage])
    }

    /// The host adapter's dedicated video memory in bytes (its physical
    /// size), or 0 where it cannot be asked. Unlike [`Self::video_memory`]'s
    /// budget this does not move with other processes or `--card-budget`.
    pub(crate) fn adapter_memory(&self) -> u64 {
        self.adapter
            .as_ref()
            .and_then(|a| unsafe { a.GetDesc1() }.ok())
            .map_or(0, |d| d.DedicatedVideoMemory as u64)
    }

    /// Whether the host GPU adapter is an AMD GPU (`VendorId == 0x1002`).
    pub(crate) fn is_amd(&self) -> bool {
        self.adapter
            .as_ref()
            .and_then(|a| unsafe { a.GetDesc1() }.ok())
            .is_some_and(|d| d.VendorId == 0x1002)
    }

    /// Whether the host GPU adapter is a discrete NVIDIA GPU (`VendorId == 0x10de`).
    pub(crate) fn is_discrete_nvidia(&self) -> bool {
        self.adapter
            .as_ref()
            .and_then(|a| unsafe { a.GetDesc1() }.ok())
            .is_some_and(|d| d.VendorId == 0x10de && d.DedicatedVideoMemory > 0)
    }

    /// Whether the active adapter is a native Windows NVIDIA Blackwell GPU
    /// (used to scope `#249`'s `ptxas` OOM workaround away from Ada/Ampere `#1201`).
    pub(crate) fn is_nvidia_blackwell(&self) -> bool {
        static BLACKWELL: OnceLock<bool> = OnceLock::new();
        *BLACKWELL.get_or_init(|| {
            if on_wine() {
                return false;
            }
            let Some(adapter) = self.adapter.as_ref() else {
                return false;
            };
            // SAFETY: plain DXGI descriptor query on live adapter.
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                return false;
            };
            if desc.VendorId != 0x10de {
                return false;
            }
            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..len]);
            is_nvidia_blackwell_description(&name)
        })
    }

    /// Converts the UMD version returned by DXGI to NVIDIA's public driver version.
    fn nvidia_driver_version_from_umd(umd: u64) -> u32 {
        let build = ((umd >> 16) & 0xffff) as u32;
        let revision = (umd & 0xffff) as u32;
        (build % 10) * 10_000 + revision
    }

    /// NVIDIA display driver version (e.g. `61664` for `616.64`) on native
    /// Windows (`VendorId == 0x10de` and `!on_wine()`), via `IDXGIAdapter::CheckInterfaceSupport`.
    pub(crate) fn nvidia_driver_version(&self) -> Option<u32> {
        static VERSION: OnceLock<Option<u32>> = OnceLock::new();
        *VERSION.get_or_init(|| {
            if on_wine() {
                return None;
            }
            let adapter = self.adapter.as_ref()?;
            // SAFETY: plain DXGI descriptor query on live adapter.
            let desc = unsafe { adapter.GetDesc1() }.ok()?;
            if desc.VendorId != 0x10de {
                return None;
            }
            // SAFETY: queries the UMD version for IDXGIDevice on this adapter.
            let umd = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.ok()? as u64;
            Some(Self::nvidia_driver_version_from_umd(umd))
        })
    }

    /// Both of the system's memory groups for this process, in bytes: for
    /// the card's own memory and then for the PC's memory shared with the
    /// card, the budget, the use, what could still be reserved and what
    /// is reserved (the layer reserves none).
    pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        let all = |m: &DXGI_QUERY_VIDEO_MEMORY_INFO| {
            [m.Budget, m.CurrentUsage, m.AvailableForReservation, m.CurrentReservation]
        };
        Some([all(&own), all(&shared)])
    }

    /// Logs [`Self::video_memory_groups`], with `when` it is said.
    pub(crate) fn log_video_memory(&self, when: &str) {
        let Some([own, shared]) = self.video_memory_groups() else {
            return;
        };
        tracing::debug!(
            "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be \
             reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be \
             reserved, {} MB reserved",
            when,
            own[0] >> 20,
            own[1] >> 20,
            own[2] >> 20,
            own[3] >> 20,
            shared[0] >> 20,
            shared[1] >> 20,
            shared[2] >> 20,
            shared[3] >> 20
        );
    }

    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    /// [`Host::shared_buffer`] for a taker that writes every byte it later
    /// reads: a piece of a heap of ours (`crate::heaps`), not zeroed; a
    /// committed one where none can be placed.
    #[track_caller]
    pub(crate) fn shared_scratch(&self, pool: Pool, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        if let Some(buffer) = crate::heaps::buffer(
            &self.device,
            crate::heaps::Kind::Shared,
            pool,
            size,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ) {
            let mut data = std::ptr::null_mut();
            // SAFETY: a live buffer in memory the CPU maps, mapped whole.
            if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_ok() {
                return Some((buffer, data.cast()));
            }
        }
        self.shared_buffer(pool, size)
    }

    /// A buffer in system memory the CPU maps and shaders read and write,
    /// counted in `pool` (`crate::hostmem`); committed, so zeroed.
    #[track_caller]
    pub(crate) fn shared_buffer(&self, pool: Pool, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        crate::made::at("shared buffer", size);
        MADE[2].fetch_add(1, Ordering::Relaxed);
        MADE[3].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        match made {
            Ok(()) => Some((
                buffer.inspect(|b| {
                    crate::hostmem::committed(pool, &heap, b);
                    crate::residency::set_resource(&self.device, b, crate::residency::Priority::Low);
                    note_buffer("shared", b, size);
                })?,
                data.cast(),
            )),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no shared buffer");
                None
            }
        }
    }

    /// A buffer in the card's memory that the CPU maps (write-combined, over
    /// the bus: the CPU should write it and not read it) and shaders read,
    /// if the host has such heaps (`GPUUploadHeapSupported`; a large BAR).
    /// Starts in the common state. Counted in `pool` (`crate::hostmem`).
    pub(crate) fn card_mapped_buffer(&self, pool: Pool, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        self.card_mapped_buffer_as(pool, size, false)
    }

    /// [`Host::card_mapped_buffer`], with `uav` one shaders may also write
    /// (unordered access). Uses `D3D12_HEAP_TYPE_GPU_UPLOAD` when advertised,
    /// or opt-in NVAPI CPU-visible VRAM (`nvapi_cvv = on` / `LARP_CVV=1`) on
    /// discrete NVIDIA cards whose BAR1 exceeds 256 MiB (e.g. RTX 20 Turing
    /// with expanded BAR1 or Windows 10 / pre-24H2 RTX 30/40/50 with ReBAR).
    pub(crate) fn card_mapped_buffer_as(
        &self,
        pool: Pool,
        size: u64,
        uav: bool,
    ) -> Option<(ID3D12Resource, *mut u8)> {
        #[derive(Clone, Copy)]
        enum Kind {
            GpuUpload,
            Cvv,
        }
        static KIND: OnceLock<Option<Kind>> = OnceLock::new();
        let kind = (*KIND.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
            // SAFETY: a plain query into a struct of its size.
            let asked = unsafe {
                self.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS16,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
            };
            if asked.is_ok() && options.GPUUploadHeapSupported.as_bool() {
                tracing::info!(supported = true, way = "GPU_UPLOAD", "card memory the CPU maps");
                crate::nvapi::note_status("D3D12 GPU_UPLOAD already active (CVV not needed)");
                Some(Kind::GpuUpload)
            } else if self.is_discrete_nvidia()
                && let Some(total) = crate::nvapi::cpu_visible_vidmem(&self.device)
            {
                if crate::nvapi::has_expanded_bar(total) {
                    let mib = total >> 20;
                    tracing::info!(
                        supported = true,
                        way = "NVAPI CVV",
                        cvv_mib = mib,
                        "card memory the CPU maps"
                    );
                    crate::nvapi::note_status(format!("active: NVAPI CVV ({mib} MiB BAR1)"));
                    Some(Kind::Cvv)
                } else {
                    let mib = total >> 20;
                    tracing::info!(
                        supported = false,
                        cvv_mib = mib,
                        "card memory the CPU maps (NVAPI CVV is not larger than 256 MiB)"
                    );
                    crate::nvapi::note_status(format!("inactive: BAR1 only {mib} MiB (needs > 256 MiB)"));
                    None
                }
            } else {
                tracing::info!(supported = false, "card memory the CPU maps");
                crate::nvapi::note_status("off or unavailable");
                None
            }
        }))?;
        let reported_heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
            ..Default::default()
        };
        // Keep `placed_heap` declared before `buffer` so on any error path `buffer` drops first.
        let mut placed_heap: Option<ID3D12Heap> = None;
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            let created = match kind {
                Kind::GpuUpload => self.device.CreateCommittedResource(
                    &reported_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                ),
                Kind::Cvv => {
                    let heap = crate::nvapi::create_cpu_visible_heap(&self.device, size);
                    match heap {
                        Ok(heap) => {
                            let r = self.device.CreatePlacedResource(
                                &heap,
                                0,
                                &desc,
                                D3D12_RESOURCE_STATE_COMMON,
                                None,
                                &mut buffer,
                            );
                            placed_heap = Some(heap);
                            r
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            created.and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                if let Some(heap) = &placed_heap {
                    // Keep the NVAPI CVV heap alive at least as long as its placed buffer.
                    const CVV_HEAP_KEY: windows::core::GUID =
                        windows::core::GUID::from_u128(0x4f78_1c83_9b0a_4d62_a3f1_28e9_6c0d_5a11);
                    b.SetPrivateDataInterface(&CVV_HEAP_KEY, heap)?;
                }
                b.Map(0, None, Some(&mut data))
            })
        };
        match made {
            Ok(()) => Some((
                buffer.inspect(|b| {
                    crate::hostmem::committed(pool, &reported_heap, b);
                    if let Some(heap) = &placed_heap {
                        crate::residency::set_heap(&self.device, heap, crate::residency::Priority::Elevated);
                    } else {
                        crate::residency::set_resource(&self.device, b, crate::residency::Priority::Elevated);
                    }
                    note_buffer("mapped in the card's memory", b, size);
                })?,
                data.cast(),
            )),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no buffer in the card's memory that the CPU maps");
                None
            }
        }
    }

    /// A device-local buffer shaders may write (unordered access) and indirect
    /// execution may read, starting in the common state, counted in `pool`
    /// (`crate::hostmem`).
    #[track_caller]
    pub(crate) fn uav_buffer(&self, pool: Pool, size: u64) -> Option<ID3D12Resource> {
        crate::made::at("card buffer", size);
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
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
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        match made {
            Ok(()) => buffer.inspect(|b| {
                crate::hostmem::committed(pool, &heap, b);
                crate::residency::set_resource(&self.device, b, crate::residency::Priority::Elevated);
                note_buffer("unordered access", b, size);
            }),
            Err(e) => {
                tracing::warn!(error = %e, size, "host buffers: no unordered-access buffer");
                None
            }
        }
    }

    #[track_caller]
    pub(crate) fn buffer_heap(&self, pool: Pool, bytes: u64) -> Option<ID3D12Heap> {
        crate::made::at("card heap", bytes);
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(bytes, Ordering::Relaxed);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: bytes.max(1),
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        let made = unsafe { self.device.CreateHeap(&desc, &mut heap) };
        match made.as_ref().ok().and(heap) {
            Some(heap) => {
                crate::hostmem::heap(pool, &heap);
                crate::residency::set_heap(&self.device, &heap, crate::residency::Priority::Elevated);
                Some(heap)
            }
            None => {
                tracing::warn!(error = ?made.err(), bytes, "host buffers: no heap in the card's memory for buffers");
                None
            }
        }
    }

    /// Title memory synchronized with enhanced barriers. Creating the buffer
    /// with an initial layout keeps copies and shader accesses in the same
    /// barrier model, including when a copy destination becomes a source in
    /// one ExecuteCommandLists scope.
    pub(crate) fn owned_title_buffer(
        &self,
        size: u64,
        placement: Option<(&ID3D12Heap, u64)>,
    ) -> Option<ID3D12Resource> {
        if crate::barriers::legacy::enabled() {
            return match placement {
                Some((heap, offset)) => self.uav_buffer_from(heap, offset, size),
                None => self.uav_buffer(Pool::Copies, size),
            };
        }
        let device = self.device.cast::<ID3D12Device10>().ok()?;
        let desc = D3D12_RESOURCE_DESC1 {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: a plain buffer, with a live heap for a placed allocation.
        let made = unsafe {
            if let Some((heap, offset)) = placement {
                device.CreatePlacedResource2(heap, offset, &desc, D3D12_BARRIER_LAYOUT_UNDEFINED, None, None, &mut buffer)
            } else {
                crate::made::at("card buffer", size);
                MADE[4].fetch_add(1, Ordering::Relaxed);
                MADE[5].fetch_add(size, Ordering::Relaxed);
                let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
                device.CreateCommittedResource3(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_BARRIER_LAYOUT_UNDEFINED,
                    None,
                    None,
                    None,
                    &mut buffer,
                ).map(|()| {
                    if let Some(buffer) = &buffer {
                        crate::hostmem::committed(Pool::Copies, &heap, buffer);
                        crate::residency::set_resource(&self.device, buffer, crate::residency::Priority::Elevated);
                        note_buffer("unordered access", buffer, size);
                    }
                })
            }
        };
        match made {
            Ok(()) => buffer,
            Err(error) => {
                tracing::warn!(%error, size, placed = placement.is_some(), "host buffers: no GPU-owned title buffer");
                None
            }
        }
    }

    /// A buffer as [`Host::uav_buffer`]'s of `size` bytes (a multiple of
    /// 64 KiB) placed at byte `lead` (a multiple of 64 KiB) of a heap of its
    /// own in the card's memory, `lead + size` bytes, running to its end,
    /// with the heap: the buffer's bytes are the heap's, so a further buffer
    /// placed in the heap shows the same bytes from another first byte
    /// ([`Host::uav_buffer_from`]), also one from below the buffer's.
    /// Zeroed, as a committed buffer is: the heap is new and made zeroed.
    /// The heap is counted in `pool` (`crate::hostmem`).
    #[track_caller]
    pub(crate) fn uav_buffer_in_heap(&self, pool: Pool, size: u64, lead: u64) -> Option<(ID3D12Resource, ID3D12Heap)> {
        crate::made::at("card buffer", size);
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: lead.saturating_add(size).max(1),
            Properties: D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        let made = unsafe { self.device.CreateHeap(&desc, &mut heap) };
        let heap = match made.ok().and(heap) {
            Some(heap) => heap,
            None => {
                tracing::warn!(size, "host buffers: no heap in the card's memory for an unordered-access buffer");
                return None;
            }
        };
        crate::hostmem::heap(pool, &heap);
        crate::residency::set_heap(&self.device, &heap, crate::residency::Priority::Elevated);
        let buffer = self.uav_buffer_from(&heap, lead, size)?;
        note_buffer("unordered access, over a heap of its own", &buffer, size);
        Some((buffer, heap))
    }

    /// A buffer as [`Host::uav_buffer`]'s of `size` bytes placed at byte
    /// `from` (a multiple of 64 KiB) of `heap`, a heap of
    /// [`Host::uav_buffer_in_heap`]'s: it takes no memory of its own and
    /// shows the heap's bytes from `from` on.
    pub(crate) fn uav_buffer_from(&self, heap: &ID3D12Heap, from: u64, size: u64) -> Option<ID3D12Resource> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation in a live heap.
        let made =
            unsafe { self.device.CreatePlacedResource(heap, from, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) };
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, from, size, "host buffers: no unordered-access buffer placed in its heap");
                None
            }
        }
    }
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (with
/// `LARP_D3D12_DRED`).
fn last_notes(runs: &[&HostList]) -> String {
    let mut text = String::new();
    for (i, r) in runs.iter().enumerate() {
        let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
        for (n, _) in notes.iter().rev().take(6).rev() {
            text.push_str(&format!("; list {i} of {}, of its {}: {n}", runs.len(), notes.len()));
        }
    }
    text
}

/// The address a device-removed page fault really was at, when the
/// runtime reports it cut to 48 bits: bit 47 set and nothing above it.
/// Intel's runtime gives `0xb80210040000` for an allocation it lists at
/// `0xffffb80210040000` (#2246). No host hands out GPU addresses past
/// 128 TiB without the sign-extended top bits, so such a value is always the
/// cut form; anything else is the address as it is (`None`).
fn sign_extended_fault(va: u64) -> Option<u64> {
    (va >> 47 == 1).then_some(va | 0xffff_0000_0000_0000)
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads.
fn pair_dred_markers(
    history: &[D3D12_AUTO_BREADCRUMB_OP], notes: &[Note], fault_va: Option<u64>,
) -> Result<Vec<(u32, String)>, usize> {
    let count = history.iter().filter(|&&op| op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER).count();
    if count != notes.len() {
        return Err(count);
    }
    Ok(history.iter().enumerate()
        .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
        .zip(notes.iter())
        .map(|((at, _), (note, range))| {
            let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
            (at as u32, format!("{note}{}", place.unwrap_or_default()))
        }).collect())
}

#[test]
fn dred_markers_never_attribute_a_truncated_history_to_another_shader() {
    let history = [
        D3D12_AUTO_BREADCRUMB_OP_SETMARKER,
        D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT,
        D3D12_AUTO_BREADCRUMB_OP_SETMARKER,
        D3D12_AUTO_BREADCRUMB_OP_DISPATCH,
    ];
    let notes = [("indirect A".into(), None), ("dispatch B".into(), None)];
    assert_eq!(pair_dred_markers(&history, &notes, None).unwrap(),
        vec![(0, "indirect A".into()), (2, "dispatch B".into())]);
    assert_eq!(pair_dred_markers(&history, &notes[..1], None), Err(2));
    assert!(in_flight(&history, &pair_dred_markers(&history, &notes, None).unwrap(), 1)
        .contains("indirect A"));
}

fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU), by kind, and what the markers just
/// before them say (`HostList::note_op`, `HostList::note_program`: with
/// device-removed data on).
fn in_flight(history: &[D3D12_AUTO_BREADCRUMB_OP], markers: &[(u32, String)], done: usize) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER;
    let from = history[..done].iter().rposition(barrier).map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    let mut shown = 0;
    // From just before the command the GPU had not finished: the first
    // twelve after the barrier named draws long done when a list of 79
    // mesh draws stopped at its 45th.
    for i in from.max(done.saturating_sub(4))..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// A window of the given client size, owned by its own message thread.
fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("larp-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

/// Callback installed by the runtime (`larp-hle`) to observe and optionally
/// consume Win32 messages delivered to the host presenter window.
pub type WindowMessageHandler = fn(*mut std::ffi::c_void, u32, usize, isize) -> bool;

static ON_PRESENTER_MESSAGE: std::sync::atomic::AtomicPtr<()> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

#[inline]
fn decode_presenter_message_handler(raw: *mut ()) -> Option<WindowMessageHandler> {
    if raw.is_null() {
        None
    } else {
        // SAFETY: `ON_PRESENTER_MESSAGE` only stores null or a valid
        // `WindowMessageHandler` function pointer cast to `*mut ()`.
        Some(unsafe { std::mem::transmute::<*mut (), WindowMessageHandler>(raw) })
    }
}

/// Atomically installs (or clears) the presenter window message handler,
/// returning any previously installed handler.
pub fn on_presenter_message(
    handler: Option<WindowMessageHandler>,
) -> Option<WindowMessageHandler> {
    let next = handler.map_or(std::ptr::null_mut(), |f| f as *mut ());
    decode_presenter_message_handler(ON_PRESENTER_MESSAGE.swap(next, Ordering::AcqRel))
}

/// Dispatches a presenter window message to the registered [`WindowMessageHandler`],
/// returning `true` when the handler consumed the message.
pub fn dispatch_presenter_message(
    hwnd: *mut std::ffi::c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> bool {
    decode_presenter_message_handler(ON_PRESENTER_MESSAGE.load(Ordering::Acquire))
        .is_some_and(|handler| handler(hwnd, message, wparam, lparam))
}

fn handle_presenter_window_proc(
    hwnd: *mut std::ffi::c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> bool {
    // Suppress keyboard menu activation (Alt / F10) so Windows never stalls
    // the presenter window thread in a modal menu loop (mirroring `lifecycle.rs`).
    if message == WM_SYSCOMMAND && (wparam & 0xFFF0) == SC_KEYMENU as usize {
        return true;
    }
    if alt_enter(hwnd, message, wparam, lparam) {
        return true;
    }
    dispatch_presenter_message(hwnd, message, wparam, lparam)
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if handle_presenter_window_proc(hwnd.0, message, wparam.0, lparam.0) {
        return LRESULT(0);
    }
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// For the procedure of a window (the title's, through `larp-hle`, or
/// ours), before anything else sees `message`: true if it is Alt+Enter in
/// the window the picture is shown in, which then goes no further. The key
/// switches that window between how it was and a borderless window over
/// its monitor ([`switch_borderless`]). The swap chain is not touched: its
/// buffers keep the title's size and stretch to the window, as they do to
/// a window of any size, so neither the copy into them nor frame
/// generation (made for the picture's size) is told anything.
/// Private message posted from the render thread to switch `hwnd` to
/// borderless fullscreen safely on its own Win32 message-loop thread.
const WM_APP_BORDERLESS: u32 = 0x8000 + 0x4C;

/// What the layer does after Alt+Enter switched the shown window, given
/// whether it is now borderless (`larp-hle`'s settings keep the mode, so the
/// menu's row shows it and the next start opens in it). Only the key calls
/// it: the menu's own switch ([`set_borderless`]) and the start's do not.
static ON_ALT_ENTER: OnceLock<fn(bool)> = OnceLock::new();

/// Sets what Alt+Enter's switch is followed by.
pub fn on_alt_enter(switched: fn(bool)) {
    let _ = ON_ALT_ENTER.set(switched);
}
/// The window back as it was, if it is borderless ([`set_borderless`]).
const WM_APP_WINDOWED: u32 = 0x8000 + 0x4D;

/// Makes the shown window borderless over its monitor (`on`) or puts it
/// back as it was, as Alt+Enter does, on the window's own thread. False if
/// no window is shown yet.
pub fn set_borderless(on: bool) -> bool {
    let hwnd = SHOWN_IN.load(Ordering::Acquire);
    if hwnd == 0 {
        return false;
    }
    let message = if on { WM_APP_BORDERLESS } else { WM_APP_WINDOWED };
    // SAFETY: a plain post to the window the swap chain was made for.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::PostMessageW(
            Some(HWND(hwnd as *mut std::ffi::c_void)),
            message,
            windows::Win32::Foundation::WPARAM(0),
            windows::Win32::Foundation::LPARAM(0),
        )
        .is_ok()
    }
}

pub fn alt_enter(hwnd: *mut std::ffi::c_void, message: u32, wparam: usize, lparam: isize) -> bool {
    if message == WM_APP_BORDERLESS {
        if WINDOWED.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            switch_borderless(HWND(hwnd));
        }
        return true;
    }
    if message == WM_APP_WINDOWED {
        if WINDOWED.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            switch_borderless(HWND(hwnd));
        }
        return true;
    }
    if message == WM_ACTIVATE && hwnd as usize == SHOWN_IN.load(Ordering::Acquire) {
        let topmost = WINDOWED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|w| w.hwnd == hwnd as usize && w.topmost);
        if topmost {
            let active = (wparam & 0xFFFF) != WA_INACTIVE as usize;
            let z_after = if active { HWND_TOPMOST } else { HWND_NOTOPMOST };
            // SAFETY: the shown window on its own thread; Z-order update only.
            unsafe {
                let _ = SetWindowPos(
                    HWND(hwnd),
                    Some(z_after),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }
        return false;
    }
    // Alt held: bit 29 of the key's flags.
    const ALT: isize = 1 << 29;
    // The key was already down: a repeat.
    const REPEAT: isize = 1 << 30;
    const VK_RETURN: usize = 0x0D;
    let enter = match message {
        WM_SYSKEYDOWN => wparam == VK_RETURN,
        // The character the key makes, which the default procedure would
        // turn into the window menu's key.
        WM_SYSCHAR => wparam == usize::from(b'\r'),
        _ => false,
    };
    if !enter || lparam & ALT == 0 || hwnd as usize != SHOWN_IN.load(Ordering::Acquire) {
        return false;
    }
    if message == WM_SYSKEYDOWN && lparam & REPEAT == 0 {
        // On the window's own thread and synchronous: the style and place
        // are changed and `WINDOWED` updated before it returns (only the
        // menu's and the start's switches are posted, as `WM_APP_*`).
        switch_borderless(HWND(hwnd));
        report_key_switch(ON_ALT_ENTER.get());
    }
    true
}

/// Gives `switched` what the window is after the key's switch: borderless
/// while [`WINDOWED`] keeps how it was before. A switch that could not be
/// made leaves `WINDOWED` as it was, so the mode reported is the unchanged
/// one and nothing new is kept.
fn report_key_switch(switched: Option<&fn(bool)>) {
    let borderless = WINDOWED.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    if let Some(switched) = switched {
        switched(borderless);
    }
}

/// How a window was before [`switch_borderless`] made it cover its monitor.
struct Windowed {
    hwnd: usize,
    style: isize,
    ex_style: isize,
    placement: WINDOWPLACEMENT,
    topmost: bool,
}

// SAFETY: a window's handle as a number and plain values.
unsafe impl Send for Windowed {}

static WINDOWED: Mutex<Option<Windowed>> = Mutex::new(None);

/// What decides whether a borderless window stays a pixel short of its
/// monitor ([`Borderless::stays_short`]).
#[derive(Clone, Copy)]
struct Borderless {
    /// `LARP_BORDERLESS_EXACT`: always cover the whole monitor.
    exact: bool,
    /// A swap chain bigger than the monitor, or `LARP_NO_TEARING` /
    /// `LARP_BORDERLESS_COMPOSED`.
    composed: bool,
    /// Running under Wine ([`on_wine`]).
    wine: bool,
}

impl Borderless {
    /// Whether the window stays a pixel short of its monitor (and topmost)
    /// so that DWM keeps it in Composed Flip. Never under Wine: there is no
    /// DWM, and winex11 marks a window full-screen
    /// (`_NET_WM_STATE_FULLSCREEN`) only if it covers its whole monitor; a
    /// window a pixel short of it is not, and without a frame it is also
    /// fixed in size, which window managers float.
    fn stays_short(self) -> bool {
        !self.exact && !self.wine && self.composed
    }
}

/// Makes `hwnd` a borderless window over the monitor it is on, or, if it
/// is one, puts back its frame, place and size. On the window's thread.
fn switch_borderless(hwnd: HWND) {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    // Not held while the window is moved: that sends it messages.
    let was = WINDOWED.lock().unwrap_or_else(|e| e.into_inner()).take();
    // SAFETY: our caller's window, on its own thread; plain calls on it.
    unsafe {
        if let Some(was) = was.filter(|w| w.hwnd == hwnd.0 as usize) {
            SetWindowLongPtrW(hwnd, GWL_STYLE, was.style);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, was.ex_style);
            let _ = SetWindowPlacement(hwnd, &was.placement);
            // The frame put back is drawn; also drop HWND_TOPMOST if composed borderless set it.
            let (after, flags) = if was.topmost {
                (Some(HWND_NOTOPMOST), SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED)
            } else {
                (None, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED)
            };
            let _ = SetWindowPos(hwnd, after, 0, 0, 0, 0, flags);
            tracing::debug!("Alt+Enter: the window is back as it was");
            return;
        }
        let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetWindowPlacement(hwnd, &mut placement).is_err()
            || !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool()
        {
            tracing::warn!("Alt+Enter: the window's place or its monitor is not known; the window stays as it is");
            return;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let frame = WS_OVERLAPPEDWINDOW.0 as isize;
        let edges = (WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE | WS_EX_STATICEDGE).0 as isize;
        SetWindowLongPtrW(hwnd, GWL_STYLE, style & !frame);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style & !edges);
        let m = monitor.rcMonitor;
        // Only trim 1px off borderless height when the swap chain exceeds the monitor's
        // dimensions (or opted in via LARP_NO_TEARING=1 / LARP_BORDERLESS_COMPOSED=1),
        // keeping full monitor height for normal native-resolution / G-SYNC setups
        // (avoids Windows 11 taskbar auto-hide regressions). Opt out with LARP_BORDERLESS_EXACT=1.
        // Never under Wine, where the trim stops the window counting as full-screen
        // ([`Borderless::stays_short`]); the three switches are then ignored.
        let env_on = |name: &str| {
            std::env::var(name)
                .ok()
                .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
        };
        let composed = OVERSIZED_SWAPCHAIN.load(Ordering::Relaxed)
            || env_on("LARP_NO_TEARING")
            || env_on("LARP_BORDERLESS_COMPOSED");
        let short = Borderless {
            exact: env_on("LARP_BORDERLESS_EXACT"),
            composed,
            wine: on_wine(),
        }
        .stays_short();
        let borderless_h = if short {
            (m.bottom - m.top).saturating_sub(1)
        } else {
            m.bottom - m.top
        };
        // When `borderless_h` is 1 px shorter than the monitor to stay in DWM Composed Flip,
        // Windows Shell does not treat the window as fullscreen and leaves the taskbar on top.
        // Promote to HWND_TOPMOST while active (cleared on WM_ACTIVATE WA_INACTIVE for Alt+Tab).
        let z_after = if short { HWND_TOPMOST } else { HWND_TOP };
        let _ = SetWindowPos(
            hwnd,
            Some(z_after),
            m.left,
            m.top,
            m.right - m.left,
            borderless_h,
            SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        );
        *WINDOWED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Windowed {
            hwnd: hwnd.0 as usize,
            style,
            ex_style,
            placement,
            topmost: short,
        });
        tracing::debug!(
            left = m.left,
            top = m.top,
            width = m.right - m.left,
            height = m.bottom - m.top,
            "Alt+Enter: the window covers its monitor, without a frame"
        );
    }
}

#[cfg(test)]
mod alt_enter_tests {
    use std::sync::atomic::{AtomicU8, Ordering};

    use super::{WINDOWED, WINDOWPLACEMENT, Windowed, report_key_switch};

    /// What the callback was last given: 0 nothing, 1 windowed, 2 borderless.
    static GIVEN: AtomicU8 = AtomicU8::new(0);

    fn record(borderless: bool) {
        GIVEN.store(if borderless { 2 } else { 1 }, Ordering::SeqCst);
    }

    fn set_windowed(was: Option<Windowed>) {
        *WINDOWED.lock().unwrap_or_else(|e| e.into_inner()) = was;
    }

    fn a_window_before() -> Windowed {
        Windowed { hwnd: 1, style: 0, ex_style: 0, placement: WINDOWPLACEMENT::default(), topmost: false }
    }

    /// The callback gets the mode the window ended in: borderless after a
    /// switch to it, windowed after the way back, the unchanged mode after a
    /// switch that could not be made, and nothing is called without one.
    #[test]
    fn the_key_switch_reports_the_resulting_mode() {
        let switched: fn(bool) = record;
        // Windowed -> borderless succeeded: `WINDOWED` keeps how it was.
        set_windowed(Some(a_window_before()));
        report_key_switch(Some(&switched));
        let to_borderless = GIVEN.load(Ordering::SeqCst);
        // Borderless -> windowed succeeded: `WINDOWED` is empty again.
        set_windowed(None);
        report_key_switch(Some(&switched));
        let to_windowed = GIVEN.load(Ordering::SeqCst);
        // Windowed -> borderless failed (place or monitor unknown): still empty.
        GIVEN.store(0, Ordering::SeqCst);
        report_key_switch(Some(&switched));
        let after_failure = GIVEN.load(Ordering::SeqCst);
        // No callback registered: nothing to call.
        GIVEN.store(0, Ordering::SeqCst);
        report_key_switch(None);
        let unregistered = GIVEN.load(Ordering::SeqCst);
        set_windowed(None);
        assert_eq!(to_borderless, 2);
        assert_eq!(to_windowed, 1);
        assert_eq!(after_failure, 1, "a failed switch reports the unchanged (windowed) mode");
        assert_eq!(unregistered, 0);
    }
}

#[cfg(test)]
mod presenter_window_proc_tests {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use super::{
        HWND, LPARAM, LRESULT, SC_KEYMENU, SC_RESTORE, SHOWN_IN, WM_LBUTTONDOWN, WM_MOUSEMOVE,
        WM_SYSCHAR, WM_SYSCOMMAND, WM_SYSKEYDOWN, WPARAM, WindowMessageHandler,
        dispatch_presenter_message, handle_presenter_window_proc, on_presenter_message,
        window_proc,
    };

    static PRESENTER_TEST_LOCK: Mutex<()> = Mutex::new(());
    static RECORDED: Mutex<Vec<(usize, u32, usize, isize)>> = Mutex::new(Vec::new());

    fn test_handler(hwnd: *mut c_void, message: u32, wparam: usize, lparam: isize) -> bool {
        RECORDED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((hwnd as usize, message, wparam, lparam));
        message == WM_LBUTTONDOWN
    }

    struct RestoreGuard {
        prev_handler: Option<WindowMessageHandler>,
        prev_shown_in: usize,
    }

    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            let _ = on_presenter_message(self.prev_handler);
            SHOWN_IN.store(self.prev_shown_in, Ordering::Release);
            RECORDED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
    }

    #[test]
    fn presenter_window_proc_routes_messages_to_registered_handler() {
        let _lock = PRESENTER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_shown_in = SHOWN_IN.load(Ordering::Acquire);
        let prev_handler = on_presenter_message(None);
        let _restore = RestoreGuard {
            prev_handler,
            prev_shown_in,
        };
        RECORDED.lock().unwrap_or_else(|e| e.into_inner()).clear();

        let fake_hwnd = 0x5050usize as *mut c_void;

        // With no handler installed, messages pass through unconsumed.
        assert!(!dispatch_presenter_message(fake_hwnd, WM_LBUTTONDOWN, 1, 2));
        assert!(!handle_presenter_window_proc(fake_hwnd, WM_LBUTTONDOWN, 1, 2));

        // Install handler and verify previous was None.
        assert!(on_presenter_message(Some(test_handler)).is_none());

        // Consumed message returns true / LRESULT(0) without touching DefWindowProcW.
        assert!(dispatch_presenter_message(fake_hwnd, WM_LBUTTONDOWN, 0x11, 0x22));
        assert_eq!(
            window_proc(HWND(fake_hwnd), WM_LBUTTONDOWN, WPARAM(0x33), LPARAM(0x44)),
            LRESULT(0)
        );

        // Unconsumed message passes through (returns false).
        assert!(!handle_presenter_window_proc(fake_hwnd, WM_MOUSEMOVE, 0x55, 0x66));

        assert_eq!(
            *RECORDED.lock().unwrap_or_else(|e| e.into_inner()),
            vec![
                (0x5050, WM_LBUTTONDOWN, 0x11, 0x22),
                (0x5050, WM_LBUTTONDOWN, 0x33, 0x44),
                (0x5050, WM_MOUSEMOVE, 0x55, 0x66),
            ]
        );
        RECORDED.lock().unwrap_or_else(|e| e.into_inner()).clear();

        // SC_KEYMENU (including low-nibble modifiers) is suppressed before reaching the handler,
        // while other WM_SYSCOMMAND codes still reach the handler.
        assert_eq!(
            window_proc(
                HWND(fake_hwnd),
                WM_SYSCOMMAND,
                WPARAM(SC_KEYMENU as usize | 0x0003),
                LPARAM(0),
            ),
            LRESULT(0)
        );
        assert!(RECORDED.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        assert!(!handle_presenter_window_proc(
            fake_hwnd,
            WM_SYSCOMMAND,
            SC_RESTORE as usize,
            0,
        ));
        assert_eq!(
            *RECORDED.lock().unwrap_or_else(|e| e.into_inner()),
            vec![(0x5050, WM_SYSCOMMAND, SC_RESTORE as usize, 0)]
        );
        RECORDED.lock().unwrap_or_else(|e| e.into_inner()).clear();

        // Alt+Enter on SHOWN_IN takes precedence over the presenter handler,
        // while F10 (WM_SYSKEYDOWN VK_F10) falls through to the presenter handler.
        SHOWN_IN.store(fake_hwnd as usize, Ordering::Release);
        assert_eq!(
            window_proc(
                HWND(fake_hwnd),
                WM_SYSCHAR,
                WPARAM(usize::from(b'\r')),
                LPARAM(1 << 29),
            ),
            LRESULT(0)
        );
        assert!(RECORDED.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

        assert!(!handle_presenter_window_proc(
            fake_hwnd,
            WM_SYSKEYDOWN,
            0x79,
            1 << 29,
        ));
        assert_eq!(
            *RECORDED.lock().unwrap_or_else(|e| e.into_inner()),
            vec![(0x5050, WM_SYSKEYDOWN, 0x79, 1 << 29)]
        );

        // Swapping back to None returns the installed handler and stops dispatch.
        let removed = on_presenter_message(None);
        assert!(
            removed.is_some_and(|f| std::ptr::fn_addr_eq(f, test_handler as WindowMessageHandler))
        );
        RECORDED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        assert!(!dispatch_presenter_message(fake_hwnd, WM_LBUTTONDOWN, 1, 2));
        assert!(RECORDED.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("larp");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("larp"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

pub(crate) fn is_nvidia_blackwell_description(description: &str) -> bool {
    let upper = description.to_ascii_uppercase();
    if upper.contains("BLACKWELL") {
        return true;
    }
    if upper.contains("QUADRO")
        || upper.contains("RTX 5000")
        || upper
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == "ADA")
    {
        return false;
    }
    upper.contains("RTX 50")
}

#[cfg(test)]
mod borderless_tests {
    use super::Borderless;

    fn short(exact: bool, composed: bool, wine: bool) -> bool {
        Borderless {
            exact,
            composed,
            wine,
        }
        .stays_short()
    }

    #[test]
    fn windows_keeps_a_pixel_off_only_for_composed_flip() {
        assert!(short(false, true, false));
        assert!(!short(false, false, false));
        assert!(!short(true, true, false));
    }

    #[test]
    fn wine_covers_its_monitor_exactly() {
        // winex11 sets _NET_WM_STATE_FULLSCREEN only for a window that
        // covers its whole monitor.
        assert!(!short(false, true, true));
        assert!(!short(false, false, true));
        assert!(!short(true, true, true));
    }
}

#[cfg(test)]
mod lazy_touch_and_submit_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn sparse_tile_mappings_wait_only_before_unmaps() {
        let operations = |unmaps| {
            let calls = std::cell::RefCell::new(Vec::new());
            let record = |name| calls.borrow_mut().push(name);
            Host::send_tile_mappings(
                unmaps,
                || record("wait for copies"),
                || record("order graphics after compute"),
                || record("mark graphics send"),
                || record("update tile mappings"),
            );
            calls.into_inner()
        };
        assert_eq!(
            operations(true),
            ["wait for copies", "order graphics after compute", "update tile mappings"]
        );
        assert_eq!(
            operations(false),
            ["wait for copies", "order graphics after compute", "update tile mappings"]
        );
    }

    fn linear_push_declared(out: &mut Vec<(usize, Vec<(usize, usize)>)>, key: usize, range: (usize, usize)) {
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some((_, ranges)) => {
                if !ranges.contains(&range) {
                    ranges.push(range);
                }
            }
            None => out.push((key, vec![range])),
        }
    }

    #[test]
    fn declared_writes_dedup_matches_linear_reference() {
        let fixed = [
            (0x100usize, (0usize, 64usize)),
            (0x200, (128, 256)),
            (0x100, (0, 64)),
            (0x100, (0, 128)),
            (0x300, (64, 96)),
            (0x200, (128, 256)),
            (0x200, (512, 640)),
            (0x100, (256, 512)),
        ];
        let mut fast: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
        let mut by_key: FastMap<usize, usize> = FastMap::default();
        let mut linear: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
        for &(key, range) in &fixed {
            push_declared_range(&mut fast, &mut by_key, key, || key, range);
            linear_push_declared(&mut linear, key, range);
        }
        assert_eq!(fast, linear);

        // Deterministic fuzz over interleaved keys and partially repeated ranges.
        let mut seed: u64 = 0x5EED_CAFE_BABE_1234;
        let mut next = || -> usize {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        let mut fast_fuzz: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
        let mut by_key_fuzz: FastMap<usize, usize> = FastMap::default();
        let mut linear_fuzz: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
        for _ in 0..300 {
            let key = 0x1000 + (next() % 17) * 8;
            let addr = (next() % 12) * 64;
            let len = ((next() % 4) + 1) * 64;
            let range = (addr, addr + len);
            push_declared_range(&mut fast_fuzz, &mut by_key_fuzz, key, || key, range);
            linear_push_declared(&mut linear_fuzz, key, range);
        }
        assert_eq!(fast_fuzz, linear_fuzz);
    }

    #[test]
    fn flight_touch_pending_materializes_lazily_and_caches() {
        let touch = FlightTouch::Pending {
            noted: PreludeNotes { moves: vec![11, 22], read: vec![33, 44] },
            from: 42,
            built: std::sync::OnceLock::new(),
        };
        match &touch {
            FlightTouch::Pending { built, .. } => assert!(built.get().is_none()),
            FlightTouch::Ready(_) => panic!("expected Pending"),
        }
        let calls = AtomicUsize::new(0);
        let first = touch.get_or_build(|noted, from| {
            calls.fetch_add(1, Ordering::Relaxed);
            Touch::of(&[], None, noted, from)
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(first.from, 42);
        assert!(first.textures.get(&11).is_some_and(|u| u.bracket && !u.write));
        assert!(first.textures.get(&22).is_some_and(|u| u.bracket && !u.write));
        assert!(first.fills.contains(&33));
        assert!(first.fills.contains(&44));

        let second = touch.get_or_build(|_, _| panic!("builder must not run twice"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(std::ptr::eq(first, second));
    }

    #[test]
    fn flight_touch_ready_returns_without_invoking_builder() {
        let touch = FlightTouch::Ready(Box::new(Touch { from: 99, ..Touch::default() }));
        let got = touch.get_or_build(|_, _| panic!("Ready touch must not invoke builder"));
        assert_eq!(got.from, 99);
    }

    #[test]
    fn clone_step_shadow_returns_none_for_out_of_bounds() {
        assert!(clone_step_shadow(&[], 0, 0).is_none());
    }
}

#[cfg(test)]
pub(crate) mod wait_test_support;

fn effective_host_max_wave(min: u32, max: u32, requested: Option<&str>) -> u32 {
    match requested.map(str::trim) {
        Some("32") if min <= 32 && max >= 32 => 32,
        Some("64") if min <= 64 && max >= 64 => 64,
        _ => max,
    }
}

#[cfg(test)]
#[test]
fn runtime_wave_override_respects_hardware_lanes() {
    for (min, max, request, expected) in [
        (32, 64, None, 64),
        (32, 64, Some("32"), 32),
        (32, 64, Some(" 32 "), 32),
        (32, 64, Some("64"), 64),
        (32, 64, Some("16"), 64),
        (32, 64, Some("invalid"), 64),
        (32, 32, Some("64"), 32),
        (64, 64, Some("32"), 64),
        (32, 64, Some(""), 64),
    ] {
        assert_eq!(effective_host_max_wave(min, max, request), expected);
    }
}

#[cfg(test)]
mod switch_tests {
    /// Set in the process [`child`] starts, to what that process expects
    /// the switches to read as: `on` or `off`.
    const EXPECT: &str = "LARP_SWITCH_TEST_EXPECT";

    /// The switches under test: read once per process, so each value is
    /// tried in a process of its own.
    const SWITCHES: [&str; 2] = ["LARP_D3D12_DRED", "LARP_NAME_OBJECTS"];

    /// Starts this test binary again for this test, with every switch set to
    /// `value`, and returns what it printed if it passed.
    fn child(value: &str, expect: &str) -> Result<(), String> {
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("this test binary"));
        command
            .args([
                "--exact",
                "host::switch_tests::set_switches_read_by_their_words",
                "--test-threads=1",
            ])
            .env(EXPECT, expect);
        for name in SWITCHES {
            command.env(name, value);
        }
        let out = command.output().expect("the test binary started again");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // One test run: a name that matches none passes with 0.
        if out.status.success() && said.contains("1 passed;") {
            Ok(())
        } else {
            Err(said)
        }
    }

    /// `=0`, `off`, `false`, `no` and an empty value leave the switches
    /// off, as unset does, where they once turned them on for any value;
    /// `=1` and `on` turn them on.
    #[test]
    fn set_switches_read_by_their_words() {
        match std::env::var(EXPECT).as_deref() {
            Ok("on") => {
                assert!(super::dred_on(), "LARP_D3D12_DRED");
                assert!(super::names_on(), "LARP_NAME_OBJECTS");
            }
            Ok("off") => {
                assert!(!super::dred_on(), "LARP_D3D12_DRED");
                assert!(!super::names_on(), "LARP_NAME_OBJECTS");
            }
            Ok(other) => panic!("{EXPECT} is {other:?}"),
            Err(_) => {
                for value in ["0", "off", "false", "no", ""] {
                    child(value, "off")
                        .unwrap_or_else(|said| panic!("{value:?} did not read as off:\n{said}"));
                }
                for value in ["1", "on"] {
                    child(value, "on")
                        .unwrap_or_else(|said| panic!("{value:?} did not read as on:\n{said}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod timing_switch_tests {
    /// Set in the process [`child`] starts, to what that process expects
    /// `LARP_GPU_TIMING` to read as: `on` or `off`.
    const EXPECT: &str = "LARP_SWITCH_TEST_EXPECT";

    /// Starts this test binary again for this test, with `LARP_GPU_TIMING`
    /// set to `value` (the switch is read once per process, so each value is
    /// tried in a process of its own), and returns what it printed if it
    /// did not pass.
    fn child(value: &str, expect: &str) -> Result<(), String> {
        let out = std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                "--exact",
                "host::timing_switch_tests::timing_reads_its_words",
                "--test-threads=1",
            ])
            .env(EXPECT, expect)
            .env("LARP_GPU_TIMING", value)
            .output()
            .expect("the test binary started again");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // One test run: a name that matches none passes with 0.
        if out.status.success() && said.contains("1 passed;") {
            Ok(())
        } else {
            Err(said)
        }
    }

    /// `LARP_GPU_TIMING=0`, `off`, `false`, `no` and an empty value leave
    /// late submission on, as unset does, where they once turned it off in
    /// every build; `1` and `on` turn it off.
    #[test]
    fn timing_reads_its_words() {
        match std::env::var(EXPECT).as_deref() {
            Ok("on") => {
                assert!(super::timing_on(), "timing_on");
                assert!(!super::late(), "late");
            }
            Ok("off") => {
                assert!(!super::timing_on(), "timing_on");
                assert!(super::late(), "late");
            }
            Ok(other) => panic!("{EXPECT} is {other:?}"),
            Err(_) => {
                for value in ["0", "off", "false", "no", ""] {
                    child(value, "off")
                        .unwrap_or_else(|said| panic!("{value:?} did not read as off:\n{said}"));
                }
                for value in ["1", "on"] {
                    child(value, "on")
                        .unwrap_or_else(|said| panic!("{value:?} did not read as on:\n{said}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod initialized_host_tests {
    use super::initialized;
    use std::sync::OnceLock;

    #[test]
    fn optional_lookup_does_not_initialize_the_cell() {
        let cell = OnceLock::<Option<u8>>::new();
        assert_eq!(initialized(&cell), None);
        assert!(cell.get().is_none());
        cell.set(Some(7)).expect("set test host");
        assert_eq!(initialized(&cell), Some(&7));
    }
}

#[cfg(test)]
pub(crate) mod pix_test_support {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{offset_of, size_of};
    use std::sync::Arc;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum MockListPixOp {
        SetMarker(String),
        BeginEvent(String),
        EndEvent,
        Close,
    }

    const VTBL_SLOTS: usize = size_of::<ID3D12GraphicsCommandList7_Vtbl>() / size_of::<*const ()>();
    const SLOT_ADD_REF: usize = 1;
    const SLOT_RELEASE: usize = 2;
    const SLOT_CLOSE: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, Close) / size_of::<*const ()>();
    const SLOT_OM_SET_RENDER_TARGETS: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, OMSetRenderTargets) / size_of::<*const ()>();
    const SLOT_SET_MARKER: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, SetMarker) / size_of::<*const ()>();
    const SLOT_BEGIN_EVENT: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, BeginEvent) / size_of::<*const ()>();
    const SLOT_END_EVENT: usize =
        offset_of!(ID3D12GraphicsCommandList_Vtbl, EndEvent) / size_of::<*const ()>();

    #[repr(C)]
    struct MockD3D12List {
        vtbl: *const [*const (); VTBL_SLOTS],
        refs: AtomicU32,
        ops: Arc<Mutex<Vec<MockListPixOp>>>,
        failures: Arc<Mutex<Vec<String>>>,
    }

    pub(crate) struct MockListLog {
        pub(crate) ops: Arc<Mutex<Vec<MockListPixOp>>>,
        pub(crate) failures: Arc<Mutex<Vec<String>>>,
    }

    static UNEXPECTED_MOCK_CALLS: AtomicU32 = AtomicU32::new(0);

    impl MockListLog {
        pub(crate) fn assert_no_failures(&self) {
            let failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                failures.is_empty(),
                "mock D3D12 command list failures: {failures:?}"
            );
            assert_eq!(
                UNEXPECTED_MOCK_CALLS.load(Ordering::Relaxed),
                0,
                "unexpected D3D12 command list vtable call in unit test"
            );
        }
    }

    fn decode_wide_arg(metadata: u32, data: *const c_void, size: u32) -> Result<String, String> {
        if metadata != 0 {
            return Err(format!(
                "host list must forward UTF-16LE (metadata 0), got {metadata}"
            ));
        }
        if data.is_null() || size < 2 || !size.is_multiple_of(2) {
            return Err(format!(
                "invalid wide marker buffer: is_null={}, size={size}",
                data.is_null()
            ));
        }
        // SAFETY: checked non-null and even `size >= 2` matching UTF-16LE buffer.
        let units = unsafe { std::slice::from_raw_parts(data.cast::<u16>(), (size / 2) as usize) };
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        Ok(String::from_utf16_lossy(&units[..end]))
    }

    unsafe extern "system" fn mock_add_ref(this: *mut c_void) -> u32 {
        let obj = unsafe { &*this.cast::<MockD3D12List>() };
        obj.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn mock_release(this: *mut c_void) -> u32 {
        let obj = unsafe { &*this.cast::<MockD3D12List>() };
        let prev = obj.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            drop(unsafe { Box::from_raw(this.cast::<MockD3D12List>()) });
        }
        prev - 1
    }

    unsafe extern "system" fn mock_close(this: *mut c_void) -> windows::core::HRESULT {
        let obj = unsafe { &*this.cast::<MockD3D12List>() };
        obj.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(MockListPixOp::Close);
        windows::core::HRESULT(0)
    }

    unsafe extern "system" fn mock_om_set_render_targets(
        _this: *mut c_void,
        _num: u32,
        _rtvs: *const D3D12_CPU_DESCRIPTOR_HANDLE,
        _single_handle: i32,
        _dsv: *const D3D12_CPU_DESCRIPTOR_HANDLE,
    ) {
    }

    unsafe extern "system" fn mock_set_marker(
        this: *mut c_void,
        metadata: u32,
        data: *const c_void,
        size: u32,
    ) {
        let obj = unsafe { &*this.cast::<MockD3D12List>() };
        match decode_wide_arg(metadata, data, size) {
            Ok(text) => obj
                .ops
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(MockListPixOp::SetMarker(text)),
            Err(err) => obj
                .failures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("SetMarker: {err}")),
        }
    }

    unsafe extern "system" fn mock_begin_event(
        this: *mut c_void,
        metadata: u32,
        data: *const c_void,
        size: u32,
    ) {
        let obj = unsafe { &*this.cast::<MockD3D12List>() };
        match decode_wide_arg(metadata, data, size) {
            Ok(text) => obj
                .ops
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(MockListPixOp::BeginEvent(text)),
            Err(err) => obj
                .failures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("BeginEvent: {err}")),
        }
    }

    unsafe extern "system" fn mock_end_event(this: *mut c_void) {
        let obj = unsafe { &*this.cast::<MockD3D12List>() };
        obj.ops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(MockListPixOp::EndEvent);
    }

    unsafe extern "system" fn mock_unexpected(this: *mut c_void) -> usize {
        UNEXPECTED_MOCK_CALLS.fetch_add(1, Ordering::Relaxed);
        if !this.is_null() {
            let obj = unsafe { &*this.cast::<MockD3D12List>() };
            obj.failures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push("unexpected D3D12 command list vtable call in unit test".to_owned());
        }
        0
    }

    const fn build_mock_vtbl() -> [*const (); VTBL_SLOTS] {
        let mut t = [mock_unexpected as *const (); VTBL_SLOTS];
        t[SLOT_ADD_REF] = mock_add_ref as *const ();
        t[SLOT_RELEASE] = mock_release as *const ();
        t[SLOT_CLOSE] = mock_close as *const ();
        t[SLOT_OM_SET_RENDER_TARGETS] = mock_om_set_render_targets as *const ();
        t[SLOT_SET_MARKER] = mock_set_marker as *const ();
        t[SLOT_BEGIN_EVENT] = mock_begin_event as *const ();
        t[SLOT_END_EVENT] = mock_end_event as *const ();
        t
    }

    #[repr(C)]
    struct SyncVtbl([*const (); VTBL_SLOTS]);
    unsafe impl Sync for SyncVtbl {}

    static MOCK_VTBL: SyncVtbl = SyncVtbl(build_mock_vtbl());

    /// Builds a standalone [`HostList`] backed by an in-memory COM vtable so
    /// list PIX marker/depth/close unit tests never create a hardware D3D12 device.
    pub(crate) fn mock_host_list() -> (HostList, MockListLog) {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let failures = Arc::new(Mutex::new(Vec::new()));
        let raw = Box::into_raw(Box::new(MockD3D12List {
            vtbl: &raw const MOCK_VTBL.0,
            refs: AtomicU32::new(2),
            ops: Arc::clone(&ops),
            failures: Arc::clone(&failures),
        }));
        let list = unsafe { ID3D12GraphicsCommandList::from_raw(raw.cast()) };
        let list7 = unsafe { ID3D12GraphicsCommandList7::from_raw(raw.cast()) };
        let host_list = HostList {
            list,
            list7,
            close_job: Default::default(),
            legacy_buffers: Mutex::default(),
            deferred: Mutex::default(),
            held_lately: std::array::from_fn(|_| std::sync::atomic::AtomicUsize::new(0)),
            scratch: Mutex::default(),
            named: Mutex::default(),
            entries: Mutex::default(),
            away: Mutex::default(),
            has_away: std::sync::atomic::AtomicBool::new(false),
            has_barrier: std::sync::atomic::AtomicBool::new(false),
            title: false,
            dirty: std::sync::atomic::AtomicBool::new(false),
            twins: Mutex::default(),
            pass_state: std::sync::atomic::AtomicBool::new(false),
            uses_changed: std::sync::atomic::AtomicU64::new(0),
            texture_writes: std::sync::atomic::AtomicU64::new(0),
            prelude: OnceLock::new(),
            behind: OnceLock::new(),
            leases: Mutex::new([None, None, None]),
            pipelines: Mutex::default(),
            budget: OnceLock::new(),
            card_budget: OnceLock::new(),
            mesh_emu_holding: std::sync::atomic::AtomicBool::new(false),
            mesh_emu_used: std::sync::atomic::AtomicBool::new(false),
            ambient_used: std::sync::atomic::AtomicBool::new(false),
            mesh_emu_flush_gen: std::sync::atomic::AtomicU32::new(0),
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
            pix_depth: AtomicU32::new(0),
            #[cfg(feature = "diagnostics")]
            stamps: OnceLock::new(),
            #[cfg(feature = "diagnostics")]
            barrier_marks: Mutex::default(),
        };
        (host_list, MockListLog { ops, failures })
    }

    #[test]
    fn host_list_pix_depth_tracks_scopes_and_balances_unclosed_begins_on_close() {
        let (host_list, log) = mock_host_list();
        assert_eq!(host_list.pix_depth(), 0);

        // Unmatched EndEvent at depth 0 is a no-op and never underflows.
        host_list.pix_end_event();
        assert_eq!(host_list.pix_depth(), 0);
        assert!(log.ops.lock().unwrap().is_empty());

        host_list.pix_begin_event("Frame");
        host_list.pix_set_marker("Checkpoint");
        host_list.pix_begin_event("GBuffer");
        host_list.pix_begin_event("Opaque");
        assert_eq!(host_list.pix_depth(), 3);

        // Close one inner scope explicitly, leaving 2 unclosed BeginEvents.
        host_list.pix_end_event();
        assert_eq!(host_list.pix_depth(), 2);

        // Closing the HostList emits 2 matching EndEvents right before Close
        // and resets pix_depth to 0.
        host_list.close();
        assert_eq!(host_list.pix_depth(), 0);
        log.assert_no_failures();
        assert_eq!(
            *log.ops.lock().unwrap(),
            vec![
                MockListPixOp::BeginEvent("Frame".to_owned()),
                MockListPixOp::SetMarker("Checkpoint".to_owned()),
                MockListPixOp::BeginEvent("GBuffer".to_owned()),
                MockListPixOp::BeginEvent("Opaque".to_owned()),
                MockListPixOp::EndEvent,
                MockListPixOp::EndEvent,
                MockListPixOp::EndEvent,
                MockListPixOp::Close,
            ]
        );
    }

    #[test]
    fn deferred_close_preserves_command_order_and_joins_before_drop() {
        let (host, log) = mock_host_list();
        host.pix_begin_event("pending");
        host.close_recording(true);
        host.wait_close();
        host.wait_close();
        assert_eq!(*log.ops.lock().unwrap(), vec![MockListPixOp::BeginEvent("pending".to_owned()), MockListPixOp::EndEvent, MockListPixOp::Close]);
        log.assert_no_failures();
        drop(host);
        let (host, log) = mock_host_list();
        host.close_recording(true);
        drop(host);
        assert_eq!(*log.ops.lock().unwrap(), vec![MockListPixOp::Close]);
        log.assert_no_failures();
    }

    #[test]
    fn skippable_after_steps_guards_barriers_queries_and_preserves_untouched() {
        let (mut host_list, _log) = mock_host_list();
        assert!(!host_list.is_title());
        assert!(host_list.untouched());
        assert!(host_list.skippable_after_steps());

        host_list.mark_title();
        assert!(host_list.is_title());

        // Buffer/global barriers guard `skippable_after_steps()` without altering
        // `untouched()` (so `list.rs` cut/end_at_write/taking keep main's semantics).
        host_list.noted_barrier();
        assert!(host_list.untouched());
        assert!(!host_list.skippable_after_steps());

        host_list.clear();
        assert!(host_list.skippable_after_steps());

        // Occlusion query activity guards `skippable_after_steps()` without altering
        // `untouched()`, and clears on query reset.
        host_list.queries().mark_touched_for_test();
        assert!(host_list.untouched());
        assert!(!host_list.skippable_after_steps());

        crate::query::reset(&host_list);
        assert!(host_list.skippable_after_steps());
    }
}

#[cfg(test)]
mod nvidia_driver_version_tests {
    use super::Host;

    #[test]
    fn decodes_the_public_version_from_the_umd_build_components() {
        // UMD 32.0.15.7628 is NVIDIA public driver version 576.28.
        assert_eq!(
            Host::nvidia_driver_version_from_umd(0x0020_0000_000f_1dcc),
            57_628
        );
        // UMD 31.0.15.4617 is NVIDIA public driver version 546.17.
        assert_eq!(
            Host::nvidia_driver_version_from_umd(0x001f_0000_000f_1209),
            54_617
        );
        // UMD 32.0.16.1664 is NVIDIA public driver version 616.64 (pins the build digit).
        assert_eq!(
            Host::nvidia_driver_version_from_umd(0x0020_0000_0010_0680),
            61_664
        );
    }
}

#[cfg(test)]
mod fault_address_tests {
    use super::*;

    #[test]
    fn a_fault_cut_to_48_bits_reads_as_the_sign_extended_address() {
        // The B580 report in #2246: DRED lists the allocation at the full
        // address and gives the fault without its top 16 bits.
        assert_eq!(
            sign_extended_fault(0xb802_1004_0000),
            Some(0xffff_b802_1004_0000)
        );
        assert_eq!(
            sign_extended_fault(0x8000_0000_0000),
            Some(0xffff_8000_0000_0000)
        );
        assert_eq!(sign_extended_fault(0xffff_ffff_ffff), Some(u64::MAX));
    }

    #[test]
    fn other_faults_are_taken_as_they_are() {
        // Below bit 47 (NVIDIA, AMD), already sign-extended, or past
        // 48 bits without the extension: nothing to undo.
        for va in [
            0x1_2345_6000,
            0x7fff_ffff_ffff,
            0xffff_b802_1004_0000,
            0x1_8000_0000_0000,
        ] {
            assert_eq!(sign_extended_fault(va), None, "{va:#x}");
        }
    }

    #[test]
    fn the_extended_fault_lands_inside_the_source_it_was_cut_from() {
        let source = (0xffff_b802_1000_0000, 0x10_0000);
        let raw = 0xb802_1004_0000;
        assert!(fault_in(raw, source).ends_with("below its source)"));
        let va = sign_extended_fault(raw).unwrap_or(raw);
        assert_eq!(fault_in(va, source), " (fault at source +0x40000)");
    }
}
