//! Host buffers cut from heaps of ours, for the buffers a frame makes and
//! lets go.
//!
//! A committed buffer is an allocation of the graphics kernel's on
//! Microsoft's runtime (`crate::made`): made and freed every frame by the
//! hundred, they keep the card at paging work. A placed buffer is a piece of
//! a heap that stays: making one maps nothing, and letting it go gives its
//! piece back for the next. vkd3d-proton cuts its buffers so by itself.
//!
//! A piece is whole multiples of 64 KiB, the alignment D3D12 places a
//! buffer on; it is given back when the host destroys the buffer, by a
//! private-data object of the buffer's that the host releases then (as
//! `crate::host`'s `Gone`). The layer lets a buffer go only once the
//! submissions that name it have finished (`crate::host::retire`, a list's
//! reset), so a piece is never taken again while the card may use it.
//!
//! What a piece holds when it is taken again is what the buffer before it
//! held: a committed buffer starts zeroed, a placed one does not. So only
//! buffers whose taker writes every byte it reads later are cut here: upload
//! memory the CPU fills, read-back buffers a copy fills, ray tracing's
//! structures, scratch, decoded inputs, instance arrays and compacted sizes
//! (zeroed by their maker), and a list's indirect arguments. Host copies of
//! title memory, which are read where nothing was written, stay committed
//! (the fed graphics heap's is placed over a heap of its own, new and
//! zeroed: `Host::uav_buffer_in_heap`).
//!
//! A piece may also be taken with no buffer in it ([`Tiles`]): the memory
//! that tiles of a reserved buffer are mapped to, ray tracing's structure
//! memory and positions' pool (`crate::sparse`), whose takers write every
//! byte before it is read too.
//!
//! **Heaps go back.** A piece is taken from the fullest heap that has room
//! for it, so that pieces gather in few heaps and the others empty. A heap
//! with every piece free is released, but for one spare of each kind kept
//! empty for the next buffers: made and let go every frame, they would
//! otherwise make and release a heap at the boundary. When memory use
//! reaches the target on a tight-budget card, the sweep can release a card
//! spare that has stayed empty for several seconds. A heap's number stays
//! its own while it lives (pieces name it); a released
//! one's number is taken by the next heap made. Releasing is safe once every
//! piece is free: a buffer's piece is given back when the host destroys the
//! buffer, and a [`Tiles`] only once no tile is mapped to it and no
//! submission may use it.
//!
//! **The lock.** `POOLS` protects the table of heaps and their free pieces.
//! The driver call that makes a heap is made with no lock held; the heap is
//! installed under the lock afterwards, its number looked for again there
//! ([`take`]). A heap is released after the lock is let go ([`put_back`]).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// A heap's size, and the largest buffer cut from one (larger ones are
/// committed, as before).
const HEAP: u64 = 128 << 20;
const MOST: u64 = 32 << 20;
/// What a buffer is placed on (`D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT`).
const STEP: u64 = 64 << 10;
/// Let buffers made every frame keep reusing the spare under pressure.
const SPARE_IDLE_MS: u64 = 5_000;

/// Where a buffer's memory is and how it is reached.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Kind {
    /// The card's memory; shaders may write it.
    Card = 0,
    /// Upload memory, mapped for writing.
    Upload = 1,
    /// Read-back memory.
    ReadBack = 2,
    /// System memory the CPU maps (write-back) and shaders read and write
    /// (`Host::shared_buffer`'s).
    Shared = 3,
}

impl Kind {
    /// Where its heaps lie, for `crate::hostmem`.
    fn place(self) -> crate::hostmem::Place {
        if self == Kind::Card { crate::hostmem::Place::Card } else { crate::hostmem::Place::Pc }
    }
}

/// The free pieces of one heap: offset to length, none touching another, and their bytes. No device in it, so
/// its rules (first fit, joining with the neighbours on a give-back) are tested alone.
#[derive(Default)]
struct FreeList {
    pieces: BTreeMap<u64, u64>,
    bytes: u64,
}

