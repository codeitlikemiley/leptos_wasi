//! Thread-local lock-free `talc` allocator for multi-threaded WASIX guests.
//!
//! Under `wasm32-wasmer-wasi`, musl's default `malloc` uses a single global
//! lock across all WASIX threads, causing severe cross-core contention on
//! allocation-heavy SSR routes. This allocator gives each thread its own
//! unsynchronized `TalcCell` arena so same-thread alloc/dealloc takes zero
//! locks and zero atomics, while cross-thread frees route safely through a
//! per-heap remote-free inbox.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use talc::{TalcCell, source::Manual};

const HEADER_ALIGN: usize = 16;
const MAX_LOCAL_SIZE: usize = 64 * 1024;
const ARENA_CHUNK_SIZE: usize = 512 * 1024;
const PTR_SIZE: usize = core::mem::size_of::<*const ThreadHeap>();

struct RemoteEntry {
    ptr: *mut u8,
    layout: Layout,
}

// SAFETY: `ptr` points to a heap allocation owned by its `ThreadHeap` and is
// only transferred back to that owning thread for deallocation.
unsafe impl Send for RemoteEntry {}

struct ThreadHeap {
    talc: TalcCell<Manual>,
    has_remote: AtomicBool,
    remote_frees: Mutex<Vec<RemoteEntry>>,
}

impl ThreadHeap {
    fn new_leaked() -> *const Self {
        let heap = Self {
            talc: TalcCell::new(Manual),
            has_remote: AtomicBool::new(false),
            remote_frees: Mutex::new(Vec::new()),
        };
        let layout = Layout::new::<Self>();
        // Allocate via `System` directly so TLS heap init never recurses into
        // `#[global_allocator]`.
        let raw = unsafe { System.alloc(layout) }.cast::<Self>();
        if raw.is_null() {
            return ptr::null();
        }
        unsafe { raw.write(heap) };
        let heap_ref = unsafe { &*raw };
        if !heap_ref.grow_arena() {
            return ptr::null();
        }
        raw.cast_const()
    }

    fn grow_arena(&self) -> bool {
        let Ok(layout) =
            Layout::from_size_align(ARENA_CHUNK_SIZE, HEADER_ALIGN)
        else {
            return false;
        };
        let chunk = unsafe { System.alloc(layout) };
        if chunk.is_null() {
            return false;
        }
        unsafe { self.talc.claim(chunk, ARENA_CHUNK_SIZE).is_some() }
    }

    #[inline]
    fn drain_remote(&self) {
        if !self.has_remote.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut list) = self.remote_frees.try_lock() {
            for entry in list.drain(..) {
                unsafe { self.talc.dealloc(entry.ptr, entry.layout) };
            }
            if list.is_empty() {
                self.has_remote.store(false, Ordering::Relaxed);
            }
        }
    }
}

thread_local! {
    static LOCAL_HEAP: Cell<*const ThreadHeap> = const { Cell::new(ptr::null()) };
    static IN_ALLOC: Cell<bool> = const { Cell::new(false) };
}

pub struct ShardedWasixAlloc;

#[inline]
fn current_heap() -> *const ThreadHeap {
    LOCAL_HEAP.with(|cell| {
        let ptr = cell.get();
        if !ptr.is_null() {
            return ptr;
        }
        let created = ThreadHeap::new_leaked();
        cell.set(created);
        created
    })
}

#[inline]
unsafe fn alloc_system(layout: Layout) -> *mut u8 {
    let pad = layout.align().max(HEADER_ALIGN);
    let Some(total_size) = layout.size().checked_add(pad) else {
        return ptr::null_mut();
    };
    let Ok(total_layout) = Layout::from_size_align(total_size, pad) else {
        return ptr::null_mut();
    };
    let base = unsafe { System.alloc(total_layout) };
    if base.is_null() {
        return ptr::null_mut();
    }
    let user = unsafe { base.add(pad) };
    let slot = unsafe { user.sub(PTR_SIZE) }.cast::<*const ThreadHeap>();
    unsafe { slot.write(ptr::null()) };
    user
}

unsafe impl GlobalAlloc for ShardedWasixAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == 0 {
            return layout.align() as *mut u8;
        }
        if layout.align() > HEADER_ALIGN || layout.size() > MAX_LOCAL_SIZE {
            return unsafe { alloc_system(layout) };
        }
        // Guard against re-entrancy (e.g. Mutex/Vec growth inside drain_remote).
        let reentrant = IN_ALLOC.with(|flag| {
            if flag.get() {
                true
            } else {
                flag.set(true);
                false
            }
        });
        if reentrant {
            return unsafe { alloc_system(layout) };
        }

        let res = (|| {
            let heap_ptr = current_heap();
            if heap_ptr.is_null() {
                return unsafe { alloc_system(layout) };
            }
            let heap = unsafe { &*heap_ptr };
            heap.drain_remote();

            let Some(total_size) = layout.size().checked_add(HEADER_ALIGN)
            else {
                return ptr::null_mut();
            };
            let Ok(total_layout) =
                Layout::from_size_align(total_size, HEADER_ALIGN)
            else {
                return ptr::null_mut();
            };
            let mut base = unsafe { heap.talc.alloc(total_layout) };
            if base.is_null() {
                if heap.grow_arena() {
                    base = unsafe { heap.talc.alloc(total_layout) };
                }
                if base.is_null() {
                    return unsafe { alloc_system(layout) };
                }
            }
            let user = unsafe { base.add(HEADER_ALIGN) };
            let slot =
                unsafe { user.sub(PTR_SIZE) }.cast::<*const ThreadHeap>();
            unsafe { slot.write(heap_ptr) };
            user
        })();

        IN_ALLOC.with(|flag| flag.set(false));
        res
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() == 0 || ptr.is_null() {
            return;
        }
        let owner =
            unsafe { ptr.sub(PTR_SIZE).cast::<*const ThreadHeap>().read() };
        if owner.is_null() {
            let pad = layout.align().max(HEADER_ALIGN);
            let base = unsafe { ptr.sub(pad) };
            let total_layout = unsafe {
                Layout::from_size_align_unchecked(layout.size() + pad, pad)
            };
            unsafe { System.dealloc(base, total_layout) };
            return;
        }

        let base = unsafe { ptr.sub(HEADER_ALIGN) };
        let total_layout = unsafe {
            Layout::from_size_align_unchecked(
                layout.size() + HEADER_ALIGN,
                HEADER_ALIGN,
            )
        };

        let same_thread = LOCAL_HEAP.with(|cell| cell.get() == owner);
        if same_thread {
            let heap = unsafe { &*owner };
            unsafe { heap.talc.dealloc(base, total_layout) };
        } else {
            // Cross-thread free: queue into owner's remote inbox.
            IN_ALLOC.with(|flag| {
                let prev = flag.replace(true);
                let heap = unsafe { &*owner };
                if let Ok(mut list) = heap.remote_frees.lock() {
                    list.push(RemoteEntry {
                        ptr: base,
                        layout: total_layout,
                    });
                    heap.has_remote.store(true, Ordering::Release);
                }
                flag.set(prev);
            });
        }
    }
}
