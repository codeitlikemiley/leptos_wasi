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
const MAX_LOCAL_ALIGN: usize = 4096;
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
            Layout::from_size_align(ARENA_CHUNK_SIZE, MAX_LOCAL_ALIGN)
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
        if layout.align() > MAX_LOCAL_ALIGN || layout.size() > MAX_LOCAL_SIZE {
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

            let pad = layout.align().max(HEADER_ALIGN);
            let Some(total_size) = layout.size().checked_add(pad) else {
                return ptr::null_mut();
            };
            let Ok(total_layout) = Layout::from_size_align(total_size, pad)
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
            let user = unsafe { base.add(pad) };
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

        let pad = layout.align().max(HEADER_ALIGN);
        let base = unsafe { ptr.sub(pad) };
        let total_layout = unsafe {
            Layout::from_size_align_unchecked(layout.size() + pad, pad)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_small_overaligned_and_fallback_layouts() {
        let alloc = ShardedWasixAlloc;
        let layouts = [
            Layout::from_size_align(0, 1).unwrap(),
            Layout::from_size_align(0, 64).unwrap(),
            Layout::from_size_align(1, 1).unwrap(),
            Layout::from_size_align(24, 8).unwrap(),
            Layout::from_size_align(64, 16).unwrap(),
            Layout::from_size_align(256, 64).unwrap(),
            Layout::from_size_align(512, 256).unwrap(),
            Layout::from_size_align(4096, 4096).unwrap(),
            // Exceeds MAX_LOCAL_ALIGN -> System fallback.
            Layout::from_size_align(8192, 8192).unwrap(),
            // Exceeds MAX_LOCAL_SIZE -> System fallback.
            Layout::from_size_align(MAX_LOCAL_SIZE + 64, 64).unwrap(),
        ];

        let mut ptrs = Vec::new();
        for layout in layouts {
            let ptr = unsafe { alloc.alloc(layout) };
            assert!(!ptr.is_null(), "allocation failed for {layout:?}");
            assert_eq!(
                ptr as usize % layout.align(),
                0,
                "pointer misaligned for {layout:?}"
            );
            if layout.size() > 0 {
                unsafe { ptr::write_bytes(ptr, 0xA5, layout.size()) };
            }
            ptrs.push((ptr, layout));
        }

        for (ptr, layout) in ptrs {
            unsafe { alloc.dealloc(ptr, layout) };
        }
    }

    #[test]
    fn cross_thread_dealloc_of_overaligned_block() {
        let alloc = ShardedWasixAlloc;
        let layout = Layout::from_size_align(256, 64).unwrap();
        let ptr = unsafe { alloc.alloc(layout) } as usize;
        assert_ne!(ptr, 0);
        assert_eq!(ptr % 64, 0);

        std::thread::spawn(move || {
            let alloc = ShardedWasixAlloc;
            unsafe { alloc.dealloc(ptr as *mut u8, layout) };
        })
        .join()
        .unwrap();

        // Trigger remote drain on the owning thread.
        let p2 = unsafe { alloc.alloc(layout) };
        assert!(!p2.is_null());
        unsafe { alloc.dealloc(p2, layout) };
    }
}