impl FreeList {
    /// A heap of `total` bytes of which the first `taken` are taken.
    fn after_first(total: u64, taken: u64) -> FreeList {
        let mut pieces = BTreeMap::new();
        if total > taken {
            pieces.insert(taken, total - taken);
        }
        FreeList { pieces, bytes: total - taken }
    }

    /// The first free piece, by offset, of `len` bytes or more: its offset and length.
    fn first_fit(&self, len: u64) -> Option<(u64, u64)> {
        self.pieces.iter().find(|&(_, &n)| n >= len).map(|(&at, &n)| (at, n))
    }

    /// Takes `len` bytes from the front of the free piece `(at, n)` that [`FreeList::first_fit`] gave.
    fn carve(&mut self, at: u64, n: u64, len: u64) {
        self.pieces.remove(&at);
        if n > len {
            self.pieces.insert(at + len, n - len);
        }
        self.bytes -= len;
    }

    /// A piece free again, joined with the free pieces beside it.
    fn give_back(&mut self, mut at: u64, mut len: u64) {
        self.bytes += len;
        if let Some((&before, &n)) = self.pieces.range(..at).next_back()
            && before + n == at
        {
            self.pieces.remove(&before);
            at = before;
            len += n;
        }
        if let Some(&n) = self.pieces.get(&(at + len)) {
            self.pieces.remove(&(at + len));
            len += n;
        }
        self.pieces.insert(at, len);
    }
}

struct Heap {
    heap: ID3D12Heap,
    free: FreeList,
    /// When a DEFAULT heap became completely free, cleared on reuse.
    empty_since: Option<u64>,
}

impl Heap {
    fn empty(&self) -> bool {
        self.free.bytes == HEAP
    }
}

#[derive(Default)]
struct Pool {
    /// By number; `None`: released, the number free for the next heap made.
    heaps: Vec<Option<Heap>>,
    /// Said once: no more heaps of this kind can be made.
    refused: bool,
}
// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Pool {}

static POOLS: Mutex<[Pool; 4]> = Mutex::new([
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
    Pool { heaps: Vec::new(), refused: false },
]);

/// Buffers placed, buffers given back, pieces lost (a buffer that took no
/// private data), heaps released.
static COUNT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn pools() -> std::sync::MutexGuard<'static, [Pool; 4]> {
    POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A piece of `len` bytes of a heap of `kind`: the heap, its number and the
/// offset. Taken from the fullest heap with a free piece that long (module
/// comment, "Heaps go back"), first fit within it; a heap is made when none
/// has room.
///
/// `POOLS` protects the table only: the heap is made with no lock held, so
/// that a creation (a driver call of 128 MiB) never holds up the buffers the
/// host gives back ([`put_back`]) or another take that finds room. The made
/// heap is then installed under the lock, in a free number looked for again
/// (one may have been released meanwhile), with its first piece cut from it.
/// A heap is in `POOLS` only once installed, so nothing cuts from it or
/// releases it before. Two takes short of room at once make a heap each; one
/// that empties goes by the rule for empty heaps, as any other.
#[track_caller]
fn take(device: &ID3D12Device, kind: Kind, len: u64) -> Option<(ID3D12Heap, usize, u64)> {
    {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let fullest = pool
            .heaps
            .iter()
            .enumerate()
            .filter_map(|(i, h)| {
                let h = h.as_ref()?;
                let (at, n) = h.free.first_fit(len)?;
                Some((h.free.bytes, i, at, n))
            })
            .min_by_key(|&(free, ..)| free);
        if let Some((_, i, at, n)) = fullest
            && let Some(h) = pool.heaps[i].as_mut()
        {
            h.free.carve(at, n, len);
            h.empty_since = None;
            return Some((h.heap.clone(), i, at));
        }
        if pool.refused {
            return None;
        }
    }
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: match kind {
            Kind::Card => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Kind::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            Kind::ReadBack => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            Kind::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { device.CreateHeap(&desc, &mut heap) };
    let Some(heap) = made.ok().and(heap) else {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        if !pool.refused {
            pool.refused = true;
            tracing::warn!(kind = kind as usize, "no heap for placed buffers: buffers of this kind are committed from now on");
        }
        return None;
    };
    crate::made::at("heap of placed buffers", HEAP);
    crate::hostmem::heap_of_pieces(kind.place(), HEAP);
    crate::host::name(&heap, || "a heap of placed buffers".into());
    let made = Heap { heap: heap.clone(), free: FreeList::after_first(HEAP, len), empty_since: None };
    let mut pools = pools();
    let pool = &mut pools[kind as usize];
    let number = match pool.heaps.iter().position(Option::is_none) {
        Some(i) => {
            pool.heaps[i] = Some(made);
            i
        }
        None => {
            pool.heaps.push(Some(made));
            pool.heaps.len() - 1
        }
    };
    Some((heap, number, 0))
}

/// Gives a placed buffer's piece back ([`put_back`]), counted.
fn give(kind: Kind, heap: usize, at: u64, len: u64) {
    put_back(kind, heap, at, len);
    COUNT[1].fetch_add(1, Ordering::Relaxed);
}

/// A piece free again: joined with the free pieces beside it. A heap it
/// leaves empty is released unless it is its kind's spare (module comment,
/// "Heaps go back").
fn put_back(kind: Kind, heap: usize, at: u64, len: u64) {
    let released = {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let Some(Some(h)) = pool.heaps.get_mut(heap) else { return };
        h.free.give_back(at, len);
        if !h.empty() {
            return;
        }
        if kind == Kind::Card {
            h.empty_since = Some(crate::host::now_ms());
        }
        if pool.heaps.iter().enumerate().any(|(i, h)| i != heap && h.as_ref().is_some_and(Heap::empty)) {
            pool.heaps[heap].take()
        } else {
            None
        }
    };
    // Dropped outside the lock: the host's release of the heap.
    release(kind, released);
}

fn release(kind: Kind, released: Option<Heap>) {
    if let Some(h) = released {
        crate::hostmem::heap_of_pieces_gone(kind.place(), HEAP);
        COUNT[3].fetch_add(1, Ordering::Relaxed);
        drop(h);
    }
}

fn spare_idle(empty_since: Option<u64>, now: u64) -> bool {
    empty_since.is_some_and(|since| now.saturating_sub(since) >= SPARE_IDLE_MS)
}

/// Releases a cold, fully empty DEFAULT heap under local memory pressure.
/// The pool lock covers the age check and removal, so a racing allocation
/// either gets the heap and clears its age or searches for another one.
pub(crate) fn trim_idle_card_spare() {
    if !crate::cardmem::tight_budget() || !crate::cardmem::figures().is_some_and(|f| f.used >= f.target()) {
        return;
    }
    let now = crate::host::now_ms();
    let released = {
        let mut pools = pools();
        pools[Kind::Card as usize].heaps.iter_mut()
            .find(|h| h.as_ref().is_some_and(|h| spare_idle(h.empty_since, now)))
            .and_then(Option::take)
    };
    release(Kind::Card, released);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bitmap of the heap's 64 KiB steps as the reference: `true` is taken.
    struct Model(Vec<bool>);

    impl Model {
        fn new() -> Model {
            Model(vec![false; (HEAP / STEP) as usize])
        }
        fn mark(&mut self, at: u64, len: u64, taken: bool) {
            for step in (at / STEP)..((at + len) / STEP) {
                assert_ne!(self.0[step as usize], taken, "step {step} {} twice", if taken { "taken" } else { "freed" });
                self.0[step as usize] = taken;
            }
        }
        /// The free extents as the list should hold them: maximal runs of free steps.
        fn free_extents(&self) -> Vec<(u64, u64)> {
            let mut out: Vec<(u64, u64)> = Vec::new();
            for (i, &taken) in self.0.iter().enumerate() {
                if taken {
                    continue;
                }
                let at = i as u64 * STEP;
                match out.last_mut() {
                    Some(last) if last.0 + last.1 == at => last.1 += STEP,
                    _ => out.push((at, STEP)),
                }
            }
            out
        }
    }

    struct Xorshift(u64);
    impl Xorshift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn check(list: &FreeList, model: &Model) {
        let extents: Vec<(u64, u64)> = list.pieces.iter().map(|(&a, &n)| (a, n)).collect();
        assert_eq!(extents, model.free_extents(), "the list is the model's maximal free runs (so none touch)");
        assert_eq!(list.bytes, extents.iter().map(|e| e.1).sum::<u64>(), "the byte count follows the pieces");
    }

    #[test]
    fn a_first_piece_taken_leaves_the_rest_and_a_give_back_joins_both_sides() {
        let mut list = FreeList::after_first(HEAP, 4 * STEP);
        assert_eq!(list.bytes, HEAP - 4 * STEP);
        assert_eq!(list.first_fit(STEP), Some((4 * STEP, HEAP - 4 * STEP)));
        assert_eq!(list.first_fit(HEAP), None);
        let (at, n) = list.first_fit(2 * STEP).unwrap();
        list.carve(at, n, 2 * STEP);
        assert_eq!(list.pieces.iter().map(|(&a, &n)| (a, n)).collect::<Vec<_>>(), [(6 * STEP, HEAP - 6 * STEP)]);
        // Giving the first piece back leaves a hole before the free run, then the middle joins all three.
        list.give_back(0, 2 * STEP);
        assert_eq!(list.pieces.len(), 2);
        list.give_back(2 * STEP, 2 * STEP);
        assert_eq!(list.pieces.len(), 2, "the piece at 4..6 steps is still taken");
        list.give_back(4 * STEP, 2 * STEP);
        assert_eq!(list.pieces.iter().map(|(&a, &n)| (a, n)).collect::<Vec<_>>(), [(0, HEAP)]);
        assert_eq!(list.bytes, HEAP);
    }

    #[test]
    fn the_list_matches_a_bitmap_through_random_takes_and_give_backs() {
        let mut rng = Xorshift(0x1234_5678_9ABC_DEF1);
        let (mut list, mut model) = (FreeList::after_first(HEAP, 0), Model::new());
        let mut live: Vec<(u64, u64)> = Vec::new();
        for round in 0..20_000 {
            let take = live.is_empty() || (rng.next() % 100 < 55 && list.bytes >= STEP);
            if take {
                // Mostly small buffers, now and then a big one, as a frame's buffers are.
                let steps = if rng.next() % 16 == 0 { 1 + rng.next() % 256 } else { 1 + rng.next() % 6 };
                let len = steps * STEP;
                match list.first_fit(len) {
                    Some((at, n)) => {
                        list.carve(at, n, len);
                        model.mark(at, len, true);
                        live.push((at, len));
                    }
                    None => assert!(model.free_extents().iter().all(|e| e.1 < len), "no fit was refused wrongly"),
                }
            } else {
                let (at, len) = live.swap_remove((rng.next() % live.len() as u64) as usize);
                list.give_back(at, len);
                model.mark(at, len, false);
            }
            if round % 97 == 0 {
                check(&list, &model);
            }
        }
        check(&list, &model);
        for (at, len) in live.drain(..) {
            list.give_back(at, len);
            model.mark(at, len, false);
        }
        check(&list, &model);
        assert_eq!(list.pieces.len(), 1, "everything given back is one piece again");
        assert_eq!(list.bytes, HEAP);
    }

    #[test]
    fn a_checkerboard_heap_refuses_what_only_a_contiguous_run_could_hold() {
        // Every other step free: HEAP / STEP / 2 pieces of one step, none able to hold two.
        let steps = HEAP / STEP;
        let mut list = FreeList::after_first(HEAP, 0);
        let (at, n) = list.first_fit(HEAP).unwrap();
        list.carve(at, n, HEAP);
        for i in (0..steps).step_by(2) {
            list.give_back(i * STEP, STEP);
        }
        assert_eq!(list.pieces.len() as u64, steps / 2);
        assert_eq!(list.bytes, HEAP / 2);
        assert_eq!(list.first_fit(2 * STEP), None, "half the heap is free and none of it holds two steps");
        assert_eq!(list.first_fit(STEP), Some((0, STEP)));
    }

    /// Synthetic microbenchmark of the free list alone, no device and no lock: the cost of one first-fit
    /// choice by how many free pieces a heap holds, and of a give-back. It says nothing about a frame's time.
    /// `cargo test -p soprano-gpu --lib --release heaps::tests::free_list_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "synthetic microbenchmark; prints figures"]
    fn free_list_cost() {
        let steps = HEAP / STEP;
        for pieces in [1u64, 16, 128, 512, steps / 2] {
            // `pieces` one-step free pieces spread over the heap, the rest taken: the worst case for a wide request.
            let mut list = FreeList::after_first(HEAP, 0);
            let (at, n) = list.first_fit(HEAP).unwrap();
            list.carve(at, n, HEAP);
            for k in 0..pieces {
                list.give_back(k * (steps / pieces) * STEP, STEP);
            }
            let tries = 20_000u32;
            let began = std::time::Instant::now();
            let mut found = 0u32;
            for _ in 0..tries {
                // A request no piece holds scans every piece; one step is found at the first.
                found += u32::from(std::hint::black_box(&list).first_fit(2 * STEP).is_some());
            }
            let scan_ns = began.elapsed().as_nanos() as f64 / f64::from(tries);
            let began = std::time::Instant::now();
            for _ in 0..tries {
                std::hint::black_box(list.first_fit(STEP));
            }
            let hit_ns = began.elapsed().as_nanos() as f64 / f64::from(tries);
            println!("free pieces {pieces:5}: first fit of a miss (full scan) {scan_ns:9.1} ns, of a hit at the front {hit_ns:7.1} ns (found {found})");
        }
        // Give-backs into a heap of many pieces: a tree, so the cost grows slowly.
        let mut list = FreeList::after_first(HEAP, 0);
        let (at, n) = list.first_fit(HEAP).unwrap();
        list.carve(at, n, HEAP);
        let began = std::time::Instant::now();
        for i in 0..steps / 2 {
            list.give_back(i * 2 * STEP, STEP);
        }
        println!("{} give-backs into a heap growing to {} pieces: {:.1} ns each", steps / 2, list.pieces.len(), began.elapsed().as_nanos() as f64 / (steps / 2) as f64);
    }

    #[test]
    fn trim_requires_a_continuously_empty_spare() {
        assert!(!spare_idle(None, 20_000));
        assert!(!spare_idle(Some(1_000), 999));
        assert!(!spare_idle(Some(1_000), 1_000 + SPARE_IDLE_MS - 1));
        assert!(spare_idle(Some(1_000), 1_000 + SPARE_IDLE_MS));
        assert!(!spare_idle(Some(6_001), 6_001));
    }
}

/// The piece a placed buffer lies in, given back when the host destroys the
/// buffer: private data of the buffer, a minimal COM object (its first
/// field the table of `IUnknown`'s three methods). Its bytes are counted in
/// `pool` (`crate::hostmem`) while it is taken.
#[repr(C)]
struct Piece {
    methods: &'static Methods,
    refs: AtomicU32,
    pool: crate::hostmem::Pool,
    kind: Kind,
    heap: usize,
    at: u64,
    len: u64,
}

#[repr(C)]
struct Methods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods { query: Piece::query, add_ref: Piece::add_ref, release: Piece::release };

/// The key of a [`Piece`] in a buffer's private data.
const KEY: GUID = GUID::from_u128(0x8f3a_2c51_6d0b_4e7a_9c14_5b2e_71d8_a6f3);

impl Piece {
    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller's pointers; `this` is a live `Piece`.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                Piece::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        unsafe { &*this.cast::<Piece>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        let left = unsafe { &*this.cast::<Piece>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `buffer`.
            let piece = unsafe { Box::from_raw(this.cast::<Piece>()) };
            crate::hostmem::piece_back(piece.pool, piece.kind.place(), piece.len);
            give(piece.kind, piece.heap, piece.at, piece.len);
        }
        left
    }
}

/// A buffer of `size` bytes of `kind` for `pool`, placed in a heap of ours,
/// starting in `state` with `flags`; `None` where it is too large for one
/// or no heap can be made (the caller makes a committed one, as before).
/// Its bytes are not zeroed.
#[track_caller]
pub(crate) fn buffer(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    let len = size.max(1).next_multiple_of(STEP);
    if len > MOST {
        return None;
    }
    let (heap, number, at) = take(device, kind, len)?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a heap of ours and a piece of it nothing else lies in.
    let placed = unsafe { device.CreatePlacedResource(&heap, at, &desc, state, None, &mut made) };
    let Some(buffer) = placed.as_ref().ok().and(made) else {
        give(kind, number, at, len);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = ?placed.err(),
                size,
                kind = kind as usize,
                "a buffer could not be placed in a heap of ours: committed instead (said once)"
            );
        });
        return None;
    };
    let piece = Box::into_raw(Box::new(Piece {
        methods: &METHODS,
        refs: AtomicU32::new(1),
        pool,
        kind,
        heap: number,
        at,
        len,
    }));
    // SAFETY: a COM object of ours, its first field its method table; the
    // `IUnknown` made here owns the reference it was made with.
    let unknown = unsafe { IUnknown::from_raw(piece.cast()) };
    // SAFETY: a plain call on a live buffer; the host takes a reference of
    // its own, and releases it when it destroys the buffer.
    if unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) }.is_err() {
        // The piece is given back when `unknown` goes, right here: keep it
        // out of the heap instead, so that nothing else is placed in it
        // while this buffer lives.
        std::mem::forget(unknown);
        COUNT[2].fetch_add(1, Ordering::Relaxed);
    }
    // Counted while taken; a lost piece stays counted, as it stays taken.
    crate::hostmem::piece(pool, kind.place(), len);
    COUNT[0].fetch_add(1, Ordering::Relaxed);
    Some(buffer)
}

/// A piece of a heap of ours with no buffer placed in it: memory that tiles of a reserved
/// resource are mapped to (`crate::sparse`). Counted in its pool (`crate::hostmem`) while it is
/// held, and given back when it is dropped: its holder drops it only once no tile is mapped to
/// it and no submission that may use it is running, so a piece is never another buffer's while
/// the card may reach it through a mapping.
/// A piece that was one buffer's is another's only in a later submission: D3D12 needs no
/// aliasing barrier there ("the synchronization definition of ExecuteCommandLists is equivalent
/// to an aliasing barrier", `CreatePlacedResource`), and a buffer needs no initialization.
pub(crate) struct Tiles {
    heap: ID3D12Heap,
    number: usize,
    at: u64,
    len: u64,
    kind: Kind,
    pool: crate::hostmem::Pool,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Tiles {}
// SAFETY: as above.
unsafe impl Sync for Tiles {}

impl Tiles {
    /// The heap it lies in.
    pub(crate) fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    /// Its offset in the heap, in bytes (on 64 KiB, a tile's size).
    pub(crate) fn at(&self) -> u64 {
        self.at
    }
}

impl Drop for Tiles {
    fn drop(&mut self) {
        crate::hostmem::piece_back(self.pool, self.kind.place(), self.len);
        put_back(self.kind, self.number, self.at, self.len);
    }
}

/// A piece of `len` bytes (whole 64 KiB tiles, at most the largest piece a buffer is cut from)
/// of a heap of `kind` for `pool`, with no buffer in it; `None` where it is larger or no heap
/// has room and none can be made.
pub(crate) fn tiles(device: &ID3D12Device, kind: Kind, pool: crate::hostmem::Pool, len: u64) -> Option<Tiles> {
    if len == 0 || !len.is_multiple_of(STEP) || len > MOST {
        return None;
    }
    let (heap, number, at) = take(device, kind, len)?;
    crate::hostmem::piece(pool, kind.place(), len);
    Some(Tiles { heap, number, at, len, kind, pool })
}

/// For the line of `crate::made`: buffers placed and given back since the
/// start, pieces lost, heaps held, heaps released since the start.
pub(crate) fn counts() -> [u64; 5] {
    let heaps = pools().iter().map(|p| p.heaps.iter().flatten().count() as u64).sum();
    [
        COUNT[0].load(Ordering::Relaxed),
        COUNT[1].load(Ordering::Relaxed),
        COUNT[2].load(Ordering::Relaxed),
        heaps,
        COUNT[3].load(Ordering::Relaxed),
    ]
}
